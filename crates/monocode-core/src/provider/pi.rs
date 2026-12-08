//! Pi/omp's NDJSON RPC. Kept separate from JSON-RPC: acknowledgements are not
//! turn completion, and retries/compaction can outlive an individual agent_end.
use super::*;
use base64::Engine;
use std::borrow::Cow;
use std::sync::OnceLock;

struct ChunkRun {
    id: String,
    count: usize,
    total_bytes: usize,
    parts: Vec<Vec<u8>>,
}

#[derive(Default)]
pub(super) struct State {
    message: usize,
    window: Option<u64>,
    retrying: bool,
    compacting: bool,
    finishing: bool,
    awaiting_settle: Option<Instant>,
    was_streaming: bool,
    waiting_ready: Option<Instant>,
    negotiating_v2: bool,
    v2_negotiated: bool,
    chunks: Option<ChunkRun>,
    error: Option<String>,
    deadlines: HashMap<&'static str, Instant>,
    cancelling: bool,
    generation: u64,
    pending: HashMap<String, &'static str>,
    prompt_id: String,
    catalog_started: Option<Instant>,
    catalog_changed: Option<Instant>,
    catalog_poll: Option<Instant>,
    catalog_signature: String,
    catalog_models: HashMap<String, Value>,
    /// Each tool's arguments as merged so far, so an update that repeats
    /// them does not parse and print the input again.
    pub(super) args: HashMap<String, Value>,
    /// `pi-subagents` async runs launched in the background and not yet
    /// reported done by `subagent-notify`.
    background_runs: std::collections::HashSet<String>,
    /// Whether Pi/omp is inside an agent loop (`agent_start` .. `agent_settled`),
    /// including a notification-triggered turn outside any MonoCode turn.
    agent_running: bool,
}

fn omp_user_extensions_dir(binary: &Path, env: &HashMap<String, String>) -> Option<PathBuf> {
    if !binary.is_file() {
        return None;
    }
    let profile = env
        .get("OMP_PROFILE")
        .cloned()
        .or_else(|| std::env::var("OMP_PROFILE").ok());
    let agent_dir = env
        .get("PI_CODING_AGENT_DIR")
        .cloned()
        .or_else(|| std::env::var("PI_CODING_AGENT_DIR").ok());
    let key = (binary.to_path_buf(), profile, agent_dir);
    type Cache = HashMap<(PathBuf, Option<String>, Option<String>), Option<PathBuf>>;
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(cached) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return cached.clone();
    }
    use crate::util::run::{Keep, Run};
    let mut run = Run::gui(binary)
        .args(["config", "path"])
        .stdout(Keep::Head(4 * 1024))
        .stderr(Keep::Nothing)
        .deadline(Duration::from_secs(5))
        .supervised();
    run.command_mut().envs(env);
    let resolved = run
        .run_blocking()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(path).join("extensions"));
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, resolved.clone());
    resolved
}

fn pi_user_extensions_dir(env: &HashMap<String, String>) -> Option<PathBuf> {
    let base = env
        .get("PI_CODING_AGENT_DIR")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PI_CODING_AGENT_DIR"))
        .filter(|value| !value.is_empty())
        .and_then(|value| {
            let path = PathBuf::from(value);
            if let Ok(suffix) = path.strip_prefix("~") {
                crate::util::env::home().map(|home| home.join(suffix))
            } else {
                path.is_absolute().then_some(path)
            }
        })
        .or_else(|| crate::util::env::home().map(|home| home.join(".pi/agent")))?;
    let dir = base.join("extensions");
    dir.is_dir().then_some(dir)
}

pub(super) fn configure(command: &mut Command, request: &Request, operation: Operation) {
    command.args(["--mode", "rpc"]);
    if matches!(operation, Operation::Models | Operation::Commands) || request.turn.text_only {
        command.arg("--no-session");
    }
    if request.turn.text_only {
        command.args(["--no-extensions", "--no-tools", "--no-skills"]);
        command.arg(if request.kind == Kind::Omp {
            "--no-rules"
        } else {
            "--no-context-files"
        });
        // Keep plugin-registered models loadable while excluding workspace extensions.
        let extensions = if request.kind == Kind::Omp {
            omp_user_extensions_dir(&request.binary, &request.turn.environment)
        } else {
            pi_user_extensions_dir(&request.turn.environment)
        };
        if let Some(dir) = extensions {
            command.arg("-e").arg(dir);
        }
    } else if request.kind == Kind::Omp
        && matches!(operation, Operation::Models | Operation::Commands)
    {
        if let Some(dir) = omp_user_extensions_dir(&request.binary, &request.turn.environment) {
            command.arg("--no-extensions").arg("-e").arg(dir);
        } else if operation == Operation::Commands {
            command.arg("--no-extensions");
        }
    } else if access::planning(&request.settings) {
        command.args([
            "--tools",
            if request.kind == Kind::Omp {
                "read,grep,glob,lsp"
            } else {
                "read,grep,find,ls"
            },
        ]);
    }
    if let Some(id) = &request.provider_id {
        command.args([
            if request.kind == Kind::Omp {
                "--resume"
            } else {
                "--session"
            },
            id,
        ]);
    }
    if let Some(model) = request.model.as_ref().filter(|model| {
        model
            .split_once('/')
            .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
    }) {
        command.args(["--model", model]);
    }
}
impl Protocol {
    fn pi_send(
        &mut self,
        id: &'static str,
        mut request: Value,
        stdin: &mut impl Write,
    ) -> Result<(), String> {
        let wire = if self.pi.generation <= 1 {
            id.into()
        } else {
            format!("{id}:{}", self.pi.generation)
        };
        request["id"] = wire.clone().into();
        self.pi.pending.retain(|_, pending| *pending != id);
        self.pi.pending.insert(wire.clone(), id);
        if id == "native-prompt" {
            self.pi.prompt_id = wire;
        }
        match deadlines::pi_request(self.request.kind, id) {
            Some(after) => self.pi.deadlines.insert(id, Instant::now() + after),
            None => self.pi.deadlines.remove(id),
        };
        write_json(stdin, request)
    }
    pub(super) fn pi_cancel(&mut self, stdin: &mut impl Write) -> Result<(), String> {
        self.pi.cancelling = true;
        self.pi.deadlines.clear();
        self.pi.pending.clear();
        for id in self
            .approvals
            .keys()
            .chain(self.questions.keys())
            .cloned()
            .collect::<Vec<_>>()
        {
            self.respond(
                Control {
                    approval_instance: None,
                    id,
                    decision: Decision::Deny,
                },
                stdin,
            )?;
        }
        self.pi_send("native-abort", json!({"type":"abort"}), stdin)
    }
    pub(super) fn pi_tick(&mut self, stdin: &mut impl Write) -> Result<Vec<Event>, String> {
        if self.operation == Operation::Models
            && self.request.kind == Kind::Omp
            && self
                .pi
                .waiting_ready
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.pi.waiting_ready = None;
            if !self.pi.negotiating_v2 && !self.pi.pending.values().any(|id| *id == "native-models")
            {
                self.pi_send(
                    "native-models",
                    json!({"type":"get_available_models"}),
                    stdin,
                )?;
            }
        }
        if self.operation == Operation::Models && self.request.kind == Kind::Pi {
            if self
                .pi
                .catalog_started
                .is_some_and(|started| started.elapsed() >= deadlines::PI_MODEL_CATALOG)
            {
                if self.pi.catalog_models.is_empty() {
                    return Err("Pi model discovery timed out".into());
                }
                self.pi_catalog_finish();
                return Ok(Vec::new());
            }
            if self
                .pi
                .catalog_poll
                .is_some_and(|poll| Instant::now() >= poll)
            {
                self.pi.catalog_poll = None;
                self.pi_send(
                    "native-models",
                    json!({"type":"get_available_models"}),
                    stdin,
                )?;
            }
        }
        if self.request.kind == Kind::Pi
            && !self.pi.finishing
            && !self.pi.retrying
            && !self.pi.compacting
            && self
                .pi
                .awaiting_settle
                .is_some_and(|at| Instant::now() >= at)
            && !self
                .pi
                .pending
                .values()
                .any(|id| *id == "native-idle-check")
        {
            self.pi.awaiting_settle = None;
            self.pi_send("native-idle-check", json!({"type":"get_state"}), stdin)?;
        }
        let expired: Vec<_> = self
            .pi
            .deadlines
            .iter()
            .filter(|(_, deadline)| Instant::now() >= **deadline)
            .map(|(id, _)| *id)
            .collect();
        let mut events = Vec::new();
        for id in expired {
            self.pi.deadlines.remove(id);
            self.pi.pending.retain(|_, pending| *pending != id);
            if self.done {
                break;
            }
            events.extend(self.pi_response_failure(id, "RPC request timed out", stdin)?);
        }
        Ok(events)
    }
    fn pi_finish(&mut self) -> Result<Vec<Event>, String> {
        self.pi.deadlines.clear();
        self.pi.pending.clear();
        self.pi.args.clear();
        if !self.pi.cancelling {
            if let Some(error) = self.pi.error.take() {
                return Err(error);
            }
        }
        self.done = true;
        Ok(vec![Event::Done])
    }
    fn pi_response_failure(
        &mut self,
        id: &str,
        error: &str,
        stdin: &mut impl Write,
    ) -> Result<Vec<Event>, String> {
        match id {
            "native-commands" if self.operation != Operation::Commands => Ok(Vec::new()),
            "native-thinking" => {
                self.pi_fast(stdin)?;
                Ok(Vec::new())
            }
            "native-fast" => {
                self.pi_prompt(stdin)?;
                Ok(if self.request.settings.fast {
                    vec![Event::Status(error.into())]
                } else {
                    Vec::new()
                })
            }
            "native-negotiate" => {
                self.pi.negotiating_v2 = false;
                self.pi.v2_negotiated = true;
                if self.operation == Operation::Models
                    && !self.pi.pending.values().any(|id| *id == "native-models")
                {
                    self.pi_send(
                        "native-models",
                        json!({"type":"get_available_models"}),
                        stdin,
                    )?;
                }
                Ok(Vec::new())
            }
            "native-idle-check" => {
                if !self.pi.finishing {
                    self.pi_settle(stdin)?;
                }
                Ok(Vec::new())
            }
            // Stats improve the context meter, but cannot fail a completed turn.
            "native-stats" | "native-abort" => self.pi_finish(),
            _ => Err(format!("{}: {error}", self.request.kind.label())),
        }
    }
    pub(super) fn pi_start(&mut self, stdin: &mut impl Write) -> Result<(), String> {
        let generation = self.pi.generation + 1;
        let v2_negotiated = self.pi.v2_negotiated;
        let background_runs = std::mem::take(&mut self.pi.background_runs);
        let agent_running = self.pi.agent_running;
        self.pi = State {
            generation,
            v2_negotiated,
            background_runs,
            agent_running,
            ..State::default()
        };
        if self.operation == Operation::Commands {
            self.pi_send(
                "native-commands", json!({"type":if self.request.kind == Kind::Omp { "get_available_commands" } else { "get_commands" }}), stdin,
            )
        } else if self.operation == Operation::Models {
            self.pi.catalog_started = Some(Instant::now());
            self.pi.catalog_changed = self.pi.catalog_started;
            if self.request.kind == Kind::Omp && !self.pi.v2_negotiated {
                // Wait for omp's `ready` frame so RPC protocol v2 can be
                // negotiated before requesting a catalog that may exceed 1 MiB.
                self.pi.waiting_ready = Some(Instant::now() + Duration::from_secs(15));
                Ok(())
            } else {
                self.pi_send(
                    "native-models",
                    json!({"type":"get_available_models"}),
                    stdin,
                )
            }
        } else {
            self.pi_send("native-state", json!({"type":"get_state"}), stdin)
        }
    }
    fn pi_catalog_finish(&mut self) {
        self.catalog_result =
            Some(json!({"models":self.pi.catalog_models.values().collect::<Vec<_>>()}));
        self.pi.deadlines.clear();
        self.pi.pending.clear();
        self.done = true;
    }
    fn pi_prompt(&mut self, stdin: &mut impl Write) -> Result<(), String> {
        if self.operation == Operation::Compact {
            return self.pi_send("native-compact", json!({"type":"compact"}), stdin);
        }
        if let Some(command) = self
            .request
            .kind
            .unsupported_slash_command(&self.request.prompt)
        {
            return Err(format!("/{command} is not supported in Pi RPC mode."));
        }
        let mut payload = json!({"type":"prompt","message":self.request.prompt,"images":self.request.pi_images()?});
        if self.request.kind == Kind::Pi && self.pi.was_streaming {
            self.pi.was_streaming = false;
            payload["streamingBehavior"] = "followUp".into();
        }
        self.pi_send("native-prompt", payload, stdin)
    }
    fn pi_fast(&mut self, stdin: &mut impl Write) -> Result<(), String> {
        if self.request.kind == Kind::Omp {
            self.pi_send(
                "native-fast",
                json!({"type":"set_fast_mode","enabled":self.request.settings.fast}),
                stdin,
            )
        } else {
            self.pi_prompt(stdin)
        }
    }
    fn pi_thinking(&mut self, stdin: &mut impl Write) -> Result<(), String> {
        if let Some(level) = self
            .request
            .settings
            .model_settings
            .get("thinking")
            .or(self.request.settings.effort.as_ref())
            .filter(|level| is_thinking_level(level))
        {
            self.pi_send(
                "native-thinking",
                json!({"type":"set_thinking_level","level":level}),
                stdin,
            )
        } else {
            self.pi_fast(stdin)
        }
    }
    pub(super) fn pi_has_background_work(&self) -> bool {
        self.request.kind.is_pi() && (!self.pi.background_runs.is_empty() || self.pi.agent_running)
    }
    /// Observe frames emitted by a parked Pi/omp process while background
    /// subagents are running so `background_runs` and `agent_running` stay
    /// accurate and the process can settle once all runs and triggered turns end.
    pub(super) fn pi_observe_background(&mut self, v: &Value) {
        match v["type"].as_str().unwrap_or("") {
            "agent_start" => self.pi.agent_running = true,
            "agent_settled" => self.pi.agent_running = false,
            "agent_end"
                if v["willRetry"] != true
                    && v["isTerminal"] != false
                    && (self.request.kind == Kind::Omp || v["isTerminal"] == true) =>
            {
                self.pi.agent_running = false;
            }
            "message_start" => {
                for run_id in pi_finished_run_ids(&v["message"]) {
                    self.pi.background_runs.remove(&run_id);
                }
            }
            "tool_execution_end"
                if v["isError"] != true
                    && v["isCancelled"] != true
                    && v["isCanceled"] != true
                    && v["toolName"].as_str().is_some_and(is_subagent_tool) =>
            {
                if let Some(run_id) = pi_background_run_id(&v["result"]) {
                    self.pi.background_runs.insert(run_id);
                }
            }
            _ => {}
        }
    }
    fn pi_settle(&mut self, stdin: &mut impl Write) -> Result<(), String> {
        self.pi.finishing = true;
        self.pi.agent_running = false;
        // A provider may finish before its prompt acknowledgement arrives.
        self.pi.deadlines.remove("native-prompt");
        self.pi_send("native-stats", json!({"type":"get_session_stats"}), stdin)
    }
    fn pi_push_chunk(&mut self, v: &Value) -> Option<Value> {
        const MAX_CHUNKS: usize = 4096;
        const MAX_BYTES: usize = 32 * 1024 * 1024;
        let id = v["chunkId"].as_str()?;
        let index = v["index"].as_u64().and_then(|n| usize::try_from(n).ok())?;
        let count = v["count"].as_u64().and_then(|n| usize::try_from(n).ok())?;
        let data = v["data"].as_str()?;
        if count == 0 || count > MAX_CHUNKS || index >= count {
            self.pi.chunks = None;
            return None;
        }
        if index == 0 {
            self.pi.chunks = Some(ChunkRun {
                id: id.into(),
                count,
                total_bytes: 0,
                parts: Vec::with_capacity(count.min(64)),
            });
        }
        let decoded = match base64::engine::general_purpose::STANDARD.decode(data) {
            Ok(bytes) => bytes,
            Err(_) => {
                self.pi.chunks = None;
                return None;
            }
        };
        let run = self.pi.chunks.as_mut()?;
        if run.id != id || run.count != count || run.parts.len() != index {
            self.pi.chunks = None;
            return None;
        }
        run.total_bytes = run.total_bytes.saturating_add(decoded.len());
        if run.total_bytes > MAX_BYTES {
            self.pi.chunks = None;
            return None;
        }
        run.parts.push(decoded);
        if run.parts.len() < run.count {
            return None;
        }
        let run = self.pi.chunks.take()?;
        let mut combined = Vec::with_capacity(run.total_bytes);
        for part in run.parts {
            combined.extend_from_slice(&part);
        }
        serde_json::from_slice(&combined).ok()
    }
    pub(super) fn pi_frame(
        &mut self,
        mut v: Value,
        stdin: &mut impl Write,
    ) -> Result<Vec<Event>, String> {
        let mut events = Vec::new();
        if v["type"] == "rpc_chunk" {
            let Some(assembled) = self.pi_push_chunk(&v) else {
                return Ok(events);
            };
            v = assembled;
        }
        let kind = v["type"].as_str().unwrap_or("");
        if kind == "ready" && self.request.kind == Kind::Omp {
            self.pi.waiting_ready = None;
            let offers_v2 = v["supportedProtocolVersions"]
                .as_array()
                .is_some_and(|versions| versions.iter().any(|ver| ver.as_u64() == Some(2)));
            if offers_v2 && !self.pi.negotiating_v2 && !self.pi.v2_negotiated {
                self.pi.negotiating_v2 = true;
                self.pi_send(
                    "native-negotiate",
                    json!({"type":"negotiate_protocol","protocolVersion":2}),
                    stdin,
                )?;
            } else if self.operation == Operation::Models
                && !self.pi.pending.values().any(|id| *id == "native-models")
            {
                self.pi_send(
                    "native-models",
                    json!({"type":"get_available_models"}),
                    stdin,
                )?;
            }
            return Ok(events);
        }
        if kind == "response" {
            let wire = v["id"].as_str().unwrap_or("");
            if self.request.kind == Kind::Omp
                && v["command"] == "prompt"
                && wire == self.pi.prompt_id
                && v["success"] == false
            {
                return Err(v["error"].as_str().unwrap_or("OMP command failed").into());
            }
            let id = match self.pi.pending.remove(wire) {
                Some(id) => id,
                None if self.pi.generation == 0 => wire,
                None => return Ok(events),
            };
            // A timed-out optional control can answer after the prompt began.
            // Ignore that stale response rather than submit the prompt twice.
            let tracked = self.pi.deadlines.remove(id).is_some();
            if !tracked && matches!(id, "native-thinking" | "native-fast") {
                return Ok(events);
            }
            if v["success"] == false {
                return self.pi_response_failure(
                    id,
                    v["error"].as_str().unwrap_or("RPC request failed"),
                    stdin,
                );
            }
            match id {
                "native-negotiate" => {
                    self.pi.negotiating_v2 = false;
                    self.pi.v2_negotiated = true;
                    if self.operation == Operation::Models
                        && !self.pi.pending.values().any(|id| *id == "native-models")
                    {
                        self.pi_send(
                            "native-models",
                            json!({"type":"get_available_models"}),
                            stdin,
                        )?;
                    }
                }
                "native-idle-check" => {
                    if self.pi.finishing {
                        return Ok(events);
                    }
                    if v["data"]["isStreaming"] == true {
                        self.pi.awaiting_settle = Some(Instant::now() + Duration::from_millis(500));
                    } else if !self.pi.retrying && !self.pi.compacting {
                        self.pi_settle(stdin)?;
                    }
                }
                "native-models" => {
                    if self.request.kind == Kind::Omp {
                        self.catalog_result = Some(v["data"].clone());
                        self.done = true;
                    } else {
                        let data = v["data"].get("models").unwrap_or(&v["data"]);
                        let signature = data.to_string();
                        if signature != self.pi.catalog_signature {
                            self.pi.catalog_signature = signature;
                            self.pi.catalog_changed = Some(Instant::now());
                        }
                        for model in data.as_array().into_iter().flatten() {
                            if let (Some(provider), Some(id)) =
                                (model["provider"].as_str(), model["id"].as_str())
                            {
                                self.pi
                                    .catalog_models
                                    .insert(format!("{provider}/{id}"), model.clone());
                            }
                        }
                        if self
                            .pi
                            .catalog_started
                            .is_some_and(|started| started.elapsed() >= Duration::from_secs(5))
                            && self
                                .pi
                                .catalog_changed
                                .is_some_and(|changed| changed.elapsed() >= Duration::from_secs(1))
                        {
                            self.pi_catalog_finish();
                        } else {
                            self.pi.catalog_poll =
                                Some(Instant::now() + Duration::from_millis(500));
                        }
                    }
                }
                "native-commands" => {
                    if self.operation == Operation::Commands {
                        if !v["data"]["commands"].is_array() {
                            return Err(
                                "Provider command catalog returned no commands array".into()
                            );
                        }
                        self.done = true;
                    }
                    events.push(Event::Commands(super::commands::parse_commands(
                        self.request.kind,
                        &v["data"]["commands"],
                    )));
                }
                "native-compact" => {
                    events.push(Event::Context {
                        used: v["data"]["estimatedTokensAfter"].as_u64(),
                        window: self.pi.window,
                    });
                    events.push(Event::Done);
                    self.done = true;
                }
                "native-state" => {
                    self.pi.was_streaming = v["data"]["isStreaming"] == true;
                    if self.operation != Operation::Compact && !self.request.turn.text_only {
                        self.pi_send(
                            "native-commands", json!({"type":if self.request.kind == Kind::Omp {"get_available_commands"} else {"get_commands"}}), stdin,
                        )?;
                    }
                    if let Some(id) = v["data"]["sessionId"]
                        .as_str()
                        .or_else(|| v["data"]["session_id"].as_str())
                    {
                        events.push(Event::SessionId(id.into()));
                    }
                    let model = &v["data"]["model"];
                    self.pi.window = model["contextWindow"].as_u64();
                    if let (Some(provider), Some(id)) =
                        (model["provider"].as_str(), model["id"].as_str())
                    {
                        events.push(Event::Model(format!("{provider}/{id}")));
                    }
                    let selected = self
                        .request
                        .model
                        .as_deref()
                        .and_then(|model| model.split_once('/'));
                    if self.request.kind == Kind::Pi
                        && selected.is_some_and(|(provider, id)| {
                            !provider.is_empty()
                                && !id.is_empty()
                                && (model["provider"].as_str() != Some(provider)
                                    || model["id"].as_str() != Some(id))
                        })
                    {
                        let (provider, id) = selected.unwrap();
                        self.pi_send(
                            "native-model",
                            json!({"type":"set_model","provider":provider,"modelId":id}),
                            stdin,
                        )?;
                    } else {
                        self.pi_thinking(stdin)?;
                    }
                }
                "native-model" => {
                    self.pi.window = v["data"]["contextWindow"].as_u64().or(self.pi.window);
                    if let Some(model) = &self.request.model {
                        events.push(Event::Model(model.clone()));
                    }
                    self.pi_thinking(stdin)?;
                }
                "native-thinking" => self.pi_fast(stdin)?,
                "native-fast" => self.pi_prompt(stdin)?,
                "native-stats" => {
                    let usage = &v["data"]["contextUsage"];
                    events.push(Event::Context {
                        used: usage["tokens"].as_u64(),
                        window: usage["contextWindow"].as_u64().or(self.pi.window),
                    });
                    events.extend(self.pi_finish()?);
                }
                "native-abort" => events.extend(self.pi_finish()?),
                "native-prompt"
                    if self.request.kind == Kind::Omp && v["data"]["agentInvoked"] == false =>
                {
                    events.extend(self.pi_finish()?)
                }
                _ => {}
            }
            return Ok(events);
        }
        if self.operation == Operation::Models {
            return Ok(events);
        }
        match kind {
            "message_start" | "message_end" if v["message"]["role"] == "custom" => {
                let message = &v["message"];
                if kind == "message_start" {
                    for run_id in pi_finished_run_ids(message) {
                        self.pi.background_runs.remove(&run_id);
                    }
                }
                let custom_type = message["customType"]
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("custom");
                // Pi/omp custom messages with `display: false` stay hidden unless
                // they are explicit subagent completion notices (internal prompts
                // like `subagent-delegation` must never leak into the transcript).
                let visible = message["display"] == true
                    || matches!(
                        custom_type,
                        "subagent-notify" | "subagent-incremental-child-notify"
                    );
                if kind == "message_start" && visible {
                    let mut text = custom_message_text(&message["content"]);
                    let mut severity = None;
                    if custom_type == "advisor" {
                        let mut notes = Vec::new();
                        for note in message["details"]["notes"].as_array().into_iter().flatten() {
                            let Some(body) =
                                note["note"].as_str().filter(|body| !body.trim().is_empty())
                            else {
                                continue;
                            };
                            notes.push(body);
                            match note["severity"].as_str() {
                                Some("blocker") => severity = Some("blocker".into()),
                                Some("concern") if severity.as_deref() != Some("blocker") => {
                                    severity = Some("concern".into())
                                }
                                Some("nit") if severity.is_none() => severity = Some("nit".into()),
                                _ => {}
                            }
                        }
                        if !notes.is_empty() {
                            text = notes.join("\n\n");
                        }
                    }
                    events.push(self.between_answers(Event::Interjection {
                        text,
                        custom_type: custom_type.into(),
                        severity,
                    }));
                }
            }
            "message_start" if v["message"]["role"] == "assistant" => self.pi.message += 1,
            "message_update" => {
                let event = &v["assistantMessageEvent"];
                let delta = event["delta"]
                    .as_str()
                    .or_else(|| event["delta"]["text"].as_str())
                    .unwrap_or("");
                match event["type"].as_str() {
                    Some("text_delta") => self.text(
                        &format!("pi-{}", self.pi.message),
                        delta,
                        false,
                        &mut events,
                    ),
                    Some("thinking_delta") => events.push(Event::Reasoning(delta.into())),
                    _ => {}
                }
            }
            "message_end" if v["message"]["role"] == "assistant" => {
                if v["message"]["stopReason"] == "error" {
                    self.pi.error = Some(
                        v["message"]["errorMessage"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Provider turn failed")
                            .into(),
                    );
                }
                let text = v["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| c["type"] == "text")
                    .filter_map(|c| c["text"].as_str())
                    .collect::<String>();
                self.text(&format!("pi-{}", self.pi.message), &text, true, &mut events);
                let usage = &v["message"]["usage"];
                let input = usage["input"].as_u64().unwrap_or(0);
                let output = usage["output"].as_u64().unwrap_or(0);
                let read = usage["cacheRead"].as_u64().unwrap_or(0);
                let write = usage["cacheWrite"].as_u64().unwrap_or(0);
                self.metrics.input_tokens += input;
                self.metrics.output_tokens += output;
                self.metrics.cache_read_tokens += read;
                self.metrics.cache_write_tokens += write;
                let total = self.metrics.input_tokens
                    + self.metrics.cache_read_tokens
                    + self.metrics.cache_write_tokens;
                if total > 0
                    && (usage.get("cacheRead").is_some() || usage.get("cacheWrite").is_some())
                {
                    self.metrics.cache_hit_percent =
                        Some(self.metrics.cache_read_tokens as f64 / total as f64 * 100.);
                }
                if self.metrics.reported() {
                    events.push(Event::Metrics(self.metrics));
                }
                events.push(Event::Context {
                    used: Some(input + output + read + write),
                    window: self.pi.window,
                });
            }
            "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
                let Some(id) = v["toolCallId"].as_str() else {
                    return Ok(events);
                };
                let tool = self
                    .tools
                    .entry(id.into())
                    .or_insert_with(|| ToolCall::new(id, v["toolName"].as_str().unwrap_or("Tool")));
                // OMP can emit an update after a terminal tool event.
                if kind == "tool_execution_update" && tool.state != ToolState::Running {
                    return Ok(events);
                }
                if let Some(input) = v.get("args").or_else(|| v.get("arguments")) {
                    let input = match input.as_str().and_then(|s| serde_json::from_str(s).ok()) {
                        Some(parsed) => Cow::Owned(parsed),
                        None => Cow::Borrowed(input),
                    };
                    let previous = self.pi.args.entry(id.into()).or_insert_with(|| {
                        if tool.input.is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str(&tool.input).unwrap_or_else(|_| json!({}))
                        }
                    });
                    let mut changed = tool.input.is_empty();
                    if let (Some(previous), Some(next)) =
                        (previous.as_object_mut(), input.as_object())
                    {
                        for (key, value) in next {
                            if previous.get(key) != Some(value) {
                                previous.insert(key.clone(), value.clone());
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        tool.input = serde_json::to_string_pretty(previous).unwrap_or_default();
                    }
                }
                let output = acp::content_text(
                    &v[if kind == "tool_execution_end" {
                        "result"
                    } else {
                        "partialResult"
                    }]["content"],
                );
                if !output.is_empty() {
                    tool.output = output.into();
                }
                if kind == "tool_execution_end" {
                    self.pi.args.remove(id);
                    let cancelled = v["isCancelled"] == true || v["isCanceled"] == true;
                    let errored = v["isError"] == true;
                    tool.state = if cancelled {
                        ToolState::Cancelled
                    } else if errored {
                        ToolState::Failed
                    } else {
                        if is_subagent_tool(&tool.name) {
                            if let Some(run_id) = pi_background_run_id(&v["result"]) {
                                self.pi.background_runs.insert(run_id);
                            }
                        }
                        ToolState::Completed
                    };
                }
                events.push(Event::Tool(tool.clone()));
            }
            "extension_ui_request" => {
                let id = v["id"].to_string();
                let method = v["method"].as_str().unwrap_or("");
                if method == "cancel" {
                    if self.questions.contains_key(&id) {
                        self.respond(
                            Control {
                                approval_instance: None,
                                id: id.clone(),
                                decision: Decision::Deny,
                            },
                            stdin,
                        )?;
                        events.push(Event::QuestionResolved(id));
                    }
                } else if method == "confirm" {
                    let instance = crate::agent::next_approval_instance();
                    self.approvals.insert(
                        id.clone(),
                        (v["id"].clone(), ApprovalReply::Pi, v.clone(), instance),
                    );
                    if self.pi.cancelling {
                        self.respond(
                            Control {
                                approval_instance: None,
                                id,
                                decision: Decision::Deny,
                            },
                            stdin,
                        )?;
                        return Ok(events);
                    }
                    let title = v["title"].as_str().unwrap_or("Provider confirmation");
                    let detail = v["message"].as_str().unwrap_or("");
                    let subjects = super::grants::exact(title, &json!(detail))
                        .into_iter()
                        .collect();
                    if self.offer(&id, subjects, title) {
                        self.respond(
                            Control {
                                approval_instance: None,
                                id,
                                decision: Decision::Allow,
                            },
                            stdin,
                        )?;
                        return Ok(events);
                    }
                    events.push(Event::Approval(Approval {
                        instance,
                        remember_scope: self.remember_scope(&id),
                        id,
                        title: title.into(),
                        detail: detail.into(),
                        can_remember: false,
                    }));
                } else if matches!(method, "select" | "input" | "editor") {
                    self.question(
                        v["id"].clone(),
                        QuestionReply::Pi,
                        v.clone(),
                        &mut events,
                        stdin,
                    )?;
                    if self.pi.cancelling {
                        self.respond(
                            Control {
                                approval_instance: None,
                                id,
                                decision: Decision::Deny,
                            },
                            stdin,
                        )?;
                        events.clear();
                    }
                } else if let Some(text) = v["message"].as_str().or_else(|| v["title"].as_str()) {
                    events.push(Event::Status(text.into()));
                }
            }
            "agent_start" => {
                self.pi.agent_running = true;
                self.pi.awaiting_settle = None;
            }
            "auto_retry_start" => {
                self.pi.retrying = true;
                self.pi.awaiting_settle = None;
                self.pi.error = None;
                events.push(Event::Status("Retrying…".into()));
            }
            "auto_retry_end" => self.pi.retrying = false,
            "compaction_start" => {
                self.pi.compacting = true;
                self.pi.awaiting_settle = None;
                self.compaction(None, ToolState::Running, &mut events);
            }
            "compaction_end" => {
                self.pi.compacting = false;
                let state = if v["aborted"] == true {
                    ToolState::Cancelled
                } else if v["error"].is_string() || v["isError"] == true {
                    ToolState::Failed
                } else {
                    ToolState::Completed
                };
                self.compaction(None, state, &mut events);
            }
            "agent_end" if v["willRetry"] == true => {
                self.pi.error = None;
                self.pi.awaiting_settle = None;
            }
            "agent_settled" if !self.pi.finishing => {
                self.pi.agent_running = false;
                self.pi.awaiting_settle = None;
                self.pi_settle(stdin)?;
            }
            "agent_end"
                if !self.pi.finishing
                    && !self.pi.retrying
                    && !self.pi.compacting
                    && v["isTerminal"] != false =>
            {
                if self.request.kind == Kind::Pi && v["isTerminal"] != true {
                    // Pi keeps `isStreaming = true` between `agent_end` and
                    // `agent_settled`; wait for `agent_settled` (with a
                    // `get_state` idle fallback for older Pi CLIs).
                    self.pi.awaiting_settle = Some(Instant::now() + Duration::from_millis(200));
                } else {
                    self.pi_settle(stdin)?;
                }
            }
            "prompt_result"
                if self.request.kind == Kind::Omp
                    && v["agentInvoked"] == false
                    && v["id"].as_str() == Some(self.pi.prompt_id.as_str()) =>
            {
                events.extend(self.pi_finish()?)
            }
            "prompt_result" if v["isError"] == true => {
                return Err(v["error"]
                    .as_str()
                    .unwrap_or("Provider prompt failed")
                    .into());
            }
            "extension_error" => events.push(Event::Status(
                v["error"].as_str().unwrap_or("Extension error").into(),
            )),
            "session_info_update" if self.request.kind == Kind::Omp => {
                if let Some(id) = v["sessionId"].as_str().filter(|id| !id.is_empty()) {
                    events.push(Event::SessionId(id.into()));
                }
            }
            "config_update" if self.request.kind == Kind::Omp => {
                let mut model = None;
                if let (Some(provider), Some(id)) =
                    (v["model"]["provider"].as_str(), v["model"]["id"].as_str())
                {
                    model = Some(format!("{provider}/{id}"));
                }
                self.pi.window = v["model"]["contextWindow"].as_u64().or(self.pi.window);
                let mut model_settings = HashMap::new();
                if let Some(thinking) = v["thinkingLevel"]
                    .as_str()
                    .filter(|level| is_thinking_level(level))
                {
                    model_settings.insert("thinking".into(), thinking.into());
                }
                if let Some(fast) = v["fastModeEnabled"].as_bool() {
                    model_settings.insert("fast".into(), fast.to_string());
                }
                events.push(Event::ConfigChanged {
                    model,
                    model_settings,
                });
            }
            "available_commands_update" if self.request.kind == Kind::Omp => {
                if v["commands"].is_array() {
                    events.push(Event::Commands(super::commands::parse_commands(
                        self.request.kind,
                        &v["commands"],
                    )));
                }
            }
            "command_output" if self.request.kind == Kind::Omp => {
                if let Some(text) = v["text"].as_str().filter(|text| !text.is_empty()) {
                    events.push(Event::Status(text.into()));
                }
            }
            "advisor_yielded" if self.request.kind == Kind::Omp => {
                events.push(Event::Status("Advisor reviewed this turn".into()))
            }
            _ => {}
        }
        Ok(events)
    }
}

/// Pi's thinking levels are the common ladder with `off` in place of `none`.
fn is_thinking_level(level: &str) -> bool {
    level == "off" || Effort::parse(level).is_some_and(|effort| effort != Effort::None)
}
fn is_subagent_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "agent" | "task" | "subagent"
    )
}
/// The run a `pi-subagents` tool call left running in the background.
/// Management calls (`mode: "management"`) do not launch a background run.
fn pi_background_run_id(result: &Value) -> Option<String> {
    let details = result.get("details")?.as_object()?;
    if details.get("mode").and_then(Value::as_str) == Some("management") {
        return None;
    }
    details
        .get("asyncId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
}
/// Runs a `pi-subagents` completion notice reports as finished.
fn pi_finished_run_ids(message: &Value) -> Vec<String> {
    if message["role"] != "custom" || message["customType"] != "subagent-notify" {
        return Vec::new();
    }
    message["details"]["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|run| [run["runId"].as_str(), run["workflowRunId"].as_str()])
        .flatten()
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
        .collect()
}
fn custom_message_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.into();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn protocol(kind: Kind) -> Protocol {
        Protocol::new(Request {
            owner: None,
            kind,
            binary: "unused".into(),
            cwd: "/tmp".into(),
            prompt: "Hello".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        })
    }
    #[test]
    fn prompt_acknowledgements_do_not_finish_a_turn_and_retries_are_kept_alive() {
        for kind in [Kind::Pi, Kind::Omp] {
            let mut p = protocol(kind);
            let mut out = Vec::new();
            p.pi_start(&mut out).unwrap();
            assert!(p.frame(json!({"type":"response","id":"native-state","success":true,"data":{"sessionId":"saved","model":{"provider":"openai","id":"model","contextWindow":200000}}}),&mut out).unwrap().contains(&Event::SessionId("saved".into())));
            p.frame(
                json!({"type":"response","id":"native-prompt","success":true}),
                &mut out,
            )
            .unwrap();
            assert!(!p.done);
            p.frame(json!({"type":"auto_retry_start"}), &mut out)
                .unwrap();
            p.frame(json!({"type":"agent_end","willRetry":true}), &mut out)
                .unwrap();
            assert!(
                !String::from_utf8_lossy(&out).contains("get_session_stats"),
                "a turn that will retry must not be settled"
            );
            p.frame(json!({"type":"auto_retry_end"}), &mut out).unwrap();
            p.frame(json!({"type":"agent_end"}), &mut out).unwrap();
            if kind == Kind::Pi {
                assert!(
                    !String::from_utf8_lossy(&out).contains("get_session_stats"),
                    "Pi must wait for agent_settled after agent_end without isTerminal:true"
                );
                p.frame(json!({"type":"agent_settled"}), &mut out).unwrap();
            }
            assert!(String::from_utf8_lossy(&out).contains("get_session_stats"));
            assert!(!p.done);
            let events = p.frame(json!({"type":"response","id":"native-stats","success":true,"data":{"contextUsage":{"tokens":50,"contextWindow":200000}}}),&mut out).unwrap();
            assert!(events.contains(&Event::Done));
            assert!(events.contains(&Event::Context {
                used: Some(50),
                window: Some(200000)
            }));
        }
    }
    #[test]
    fn streamed_text_and_completed_snapshots_do_not_duplicate_or_count_usage_twice() {
        let mut p = protocol(Kind::Pi);
        let mut out = Vec::new();
        p.frame(
            json!({"type":"message_start","message":{"role":"assistant"}}),
            &mut out,
        )
        .unwrap();
        p.frame(json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"Hello"}}),&mut out).unwrap();
        let events = p.frame(json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Hello!"}],"usage":{"input":100,"output":20,"cacheRead":900}}}),&mut out).unwrap();
        assert!(events.contains(&Event::Text("!".into())));
        assert_eq!(p.metrics.input_tokens, 100);
        p.frame(json!({"type":"turn_end","message":{"usage":{"input":100,"output":20,"cacheRead":900}}}),&mut out).unwrap();
        assert_eq!(p.metrics.input_tokens, 100);
    }
    #[test]
    fn a_tool_update_that_repeats_the_args_leaves_the_input_text_alone() {
        let mut p = protocol(Kind::Pi);
        let mut out = Vec::new();
        p.frame(json!({"type":"tool_execution_start","toolCallId":"t","toolName":"bash","args":{"command":"make"}}),&mut out).unwrap();
        let built = p.tools["t"].input.as_ptr();
        for chunk in ["a", "b", "c"] {
            p.frame(json!({"type":"tool_execution_update","toolCallId":"t","args":{"command":"make"},"partialResult":{"content":[{"text":chunk}]}}),&mut out).unwrap();
        }
        assert_eq!(p.tools["t"].input.as_ptr(), built);
        assert_eq!(p.tools["t"].output, "c");
    }
    #[test]
    fn string_and_object_args_merge_by_key_to_the_same_json() {
        let mut p = protocol(Kind::Pi);
        let mut out = Vec::new();
        p.frame(json!({"type":"tool_execution_start","toolCallId":"t","toolName":"edit","args":"{\"path\":\"file\",\"lines\":[1,2]}"}),&mut out).unwrap();
        p.frame(json!({"type":"tool_execution_update","toolCallId":"t","args":{"offset":2,"path":"file"}}),&mut out).unwrap();
        let merged = json!({"path":"file","lines":[1,2],"offset":2});
        assert_eq!(
            p.tools["t"].input,
            serde_json::to_string_pretty(&merged).unwrap()
        );
        let built = p.tools["t"].input.as_ptr();
        p.frame(
            json!({"type":"tool_execution_update","toolCallId":"t","args":"{\"offset\":2}"}),
            &mut out,
        )
        .unwrap();
        assert_eq!(p.tools["t"].input.as_ptr(), built);
        assert_eq!(p.pi.args["t"], merged);
    }
    #[test]
    fn tool_events_merge_input_and_keep_terminal_errors() {
        let mut p = protocol(Kind::Omp);
        let mut out = Vec::new();
        p.frame(json!({"type":"tool_execution_start","toolCallId":"t","toolName":"read","args":{"path":"file"}}),&mut out).unwrap();
        p.frame(json!({"type":"tool_execution_update","toolCallId":"t","args":{"offset":2},"partialResult":{"content":[{"text":"partial"}]}}),&mut out).unwrap();
        p.frame(json!({"type":"tool_execution_end","toolCallId":"t","isError":true,"result":{"content":[{"text":"failed"}]}}),&mut out).unwrap();
        let tool = &p.tools["t"];
        assert!(tool.input.contains("file") && tool.input.contains("offset"));
        assert_eq!(
            serde_json::from_str::<Value>(&tool.input).unwrap(),
            json!({"path":"file","offset":2})
        );
        assert!(!p.pi.args.contains_key("t"));
        assert_eq!(tool.output, "failed");
        assert_eq!(tool.state, ToolState::Failed);
        p.frame(json!({"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"Unauthorized"}}),&mut out).unwrap();
        assert!(p
            .frame(
                json!({"type":"response","id":"native-stats","success":true,"data":{}}),
                &mut out
            )
            .unwrap_err()
            .contains("Unauthorized"));
    }
    #[test]
    fn tool_args_are_released_on_tool_end_and_turn_finish() {
        let mut p = protocol(Kind::Pi);
        let mut out = Vec::new();
        p.frame(
            json!({"type":"tool_execution_start","toolCallId":"t1","toolName":"edit","args":{"path":"a.rs"}}),
            &mut out,
        )
        .unwrap();
        p.frame(
            json!({"type":"tool_execution_update","toolCallId":"t1","args":{"content":"body"}}),
            &mut out,
        )
        .unwrap();
        assert_eq!(
            p.pi.args.get("t1"),
            Some(&json!({"path":"a.rs","content":"body"}))
        );
        p.frame(
            json!({"type":"tool_execution_end","toolCallId":"t1","args":{"line":1},"result":{"content":[{"text":"ok"}]}}),
            &mut out,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&p.tools["t1"].input).unwrap(),
            json!({"path":"a.rs","content":"body","line":1})
        );
        assert!(
            !p.pi.args.contains_key("t1"),
            "completed tool args should be released"
        );
        p.frame(
            json!({"type":"tool_execution_update","toolCallId":"t1","args":{"late":true}}),
            &mut out,
        )
        .unwrap();
        assert!(!p.pi.args.contains_key("t1"));

        p.frame(
            json!({"type":"tool_execution_start","toolCallId":"t2","toolName":"read","args":{"path":"b.rs"}}),
            &mut out,
        )
        .unwrap();
        assert!(p.pi.args.contains_key("t2"));
        p.frame(
            json!({"type":"response","id":"native-stats","success":true,"data":{}}),
            &mut out,
        )
        .unwrap();
        assert!(p.pi.args.is_empty(), "pi_finish should clear leftover args");

        let mut errored = protocol(Kind::Omp);
        errored
            .frame(
                json!({"type":"tool_execution_start","toolCallId":"t3","toolName":"read","args":{"path":"c.rs"}}),
                &mut out,
            )
            .unwrap();
        errored
            .frame(
                json!({"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"boom"}}),
                &mut out,
            )
            .unwrap();
        assert!(errored
            .frame(
                json!({"type":"response","id":"native-stats","success":true,"data":{}}),
                &mut out,
            )
            .is_err());
        assert!(
            errored.pi.args.is_empty(),
            "pi_finish should clear args even on error"
        );
    }

    #[test]
    fn pi_waits_while_streaming_after_agent_end_and_falls_back_when_idle() {
        let mut p = protocol(Kind::Pi);
        let mut out = Vec::new();
        p.pi_start(&mut out).unwrap();
        p.frame(
            json!({"type":"response","id":"native-state","success":true,"data":{"sessionId":"s1","isStreaming":true}}),
            &mut out,
        )
        .unwrap();
        let sent = String::from_utf8_lossy(&out).into_owned();
        assert!(
            sent.contains(r#""streamingBehavior":"followUp""#),
            "warm prompt while Pi is still streaming should pass streamingBehavior: {sent}"
        );
        out.clear();
        p.frame(json!({"type":"agent_end"}), &mut out).unwrap();
        assert!(out.is_empty(), "agent_end alone must not settle Pi early");
        p.pi.awaiting_settle = Some(Instant::now() - Duration::from_millis(1));
        p.pi_tick(&mut out).unwrap();
        assert!(
            String::from_utf8_lossy(&out).contains("native-idle-check"),
            "expired settle grace should poll get_state for legacy Pi"
        );
        out.clear();
        p.frame(
            json!({"type":"response","id":"native-idle-check","success":true,"data":{"isStreaming":true}}),
            &mut out,
        )
        .unwrap();
        assert!(
            out.is_empty(),
            "must keep waiting while get_state reports isStreaming:true"
        );
        p.pi.awaiting_settle = Some(Instant::now() - Duration::from_millis(1));
        p.pi_tick(&mut out).unwrap();
        out.clear();
        p.frame(
            json!({"type":"response","id":"native-idle-check","success":true,"data":{"isStreaming":false}}),
            &mut out,
        )
        .unwrap();
        assert!(
            String::from_utf8_lossy(&out).contains("get_session_stats"),
            "legacy Pi that reports isStreaming:false settles cleanly"
        );
    }

    #[test]
    fn pi_renders_extension_custom_messages_and_subagent_notices_without_leaking_internal_prompts()
    {
        let mut p = protocol(Kind::Pi);
        let mut out = Vec::new();
        // Visible custom message on Pi renders as Interjection.
        let events = p
            .frame(
                json!({"type":"message_start","message":{"role":"custom","customType":"my-ext","display":true,"content":"Hello from extension"}}),
                &mut out,
            )
            .unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Interjection { text, custom_type, .. }
                if text == "Hello from extension" && custom_type == "my-ext"
        )));
        // Allowlisted subagent notice renders even with display: false.
        let events = p
            .frame(
                json!({"type":"message_start","message":{"role":"custom","customType":"subagent-notify","display":false,"content":"Subagent finished"}}),
                &mut out,
            )
            .unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Interjection { text, custom_type, .. }
                if text == "Subagent finished" && custom_type == "subagent-notify"
        )));
        // Internal non-allowlisted custom prompt with display: false stays hidden.
        let events = p
            .frame(
                json!({"type":"message_start","message":{"role":"custom","customType":"subagent-delegation","display":false,"content":"Internal prompt"}}),
                &mut out,
            )
            .unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn pi_handles_extension_dialog_cancel() {
        let mut p = protocol(Kind::Pi);
        let mut out = Vec::new();
        let asked = p
            .frame(
                json!({"type":"extension_ui_request","id":"dlg-1","method":"select","title":"Pick","options":["A","B"]}),
                &mut out,
            )
            .unwrap();
        assert!(matches!(asked.as_slice(), [Event::Question(_)]));
        let cancelled = p
            .frame(
                json!({"type":"extension_ui_request","id":"dlg-1","method":"cancel"}),
                &mut out,
            )
            .unwrap();
        assert_eq!(cancelled, vec![Event::QuestionResolved("\"dlg-1\"".into())]);
    }

    #[test]
    fn omp_negotiates_rpc_v2_and_reassembles_chunked_model_catalogs() {
        let mut p = protocol(Kind::Omp);
        p.operation = Operation::Models;
        let mut out = Vec::new();
        p.pi_start(&mut out).unwrap();
        assert!(
            out.is_empty(),
            "omp catalog probe should wait for ready before requesting models"
        );
        p.frame(
            json!({"type":"ready","supportedProtocolVersions":[1,2]}),
            &mut out,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("negotiate_protocol"));
        out.clear();
        p.frame(
            json!({"type":"response","id":"native-negotiate","success":true,"data":{"protocolVersion":2}}),
            &mut out,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("get_available_models"));
        // Corrupt base64 chunk is discarded safely without poisoning the next response.
        assert!(p
            .frame(
                json!({"type":"rpc_chunk","chunkId":"bad","index":0,"count":1,"data":"!!!not-base64!!!"}),
                &mut out,
            )
            .unwrap()
            .is_empty());
        assert!(p.pi.chunks.is_none());
        // Valid 2-part chunked catalog response reassembles cleanly.
        let payload = json!({
            "type": "response",
            "id": "native-models",
            "success": true,
            "data": {"models": [{"provider": "openai", "id": "big-model", "name": "Big Model"}]}
        })
        .to_string();
        let split = payload.len() / 2;
        let part0 = base64::engine::general_purpose::STANDARD.encode(&payload.as_bytes()[..split]);
        let part1 = base64::engine::general_purpose::STANDARD.encode(&payload.as_bytes()[split..]);
        p.frame(
            json!({"type":"rpc_chunk","chunkId":"cat-1","index":0,"count":2,"data":part0}),
            &mut out,
        )
        .unwrap();
        assert!(!p.done);
        p.frame(
            json!({"type":"rpc_chunk","chunkId":"cat-1","index":1,"count":2,"data":part1}),
            &mut out,
        )
        .unwrap();
        assert!(p.done);
        assert_eq!(p.catalog_result.unwrap()["models"][0]["id"], "big-model");
    }

    #[cfg(unix)]
    #[test]
    fn omp_isolated_jobs_keep_user_extensions_via_config_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("omp");
        let agent_dir = dir.path().join("agent-home");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\nif [ \"$1 $2\" = \"config path\" ]; then echo '{}'; fi\n",
                agent_dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut request = protocol(Kind::Omp).request;
        request.binary = binary;
        request.turn.text_only = true;
        let mut cmd = Command::new(&request.binary);
        configure(&mut cmd, &request, Operation::Turn);
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let expected_ext = agent_dir.join("extensions").to_string_lossy().into_owned();
        assert!(args.contains(&"--no-extensions".into()), "{args:?}");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-e" && w[1] == expected_ext),
            "expected -e {expected_ext} in {args:?}"
        );
        // Commands discovery in workspace also isolates workspace extensions while keeping user extensions.
        request.turn.text_only = false;
        let mut cmd = Command::new(&request.binary);
        configure(&mut cmd, &request, Operation::Commands);
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--no-extensions".into()), "{args:?}");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-e" && w[1] == expected_ext),
            "{args:?}"
        );
    }

    #[test]
    fn pi_tracks_background_subagent_runs_and_clears_them_on_notify() {
        let mut p = protocol(Kind::Pi);
        let mut out = Vec::new();
        assert!(!p.pi_has_background_work());
        // Management calls do not start background runs.
        p.frame(
            json!({"type":"tool_execution_start","toolCallId":"m1","toolName":"subagent","args":{"action":"status"}}),
            &mut out,
        )
        .unwrap();
        p.frame(
            json!({"type":"tool_execution_end","toolCallId":"m1","toolName":"subagent","isError":false,"result":{"details":{"mode":"management","asyncId":"mgmt-1"}}}),
            &mut out,
        )
        .unwrap();
        assert!(!p.pi_has_background_work());
        // Async subagent launch records asyncId.
        p.frame(
            json!({"type":"tool_execution_start","toolCallId":"s1","toolName":"subagent","args":{"async":true}}),
            &mut out,
        )
        .unwrap();
        p.frame(
            json!({"type":"tool_execution_end","toolCallId":"s1","toolName":"subagent","isError":false,"result":{"details":{"asyncId":"run-42"}}}),
            &mut out,
        )
        .unwrap();
        assert!(p.pi_has_background_work());
        // Warm next turn preserves pending background run tracking.
        p.pi_start(&mut out).unwrap();
        assert!(p.pi_has_background_work());
        // subagent-notify clears the completed runId.
        p.frame(
            json!({"type":"message_start","message":{"role":"custom","customType":"subagent-notify","display":false,"content":"done","details":{"runs":[{"runId":"run-42"}]}}}),
            &mut out,
        )
        .unwrap();
        assert!(!p.pi_has_background_work());
    }

    #[test]
    fn pi_prompt_rejects_unsupported_slash_commands_without_sending_to_llm() {
        let mut p = protocol(Kind::Pi);
        p.request.prompt = "/reload".into();
        let mut out = Vec::new();
        let err = p
            .pi_prompt(&mut out)
            .expect_err("/reload must not be sent as a literal LLM prompt");
        assert!(err.contains("/reload"), "{err}");
        assert!(
            out.is_empty(),
            "must write nothing to Pi stdin on rejection"
        );

        // Native Pi /skill:... invocations and file paths still go through cleanly.
        p.request.prompt = "/skill:review check this".into();
        p.pi_prompt(&mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("/skill:review check this"));

        out.clear();
        p.request.prompt = "/tmp/file.rs explain".into();
        p.pi_prompt(&mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("/tmp/file.rs explain"));
    }
}
