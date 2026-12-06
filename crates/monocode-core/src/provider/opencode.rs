//! Native OpenCode HTTP/SSE transport.
//! v1 owns a local `serve` child; v2 connects to OpenCode's managed service.
use super::*;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::SystemTime;
mod client;
mod events;
use client::Client;

enum Wire {
    Connected,
    Frame(Value),
    Ended(String),
    Admitted(Result<Option<String>, client::PromptError>),
    Steered(crate::follow_up::Message, Result<Option<String>, String>),
}
#[derive(Clone, PartialEq, Eq, Hash)]
struct UnsubmittedKey {
    session: String,
    account: String,
    cwd: PathBuf,
}
impl UnsubmittedKey {
    fn new(session: &str, account: &str, cwd: &Path) -> Self {
        Self {
            session: session.into(),
            account: account.into(),
            cwd: cwd.into(),
        }
    }
}
#[derive(Default)]
struct UnsubmittedTurns {
    sequence: u64,
    sessions: HashMap<UnsubmittedKey, u64>,
}
fn unsubmitted() -> &'static Mutex<UnsubmittedTurns> {
    static UNSUBMITTED: OnceLock<Mutex<UnsubmittedTurns>> = OnceLock::new();
    UNSUBMITTED.get_or_init(Default::default)
}
fn mark_unsubmitted(session: &str, account: &str, cwd: &Path) -> u64 {
    let mut state = unsubmitted().lock().unwrap_or_else(|e| e.into_inner());
    state.sequence += 1;
    let token = state.sequence;
    state
        .sessions
        .insert(UnsubmittedKey::new(session, account, cwd), token);
    token
}
fn current_unsubmitted(session: &str, account: &str, cwd: &Path) -> Option<u64> {
    unsubmitted()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sessions
        .get(&UnsubmittedKey::new(session, account, cwd))
        .copied()
}
fn clear_unsubmitted_if(session: &str, account: &str, cwd: &Path, expected: Option<u64>) {
    let Some(expected) = expected else {
        return;
    };
    let mut state = unsubmitted().lock().unwrap_or_else(|e| e.into_inner());
    let key = UnsubmittedKey::new(session, account, cwd);
    if state.sessions.get(&key).copied() == Some(expected) {
        state.sessions.remove(&key);
    }
}
fn take_unsubmitted(session: &str, account: &str, cwd: &Path) -> bool {
    unsubmitted()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sessions
        .remove(&UnsubmittedKey::new(session, account, cwd))
        .is_some()
}
struct StreamStop(Arc<AtomicBool>);
impl Drop for StreamStop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
pub(super) struct Server {
    pub(super) child: std::process::Child,
    url: String,
    _registration: process::Registration,
    _account: crate::accounts::Tracked,
}
impl Drop for Server {
    fn drop(&mut self) {
        process::terminate(&mut self.child);
    }
}
pub(super) fn forget_session(provider_id: &str, account_id: &str, cwd: &Path) {
    take_unsubmitted(provider_id, account_id, cwd);
    events::forget_session(provider_id, account_id, cwd);
    parked::forget(&parked::Binding::session(
        Kind::OpenCode,
        provider_id,
        account_id,
        cwd,
    ));
}
fn exec(request: &Request, args: &[&str], cancel: &AtomicBool) -> Result<String, String> {
    let mut command = launch::command(request)?;
    command.stdin(Stdio::null()).args(args);
    let launch::Spawned {
        mut child,
        registration: _registration,
        account: _account,
    } = launch::spawn(&mut command, request)?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let output = Arc::new(Mutex::new(String::new()));
    let mut readers = Vec::new();
    for stream in [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)] {
        let output = output.clone();
        readers.push(thread::spawn(move || {
            // Lossy: one invalid byte must not discard the whole stream (and
            // with it the version line).
            let mut bytes = Vec::new();
            let _ = stream.take(8 * 1024 * 1024).read_to_end(&mut bytes);
            output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_str(&String::from_utf8_lossy(&bytes));
        }));
    }
    let started = Instant::now();
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err(STOPPED.into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break if status.success() {
                    Ok(())
                } else {
                    Err(format!("OpenCode {} failed", args.join(" ")))
                };
            }
            Err(error) => break Err(error.to_string()),
            _ => {}
        }
        if started.elapsed() >= deadlines::OPENCODE_STARTUP {
            break Err(format!("OpenCode {} timed out", args.join(" ")));
        }
        thread::sleep(batch::POLL);
    };
    process::terminate(&mut child);
    for reader in readers {
        let _ = reader.join();
    }
    let text = output.lock().unwrap_or_else(|e| e.into_inner()).clone();
    result.map(|_| text.clone()).map_err(|error: String| {
        if text.trim().is_empty() {
            error
        } else {
            format!("{error}: {}", text.trim())
        }
    })
}
/// Starting `opencode` just to read its version costs a process (Bun) per
/// turn, so the answer is kept for as long as the binary is unchanged.
fn generation(request: &Request, cancel: &AtomicBool) -> Result<bool, String> {
    type Known = HashMap<PathBuf, (Option<SystemTime>, bool)>;
    static KNOWN: OnceLock<Mutex<Known>> = OnceLock::new();
    let modified = std::fs::metadata(&request.binary)
        .and_then(|meta| meta.modified())
        .ok();
    let known = KNOWN.get_or_init(Default::default);
    if let Some(&(at, v2)) = known
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&request.binary)
    {
        if modified.is_some() && at == modified {
            return Ok(v2);
        }
    }
    let v2 = read_generation(request, cancel)?;
    known
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(request.binary.clone(), (modified, v2));
    Ok(v2)
}
fn read_generation(request: &Request, cancel: &AtomicBool) -> Result<bool, String> {
    let output = exec(request, &["--version"], cancel)?;
    // No word boundaries: `v1.14.20` and ANSI-colored output must still match.
    static VERSION: OnceLock<regex::Regex> = OnceLock::new();
    let re = VERSION.get_or_init(|| regex::Regex::new(r"(\d+)\.(\d+)\.(\d+)").unwrap());
    let version = re.captures(&output).ok_or_else(|| {
        format!(
            "Unable to determine OpenCode version from {:?}. MonoCode requires v1.14.19 or newer.",
            output.trim().chars().take(200).collect::<String>()
        )
    })?;
    let components: Vec<u64> = (1..=3).map(|ix| version[ix].parse().unwrap_or(0)).collect();
    match components[0] {
        1 if components.as_slice() >= [1, 14, 19].as_slice() => Ok(false),
        2 if components.as_slice() >= [2, 0, 15].as_slice() => Ok(true),
        1 => Err(format!(
            "OpenCode v{} is too old. Upgrade to v1.14.19 or newer.",
            &version[0]
        )),
        2 => Err(format!(
            "OpenCode v{} is too old. Upgrade to v2.0.15 or newer.",
            &version[0]
        )),
        _ => Err(format!(
            "OpenCode v{} is not supported. MonoCode supports OpenCode v1 and v2.",
            &version[0]
        )),
    }
}
fn service_url(output: &str) -> Option<String> {
    let re = regex::Regex::new(r"(?i)^https?://(?:127\.0\.0\.1|localhost):\d+/?$").unwrap();
    output
        .lines()
        .map(str::trim)
        .find(|line| re.is_match(line))
        .map(|line| line.trim_end_matches('/').into())
}
/// Where the managed service listens and its password, as last found. Asking
/// costs several `opencode` processes, so a turn reuses the answer until a
/// request to the service fails.
type ServiceKey = (PathBuf, String);
type Service = (String, String);
fn services() -> &'static Mutex<HashMap<ServiceKey, Service>> {
    static SERVICES: OnceLock<Mutex<HashMap<ServiceKey, Service>>> = OnceLock::new();
    SERVICES.get_or_init(Default::default)
}
fn service_key(request: &Request) -> ServiceKey {
    (request.binary.clone(), request.settings.account.id.clone())
}
/// Forget the service found for this request; true if one was known.
fn forget_service(request: &Request) -> bool {
    services()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&service_key(request))
        .is_some()
}
fn find_service(request: &Request, cancel: &AtomicBool) -> Result<Service, String> {
    let mut url = exec(request, &["service", "status"], cancel)
        .ok()
        .and_then(|output| service_url(&output));
    if url.is_none() {
        url = service_url(&exec(request, &["service", "start"], cancel)?);
        if url.is_none() {
            url = service_url(&exec(request, &["service", "status"], cancel)?);
        }
    }
    let url = url.ok_or("OpenCode background service did not report a local URL.")?;
    let password = exec(request, &["service", "get", "password"], cancel)?
        .trim()
        .to_owned();
    if password.is_empty() {
        return Err("OpenCode background service did not report a password.".into());
    }
    Ok((url, password))
}
fn connect(
    request: &Request,
    cancel: &AtomicBool,
    v2: bool,
) -> Result<(Client, Option<Server>), String> {
    let directory = request.cwd.to_string_lossy().into_owned();
    if v2 {
        let known = services()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&service_key(request))
            .cloned();
        let (url, password) = match known {
            Some(service) => service,
            None => {
                let service = find_service(request, cancel)?;
                services()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(service_key(request), service.clone());
                service
            }
        };
        return Ok((Client::new(url, directory, true, Some(password)), None));
    }
    if request.provider_id.is_some() {
        if let Some(parked::Warm::OpenCode(server)) = parked::take(&parked::key(request)) {
            return Ok((
                Client::new(server.url.clone(), directory, false, None),
                Some(server),
            ));
        }
    }
    // The port is only known free until `serve` binds it, so a server that
    // dies before it is ready gets another port.
    let mut attempts = 3;
    loop {
        match start_server(request, cancel, &directory) {
            Err(error) if error.starts_with(SERVER_EXITED) && attempts > 1 => attempts -= 1,
            started => return started,
        }
    }
}
const SERVER_EXITED: &str = "OpenCode server exited before";
fn start_server(
    request: &Request,
    cancel: &AtomicBool,
    directory: &str,
) -> Result<(Client, Option<Server>), String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    drop(listener);
    let mut command = launch::command(request)?;
    command
        .stdin(Stdio::null())
        .args(["serve", "--hostname=127.0.0.1", &format!("--port={port}")]);
    let launch::Spawned {
        mut child,
        registration,
        account,
    } = launch::spawn(&mut command, request)?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (send, receive) = mpsc::channel();
    for stream in [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)] {
        let send = send.clone();
        thread::spawn(move || {
            let mut sent = false;
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if !sent && line.to_lowercase().contains("listening") {
                    // The advertised URL may contain punctuation after it.
                    let url = line
                        .split_whitespace()
                        .find(|part| part.starts_with("http://") || part.starts_with("https://"));
                    if let Some(url) = url {
                        let _ = send.send(url.trim_end_matches([',', '.', ';']).to_owned());
                        sent = true;
                    }
                }
            }
        });
    }
    drop(send);
    let mut server = Server {
        child,
        url: String::new(),
        _registration: registration,
        _account: account,
    };
    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        if !matches!(server.child.try_wait(), Ok(None)) {
            return Err(format!("{SERVER_EXITED} it was ready"));
        }
        match receive.recv_timeout(batch::POLL) {
            Ok(url) => {
                server.url = url.clone();
                return Ok((
                    Client::new(url, directory.to_owned(), false, None),
                    Some(server),
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(format!("{SERVER_EXITED} reporting a URL"));
            }
            _ => {}
        }
        if started.elapsed() >= deadlines::OPENCODE_STARTUP {
            return Err("OpenCode server startup timed out".into());
        }
    }
}

pub(super) fn run(
    mut request: Request,
    cancel: Arc<AtomicBool>,
    controls: Option<mpsc::Receiver<Control>>,
    operation: Operation,
    mut emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<Option<Value>, String> {
    let v2 = generation(&request, &cancel)?;
    let compact = operation == Operation::Compact;
    if operation == Operation::Models {
        return catalog(&request, &cancel, v2)
            .inspect_err(|_| {
                forget_service(&request);
            })
            .map(Some);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(STOPPED.into());
    }
    if let Err(error) = client::parse_model(&request) {
        if let Some(session) = request.provider_id.as_deref() {
            mark_unsubmitted(session, &request.settings.account.id, &request.cwd);
        }
        return Err(error);
    }
    request.prompt = commands::prepare_prompt(
        Kind::OpenCode,
        request
            .turn
            .prepared_prompt
            .as_deref()
            .unwrap_or(&request.prompt),
        &request.cwd.to_string_lossy(),
        &request.turn.attachments,
        &request.turn.disabled_skill_paths,
    )?;
    let (client, mut server, session) = match connect(&request, &cancel, v2)
        .and_then(|(client, server)| client.session(&request).map(|s| (client, server, s)))
    {
        Ok(opened) => opened,
        // The service may have restarted since it was last found.
        Err(error) if v2 && forget_service(&request) => {
            let (client, server) = connect(&request, &cancel, v2).map_err(|_| {
                if !cancel.load(Ordering::Relaxed) {
                    if let Some(session) = request.provider_id.as_deref() {
                        mark_unsubmitted(session, &request.settings.account.id, &request.cwd);
                    }
                }
                error
            })?;
            let session = client.session(&request).inspect_err(|_| {
                if !cancel.load(Ordering::Relaxed) {
                    if let Some(session) = request.provider_id.as_deref() {
                        mark_unsubmitted(session, &request.settings.account.id, &request.cwd);
                    }
                }
            })?;
            (client, server, session)
        }
        Err(error) => {
            if !cancel.load(Ordering::Relaxed) {
                if let Some(session) = request.provider_id.as_deref() {
                    mark_unsubmitted(session, &request.settings.account.id, &request.cwd);
                }
            }
            return Err(error);
        }
    };
    let unsubmitted_token =
        current_unsubmitted(&session, &request.settings.account.id, &request.cwd);
    request.provider_id = Some(session.clone());
    emit(vec![Event::SessionId(session.clone())])?;
    let mut state = events::State::new(request.clone(), session.clone(), compact);
    let (send, receive) = mpsc::channel();
    let stop = StreamStop(Arc::new(AtomicBool::new(false)));
    client.events(send.clone(), stop.0.clone());
    let started = Instant::now();
    let mut connected = false;
    let mut steering = false;
    let mut aborted = false;
    let mut queue = VecDeque::new();
    let mut pending = batch::Batch::new();
    let result = (|| -> Result<(), String> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                state.cancel(&client);
                aborted = true;
                return Err(STOPPED.into());
            }
            if let Some(server) = server.as_mut() {
                if !matches!(server.child.try_wait(), Ok(None)) {
                    return Err("OpenCode server exited".into());
                }
            }
            if let Some(controls) = &controls {
                while let Ok(control) = controls.try_recv() {
                    if let Decision::Steer(message) = control.decision {
                        queue.push_back(message);
                    } else {
                        pending.extend(state.respond(&client, control)?);
                    }
                }
            }
            if connected && state.admitted && !steering {
                if let Some(message) = queue.pop_front() {
                    steering = true;
                    let client = client.clone();
                    let session = session.clone();
                    let mut request = request.clone();
                    let send = send.clone();
                    thread::spawn(move || {
                        request.turn.attachments = message.attachments.clone();
                        let result = commands::prepare_prompt(
                            Kind::OpenCode,
                            message.prepared_prompt.as_deref().unwrap_or(&message.text),
                            &request.cwd.to_string_lossy(),
                            &message.attachments,
                            &request.turn.disabled_skill_paths,
                        )
                        .and_then(|prompt| {
                            request.prompt = prompt;
                            client
                                .prompt(&request, &session, true, false)
                                .map_err(|error| error.message)
                        });
                        let _ = send.send(Wire::Steered(message, result));
                    });
                }
            }
            match receive.recv_timeout(pending.wait()) {
                Ok(Wire::Connected) => {
                    connected = true;
                    let client = client.clone();
                    let request = request.clone();
                    let session = session.clone();
                    let send = send.clone();
                    thread::spawn(move || {
                        let _ = send.send(Wire::Admitted(
                            client.prompt(&request, &session, false, compact),
                        ));
                    });
                }
                Ok(Wire::Frame(event)) => {
                    for event in state.frame(&client, event, controls.is_some())? {
                        pending.push(event);
                    }
                }
                Ok(Wire::Admitted(result)) => {
                    let admitted = match result {
                        Ok(id) => {
                            clear_unsubmitted_if(
                                &session,
                                &request.settings.account.id,
                                &request.cwd,
                                unsubmitted_token,
                            );
                            id
                        }
                        Err(error) => {
                            if error.pre_submission && !cancel.load(Ordering::Relaxed) {
                                mark_unsubmitted(
                                    &session,
                                    &request.settings.account.id,
                                    &request.cwd,
                                );
                            }
                            return Err(error.message);
                        }
                    };
                    state.admit(admitted);
                    if compact && !v2 {
                        pending.extend([Event::Done]);
                        return emit(pending.take());
                    }
                    if !compact {
                        pending.extend([Event::Ready]);
                    }
                }
                Ok(Wire::Steered(message, result)) => {
                    steering = false;
                    match result {
                        Ok(_) => {
                            pending
                                .extend([state.protocol.between_answers(Event::FollowUp(message))]);
                        }
                        Err(error) => pending.extend([Event::FollowUpFailed {
                            id: message.id,
                            error,
                        }]),
                    }
                }
                Ok(Wire::Ended(error)) => return Err(error),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("OpenCode event stream ended unexpectedly.".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if let Some(result) = state.terminal.take() {
                result?;
                pending.extend([Event::Done]);
                return emit(pending.take());
            }
            if pending.due() {
                emit(pending.take())?;
            }
            if crate::visual_bridge::pending(&request.turn.environment) {
                emit(Vec::new())?;
            }
            if !connected && started.elapsed() >= deadlines::OPENCODE_STARTUP {
                return Err("OpenCode event stream startup timed out".into());
            }
            if compact && started.elapsed() >= deadlines::OPENCODE_COMPACTION {
                return Err("OpenCode compaction timed out".into());
            }
            if request.turn.text_only && started.elapsed() >= deadlines::TEXT_ONLY {
                return Err("Background text request timed out".into());
            }
        }
    })();
    if !pending.is_empty() {
        let _ = emit(pending.take());
    }
    drop(stop);
    if result.is_err() && !aborted {
        state.cancel(&client);
        aborted = true;
    }
    // Stop aborts the prompt while retaining the local HTTP server. A
    // transport failure still retires its server.
    if result.is_ok() || (aborted && cancel.load(Ordering::Relaxed)) {
        if let Some(server) = server.take() {
            parked::park_server(server, &request, &session);
        }
    }
    result.map(|_| None)
}

fn catalog(request: &Request, cancel: &AtomicBool, v2: bool) -> Result<Value, String> {
    let mut models = Vec::new();
    let mut agents = Vec::new();
    if v2 {
        let (mut client, _) = connect(request, cancel, true)?;
        client.directory.clear();
        let raw = client.request("GET", &client.path("/model"), None)?;
        let providers = client.request("GET", &client.path("/provider"), None)?;
        let raw_agents = client
            .request("GET", &client.path("/agent"), None)
            .unwrap_or_else(|_| json!([]));
        for agent in raw_agents.as_array().into_iter().flatten() {
            let id = agent["id"]
                .as_str()
                .or_else(|| agent["name"].as_str())
                .unwrap_or("");
            let primary = agent["mode"]
                .as_str()
                .is_none_or(|mode| matches!(mode, "primary" | "all"));
            if primary
                && !id.is_empty()
                && agent["hidden"] != true
                && !matches!(id, "compaction" | "summary" | "title")
            {
                agents.push(json!({"value":id,"name":agent["name"].as_str().unwrap_or(id)}));
            }
        }
        for row in raw.as_array().into_iter().flatten() {
            let Some(provider) = row["providerID"].as_str() else {
                continue;
            };
            let Some(raw_id) = row["id"].as_str().or_else(|| row["modelID"].as_str()) else {
                continue;
            };
            if row["enabled"] == false {
                continue;
            }
            let id = raw_id
                .strip_prefix(&format!("{provider}/"))
                .unwrap_or(raw_id);
            let provider_name = providers
                .as_array()
                .into_iter()
                .flatten()
                .find(|p| p["id"] == provider)
                .and_then(|p| p["name"].as_str())
                .unwrap_or(provider);
            models.push(catalog_row(
                &format!("{provider}/{id}"),
                row,
                Some(provider_name),
                &agents,
            ));
        }
    } else {
        if let Ok(output) = exec(request, &["agent", "list"], cancel) {
            let re = regex::Regex::new(r"^(.+)\s+\((\S+)\)\s*$").unwrap();
            for line in output.lines() {
                if let Some(row) = re.captures(line) {
                    let id = row[1].trim();
                    if matches!(&row[2], "primary" | "all")
                        && !matches!(id, "compaction" | "summary" | "title")
                    {
                        agents.push(json!({"value":id,"name":id}));
                    }
                }
            }
        }
        let output = exec(request, &["models", "--verbose"], cancel)?;
        let slug = regex::Regex::new(r"^(\S+/\S+)\s*$").unwrap();
        let mut current: Option<String> = None;
        let mut json = String::new();
        for line in output.lines() {
            let next = slug.captures(line).map(|row| row[1].to_owned());
            if next.is_some() {
                if let Some(id) = current.take() {
                    if let Ok(row) = serde_json::from_str::<Value>(&json) {
                        models.push(catalog_row(&id, &row, None, &agents));
                    }
                }
                json.clear();
                current = next;
            } else if current.is_some() {
                json.push_str(line);
                json.push('\n');
            }
        }
        if let Some(id) = current {
            if let Ok(row) = serde_json::from_str::<Value>(&json) {
                models.push(catalog_row(&id, &row, None, &agents));
            }
        }
    }
    models.sort_by_key(|row| row["name"].as_str().unwrap_or("").to_lowercase());
    Ok(json!({"availableModels":models}))
}
fn catalog_row(id: &str, row: &Value, provider: Option<&str>, agents: &[Value]) -> Value {
    let mut variants: Vec<Value> = if let Some(rows) = row["variants"].as_array() {
        rows.iter()
            .filter_map(|row| row["id"].as_str().map(|id| json!({"value":id,"name":id})))
            .collect()
    } else {
        row["variants"]
            .as_object()
            .into_iter()
            .flat_map(|rows| rows.keys())
            .map(|id| json!({"value":id,"name":id}))
            .collect()
    };
    // Some OpenCode providers name levels between and beyond the common ladder.
    let rank = |value: &str| match value {
        "extra-high" => Some(Effort::XHigh as usize * 2 + 1),
        "ultra" => Some(Effort::Max as usize * 2 + 1),
        _ => Effort::parse(value).map(|effort| effort as usize * 2),
    };
    variants.sort_by_key(|row| {
        let value = row["value"].as_str().unwrap_or("").to_lowercase();
        (rank(&value).unwrap_or(usize::MAX), value)
    });
    let mut config = Vec::new();
    let provider_id = id.split('/').next().unwrap_or("");
    if !variants.is_empty() {
        let preferred = if provider_id == "anthropic" || provider_id.starts_with("google") {
            ["high", ""]
        } else {
            ["medium", "high"]
        };
        let selected = preferred
            .iter()
            .find_map(|preferred| variants.iter().find(|row| row["value"] == *preferred))
            .unwrap_or(&variants[0])["value"]
            .clone();
        config.push(json!({"id":"variant","name":"Variant","type":"select","currentValue":selected,"options":variants}));
    }
    if !agents.is_empty() {
        let selected = agents
            .iter()
            .find(|row| row["value"] == "build")
            .unwrap_or(&agents[0])["value"]
            .clone();
        config.push(json!({"id":"agent","name":"Agent","type":"select","currentValue":selected,"options":agents}));
    }
    let name = row["name"].as_str().unwrap_or(id);
    let name = provider
        .map(|provider| format!("{name} · {provider}"))
        .unwrap_or_else(|| name.into());
    json!({"modelId":id,"name":name,"configOptions":config})
}
pub(super) fn rewind(
    request: &Request,
    _before_turn: Option<&str>,
) -> Result<String, rewind::RewindError> {
    let cancel = AtomicBool::new(false);
    let session = request
        .provider_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or("The conversation has no saved provider session to rewind")?;
    let was_unsubmitted = take_unsubmitted(session, &request.settings.account.id, &request.cwd);
    // Retire every warm launch configuration for this binding before changing
    // durable history, including a process parked with an older model.
    forget_session(session, &request.settings.account.id, &request.cwd);
    if was_unsubmitted {
        return Ok(session.into());
    }
    let v2 = generation(request, &cancel)?;
    let (client, server) = connect(request, &cancel, v2)?;
    let messages = client.messages(session).inspect_err(|_| {
        forget_service(request);
    })?;
    if messages.is_empty() {
        drop(server);
        return Ok(session.into());
    }
    let mut candidates: Vec<_> = messages
        .iter()
        .filter_map(|row| {
            let info = row.get("info").unwrap_or(row);
            if info["role"] == "user" || info["type"] == "user" {
                info["id"]
                    .as_str()
                    .map(|id| (id.to_owned(), info["time"]["created"].as_f64()))
            } else {
                None
            }
        })
        .collect();
    if candidates.iter().all(|(_, time)| time.is_some()) {
        candidates.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    }
    let message = candidates
        .last()
        .map(|(id, _)| id)
        .ok_or("OpenCode did not expose the last user message")?;
    let result = client.revert(session, message);
    result.map_err(|message| rewind::RewindError {
        message,
        provider_may_have_changed: true,
    })?;
    // A reverted history must never be resumed by the old warm generation.
    drop(server);
    Ok(session.into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// An `opencode` that logs each call and answers like a v2 install.
    fn fake_opencode(dir: &Path) -> Request {
        let binary = dir.join("opencode");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\necho \"$@\" >> {}/calls\ncase \"$1 $2\" in\n\"--version \") echo 2.0.15;;\n\"service status\") echo http://127.0.0.1:4096;;\n\"service get\") echo secret;;\nesac\n",
                dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        Request {
            owner: None,
            kind: Kind::OpenCode,
            binary,
            cwd: dir.into(),
            prompt: String::new(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        }
    }
    fn calls(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("calls")).map_or(0, |calls| calls.lines().count())
    }

    #[test]
    fn a_server_that_loses_its_port_is_started_again_on_another() {
        let dir = tempfile::tempdir().unwrap();
        let mut request = fake_opencode(dir.path());
        std::fs::write(
            &request.binary,
            format!(
                "#!/bin/sh\necho \"$@\" >> {0}/serves\nif [ \"$(wc -l < {0}/serves)\" -lt 2 ]; then echo 'address in use' >&2; exit 1; fi\necho 'opencode server listening on http://127.0.0.1:4096'\nsleep 30\n",
                dir.path().display()
            ),
        )
        .unwrap();
        request.provider_id = None;
        let (client, server) = connect(&request, &AtomicBool::new(false), false).unwrap();
        assert_eq!(client.url, "http://127.0.0.1:4096");
        assert!(server.is_some());
        let serves = std::fs::read_to_string(dir.path().join("serves")).unwrap();
        let ports: Vec<_> = serves.lines().map(|line| line.rsplit('=').next()).collect();
        assert_eq!(ports.len(), 2);
        assert_ne!(ports[0], ports[1]);
    }

    #[test]
    fn the_version_is_read_once_per_binary() {
        let dir = tempfile::tempdir().unwrap();
        let request = fake_opencode(dir.path());
        let cancel = AtomicBool::new(false);
        for _ in 0..3 {
            assert!(generation(&request, &cancel).unwrap());
        }
        assert_eq!(calls(dir.path()), 1);
    }

    #[test]
    fn the_service_is_looked_up_once_until_a_request_to_it_fails() {
        let dir = tempfile::tempdir().unwrap();
        let request = fake_opencode(dir.path());
        let cancel = AtomicBool::new(false);
        for _ in 0..3 {
            let (client, server) = connect(&request, &cancel, true).unwrap();
            assert_eq!(client.url, "http://127.0.0.1:4096");
            assert_eq!(client.password.as_deref(), Some("secret"));
            assert!(server.is_none());
        }
        assert_eq!(calls(dir.path()), 2);
        assert!(forget_service(&request));
        connect(&request, &cancel, true).unwrap();
        assert_eq!(calls(dir.path()), 4);
    }

    #[test]
    fn invalid_model_rejects_before_creating_a_session_or_emitting_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut request = fake_opencode(dir.path());
        request.model = Some("glm-5".into());
        let mut emitted = Vec::new();
        let error = run(
            request,
            Arc::new(AtomicBool::new(false)),
            None,
            Operation::Turn,
            |events| {
                emitted.extend(events);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error.contains("provider/model"), "{error}");
        assert!(
            emitted.is_empty(),
            "must not emit SessionId on invalid model"
        );
        // Only `--version` ran; `service status` / session creation were skipped.
        assert_eq!(calls(dir.path()), 1);
    }

    #[test]
    fn rewind_skips_server_revert_after_pre_submission_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let mut request = fake_opencode(dir.path());
        request.provider_id = Some("ses-unsubmitted".into());
        request.model = Some("glm-5".into());
        let error = run(
            request.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            Operation::Turn,
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(error.contains("provider/model"), "{error}");
        let calls_before = calls(dir.path());
        assert_eq!(rewind(&request, None).unwrap(), "ses-unsubmitted");
        // Rewind skipped connecting to the server and did not revert an older turn.
        assert_eq!(calls(dir.path()), calls_before);
    }

    #[test]
    fn rewind_treats_empty_server_history_as_nothing_to_revert() {
        let url = client::testing::serve(|method, path| match (method, path) {
            ("get", p) if p.starts_with("/api/session/ses-empty/message") => {
                (200, r#"{"data":[]}"#)
            }
            _ => (500, "unexpected revert"),
        });
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("opencode");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n\"--version \") echo 2.0.19;;\n\"service status\") echo {url};;\n\"service get\") echo secret;;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let request = Request {
            owner: None,
            kind: Kind::OpenCode,
            binary,
            cwd: dir.path().into(),
            prompt: String::new(),
            provider_id: Some("ses-empty".into()),
            model: Some("openai/gpt-5".into()),
            settings: Default::default(),
            turn: Default::default(),
        };
        assert_eq!(rewind(&request, None).unwrap(), "ses-empty");
    }
}
