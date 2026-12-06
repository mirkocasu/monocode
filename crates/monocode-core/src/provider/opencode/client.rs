//! OpenCode's versioned HTTP API.
use super::*;
use base64::Engine;

#[derive(Clone)]
pub(super) struct Client {
    pub url: String,
    pub directory: String,
    pub v2: bool,
    pub password: Option<String>,
    agent: ureq::Agent,
    /// A read of the event stream gives up after `deadlines::OPENCODE_STREAM_POLL`
    /// so the reader can notice Stop; a quiet stream is not an error. Nothing
    /// else can interrupt a blocked read, as ureq keeps the socket to itself.
    stream_agent: ureq::Agent,
}
impl Client {
    pub fn new(url: String, directory: String, v2: bool, password: Option<String>) -> Self {
        Self {
            url,
            directory,
            v2,
            password,
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(15))
                .max_idle_connections(0)
                .build(),
            stream_agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(15))
                .timeout_read(deadlines::OPENCODE_STREAM_POLL)
                .max_idle_connections(0)
                .build(),
        }
    }
    pub fn path(&self, path: &str) -> String {
        if self.v2 {
            format!("/api{path}")
        } else {
            path.into()
        }
    }
    fn wire(&self, method: &str, path: &str) -> ureq::Request {
        self.wire_on(&self.agent, method, path)
            .set("Connection", "close")
    }
    fn wire_on(&self, agent: &ureq::Agent, method: &str, path: &str) -> ureq::Request {
        let mut request = agent.request(
            method,
            &format!("{}{}", self.url.trim_end_matches('/'), path),
        );
        if !self.directory.is_empty() {
            request = request
                .query("directory", &self.directory)
                .set("x-opencode-directory", &encode(&self.directory));
        }
        if let Some(password) = &self.password {
            let auth =
                base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
            request = request.set("Authorization", &format!("Basic {auth}"));
        }
        request
    }
    pub fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        self.request_timeout(method, path, body, Duration::from_secs(30))
    }
    pub fn request_timeout(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let mut value = self.request_raw(method, path, body, timeout)?;
        if value.get("data").is_some() {
            value = value["data"].take();
        }
        Ok(value)
    }
    fn request_raw(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let wire = self.wire(method, path).timeout(timeout);
        let response = if let Some(body) = body {
            wire.set("Content-Type", "application/json")
                .send_string(&body.to_string())
        } else {
            wire.call()
        };
        let response = match response {
            Ok(response) => response,
            Err(ureq::Error::Status(code, response)) => {
                let body = response.into_string().unwrap_or_default();
                return Err(format!("OpenCode HTTP {code}: {body}"));
            }
            Err(error) => return Err(format!("OpenCode HTTP request failed: {error}")),
        };
        let text = response.into_string().map_err(|e| e.to_string())?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| format!("OpenCode returned invalid JSON: {e}"))
    }
    pub fn events(&self, send: mpsc::Sender<Wire>, stop: Arc<AtomicBool>) {
        let client = self.clone();
        thread::spawn(move || {
            let result = (|| -> Result<(), String> {
                let body = client.event_body(&stop)?;
                send.send(Wire::Connected).map_err(|e| e.to_string())?;
                let mut reader = BufReader::new(body);
                let mut line = Vec::new();
                let mut data = String::new();
                loop {
                    // A read that times out keeps what it has in `line`.
                    let bytes = match reader.read_until(b'\n', &mut line) {
                        Err(error) if is_timeout(&error) => {
                            if stop.load(Ordering::Relaxed) {
                                return Ok(());
                            }
                            continue;
                        }
                        read => read.map_err(|e| e.to_string())?,
                    };
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    if bytes == 0 {
                        return Err("OpenCode event stream ended unexpectedly.".into());
                    }
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim_end_matches(['\r', '\n']);
                    if text.is_empty() {
                        if !data.is_empty() {
                            if let Ok(event) = serde_json::from_str::<Value>(data.trim_end()) {
                                if send.send(Wire::Frame(event)).is_err() {
                                    return Ok(());
                                }
                            }
                            data.clear();
                        }
                    } else if let Some(part) = text.strip_prefix("data:") {
                        data.push_str(part.strip_prefix(' ').unwrap_or(part));
                        data.push('\n');
                    }
                    line.clear();
                }
            })();
            if let Err(error) = result {
                if !stop.load(Ordering::Relaxed) {
                    let _ = send.send(Wire::Ended(error));
                }
            }
        });
    }
    /// The open event stream. A quiet stream stays open. A response head
    /// that takes longer than one poll is asked for again, until the stream's
    /// startup deadline.
    fn event_body(&self, stop: &AtomicBool) -> Result<Box<dyn Read + Send + Sync>, String> {
        let started = Instant::now();
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            match self
                .wire_on(&self.stream_agent, "GET", &self.path("/event"))
                .set("Accept", "text/event-stream")
                // A read that times out inside a gzip decoder could lose part
                // of an event, so the stream comes uncompressed.
                .set("Accept-Encoding", "identity")
                .call()
            {
                Ok(response) => return Ok(response.into_reader()),
                Err(ureq::Error::Status(code, _)) => {
                    return Err(format!("OpenCode event stream failed: HTTP {code}"))
                }
                Err(ureq::Error::Transport(error))
                    if std::error::Error::source(&error)
                        .and_then(|source| source.downcast_ref::<std::io::Error>())
                        .is_some_and(is_timeout)
                        && started.elapsed() < deadlines::OPENCODE_STARTUP => {}
                Err(error) => return Err(format!("OpenCode event stream failed: {error}")),
            }
        }
    }
    pub fn session(&self, request: &Request) -> Result<String, String> {
        let permissions = self.permissions(request);
        if let Some(id) = &request.provider_id {
            match self.request("GET", &self.path(&format!("/session/{}", encode(id))), None) {
                Ok(session) => {
                    let directory = session["directory"]
                        .as_str()
                        .or_else(|| session["location"]["directory"].as_str());
                    let mut resolved = session["id"].as_str().unwrap_or(id).to_owned();
                    if directory.is_some_and(|directory| {
                        normalize_directory(directory) != normalize_directory(&self.directory)
                    }) {
                        let fork = match self.request(
                            "POST",
                            &self.path(&format!("/session/{}/fork", encode(id))),
                            Some(json!({})),
                        ) {
                            Err(error)
                                if error.contains("HTTP 404")
                                    || error.contains("empty_session") =>
                            {
                                return self.create_session(permissions);
                            }
                            result => result?,
                        };
                        resolved = fork["id"]
                            .as_str()
                            .ok_or("OpenCode fork returned no session id")?
                            .into();
                        if self.v2 {
                            let moved = self
                                .request(
                                    "POST",
                                    &self.path(&format!("/session/{}/move", encode(&resolved))),
                                    Some(json!({"directory":self.directory,"delivery":"queue"})),
                                )
                                .and_then(|_| {
                                    self.request(
                                        "GET",
                                        &self.path(&format!("/session/{}", encode(&resolved))),
                                        None,
                                    )
                                });
                            if !moved
                                .as_ref()
                                .ok()
                                .and_then(|v| {
                                    v["location"]["directory"]
                                        .as_str()
                                        .or_else(|| v["directory"].as_str())
                                })
                                .is_some_and(|directory| {
                                    normalize_directory(directory)
                                        == normalize_directory(&self.directory)
                                })
                            {
                                let _ = self.request(
                                    "DELETE",
                                    &self.path(&format!("/session/{}", encode(&resolved))),
                                    None,
                                );
                                return Err(
                                    "OpenCode did not move the forked session into this workspace"
                                        .into(),
                                );
                            }
                        }
                    }
                    // A resumed session keeps the rules it was created with
                    // unless this replaces them.
                    self.request(
                        "PATCH",
                        &self.path(&format!("/session/{}", encode(&resolved))),
                        Some(permissions),
                    )
                    .map_err(|error| {
                        format!("OpenCode did not apply the session's permissions: {error}")
                    })?;
                    self.repair_unsupported_file_turn(&resolved)
                        .map_err(|error| {
                            format!("OpenCode could not repair the session's last turn: {error}")
                        })?;
                    return Ok(resolved);
                }
                Err(error) if error.contains("HTTP 404") || error.contains("empty_session") => {}
                Err(error) => return Err(error),
            }
        }
        self.create_session(permissions)
    }
    fn create_session(&self, permissions: Value) -> Result<String, String> {
        let mut body = permissions;
        if self.v2 {
            body["location"] = json!({"directory":self.directory});
        }
        let session = self.request("POST", &self.path("/session"), Some(body))?;
        session["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "OpenCode returned no session id".into())
    }
    pub fn revert(&self, session: &str, message: &str) -> Result<(), String> {
        let base = format!("/session/{}", encode(session));
        if self.v2 {
            self.request(
                "POST",
                &self.path(&format!("{base}/revert/stage")),
                Some(json!({"messageID":message})),
            )?;
            self.request("POST", &self.path(&format!("{base}/revert/commit")), None)?;
        } else {
            self.request(
                "POST",
                &format!("{base}/revert"),
                Some(json!({"messageID":message})),
            )?;
        }
        Ok(())
    }
    pub fn messages(&self, session: &str) -> Result<Vec<Value>, String> {
        let base = self.path(&format!("/session/{}/message", encode(session)));
        if !self.v2 {
            let messages = self.request("GET", &base, None)?;
            return Ok(messages.as_array().cloned().unwrap_or_default());
        }
        let mut all = Vec::new();
        let mut cursors = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        let mut parent_id: Option<String> = None;
        loop {
            let path = match &cursor {
                Some(next) => format!("{base}?cursor={}&limit=200", encode(next)),
                None => format!("{base}?order=asc&limit=200"),
            };
            let page = self.request_raw("GET", &path, None, Duration::from_secs(30))?;
            let Some(rows) = page["data"].as_array() else {
                return Err("OpenCode returned an invalid message page".into());
            };
            for row in rows {
                let mut row = row.clone();
                let is_wrapped = row.get("info").is_some();
                let role = {
                    let info = row.get("info").unwrap_or(&row);
                    info["role"]
                        .as_str()
                        .or_else(|| info["type"].as_str())
                        .map(str::to_owned)
                };
                if role.as_deref() == Some("user") {
                    let info = row.get("info").unwrap_or(&row);
                    parent_id = info["id"].as_str().map(str::to_owned);
                } else if role.as_deref() == Some("assistant") {
                    if let Some(parent) = &parent_id {
                        let info = if is_wrapped {
                            &mut row["info"]
                        } else {
                            &mut row
                        };
                        if info["parentID"].as_str().is_none() {
                            info["parentID"] = parent.clone().into();
                        }
                    }
                }
                all.push(row);
            }
            let next = if rows.is_empty() {
                None
            } else {
                page["cursor"]["next"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            };
            match next {
                Some(next) => {
                    if !cursors.insert(next.clone()) {
                        return Err("OpenCode repeated a message pagination cursor".into());
                    }
                    cursor = Some(next);
                }
                None => break,
            }
        }
        Ok(all)
    }
    pub fn repair_unsupported_file_turn(&self, session: &str) -> Result<(), String> {
        let rows = self.messages(session)?;
        let media = regex::Regex::new(r#"(?i)file part media type\s+([^\s'\"`]+)"#).unwrap();
        let mut failures = Vec::new();
        for row in &rows {
            let info = row.get("info").unwrap_or(row);
            if info["role"] != "assistant" && info["type"] != "assistant" {
                continue;
            }
            let error = events::error_message(&info["error"]);
            if !error.to_lowercase().contains("functionality not supported") {
                continue;
            }
            let Some(mime) = media
                .captures(&error)
                .map(|capture| capture[1].to_lowercase())
            else {
                continue;
            };
            let Some(parent) = info["parentID"].as_str() else {
                continue;
            };
            let Some(created) = info["time"]["created"].as_f64() else {
                continue;
            };
            let rejected = rows
                .iter()
                .find(|row| row["info"]["id"] == parent || row["id"] == parent)
                .is_some_and(|row| {
                    row["parts"].as_array().into_iter().flatten().any(|part| {
                        part["type"] == "file" && part_mime(part).is_some_and(|value| value == mime)
                    })
                });
            if !rejected {
                continue;
            }
            let later_success = rows.iter().any(|row| {
                let info = row.get("info").unwrap_or(row);
                (info["role"] == "assistant" || info["type"] == "assistant")
                    && info["error"].is_null()
                    && info["time"]["created"]
                        .as_f64()
                        .is_some_and(|time| time > created)
            });
            if !later_success {
                failures.push((parent.to_owned(), created));
            }
        }
        failures.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        if let Some((message, _)) = failures.first() {
            self.revert(session, message)?;
        }
        Ok(())
    }
    fn permissions(&self, request: &Request) -> Value {
        let user_config = has_user_permission_config(&request.cwd, &request.turn.environment);
        self.permissions_with(request.settings.access, user_config)
    }
    fn permissions_with(&self, access: AccessMode, has_user_config: bool) -> Value {
        // OpenCode evaluates session rules after opencode.json (last match wins).
        // When the user configured rules in opencode.json, never send a `*: ask`
        // wildcard that would clobber their allow rules; send an empty ruleset
        // for Supervised (clearing any prior session override on resume) and
        // narrow allow rules for AutoAcceptEdits / stepped-down Auto.
        let rules: Vec<(&str, &str)> = match access {
            AccessMode::FullAccess => vec![("*", "allow")],
            AccessMode::AutoAcceptEdits | AccessMode::Auto => {
                if has_user_config {
                    vec![("question", "allow"), ("edit", "allow")]
                } else {
                    vec![("*", "ask"), ("question", "allow"), ("edit", "allow")]
                }
            }
            AccessMode::Supervised | AccessMode::ReadOnly => {
                if has_user_config {
                    Vec::new()
                } else {
                    vec![("*", "ask"), ("question", "allow")]
                }
            }
        };
        let rows: Vec<_> = rules
            .into_iter()
            .map(|(permission, action)| {
                if self.v2 {
                    json!({"action":permission,"resource":"*","effect":action})
                } else {
                    json!({"permission":permission,"pattern":"*","action":action})
                }
            })
            .collect();
        if self.v2 {
            json!({"permissions":rows})
        } else {
            json!({"permission":rows})
        }
    }
    pub fn prompt(
        &self,
        request: &Request,
        session: &str,
        steer: bool,
        compact: bool,
    ) -> Result<Option<String>, PromptError> {
        let (provider, model) = parse_model(request).map_err(PromptError::pre_submission)?;
        let base = format!("/session/{}", encode(session));
        let variant = request.settings.model_settings.get("variant");
        if self.v2 {
            let mut selected = json!({"providerID":provider,"id":model});
            if let Some(variant) = variant {
                selected["variant"] = variant.clone().into();
            }
            self.request(
                "POST",
                &self.path(&format!("{base}/model")),
                Some(json!({"model":selected})),
            )
            .map_err(PromptError::pre_submission)?;
        }
        if compact {
            let result = if self.v2 {
                self.request(
                    "POST",
                    &self.path(&format!("{base}/compact")),
                    Some(json!({"delivery":"queue"})),
                )
            } else {
                self.request_timeout(
                    "POST",
                    &format!("{base}/summarize"),
                    Some(json!({"providerID":provider,"modelID":model})),
                    Duration::from_secs(30 * 60),
                )
            }
            .map_err(PromptError::post_submission)?;
            return Ok(result["id"].as_str().map(str::to_owned));
        }
        let agent = if access::planning(&request.settings) {
            "plan"
        } else {
            request
                .settings
                .model_settings
                .get("agent")
                .map(String::as_str)
                .filter(|agent| *agent != "plan")
                .unwrap_or("build")
        };
        let parts = parts(request).map_err(PromptError::pre_submission)?;
        let result = if self.v2 {
            self.request(
                "POST",
                &self.path(&format!("{base}/agent")),
                Some(json!({"agent":agent})),
            )
            .map_err(PromptError::pre_submission)?;
            let files: Vec<_> = parts
                .iter()
                .filter(|part| part["type"] == "file")
                .map(|part| json!({"uri":part["url"],"name":part["filename"]}))
                .collect();
            let text = parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            self.request(
                "POST",
                &self.path(&format!("{base}/prompt")),
                Some(
                    json!({"text":text,"files":files,"delivery":if steer {"steer"} else {"queue"}}),
                ),
            )
            .map_err(PromptError::post_submission)?
        } else {
            let mut body = json!({"model":{"providerID":provider,"modelID":model},"agent":agent,"parts":parts});
            if let Some(variant) = variant {
                body["variant"] = variant.clone().into();
            }
            self.request("POST", &format!("{base}/prompt_async"), Some(body))
                .map_err(PromptError::post_submission)?
        };
        Ok(result["id"].as_str().map(str::to_owned))
    }
    pub fn abort(&self, session: &str) {
        let base = format!("/session/{}", encode(session));
        if self.v2 {
            let _ = self.request(
                "POST",
                &format!("{}?resume=false", self.path(&format!("{base}/interrupt"))),
                None,
            );
        } else {
            let _ = self.request("POST", &format!("{base}/abort"), Some(json!({})));
        }
    }
    pub fn permission(&self, session: &str, id: &str, allow: bool) -> Result<(), String> {
        let reply = if allow { "once" } else { "reject" };
        let (path, body) = if self.v2 {
            (
                self.path(&format!(
                    "/session/{}/permission/{}/reply",
                    encode(session),
                    encode(id)
                )),
                json!({"decision":reply}),
            )
        } else {
            (
                format!("/permission/{}/reply", encode(id)),
                json!({"reply":reply}),
            )
        };
        self.request("POST", &path, Some(body)).map(|_| ())
    }
}
fn has_user_permission_config(cwd: &Path, env: &HashMap<String, String>) -> bool {
    let mut candidates = Vec::new();
    if let Some(explicit) = env
        .get("OPENCODE_CONFIG")
        .cloned()
        .or_else(|| std::env::var("OPENCODE_CONFIG").ok())
        .filter(|value| !value.trim().is_empty())
    {
        candidates.push(PathBuf::from(explicit));
    }
    candidates.push(cwd.join("opencode.json"));
    candidates.push(cwd.join("opencode.jsonc"));
    let config_root = env
        .get("XDG_CONFIG_HOME")
        .cloned()
        .or_else(|| std::env::var("XDG_CONFIG_HOME").ok())
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::util::env::home().map(|home| home.join(".config")));
    if let Some(root) = config_root {
        candidates.push(root.join("opencode/opencode.json"));
        candidates.push(root.join("opencode/opencode.jsonc"));
    }
    has_user_permission_config_in(&candidates)
}
fn has_user_permission_config_in(paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| file_defines_permissions(path))
}
fn file_defines_permissions(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut raw = String::new();
    if file.take(512 * 1024).read_to_string(&mut raw).is_err() {
        return false;
    }
    let cleaned = strip_jsonc_comments(&raw);
    let Ok(value) = serde_json::from_str::<Value>(&cleaned) else {
        return false;
    };
    let non_empty = |field: &Value| match field {
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::String(text) => !text.trim().is_empty(),
        _ => false,
    };
    value.get("permissions").is_some_and(non_empty)
        || value.get("permission").is_some_and(non_empty)
}
/// Strip `//` and `/* ... */` comments outside quoted strings (and trailing
/// commas before `}` / `]`) so `opencode.jsonc` parses cleanly as JSON.
fn strip_jsonc_comments(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        no_comments.push(ch);
        i += 1;
    }
    let chars: Vec<char> = no_comments.chars().collect();
    let mut cleaned = String::with_capacity(no_comments.len());
    let mut idx = 0;
    in_string = false;
    escaped = false;
    while idx < chars.len() {
        let c = chars[idx];
        if in_string {
            cleaned.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            cleaned.push(c);
            idx += 1;
            continue;
        }
        if c == ',' {
            let mut look = idx + 1;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            if look < chars.len() && matches!(chars[look], '}' | ']') {
                idx += 1;
                continue;
            }
        }
        cleaned.push(c);
        idx += 1;
    }
    cleaned
}
pub(super) struct PromptError {
    pub message: String,
    pub pre_submission: bool,
}
impl PromptError {
    fn pre_submission(message: String) -> Self {
        Self {
            message,
            pre_submission: true,
        }
    }
    fn post_submission(message: String) -> Self {
        Self {
            message,
            pre_submission: false,
        }
    }
}
pub(super) fn parse_model(request: &Request) -> Result<(&str, &str), String> {
    const INVALID: &str =
        "OpenCode models use provider/model ids. Wait for the catalog to load, then pick a model.";
    let model = request.model.as_deref().ok_or(INVALID)?;
    model
        .split_once('/')
        .filter(|(provider, id)| !provider.is_empty() && !id.is_empty())
        .ok_or_else(|| INVALID.into())
}
fn part_mime(part: &Value) -> Option<String> {
    if let Some(mime) = part["mime"].as_str().filter(|value| !value.is_empty()) {
        return Some(mime.to_lowercase());
    }
    let uri = part["uri"].as_str().or_else(|| part["url"].as_str())?;
    let rest = uri.strip_prefix("data:")?;
    let meta = rest.split_once(',')?.0;
    let mime = meta.split(';').next()?.trim();
    (!mime.is_empty()).then(|| mime.to_lowercase())
}
pub(super) fn encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}
fn normalize_directory(value: &str) -> String {
    value.replace('\\', "/").trim_end_matches('/').into()
}
/// Whether the start of the file reads as text: the whole file is not worth
/// loading to decide how to label it.
fn looks_like_text(path: &Path) -> bool {
    const SNIFF: u64 = 8 * 1024;
    let mut head = Vec::new();
    if std::fs::File::open(path)
        .and_then(|file| file.take(SNIFF).read_to_end(&mut head))
        .is_err()
    {
        return false;
    }
    !head.contains(&0)
        && match std::str::from_utf8(&head) {
            Ok(_) => true,
            // The cut may land inside a character.
            Err(error) => error.error_len().is_none() && head.len() as u64 == SNIFF,
        }
}
fn parts(request: &Request) -> Result<Vec<Value>, String> {
    let mut parts = Vec::new();
    if !request.prompt.is_empty() {
        parts.push(json!({"type":"text","text":request.prompt}));
    }
    for path in &request.turn.attachments {
        let mime = crate::composer::image_mime(path)
            .map(str::to_owned)
            .or_else(|| looks_like_text(path).then(|| "text/plain".into()));
        if let Some(mime) = mime {
            let file = url::Url::from_file_path(path)
                .map_err(|_| "OpenCode attachment path must be absolute")?;
            parts.push(json!({"type":"file","mime":mime,"filename":path.file_name().unwrap_or_default().to_string_lossy(),"url":file.as_str()}));
        }
    }
    Ok(parts)
}
fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;
    use std::net::TcpListener;

    pub(in crate::provider) fn read_head(socket: &mut std::net::TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            if socket.read(&mut byte).unwrap_or(0) == 0 {
                break;
            }
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).to_lowercase()
    }

    /// Answers each request with `reply(method, path)`, as status and body.
    pub(in crate::provider) fn serve(reply: fn(&str, &str) -> (u16, &'static str)) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut socket = socket;
                    let head = read_head(&mut socket);
                    let mut words = head.split_whitespace();
                    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .and_then(|length| length.trim().parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    let _ = socket.read_exact(&mut body);
                    let (status, text) = reply(method, path);
                    let _ = write!(
                        socket,
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                });
            }
        });
        url
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{read_head, serve};
    use super::*;
    use std::net::TcpListener;

    fn quick_polls(mut client: Client) -> Client {
        client.stream_agent = ureq::AgentBuilder::new()
            .timeout_read(Duration::from_millis(100))
            .build();
        client
    }

    fn chunk(text: &str) -> String {
        format!("{:x}\r\n{text}\r\n", text.len())
    }

    #[test]
    fn a_resumed_session_whose_permissions_were_not_applied_is_not_used() {
        let url = serve(
            |method, path| match (method, path.split('?').next().unwrap()) {
                ("get", "/session/ses") => (200, r#"{"id":"ses","directory":"/work"}"#),
                _ => (500, "boom"),
            },
        );
        let client = Client::new(url, "/work".into(), false, None);
        let request = Request {
            owner: None,
            kind: Kind::OpenCode,
            binary: "unused".into(),
            cwd: "/work".into(),
            prompt: String::new(),
            provider_id: Some("ses".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let error = client.session(&request).unwrap_err();
        assert!(
            error.contains("permissions") && error.contains("500"),
            "{error}"
        );
    }

    #[test]
    fn a_resumed_session_whose_broken_turn_cannot_be_repaired_is_not_used() {
        let url = serve(
            |method, path| match (method, path.split('?').next().unwrap()) {
                ("get", "/session/ses") => (200, r#"{"id":"ses","directory":"/work"}"#),
                ("patch", "/session/ses") => (200, "{}"),
                _ => (500, "boom"),
            },
        );
        let client = Client::new(url, "/work".into(), false, None);
        let request = Request {
            owner: None,
            kind: Kind::OpenCode,
            binary: "unused".into(),
            cwd: "/work".into(),
            prompt: String::new(),
            provider_id: Some("ses".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let error = client.session(&request).unwrap_err();
        assert!(error.contains("repair"), "{error}");
    }

    fn frame(wire: Wire) -> Value {
        match wire {
            Wire::Frame(value) => value,
            _ => panic!("expected an event"),
        }
    }

    #[test]
    fn a_quiet_chunked_stream_keeps_its_events_and_closes_when_stopped() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (closed, closed_at) = mpsc::channel();
        let (head, head_at) = mpsc::channel();
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            head.send(read_head(&mut socket)).unwrap();
            let mut write = |text: &str| {
                socket.write_all(text.as_bytes()).unwrap();
                thread::sleep(Duration::from_millis(350));
            };
            write("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n");
            write(&chunk("data: {\"n\":1}\n\n"));
            write(&chunk("data: {\"n\""));
            write(&chunk(":2}\n\n"));
            let mut rest = [0; 8];
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            closed.send(socket.read(&mut rest).unwrap_or(1)).unwrap();
        });
        let client = quick_polls(Client::new(
            url,
            "/work tree".into(),
            false,
            Some("secret".into()),
        ));
        let (send, receive) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        client.events(send, stop.clone());
        assert!(matches!(receive.recv().unwrap(), Wire::Connected));
        assert_eq!(frame(receive.recv().unwrap())["n"], 1);
        assert_eq!(frame(receive.recv().unwrap())["n"], 2);
        let head = head_at.recv().unwrap();
        assert!(head.starts_with("get /event?directory="));
        assert!(head.contains("accept: text/event-stream"));
        assert!(head.contains("x-opencode-directory: %2fwork%20tree"));
        assert!(head.contains("authorization: basic "));
        assert!(head.contains("accept-encoding: identity"));
        stop.store(true, Ordering::Relaxed);
        assert_eq!(closed_at.recv_timeout(Duration::from_secs(8)).unwrap(), 0);
        assert!(receive.try_recv().is_err());
    }

    #[test]
    fn a_stream_whose_head_is_slow_is_asked_for_again() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut slow, _) = listener.accept().unwrap();
            read_head(&mut slow);
            let (mut socket, _) = listener.accept().unwrap();
            read_head(&mut socket);
            socket
                .write_all(b"HTTP/1.0 200 OK\r\n\r\ndata: {\"n\":1}\r\n\r\n")
                .unwrap();
            drop(slow);
        });
        let client = quick_polls(Client::new(url, String::new(), false, None));
        let (send, receive) = mpsc::channel();
        client.events(send, Arc::new(AtomicBool::new(false)));
        assert!(matches!(receive.recv().unwrap(), Wire::Connected));
        assert_eq!(frame(receive.recv().unwrap())["n"], 1);
    }

    #[test]
    fn a_stream_without_chunking_is_read_to_its_end() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            read_head(&mut socket);
            socket
                .write_all(b"HTTP/1.0 200 OK\r\n\r\ndata: {\"n\":1}\r\n\r\n")
                .unwrap();
        });
        let client = quick_polls(Client::new(url, String::new(), false, None));
        let (send, receive) = mpsc::channel();
        client.events(send, Arc::new(AtomicBool::new(false)));
        assert!(matches!(receive.recv().unwrap(), Wire::Connected));
        assert_eq!(frame(receive.recv().unwrap())["n"], 1);
        assert!(matches!(receive.recv().unwrap(), Wire::Ended(_)));
    }

    #[test]
    fn a_refused_stream_reports_its_status() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            read_head(&mut socket);
            socket
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let client = quick_polls(Client::new(url, String::new(), false, None));
        let (send, receive) = mpsc::channel();
        client.events(send, Arc::new(AtomicBool::new(false)));
        let Wire::Ended(error) = receive.recv().unwrap() else {
            panic!("the stream should have failed")
        };
        assert!(error.contains("401"), "{error}");
    }

    #[test]
    fn attachments_are_sorted_into_text_from_their_start() {
        let temp = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = temp.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        assert!(looks_like_text(&write("notes.txt", "héllo\n".as_bytes())));
        assert!(!looks_like_text(&write("blob", &[0, 1, 2])));
        assert!(!looks_like_text(&write("latin", &[b'a', 0xE9, b'b'])));
        let mut cut = vec![b'a'; 8 * 1024 - 1];
        cut.extend("é".as_bytes());
        assert!(looks_like_text(&write("cut", &cut)));
        let mut late = vec![b'a'; 64 * 1024];
        late.push(0);
        assert!(looks_like_text(&write("late", &late)));
        assert!(!looks_like_text(&temp.path().join("missing")));
    }

    #[test]
    fn stale_keep_alive_socket_does_not_fail_subsequent_post_request() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (headers_tx, headers_rx) = mpsc::channel();
        thread::spawn(move || {
            for index in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let head = read_head(&mut socket);
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .and_then(|length| length.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                let _ = socket.read_exact(&mut body);
                headers_tx.send(head).unwrap();
                let text = format!(r#"{{"ok":{index}}}"#);
                // Advertise HTTP/1.1 without Connection: close, then drop the
                // socket immediately like an idle-expired OpenCode v2 server.
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{text}",
                    text.len()
                );
                let _ = socket.flush();
                drop(socket);
            }
        });
        let client = Client::new(url, "/work".into(), true, None);
        assert_eq!(
            client
                .request("POST", "/api/session/s1/model", Some(json!({})))
                .unwrap()["ok"],
            0
        );
        assert_eq!(
            client
                .request("POST", "/api/session/s1/prompt", Some(json!({})))
                .unwrap()["ok"],
            1
        );
        for _ in 0..2 {
            let head = headers_rx.recv().unwrap();
            assert!(
                head.contains("connection: close"),
                "expected Connection: close header: {head}"
            );
        }
    }

    #[test]
    fn v2_messages_paginate_synthesize_parent_id_and_repair_data_uri_files() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (reverted_tx, reverted_rx) = mpsc::channel();
        thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let reverted_tx = reverted_tx.clone();
                thread::spawn(move || {
                    let mut socket = socket;
                    let head = read_head(&mut socket);
                    let mut words = head.split_whitespace();
                    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .and_then(|length| length.trim().parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    let _ = socket.read_exact(&mut body);
                    let (status, text) = match (method, path) {
                        ("get", p) if p.contains("cursor=page2") => (
                            200,
                            r#"{"data":[{"id":"a1","type":"assistant","time":{"created":2},"error":{"message":"Functionality not supported: file part media type application/pdf"}}]}"#,
                        ),
                        ("get", p)
                            if p.contains("/api/session/ses/message")
                                && p.contains("order=asc") =>
                        {
                            (
                                200,
                                r#"{"data":[{"id":"u1","type":"user","time":{"created":1},"parts":[{"type":"file","uri":"data:application/pdf;base64,JVBERi0="}]}],"cursor":{"next":"page2"}}"#,
                            )
                        }
                        ("post", p) if p.starts_with("/api/session/ses/revert/stage") => {
                            let _ = reverted_tx.send(String::from_utf8_lossy(&body).into_owned());
                            (200, "{}")
                        }
                        ("post", p) if p.starts_with("/api/session/ses/revert/commit") => {
                            (200, "{}")
                        }
                        _ => (404, "not found"),
                    };
                    let _ = write!(
                        socket,
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                });
            }
        });
        let client = Client::new(url, "/work".into(), true, None);
        let rows = client.messages("ses").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["parentID"], "u1");
        client.repair_unsupported_file_turn("ses").unwrap();
        let staged: Value =
            serde_json::from_str(&reverted_rx.recv_timeout(Duration::from_secs(5)).unwrap())
                .unwrap();
        assert_eq!(staged["messageID"], "u1");
    }

    #[test]
    fn v2_messages_reject_repeated_pagination_cursor() {
        let url = serve(|_, _| {
            (
                200,
                r#"{"data":[{"id":"u1","type":"user"}],"cursor":{"next":"same"}}"#,
            )
        });
        let client = Client::new(url, "/work".into(), true, None);
        let error = client.messages("ses").unwrap_err();
        assert!(error.contains("repeated"), "{error}");
    }

    #[test]
    fn opencode_permissions_preserve_user_opencode_json_and_step_down_auto() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("opencode.jsonc");
        std::fs::write(
            &cfg,
            r#"{
              // Allow shell commands like https://opencode.ai/docs
              "permissions": [
                { "action": "shell", "resource": "*", "effect": "allow" },
              ],
            }"#,
        )
        .unwrap();
        assert!(has_user_permission_config_in(std::slice::from_ref(&cfg)));
        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, r#"{"permissions": []}"#).unwrap();
        assert!(!has_user_permission_config_in(&[empty]));

        let v2 = Client::new("http://127.0.0.1:1".into(), "/work".into(), true, None);
        // With opencode.json configured, Supervised clears session rules so opencode.json wins.
        assert_eq!(
            v2.permissions_with(AccessMode::Supervised, true),
            json!({"permissions": []})
        );
        // AutoAcceptEdits & legacy Auto add edit/question allow without clobbering `*` with ask.
        assert_eq!(
            v2.permissions_with(AccessMode::AutoAcceptEdits, true),
            json!({"permissions": [
                {"action":"question","resource":"*","effect":"allow"},
                {"action":"edit","resource":"*","effect":"allow"}
            ]})
        );
        assert_eq!(
            v2.permissions_with(AccessMode::Auto, true),
            v2.permissions_with(AccessMode::AutoAcceptEdits, true)
        );
        // Without opencode.json, safe default ruleset applies and Auto steps down to AutoAcceptEdits.
        assert_eq!(
            v2.permissions_with(AccessMode::Auto, false),
            json!({"permissions": [
                {"action":"*","resource":"*","effect":"ask"},
                {"action":"question","resource":"*","effect":"allow"},
                {"action":"edit","resource":"*","effect":"allow"}
            ]})
        );
        // FullAccess explicitly allows all actions.
        assert_eq!(
            v2.permissions_with(AccessMode::FullAccess, true),
            json!({"permissions": [{"action":"*","resource":"*","effect":"allow"}]})
        );
    }
}
