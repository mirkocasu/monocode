//! OpenCode's versioned HTTP API, matching opencodeClient.ts.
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
                .build(),
            stream_agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(15))
                .timeout_read(deadlines::OPENCODE_STREAM_POLL)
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
        let mut value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("OpenCode returned invalid JSON: {e}"))?;
        if value.get("data").is_some() {
            value = value["data"].take();
        }
        Ok(value)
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
    pub fn repair_unsupported_file_turn(&self, session: &str) -> Result<(), String> {
        let messages = self.request(
            "GET",
            &self.path(&format!("/session/{}/message", encode(session))),
            None,
        )?;
        let rows: Vec<_> = messages.as_array().into_iter().flatten().collect();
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
                        part["type"] == "file"
                            && part["mime"]
                                .as_str()
                                .is_some_and(|value| value.to_lowercase() == mime)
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
        let mut rules = if request.settings.access == AccessMode::FullAccess {
            vec![("*", "allow")]
        } else {
            vec![("*", "ask"), ("question", "allow")]
        };
        if matches!(
            request.settings.access,
            AccessMode::AutoAcceptEdits | AccessMode::Auto
        ) {
            rules.push(("edit", "allow"));
        }
        if request.settings.access == AccessMode::Auto {
            rules.push(("read", "allow"));
        }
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
    ) -> Result<Option<String>, String> {
        let model = request.model.as_deref().ok_or("OpenCode models use provider/model ids. Wait for the catalog to load, then pick a model.")?;
        let (provider, model) = model.split_once('/').filter(|(p,m)| !p.is_empty() && !m.is_empty())
            .ok_or("OpenCode models use provider/model ids. Wait for the catalog to load, then pick a model.")?;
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
            )?;
        }
        if compact {
            let result = if self.v2 {
                self.request(
                    "POST",
                    &self.path(&format!("{base}/compact")),
                    Some(json!({"delivery":"queue"})),
                )?
            } else {
                self.request_timeout(
                    "POST",
                    &format!("{base}/summarize"),
                    Some(json!({"providerID":provider,"modelID":model})),
                    Duration::from_secs(30 * 60),
                )?
            };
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
        let parts = parts(request)?;
        let result = if self.v2 {
            self.request(
                "POST",
                &self.path(&format!("{base}/agent")),
                Some(json!({"agent":agent})),
            )?;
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
            )?
        } else {
            let mut body = json!({"model":{"providerID":provider,"modelID":model},"agent":agent,"parts":parts});
            if let Some(variant) = variant {
                body["variant"] = variant.clone().into();
            }
            self.request("POST", &format!("{base}/prompt_async"), Some(body))?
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
}
