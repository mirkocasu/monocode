//! Claude Code `stream-json` with its control protocol.
use super::*;
use std::collections::HashSet;
use std::sync::OnceLock;

/// Read-only `/btw` side answers may use tools, but stay bounded.
pub(super) const READ_ONLY_SIDE_MAX_TURNS: &str = "8";
/// Read-only tools available to Claude `/btw` side answers (never mutating).
pub(super) const READ_ONLY_SIDE_TOOLS: &str = "Read,Glob,Grep,LS,WebFetch,WebSearch";

/// Interactive `/btw` side questions run with `text_only: true`, `text_deadline: None`,
/// and `AccessMode::ReadOnly`, unlike background `run_text` chores which carry a deadline
/// and stay strictly single-turn without tools.
pub(super) fn is_read_only_side_question(request: &Request) -> bool {
    request.kind == Kind::Claude
        && request.turn.text_only
        && request.turn.text_deadline.is_none()
        && request.settings.access == AccessMode::ReadOnly
}

/// Where a user turn sits in a Claude transcript: the entry it continued from
/// (empty for a conversation's first turn) and the uuid of its prompt.
/// `--resume-session-at` keeps the transcript up to `resume_at`, and
/// `--resume-drops-turn` refuses that resume if anything other than this
/// prompt's turn would be cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnBoundary {
    pub resume_at: String,
    pub prompt: String,
}

/// Stored as the user block's `providerTurnId`; uuids never contain `_`.
pub fn format_turn_boundary(boundary: &TurnBoundary) -> String {
    format!("{}_{}", boundary.resume_at, boundary.prompt)
}

pub fn parse_turn_boundary(provider_turn_id: &str) -> Option<TurnBoundary> {
    let (resume_at, prompt) = provider_turn_id.rsplit_once('_')?;
    if prompt.is_empty() {
        return None;
    }
    Some(TurnBoundary {
        resume_at: resume_at.to_owned(),
        prompt: prompt.to_owned(),
    })
}

/// True when `provider_turn_id` is a well-formed Claude turn boundary that has
/// not been sealed by a subsequent compaction on `session_id`.
pub fn is_valid_turn_boundary(session_id: Option<&str>, provider_turn_id: &str) -> bool {
    parse_turn_boundary(provider_turn_id).is_some()
        && !session_id.is_some_and(|id| is_sealed_boundary(id, provider_turn_id))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct SessionKey {
    session_id: String,
    account_id: String,
    cwd: PathBuf,
}

impl SessionKey {
    pub(super) fn new(session_id: &str, account_id: &str, cwd: &Path) -> Self {
        Self {
            session_id: session_id.to_owned(),
            account_id: account_id.to_owned(),
            cwd: cwd.to_path_buf(),
        }
    }

    pub(super) fn from_request(request: &Request, session_id: &str) -> Self {
        Self::new(session_id, &request.settings.account.id, &request.cwd)
    }
}

#[derive(Default)]
struct SessionTracker {
    /// Last transcript entry UUID streamed for each Claude session.
    /// Empty string for a fresh conversation with no entries yet.
    /// Absent when unknown (after app restart, compaction, or interrupt).
    leaves: HashMap<SessionKey, String>,
    /// Pending rewind whose replacement turn has not been replayed yet.
    rewinds: HashMap<SessionKey, TurnBoundary>,
    /// Turn boundaries emitted for each session since its last compaction.
    emitted_turns: HashMap<SessionKey, Vec<String>>,
    /// Turn boundaries sealed by compaction per Claude session id, which Claude
    /// cannot rewind across.
    sealed_boundaries: HashMap<String, HashSet<String>>,
}

fn tracker() -> std::sync::MutexGuard<'static, SessionTracker> {
    static TRACKER: OnceLock<Mutex<SessionTracker>> = OnceLock::new();
    TRACKER
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub(super) fn is_sealed_boundary(session_id: &str, provider_turn_id: &str) -> bool {
    tracker()
        .sealed_boundaries
        .get(session_id)
        .is_some_and(|sealed| sealed.contains(provider_turn_id))
}

pub(super) fn pending_rewind(request: &Request) -> Option<TurnBoundary> {
    let session_id = request
        .provider_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())?;
    let key = SessionKey::from_request(request, session_id);
    tracker().rewinds.get(&key).cloned()
}

pub(super) fn record_rewind(request: &Request, session_id: &str, boundary: TurnBoundary) {
    let key = SessionKey::from_request(request, session_id);
    let mut state = tracker();
    state.leaves.insert(key.clone(), boundary.resume_at.clone());
    state.rewinds.insert(key, boundary);
}

pub(super) fn forget_session(session_id: &str, account_id: &str, cwd: &Path) {
    let key = SessionKey::new(session_id, account_id, cwd);
    let mut state = tracker();
    state.leaves.remove(&key);
    state.rewinds.remove(&key);
    state.emitted_turns.remove(&key);
    state.sealed_boundaries.remove(session_id);
}

/// Configure Claude Code CLI arguments for interactive turns, isolated text
/// chores, read-only `/btw` side answers, and truncated rewind resumes.
pub(super) fn configure(
    command: &mut Command,
    request: &Request,
    new_session_id: Option<&str>,
    rewind: Option<&TurnBoundary>,
) {
    command.args([
        "--verbose",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--include-partial-messages",
        "--permission-prompt-tool",
        "stdio",
    ]);
    let settings = &request.settings;
    let turn = &request.turn;
    if !turn.text_only {
        // Replayed prompts carry the uuid Claude stored them under, which a
        // later rewind needs to name the turn it drops.
        command.arg("--replay-user-messages");
    }
    let mode = if settings.plan {
        "plan"
    } else {
        access::claude(settings.access)
    };
    command.args(["--permission-mode", mode]);
    let side_read_only = is_read_only_side_question(request);
    if turn.text_only {
        if side_read_only {
            command.args([
                "--tools",
                READ_ONLY_SIDE_TOOLS,
                "--max-turns",
                READ_ONLY_SIDE_MAX_TURNS,
            ]);
        } else {
            command.args(["--tools", "", "--max-turns", "1"]);
        }
        command.args([
            "--no-session-persistence",
            "--strict-mcp-config",
            "--mcp-config",
            "{\"mcpServers\":{}}",
        ]);
    }
    let visual_server = (!turn.text_only)
        .then(|| crate::visual_bridge::mcp_server(&turn.environment))
        .flatten();
    let mut allowed = Vec::new();
    if side_read_only {
        allowed.push(READ_ONLY_SIDE_TOOLS);
    } else if !turn.text_only && settings.access == AccessMode::ReadOnly {
        command.args(["--tools", "Read,Glob,Grep,Bash"]);
        allowed.push("Read,Glob,Grep,Bash(git status *),Bash(git diff *),Bash(git log *),Bash(git show *),Bash(pwd),Bash(ls *),Bash(rg *)");
    }
    let app_server = (!turn.text_only)
        .then(|| {
            crate::mono::bridge::mcp_server(
                turn.mono.as_ref().map(|mono| mono.executable.as_path()),
                &turn.environment,
            )
        })
        .flatten();
    let mut servers = serde_json::Map::new();
    if let Some(server) = app_server {
        servers.insert(crate::mono::bridge::MCP_SERVER.into(), server);
        allowed.push(crate::mono::bridge::CLAUDE_ALLOWED_TOOLS);
    }
    let mut system = Vec::new();
    if let Some(mono) = turn.mono.as_ref().filter(|_| !turn.text_only) {
        system.push(crate::mono::instructions(&mono.mono, &mono.executable));
    }
    if let Some(server) = visual_server {
        servers.insert(crate::visual_bridge::SERVER_NAME.into(), server);
        allowed.push(crate::visual_bridge::CLAUDE_ALLOWED_TOOLS);
        if let Some(instructions) = crate::visual_bridge::instructions(&turn.environment, true) {
            system.push(instructions);
        }
    }
    if !system.is_empty() {
        command.args(["--append-system-prompt", &system.join("\n\n")]);
    }
    if !servers.is_empty() {
        command.args(["--mcp-config", &json!({"mcpServers":servers}).to_string()]);
    }
    if !allowed.is_empty() {
        command.args(["--allowedTools", &allowed.join(",")]);
    }
    if mode == "bypassPermissions" {
        command.arg("--allow-dangerously-skip-permissions");
    }
    let mut config = json!({});
    if turn.disable_claude_hooks || turn.text_only {
        config["disableAllHooks"] = true.into();
    }
    if settings.fast {
        config["fastMode"] = true.into();
    }
    if settings.thinking == Some(true) {
        config["alwaysThinkingEnabled"] = true.into();
    }
    if let Some(effort_value) = settings.effort.as_deref().filter(|e| *e != "ultrathink") {
        if effort_value == "ultracode" {
            config["ultracode"] = true.into();
        }
        command.args(["--effort", effort(request.model.as_deref(), effort_value)]);
    }
    command.args(["--settings", &config.to_string()]);
    if !turn.text_only {
        command.arg("--setting-sources=user,project,local");
    }
    let resume = request
        .provider_id
        .as_deref()
        .filter(|id| !id.trim().is_empty());
    if let Some(id) = resume {
        command.args(["--resume", id]);
        if let Some(boundary) = rewind.filter(|b| !b.resume_at.is_empty()) {
            command.args([
                "--resume-session-at",
                &boundary.resume_at,
                "--resume-drops-turn",
                &boundary.prompt,
            ]);
        }
    } else if let Some(id) = new_session_id {
        command.args(["--session-id", id]);
    }
    if let Some(selected_model) = &request.model {
        command.args(["--model", &model(selected_model, settings)]);
    }
}

#[derive(Default)]
pub(super) struct State {
    pub prompt_sent: bool,
    pub prompt_replay_seen: bool,
    pub result_seen: bool,
    pub context_compacted: bool,
    pub assistant_context_seen: bool,
    pub main_model: Option<String>,
    /// Newly generated `--session-id` held until Claude initializes so a failed
    /// startup never persists a poisoned session id.
    pub pending_session_id: Option<String>,
    /// Active Claude session id for tracking transcript leaves and rewinds.
    pub active_session_id: Option<String>,
    /// Last transcript entry UUID observed for this session; empty for a fresh
    /// conversation, `None` when unknown (after restart, compaction, or stop).
    pub transcript_leaf: Option<String>,
    /// Mid-turn steered user messages sent before the current query emitted its
    /// `result`; each arms the follow-up window when the earlier result arrives.
    pub pending_steers: usize,
    /// A steered message's answer is owed: the earlier query's `result` has
    /// arrived but the query for the steer has not yet started.
    pub steer_owed: bool,
    /// Background tasks that ended since the last woken query began, and the
    /// ended tasks beyond the one that query serves. Each one past the first
    /// may get a separate query, so the wake's `result` keeps the turn open.
    pub wake_completions: usize,
    pub wakes_queued: usize,
    /// A backgrounded task sent its `task_notification` before the parent turn
    /// emitted `result`; arm the self-wake window when that `result` arrives.
    pub background_notified: bool,
    pub usage_limit: Option<crate::usage::Limit>,
    pub resume_at: Option<Instant>,
    pub message: usize,
    /// Streaming tool id and its partial input JSON, by content block index.
    pub tools: HashMap<u64, (String, PartialObject)>,
    pub blocks: super::shown::Blocks,
    /// A `system/api_retry` status is currently showing for the active request.
    pub api_retrying: bool,
    /// Live `get_context_usage` control-request state for auto-compaction window display.
    pub context_usage: ContextUsageTracker,
}

const CONTEXT_USAGE_PREFIX: &str = "monocode_context_";
const CONTEXT_USAGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Result of inspecting a `control_response` frame for a `get_context_usage` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContextResponse {
    /// Not a `monocode_context_*` reply; handle normally.
    Unrelated,
    /// A stale, timed-out, or transiently failed reply; consume quietly.
    Ignored,
    /// Publish an updated auto-compaction window (`None` clears it).
    Publish(Option<u64>),
}

/// Extracts `rawMaxTokens` from Claude's `get_context_usage` control response
/// when auto-compaction is enabled.
pub(super) fn compaction_window_from_context_usage(value: &Value) -> Option<u64> {
    if value["isAutoCompactEnabled"].as_bool() != Some(true) {
        return None;
    }
    let raw = &value["rawMaxTokens"];
    if let Some(window) = raw.as_u64() {
        return (window > 0).then_some(window);
    }
    raw.as_f64()
        .filter(|window| window.is_finite() && *window > 0. && window.fract() == 0.)
        .map(|window| window as u64)
}

fn is_unsupported_context_usage_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    if let Some(pos) = lower.find("get_context_usage") {
        let rest = &lower[pos + "get_context_usage".len()..];
        if rest.contains("not supported") || rest.contains("not recognized") {
            return true;
        }
    }
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    for window in words.windows(2) {
        if matches!(window[0], "unknown" | "unsupported" | "unrecognized")
            && matches!(window[1], "request" | "subtype")
        {
            return true;
        }
    }
    for window in words.windows(3) {
        if matches!(window[0], "unknown" | "unsupported" | "unrecognized")
            && window[1] == "control"
            && matches!(window[2], "request" | "subtype")
        {
            return true;
        }
    }
    false
}

/// Non-blocking tracker for Claude Code's `get_context_usage` control request.
#[derive(Default)]
pub(super) struct ContextUsageTracker {
    sequence: u64,
    pending: Option<(String, Instant)>,
    unsupported: bool,
    last_window: Option<u64>,
}

impl ContextUsageTracker {
    pub(super) fn carry_over(&mut self, previous: &Self) {
        self.sequence = previous.sequence;
        self.unsupported = previous.unsupported;
        self.last_window = previous.last_window;
    }

    pub(super) fn last_window(&self) -> Option<u64> {
        self.last_window
    }

    pub(super) fn refresh(&mut self, stdin: &mut impl Write) {
        self.refresh_at(stdin, Instant::now());
    }

    fn refresh_at(&mut self, stdin: &mut impl Write, now: Instant) {
        if self.unsupported {
            return;
        }
        self.sequence += 1;
        let id = format!("{CONTEXT_USAGE_PREFIX}{}", self.sequence);
        let request = json!({
            "type": "control_request",
            "request_id": id,
            "request": { "subtype": "get_context_usage" }
        });
        if write_json(stdin, request).is_ok() {
            self.pending = Some((id, now));
        } else {
            self.pending = None;
        }
    }

    pub(super) fn handle_response(&mut self, v: &Value) -> ContextResponse {
        self.handle_response_at(v, Instant::now())
    }

    fn handle_response_at(&mut self, v: &Value, now: Instant) -> ContextResponse {
        if v["type"] != "control_response" {
            return ContextResponse::Unrelated;
        }
        let response = &v["response"];
        let Some(request_id) = response["request_id"].as_str() else {
            return ContextResponse::Unrelated;
        };
        if !request_id.starts_with(CONTEXT_USAGE_PREFIX) {
            return ContextResponse::Unrelated;
        }
        if let Some((_, sent_at)) = &self.pending {
            if now.saturating_duration_since(*sent_at) >= CONTEXT_USAGE_TIMEOUT {
                self.pending = None;
            }
        }
        let matches = self
            .pending
            .as_ref()
            .is_some_and(|(id, _)| id == request_id);
        if !matches {
            return ContextResponse::Ignored;
        }
        self.pending = None;
        if response["subtype"] == "success" {
            let window = compaction_window_from_context_usage(&response["response"]);
            self.last_window = window;
            ContextResponse::Publish(window)
        } else {
            let error = response["error"].as_str().unwrap_or("");
            if is_unsupported_context_usage_error(error) {
                self.unsupported = true;
                self.last_window = None;
                ContextResponse::Publish(None)
            } else {
                ContextResponse::Ignored
            }
        }
    }
}

/// A JSON object that arrives in pieces. It notices where the object closes
/// from the pieces alone, so a large input is parsed once, not once per piece.
#[derive(Default)]
pub(super) struct PartialObject {
    text: String,
    depth: usize,
    in_string: bool,
    escaped: bool,
}

impl PartialObject {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// True when `piece` leaves the object closed.
    fn push(&mut self, piece: &str) -> bool {
        for byte in piece.bytes() {
            if self.in_string {
                match (self.escaped, byte) {
                    (true, _) => self.escaped = false,
                    (false, b'\\') => self.escaped = true,
                    (false, b'"') => self.in_string = false,
                    _ => {}
                }
            } else {
                match byte {
                    b'"' => self.in_string = true,
                    b'{' | b'[' => self.depth += 1,
                    b'}' | b']' => self.depth = self.depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
        self.text.push_str(piece);
        self.depth == 0 && !self.in_string && self.text.trim_start().starts_with('{')
    }
}

/// The `--effort` level the CLI accepts for `model`: the listed models take
/// `max` in place of `xhigh`, and Sonnet 4.6 takes `high` in place of `max`.
pub(super) fn effort<'a>(model: Option<&str>, effort: &'a str) -> &'a str {
    const MAX_IS_TOP: [&str; 8] = [
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "claude-opus-4-5",
        "claude-haiku-4-5",
        "claude-opus-4-1",
        "claude-opus-4-0",
        "claude-sonnet-4-0",
        "claude-sonnet-4-5",
    ];
    match effort {
        "ultracode" => "xhigh",
        "xhigh" if model.is_some_and(|model| MAX_IS_TOP.contains(&model)) => "max",
        "max" if model == Some("claude-sonnet-4-6") => "high",
        effort => effort,
    }
}

/// The `--model` argument; the 1M context window is a suffix on the id.
pub(super) fn model(model: &str, settings: &Settings) -> String {
    let long = settings
        .model_settings
        .get("context")
        .is_some_and(|value| value == "1m");
    if long && !model.ends_with("[1m]") {
        format!("{model}[1m]")
    } else {
        model.to_owned()
    }
}

impl Protocol {
    pub(super) fn claude_init_turn(&mut self, new_session_id: Option<&str>) {
        if self.request.turn.text_only {
            return;
        }
        let resume = self
            .request
            .provider_id
            .as_deref()
            .filter(|id| !id.trim().is_empty());
        if let Some(id) = resume {
            let key = SessionKey::from_request(&self.request, id);
            self.claude.active_session_id = Some(id.to_owned());
            self.claude.transcript_leaf = tracker().leaves.get(&key).cloned();
        } else {
            self.claude.active_session_id = new_session_id.map(str::to_owned);
            self.claude.transcript_leaf = Some(String::new());
        }
    }

    pub(super) fn claude_clear_leaf(&mut self) {
        self.claude.transcript_leaf = None;
        if let Some(key) = self.claude_session_key() {
            tracker().leaves.remove(&key);
        }
    }

    fn claude_session_key(&self) -> Option<SessionKey> {
        let session_id = self
            .claude
            .active_session_id
            .as_deref()
            .or(self.request.provider_id.as_deref())
            .filter(|id| !id.trim().is_empty())?;
        Some(SessionKey::from_request(&self.request, session_id))
    }

    fn note_claude_transcript_entry(&mut self, v: &Value) {
        if self.request.turn.text_only || !v["parent_tool_use_id"].is_null() {
            return;
        }
        let Some(uuid) = v["uuid"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        self.claude.transcript_leaf = Some(uuid.to_owned());
        if let Some(key) = self.claude_session_key() {
            tracker().leaves.insert(key, uuid.to_owned());
        }
    }

    fn claude_seal_compaction(&mut self) {
        self.claude.transcript_leaf = None;
        if let Some(key) = self.claude_session_key() {
            let mut state = tracker();
            state.leaves.remove(&key);
            if let Some(turns) = state.emitted_turns.remove(&key) {
                state
                    .sealed_boundaries
                    .entry(key.session_id)
                    .or_default()
                    .extend(turns);
            }
        }
    }

    /// Claude echoes each prompt written to it under the uuid it stored.
    /// A written steer Claude has not echoed yet may still be taken by the
    /// running process, so the turn stays open and the process is not reused.
    pub(super) fn claude_steer_unechoed(&self) -> bool {
        self.request.kind == Kind::Claude
            && (self.claude.pending_steers > 0 || !self.steering.is_empty())
    }
    fn handle_claude_replayed_prompt(&mut self, v: &Value, events: &mut Vec<Event>) {
        let Some(prompt) = v["uuid"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        let key = self.claude_session_key();
        if let Some(key) = &key {
            // The replacement turn is stored now, so a plain resume finds it.
            tracker().rewinds.remove(key);
        }
        let resume_at = self.claude.transcript_leaf.clone();
        self.claude.transcript_leaf = Some(prompt.to_owned());
        if let Some(key) = &key {
            tracker().leaves.insert(key.clone(), prompt.to_owned());
        }
        // A steered message counts as delivered when Claude echoes it. An echo
        // before the running query's `result` means that query took it at a
        // tool boundary and answers it in the same `result`; only an echo
        // after the `result` starts a second query, which `pending_steers`
        // already waits for (captures steer/claude_steer_uuid2,
        // steer/claude_steer_tool).
        // An echo whose uuid matches nothing is still a steer's when one is
        // waiting: the oldest written message is the one taken first.
        let oldest = (self.claude.prompt_replay_seen && v["parent_tool_use_id"].is_null())
            .then(|| {
                self.steering
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(uuid, _)| uuid.clone())
            })
            .flatten();
        let taken = self
            .steering
            .remove(prompt)
            .or_else(|| oldest.and_then(|uuid| self.steering.remove(&uuid)));
        if let Some((message, _)) = taken {
            if !self.claude.result_seen && self.claude.pending_steers > 0 {
                self.claude.pending_steers -= 1;
            }
            events.push(self.between_answers(Event::FollowUp(message)));
        }
        // Steered messages join the running turn rather than start one.
        if self.operation != Operation::Turn
            || self.request.turn.text_only
            || !self.claude.prompt_sent
            || self.claude.prompt_replay_seen
        {
            return;
        }
        self.claude.prompt_replay_seen = true;
        let Some(resume_at) = resume_at else {
            return;
        };
        let boundary = format_turn_boundary(&TurnBoundary {
            resume_at,
            prompt: prompt.to_owned(),
        });
        if let Some(key) = key {
            tracker()
                .emitted_turns
                .entry(key)
                .or_default()
                .push(boundary.clone());
        }
        events.push(Event::TurnId(boundary));
    }

    /// Control frames answered before the turn sees them, and the start of a
    /// new message after a result.
    pub(super) fn claude_intercept(
        &mut self,
        v: &Value,
        stdin: &mut impl Write,
    ) -> Result<Option<Vec<Event>>, String> {
        if v["type"] == "control_cancel_request" {
            let id = v["request_id"].to_string();
            let mut events = Vec::new();
            if self.approvals.remove(&id).is_some() {
                self.offers.remove(&id);
                events.push(Event::ApprovalResolved(id.clone()));
            }
            if self.questions.remove(&id).is_some() {
                if self.visible_question.as_deref() == Some(id.as_str()) {
                    self.visible_question = None;
                }
                events.push(Event::QuestionResolved(id));
                events.extend(self.show_next_question());
            }
            return Ok(Some(events));
        }
        if v["type"] == "control_response" {
            match self.claude.context_usage.handle_response(v) {
                ContextResponse::Publish(window) => {
                    return Ok(Some(vec![Event::CompactionWindow(window)]));
                }
                ContextResponse::Ignored => return Ok(Some(Vec::new())),
                ContextResponse::Unrelated => {}
            }
            if v["response"]["request_id"] == "native-init" && v["response"]["subtype"] == "error" {
                let message = v["response"]["error"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Claude Code failed to initialize");
                return Err(message.to_owned());
            }
            self.initialized = true;
            if !self.claude.prompt_sent
                && !self.request.turn.text_only
                && self.operation == Operation::Turn
            {
                self.claude.context_usage.refresh(stdin);
            }
            self.claude_prompt(stdin)?;
        } else if v["type"] == "system"
            && matches!(v["subtype"].as_str(), Some("init" | "initialized"))
        {
            self.initialized = true;
            if !self.claude.prompt_sent
                && !self.request.turn.text_only
                && self.operation == Operation::Turn
            {
                self.claude.context_usage.refresh(stdin);
            }
            self.claude_prompt(stdin)?;
        }
        // Any of these reopens a yielded turn: the CLI writes `init` and
        // `requesting` as soon as a self-woken query begins, and the streamed
        // `message_start` and `assistant` frames follow about a second later.
        let starts_message = v["parent_tool_use_id"].is_null()
            && (v["type"] == "assistant"
                || (v["type"] == "stream_event" && v["event"]["type"] == "message_start")
                || (v["type"] == "system"
                    && (v["subtype"] == "init"
                        || (v["subtype"] == "status" && v["status"] == "requesting"))));
        if starts_message && self.claude.result_seen {
            self.claude.result_seen = false;
            self.claude.resume_at = None;
            self.claude.background_notified = false;
            self.claude.steer_owed = false;
            self.claude.wakes_queued =
                std::mem::take(&mut self.claude.wake_completions).saturating_sub(1);
            self.end_answer();
        }
        Ok(None)
    }

    pub(super) fn claude_system(&mut self, v: &Value, events: &mut Vec<Event>) {
        if v["type"] != "system" {
            return;
        }
        if let Some(status) = api_retry_status_text(v) {
            self.claude.api_retrying = true;
            events.push(Event::Status(status));
            return;
        }
        if v["subtype"] == "init" {
            self.follow_up_ready = true;
            if v["parent_tool_use_id"].is_null() {
                if let Some(model) = v["model"].as_str().filter(|m| !m.trim().is_empty()) {
                    self.claude.main_model = Some(model.into());
                }
            }
        }
        if v["status"] == "compacting" {
            self.compaction(None, ToolState::Running, events);
        } else if v["subtype"]
            .as_str()
            .is_some_and(|subtype| subtype.starts_with("compact"))
        {
            self.compaction(None, ToolState::Completed, events);
            if v["parent_tool_use_id"].is_null() {
                if v["subtype"] == "compact_boundary" {
                    self.claude.context_compacted = true;
                    // Claude cannot resume at an entry from before the compaction.
                    self.claude_seal_compaction();
                }
                if let Some(used) = crate::context::claude_compacted(v) {
                    events.push(Event::Context {
                        used: Some(used),
                        window: None,
                    });
                }
            }
        }
    }

    pub(super) fn claude_frame(
        &mut self,
        v: Value,
        mut events: Vec<Event>,
        stdin: &mut impl Write,
    ) -> Result<Vec<Event>, String> {
        if self.operation == Operation::Compact
            && v["type"] == "system"
            && v["subtype"]
                .as_str()
                .is_some_and(|s| s.starts_with("compact"))
        {
            self.compact_confirmed = true;
        }
        if let Some(id) = v["session_id"].as_str().filter(|id| !id.is_empty()) {
            self.initialized = true;
            self.claude.pending_session_id = None;
            let changed = self
                .claude
                .active_session_id
                .as_deref()
                .is_some_and(|current| current != id);
            if changed {
                if let Some(old_key) = self.claude_session_key() {
                    let mut state = tracker();
                    state.leaves.remove(&old_key);
                    state.rewinds.remove(&old_key);
                }
                if self.request.provider_id.is_some() || self.claude.prompt_sent {
                    self.claude.transcript_leaf = None;
                }
            }
            self.claude.active_session_id = Some(id.into());
            events.push(Event::SessionId(id.into()));
        } else if self.initialized {
            if let Some(id) = self.claude.pending_session_id.take() {
                self.claude.active_session_id = Some(id.clone());
                events.push(Event::SessionId(id));
            }
        }
        if let Some(model) = v["model"].as_str().filter(|_| v["type"] == "system") {
            events.push(Event::Model(model.into()));
        }
        let frame_type = v["type"].as_str().unwrap_or("");
        // Any output or terminal frame means the retried request moved on.
        if self.claude.api_retrying
            && !matches!(
                frame_type,
                "system" | "rate_limit_event" | "control_response"
            )
        {
            self.claude.api_retrying = false;
            if frame_type != "result" {
                events.push(Event::Status("Working…".into()));
            }
        }
        match frame_type {
            "rate_limit_event" if v["parent_tool_use_id"].is_null() => {
                self.claude.usage_limit =
                    crate::usage::Limit::from_claude_info(&v["rate_limit_info"]);
            }
            "stream_event" => {
                let e = &v["event"];
                if e["type"] == "message_start" {
                    self.claude.message += 1;
                    self.claude.tools.clear();
                    self.claude.blocks.clear();
                }
                if e["type"] == "content_block_start" && e["content_block"]["type"] == "tool_use" {
                    let block = &e["content_block"];
                    let id = block["id"].as_str().unwrap_or("");
                    let tool = ToolCall::new(id, block["name"].as_str().unwrap_or("Tool"));
                    self.claude.tools.insert(
                        e["index"].as_u64().unwrap_or(0),
                        (id.into(), PartialObject::new()),
                    );
                    self.tools.insert(id.into(), tool.clone());
                    events.push(Event::Tool(tool));
                }
                if e["type"] == "content_block_delta" && e["delta"]["type"] == "input_json_delta" {
                    // Keep the last input that parses; a half-streamed object
                    // is not shown.
                    if let Some((id, partial)) =
                        self.claude.tools.get_mut(&e["index"].as_u64().unwrap_or(0))
                    {
                        let closed =
                            partial.push(e["delta"]["partial_json"].as_str().unwrap_or(""));
                        let parsed = closed
                            && serde_json::from_str::<Value>(&partial.text)
                                .is_ok_and(|value| value.is_object());
                        if let Some(tool) = self.tools.get_mut(id.as_str()).filter(|_| parsed) {
                            tool.input = partial.text.clone();
                            events.push(Event::Tool(tool.clone()));
                        }
                    }
                }
                if e["type"] == "content_block_delta" && e["delta"]["type"] == "thinking_delta" {
                    events.push(Event::Reasoning(
                        e["delta"]["thinking"].as_str().unwrap_or("").into(),
                    ));
                }
                if e["type"] == "content_block_delta" && e["delta"]["type"] == "text_delta" {
                    let text = e["delta"]["text"].as_str().unwrap_or("");
                    self.claude
                        .blocks
                        .stream(e["index"].as_u64().unwrap_or(0), text);
                    self.text(&self.claude.message.to_string(), text, false, &mut events);
                }
            }
            "assistant" => {
                if let Some(error) = v["error"].as_str() {
                    return Err(self.claude_error(error, &v));
                }
                self.initialized = true;
                if let Some(id) = self.claude.pending_session_id.take() {
                    events.push(Event::SessionId(id));
                }
                if v["parent_tool_use_id"].is_null() {
                    if let Some(model) = v["message"]["model"]
                        .as_str()
                        .filter(|model| !model.trim().is_empty())
                    {
                        self.claude.main_model = Some(model.into());
                    }
                    let usage = &v["message"]["usage"];
                    let level = usage["iterations"]
                        .as_array()
                        .and_then(|iterations| iterations.last())
                        .unwrap_or(usage);
                    if let Some(used) = crate::context::claude_used(level) {
                        self.claude.context_compacted = false;
                        self.claude.assistant_context_seen = true;
                        events.push(Event::Context {
                            used: Some(used),
                            window: None,
                        });
                    }
                }
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_use" {
                        let id = block["id"].as_str().unwrap_or("");
                        let tool = self.tools.entry(id.into()).or_insert_with(|| {
                            ToolCall::new(id, block["name"].as_str().unwrap_or("Tool"))
                        });
                        tool.input =
                            serde_json::to_string_pretty(&block["input"]).unwrap_or_default();
                        tool.refresh_agent_input();
                        events.push(Event::Tool(tool.clone()));
                    }
                }
                // Claude Code sends one frame per content block, so a frame's
                // text can sit in the middle of what the stream already gave.
                let key = self.claude.message.to_string();
                for text in v["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                {
                    if !text.is_empty() && !self.claude.blocks.contains(text) {
                        self.text(&key, text, true, &mut events);
                        self.claude.blocks.frame(text);
                    }
                }
                self.note_claude_transcript_entry(&v);
            }
            "user" => {
                if v["isReplay"] == true {
                    self.handle_claude_replayed_prompt(&v, &mut events);
                    return Ok(events);
                }
                let mut had_tool_result = false;
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        had_tool_result = true;
                        // A background Agent's launch receipt is not its final report.
                        if block["is_error"] != true
                            && block["tool_use_id"]
                                .as_str()
                                .is_some_and(|id| self.activities.background_calls.contains(id))
                        {
                            continue;
                        }
                        if let Some(tool_use_id) = block["tool_use_id"].as_str() {
                            self.clear_claude_tool_tasks(tool_use_id, block["is_error"] == true);
                        }
                        if let Some(tool) = block["tool_use_id"]
                            .as_str()
                            .and_then(|id| self.tools.get_mut(id))
                        {
                            tool.output = block["content"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    block["content"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(|b| b["text"].as_str())
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                })
                                .into();
                            tool.state = if block["is_error"] == true {
                                ToolState::Failed
                            } else {
                                ToolState::Completed
                            };
                            events.push(Event::Tool(tool.clone()));
                        }
                    }
                }
                if had_tool_result {
                    self.claude.message += 1;
                    self.claude.blocks.clear();
                    self.end_answer();
                }
                self.note_claude_transcript_entry(&v);
            }
            "result" if claude_turn_result(&v) => {
                if self.operation == Operation::Compact
                    && !self.compact_confirmed
                    && v["is_error"] != true
                {
                    return Err("Claude Code did not confirm context compaction".into());
                }
                let usage = &v["usage"];
                let input = usage["input_tokens"].as_u64().unwrap_or(0);
                let output = usage["output_tokens"].as_u64().unwrap_or(0);
                let read = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
                let write = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                let api_duration_ms = v["duration_api_ms"].as_u64().filter(|&ms| ms > 0);
                let metrics = TurnMetrics {
                    input_tokens: input,
                    output_tokens: output,
                    cache_read_tokens: read,
                    cache_write_tokens: write,
                    cache_hit_percent: ((usage.get("cache_read_input_tokens").is_some()
                        || usage.get("cache_creation_input_tokens").is_some())
                        && input + read + write > 0)
                        .then(|| read as f64 / (input + read + write) as f64 * 100.),
                    api_duration_ms,
                    total_cost_usd: v["total_cost_usd"].as_f64(),
                    ..Default::default()
                };
                if metrics.reported() {
                    events.push(Event::Metrics(metrics));
                }
                // `usage` sums every request of the turn, so only the last
                // iteration is a level. Without one, a turn that ran several
                // requests would report its total and pin the meter near 100%
                // for the rest of the session.
                //
                // A boundary without a newer assistant reading makes result
                // usage the summarizer's pre-compaction request.
                let iterations = v["usage"]["iterations"].as_array();
                let empty_iterations = iterations.is_some_and(Vec::is_empty);
                let level = iterations
                    .and_then(|iterations| iterations.last())
                    .or_else(|| {
                        let requests = v["num_turns"].as_u64();
                        let multi_request = requests.is_some_and(|count| count > 1)
                            || (empty_iterations
                                && requests.is_none()
                                && self.claude.assistant_context_seen);
                        (!multi_request).then_some(&v["usage"])
                    });
                let used = level
                    .filter(|_| {
                        self.operation != Operation::Compact && !self.claude.context_compacted
                    })
                    .and_then(crate::context::claude_used);
                self.claude.context_compacted = false;
                self.claude.assistant_context_seen = false;
                let main_model = self
                    .claude
                    .main_model
                    .as_deref()
                    .or(self.request.model.as_deref());
                let window = window_from_model_usage(&v["modelUsage"], main_model);
                if used.is_some() || window.is_some() {
                    events.push(Event::Context { used, window });
                }
                let last_usage = iterations
                    .and_then(|iterations| iterations.last())
                    .unwrap_or(&v["usage"]);
                if let Some(ttl) = crate::context::claude_cache_ttl_ms(last_usage)
                    .or_else(|| crate::context::claude_cache_ttl_ms(&v["usage"]))
                {
                    events.push(Event::CacheTtl(ttl));
                }
                if v["parent_tool_use_id"].is_null()
                    && !self.request.turn.text_only
                    && self.operation == Operation::Turn
                {
                    self.claude.context_usage.refresh(stdin);
                }
                if v["subtype"] == "error_max_turns" {
                    return Err("Claude used too many tool steps to answer.".into());
                }
                if v["is_error"] == true {
                    let error = v["result"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            v["errors"]
                                .as_array()
                                .map(|errors| {
                                    errors
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .collect::<Vec<_>>()
                                        .join("; ")
                                })
                                .filter(|s| !s.trim().is_empty())
                        })
                        .or_else(|| {
                            v["terminal_reason"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| "Claude Code returned an error".into());
                    return Err(self.claude_error(&error, &v));
                }
                self.initialized = true;
                if let Some(id) = self.claude.pending_session_id.take() {
                    events.push(Event::SessionId(id));
                }
                // Some versions omit partial/assistant frames in simple turns.
                if !self.begun {
                    self.text(
                        &self.claude.message.to_string(),
                        v["result"].as_str().unwrap_or(""),
                        true,
                        &mut events,
                    );
                }
                self.claude.result_seen = true;
                let woken = std::mem::take(&mut self.claude.background_notified);
                let wake_again = self.claude.wakes_queued > 0;
                self.claude.wakes_queued = self.claude.wakes_queued.saturating_sub(1);
                self.claude.steer_owed = self.claude.pending_steers > 0;
                if self.claude.pending_steers > 0 {
                    self.claude.pending_steers -= 1;
                    self.claude.resume_at = Some(Instant::now() + deadlines::CLAUDE_SELF_WAKE);
                } else if woken || wake_again {
                    self.claude.resume_at = Some(Instant::now() + deadlines::CLAUDE_SELF_WAKE);
                }
                if self.activities.claude_background.is_empty()
                    && self.activities.claude_pending.is_empty()
                    && self.claude.resume_at.is_none()
                    && !self.claude_steer_unechoed()
                {
                    events.push(Event::Done);
                    self.done = true;
                } else if !self.activities.claude_background.is_empty()
                    || !self.activities.claude_pending.is_empty()
                {
                    events.push(Event::Status("Waiting for background tasks…".into()));
                }
            }
            // A limit reported for the replay must not carry over to the real turn.
            "result" => self.claude.usage_limit = None,
            "control_request" => {
                let request = &v["request"];
                if request["subtype"] == "can_use_tool" {
                    if request["tool_name"] == "AskUserQuestion" {
                        self.question(
                            v["request_id"].clone(),
                            QuestionReply::Claude,
                            request.clone(),
                            &mut events,
                            stdin,
                        )?;
                        return Ok(events);
                    }
                    let detail =
                        serde_json::to_string_pretty(&request["input"]).unwrap_or_default();
                    self.approval(
                        v["request_id"].clone(),
                        ApprovalReply::Claude,
                        request.clone(),
                        detail,
                        stdin,
                        &mut events,
                    )?;
                } else {
                    write_json(
                        stdin,
                        json!({"type":"control_response","response":{"subtype":"error","request_id":v["request_id"],"error":"Unsupported host request"}}),
                    )?;
                }
            }
            _ => {}
        }
        Ok(events)
    }
}

/// Claude Code retries a failed API request itself (dropped connection, rate
/// limit, overload) and reports each attempt as `system/api_retry`. Without a
/// live status for it, minutes of backoff read as a hung turn.
fn api_retry_status_text(v: &Value) -> Option<String> {
    if v["type"] != "system" || v["subtype"] != "api_retry" {
        return None;
    }
    let attempt = v["attempt"].as_u64()?;
    let max = v["max_retries"].as_u64()?;
    let reason = api_retry_reason(v);
    let delay = v["retry_delay_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .map(crate::time::elapsed);
    Some(match delay {
        Some(delay) => format!("{reason} · retrying ({attempt}/{max}) in {delay}…"),
        None => format!("{reason} · retrying ({attempt}/{max})…"),
    })
}

fn api_retry_reason(v: &Value) -> String {
    let status = v["error_status"].as_u64();
    if v["no_response"].as_bool() == Some(true) {
        return "No response from the API".into();
    }
    if v["error"] == "overloaded" || status == Some(529) {
        return "API overloaded".into();
    }
    if v["error"] == "rate_limit" || status == Some(429) {
        return "Rate limited".into();
    }
    match status {
        None => "Connection error".into(),
        Some(code) => format!("API error {code}"),
    }
}

/// Window of the model serving the main loop.
///
/// `modelUsage` spans main loop, subagents, sidechains, and internal calls, so
/// taking `max()` lets a 1M subagent underreport a 200K parent session. Match
/// the main-loop model first, and only accept an unmatched ledger when it has a
/// single entry.
fn window_from_model_usage(model_usage: &Value, main_model: Option<&str>) -> Option<u64> {
    let windows: Vec<(&str, u64)> = model_usage
        .as_object()?
        .iter()
        .filter_map(|(key, value)| {
            let window = value["contextWindow"].as_u64().filter(|w| *w > 0)?;
            Some((key.as_str(), window))
        })
        .collect();
    if let Some(model) = main_model {
        if let Some((_, window)) = windows
            .iter()
            .find(|(key, _)| same_claude_model(key, model))
        {
            return Some(*window);
        }
    }
    (windows.len() == 1).then(|| windows[0].1)
}

/// Requests for a 1M context window carry a `[1m]` suffix that `modelUsage`
/// ledger keys omit.
fn same_claude_model(left: &str, right: &str) -> bool {
    fn bare(model: &str) -> &str {
        let trimmed = model.trim();
        trimmed
            .strip_suffix("[1m]")
            .or_else(|| trimmed.strip_suffix("[1M]"))
            .unwrap_or(trimmed)
    }
    bare(left).eq_ignore_ascii_case(bare(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_protocol() -> Protocol {
        Protocol::new(Request {
            owner: None,
            kind: Kind::Claude,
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
    fn an_input_is_reported_closed_only_by_the_piece_that_ends_it() {
        let pieces = [
            r#"{"content": "a } "#,
            r#"and a \" quote"#,
            r#"", "nested": {"list": [1, 2"#,
            "]}",
            "}",
        ];
        let mut input = PartialObject::new();
        let closed: Vec<bool> = pieces.iter().map(|piece| input.push(piece)).collect();
        assert_eq!(closed, [false, false, false, false, true]);
        assert!(serde_json::from_str::<Value>(&input.text).is_ok());
    }

    #[test]
    fn multi_request_result_total_is_not_read_as_context_level() {
        let mut claude = claude_protocol();
        // Three requests summed without iterations (or with empty iterations on
        // routed models): keep only the window, never the cumulative sum.
        for usage in [
            json!({"input_tokens": 683_114}),
            json!({"input_tokens": 683_114, "iterations": []}),
        ] {
            let events = claude
                .frame(
                    json!({
                        "type": "result",
                        "num_turns": 3,
                        "usage": usage,
                        "modelUsage": {"model": {"contextWindow": 1_000_000}}
                    }),
                    &mut Vec::new(),
                )
                .unwrap();
            assert!(!events.contains(&Event::Context {
                used: Some(683_114),
                window: Some(1_000_000)
            }));
            assert!(events.contains(&Event::Context {
                used: None,
                window: Some(1_000_000)
            }));
        }

        // Even when num_turns is omitted, an empty iterations array does not
        // overwrite an accurate per-call assistant reading from the same turn.
        let mut routed = claude_protocol();
        let assistant_events = routed
            .frame(
                json!({
                    "type": "assistant",
                    "message": {
                        "model": "deepseek-v4",
                        "content": [],
                        "usage": {"input_tokens": 450_429}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let result_events = routed
            .frame(
                json!({
                    "type": "result",
                    "usage": {"input_tokens": 6_082_787, "iterations": []},
                    "modelUsage": {"deepseek-v4": {"contextWindow": 1_048_576}}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let mut merged = crate::context::Usage::default();
        for event in assistant_events.into_iter().chain(result_events) {
            if let Event::Context { used, window } = event {
                merged.merge(used, window);
            }
        }
        assert_eq!(merged.used, 450_429);
        assert_eq!(merged.window, Some(1_048_576));

        // A single request is the level itself.
        let mut one = claude_protocol();
        let events = one
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {"input_tokens": 12_000, "output_tokens": 400}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(12_400),
            window: None
        }));
    }

    #[test]
    fn compact_boundary_reports_rebuilt_size_and_result_does_not_overwrite_it() {
        for operation in [Operation::Turn, Operation::Compact] {
            for usage in [
                json!({"input_tokens": 140_000}),
                json!({"input_tokens": 140_000, "iterations": [{"input_tokens": 140_000}]}),
            ] {
                let mut claude = claude_protocol();
                claude.operation = operation;
                let mut events = claude
                    .frame(
                        json!({
                            "type": "system",
                            "subtype": "compact_boundary",
                            "compact_metadata": {
                                "trigger": "manual",
                                "pre_tokens": 149_697,
                                "post_tokens": 6_316
                            }
                        }),
                        &mut Vec::new(),
                    )
                    .unwrap();
                assert!(events.contains(&Event::Context {
                    used: Some(6_316),
                    window: None
                }));
                events.extend(
                    claude
                        .frame(
                            json!({
                                "type": "result",
                                "subtype": "success",
                                "num_turns": 1,
                                "usage": usage,
                                "modelUsage": {"model": {"contextWindow": 1_000_000}}
                            }),
                            &mut Vec::new(),
                        )
                        .unwrap(),
                );
                let mut context = crate::context::Usage::default();
                for event in events {
                    if let Event::Context { used, window } = event {
                        context.merge(used, window);
                    }
                }
                assert_eq!(context.used, 6_316);
                assert_eq!(context.window, Some(1_000_000));
            }
        }
    }

    #[test]
    fn fresh_assistant_usage_after_auto_compaction_replaces_boundary_reading() {
        let mut claude = claude_protocol();
        claude
            .frame(
                json!({
                    "type": "system",
                    "subtype": "compact_boundary",
                    "compact_metadata": {"trigger": "auto", "post_tokens": 6_316}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let assistant = claude
            .frame(
                json!({
                    "type": "assistant",
                    "message": {
                        "content": [],
                        "usage": {"input_tokens": 9_000, "output_tokens": 100}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(assistant.contains(&Event::Context {
            used: Some(9_100),
            window: None
        }));
        let result = claude
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 2,
                    "usage": {
                        "input_tokens": 149_000,
                        "iterations": [{"input_tokens": 9_000, "output_tokens": 200}]
                    },
                    "modelUsage": {"model": {"contextWindow": 1_000_000}}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(result.contains(&Event::Context {
            used: Some(9_200),
            window: Some(1_000_000)
        }));
    }

    #[test]
    fn model_usage_window_matches_main_loop_model_instead_of_subagent_max() {
        let mut claude = claude_protocol();
        claude
            .frame(
                json!({
                    "type": "assistant",
                    "message": {
                        "model": "claude-sonnet-4-6",
                        "content": [],
                        "usage": {"input_tokens": 100_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        // Subagent runs on a 1M model — must never overwrite main_model or inflate window.
        claude
            .frame(
                json!({
                    "type": "assistant",
                    "parent_tool_use_id": "agent-1",
                    "message": {
                        "model": "claude-opus-4-6",
                        "content": [],
                        "usage": {"input_tokens": 50_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let events = claude
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {"input_tokens": 100_000},
                    "modelUsage": {
                        "claude-sonnet-4-6": {"contextWindow": 200_000},
                        "claude-opus-4-6": {"contextWindow": 1_000_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(100_000),
            window: Some(200_000)
        }));

        // `[1m]` suffix on requested model still matches bare key in modelUsage.
        let mut long = claude_protocol();
        long.request.model = Some("claude-opus-4-6[1m]".into());
        let events = long
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {"input_tokens": 50_000},
                    "modelUsage": {
                        "claude-opus-4-6": {"contextWindow": 1_000_000},
                        "claude-haiku-4-5": {"contextWindow": 200_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(50_000),
            window: Some(1_000_000)
        }));

        // Ambiguous multi-model ledger with no known main model does not guess max().
        let mut unknown = claude_protocol();
        let events = unknown
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {"input_tokens": 50_000},
                    "modelUsage": {
                        "claude-sonnet-4-6": {"contextWindow": 200_000},
                        "claude-opus-4-6": {"contextWindow": 1_000_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(50_000),
            window: None
        }));
    }

    #[test]
    fn error_result_with_success_subtype_and_terminal_reason_fails_turn() {
        let mut claude = claude_protocol();
        let err = claude
            .frame(
                json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": true,
                    "terminal_reason": "api_error",
                    "result": ""
                }),
                &mut Vec::new(),
            )
            .unwrap_err();
        assert_eq!(err, "api_error");
        assert!(!claude.done);
    }

    #[test]
    fn result_records_positive_duration_api_ms_on_turn_metrics() {
        let mut claude = claude_protocol();
        let events = claude
            .frame(
                json!({
                    "type": "result",
                    "duration_ms": 20_000,
                    "duration_api_ms": 2_500,
                    "usage": {"input_tokens": 500, "output_tokens": 250}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let metrics = events.iter().find_map(|event| match event {
            Event::Metrics(metrics) => Some(*metrics),
            _ => None,
        });
        assert_eq!(
            metrics,
            Some(TurnMetrics {
                input_tokens: 500,
                output_tokens: 250,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_hit_percent: None,
                api_duration_ms: Some(2_500),
                ..Default::default()
            })
        );

        let mut zero = claude_protocol();
        let events = zero
            .frame(
                json!({
                    "type": "result",
                    "duration_ms": 20_000,
                    "duration_api_ms": 0,
                    "usage": {"input_tokens": 500, "output_tokens": 250}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let metrics = events.iter().find_map(|event| match event {
            Event::Metrics(metrics) => Some(*metrics),
            _ => None,
        });
        assert_eq!(metrics.unwrap().api_duration_ms, None);
    }

    #[test]
    fn api_retry_status_text_names_reason_attempt_and_optional_delay() {
        let retry = |extra: Value| {
            let mut frame = json!({
                "type": "system",
                "subtype": "api_retry",
                "attempt": 7,
                "max_retries": 10
            });
            if let Some(map) = extra.as_object() {
                for (k, v) in map {
                    frame[k] = v.clone();
                }
            }
            api_retry_status_text(&frame)
        };
        assert_eq!(
            retry(json!({"error_status": null})).as_deref(),
            Some("Connection error · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"error": "overloaded", "error_status": 529})).as_deref(),
            Some("API overloaded · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"error_status": 429})).as_deref(),
            Some("Rate limited · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"no_response": true})).as_deref(),
            Some("No response from the API · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"error_status": 500})).as_deref(),
            Some("API error 500 · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"error_status": 529, "retry_delay_ms": 4_000})).as_deref(),
            Some("API overloaded · retrying (7/10) in 4s…")
        );
        assert_eq!(
            api_retry_status_text(&json!({"type": "system", "subtype": "status", "attempt": 1})),
            None
        );
        assert_eq!(
            api_retry_status_text(&json!({"type": "system", "subtype": "api_retry", "attempt": 1})),
            None
        );
    }

    #[test]
    fn api_retry_emits_live_status_and_clears_once_output_resumes() {
        let mut claude = claude_protocol();
        let mut collected = Vec::new();
        for attempt in [1, 2] {
            collected.extend(
                claude
                    .frame(
                        json!({
                            "type": "system",
                            "subtype": "api_retry",
                            "session_id": "sess_1",
                            "attempt": attempt,
                            "max_retries": 10,
                            "error_status": null
                        }),
                        &mut Vec::new(),
                    )
                    .unwrap(),
            );
        }
        // Rate limit telemetry while retrying must not clear the retry status.
        collected.extend(
            claude
                .frame(
                    json!({
                        "type": "rate_limit_event",
                        "rate_limit_info": {"status": "allowed"}
                    }),
                    &mut Vec::new(),
                )
                .unwrap(),
        );
        assert!(claude.claude.api_retrying);
        // First assistant output clears the retry status exactly once.
        collected.extend(
            claude
                .frame(
                    json!({
                        "type": "assistant",
                        "session_id": "sess_1",
                        "message": {"content": [{"type": "text", "text": "Back online."}]}
                    }),
                    &mut Vec::new(),
                )
                .unwrap(),
        );
        assert!(!claude.claude.api_retrying);
        // Subsequent output does not emit another clear status.
        collected.extend(
            claude
                .frame(
                    json!({
                        "type": "assistant",
                        "session_id": "sess_1",
                        "message": {"content": [{"type": "text", "text": " Still going."}]}
                    }),
                    &mut Vec::new(),
                )
                .unwrap(),
        );
        let statuses: Vec<&str> = collected
            .iter()
            .filter_map(|event| match event {
                Event::Status(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            statuses,
            vec![
                "Connection error · retrying (1/10)…",
                "Connection error · retrying (2/10)…",
                "Working…",
            ]
        );

        // Ending a turn directly from retrying clears api_retrying cleanly.
        claude
            .frame(
                json!({
                    "type": "system",
                    "subtype": "api_retry",
                    "attempt": 1,
                    "max_retries": 3,
                    "error_status": 529
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(claude.claude.api_retrying);
        claude
            .frame(
                json!({"type": "result", "subtype": "success", "result": "Done"}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(!claude.claude.api_retrying);
    }

    fn command_args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn claude_turn_boundary_round_trips_and_rejects_other_harnesses() {
        for boundary in [
            TurnBoundary {
                resume_at: "8e232498-1f4c-4f2b-9a0e-5d8a4c3b2a10".into(),
                prompt: "197b5ed0-082f-4f62-b9a1-40014adedd27".into(),
            },
            TurnBoundary {
                resume_at: String::new(),
                prompt: "197b5ed0-082f-4f62-b9a1-40014adedd27".into(),
            },
        ] {
            let encoded = format_turn_boundary(&boundary);
            assert_eq!(parse_turn_boundary(&encoded), Some(boundary));
            assert!(is_valid_turn_boundary(Some("sess-round-trip"), &encoded));
        }
        assert_eq!(parse_turn_boundary("turn-1"), None);
        assert_eq!(parse_turn_boundary("a1_"), None);
        assert!(!is_valid_turn_boundary(Some("sess-round-trip"), "turn-1"));
    }

    #[test]
    fn claude_spawn_args_replay_interactive_only_and_apply_rewind_on_resume() {
        let base = Request {
            owner: None,
            kind: Kind::Claude,
            binary: "claude".into(),
            cwd: "/tmp".into(),
            prompt: "hi".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let mut interactive = Command::new("claude");
        configure(&mut interactive, &base, Some("new-sess"), None);
        let args = command_args(&interactive);
        assert!(args.iter().any(|a| a == "--replay-user-messages"));
        assert!(args.windows(2).any(|w| w == ["--session-id", "new-sess"]));

        let rewind = TurnBoundary {
            resume_at: "a1".into(),
            prompt: "p2".into(),
        };
        let mut resumed = Command::new("claude");
        let mut resume_req = base.clone();
        resume_req.provider_id = Some("sess-1".into());
        configure(&mut resumed, &resume_req, None, Some(&rewind));
        let args = command_args(&resumed);
        assert!(args.windows(2).any(|w| w == ["--resume", "sess-1"]));
        assert!(args.windows(2).any(|w| w == ["--resume-session-at", "a1"]));
        assert!(args.windows(2).any(|w| w == ["--resume-drops-turn", "p2"]));

        // Fresh session ignores rewind flags.
        let mut fresh = Command::new("claude");
        configure(&mut fresh, &base, Some("sess-1"), Some(&rewind));
        let args = command_args(&fresh);
        assert!(!args.iter().any(|a| a == "--resume-session-at"));
        assert!(!args.iter().any(|a| a == "--resume-drops-turn"));

        // Isolated text_only omits --replay-user-messages.
        let mut isolated = Command::new("claude");
        let mut iso_req = base;
        iso_req.turn.text_only = true;
        configure(&mut isolated, &iso_req, None, None);
        assert!(!command_args(&isolated)
            .iter()
            .any(|a| a == "--replay-user-messages"));
    }

    #[test]
    fn claude_read_only_side_question_uses_bounded_read_only_tools_while_background_text_stays_single_turn(
    ) {
        let mut side = Request {
            owner: None,
            kind: Kind::Claude,
            binary: "claude".into(),
            cwd: "/tmp".into(),
            prompt: "where is auth?".into(),
            provider_id: None,
            model: None,
            settings: Settings {
                access: AccessMode::ReadOnly,
                ..Default::default()
            },
            turn: TurnRequest {
                text_only: true,
                text_deadline: None,
                disable_claude_hooks: true,
                ..Default::default()
            },
        };
        assert!(is_read_only_side_question(&side));
        let mut side_cmd = Command::new("claude");
        configure(&mut side_cmd, &side, None, None);
        let side_args = command_args(&side_cmd);
        assert!(side_args
            .windows(2)
            .any(|w| w == ["--permission-mode", "plan"]));
        assert!(side_args
            .windows(2)
            .any(|w| w == ["--max-turns", READ_ONLY_SIDE_MAX_TURNS]));
        assert!(!side_args.windows(2).any(|w| w == ["--max-turns", "1"]));
        assert!(side_args
            .windows(2)
            .any(|w| w == ["--tools", READ_ONLY_SIDE_TOOLS]));
        assert!(side_args
            .windows(2)
            .any(|w| w == ["--allowedTools", READ_ONLY_SIDE_TOOLS]));
        assert!(!side_args.windows(2).any(|w| w == ["--tools", ""]));

        // Background text chore with deadline stays single-turn without tools.
        side.turn.text_deadline = Some(deadlines::TEXT_ONLY);
        assert!(!is_read_only_side_question(&side));
        let mut bg_cmd = Command::new("claude");
        configure(&mut bg_cmd, &side, None, None);
        let bg_args = command_args(&bg_cmd);
        assert!(bg_args.windows(2).any(|w| w == ["--max-turns", "1"]));
        assert!(bg_args.windows(2).any(|w| w == ["--tools", ""]));
    }

    #[test]
    fn claude_replayed_prompt_emits_turn_boundary_and_compaction_seals_it() {
        let sid = "claude-boundary-test-sess";
        forget_session(
            sid,
            &crate::accounts::Profile::default().id,
            Path::new("/tmp"),
        );
        let mut p1 = claude_protocol();
        p1.claude_init_turn(Some(sid));
        p1.claude.prompt_sent = true;
        let events = p1
            .frame(
                json!({
                    "type": "user",
                    "isReplay": true,
                    "uuid": "p1",
                    "session_id": sid,
                    "parent_tool_use_id": null,
                    "message": {"role": "user", "content": [{"type": "text", "text": "hello"}]}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::TurnId("_p1".into())));

        // A steered replay in the same turn does not emit a second TurnId.
        let steered = p1
            .frame(
                json!({
                    "type": "user",
                    "isReplay": true,
                    "uuid": "p1-steer",
                    "session_id": sid,
                    "parent_tool_use_id": null,
                    "message": {"role": "user", "content": [{"type": "text", "text": "more"}]}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(!steered.iter().any(|e| matches!(e, Event::TurnId(_))));

        // Assistant message updates the leaf to a1.
        p1.frame(
            json!({
                "type": "assistant",
                "uuid": "a1",
                "session_id": sid,
                "message": {"content": [{"type": "text", "text": "hi"}]}
            }),
            &mut Vec::new(),
        )
        .unwrap();

        // Next turn picks up leaf a1 and emits a1_p2.
        let mut p2 = claude_protocol();
        p2.request.provider_id = Some(sid.into());
        p2.claude_init_turn(None);
        p2.claude.prompt_sent = true;
        let events = p2
            .frame(
                json!({
                    "type": "user",
                    "isReplay": true,
                    "uuid": "p2",
                    "session_id": sid,
                    "parent_tool_use_id": null,
                    "message": {"role": "user", "content": [{"type": "text", "text": "next"}]}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::TurnId("a1_p2".into())));
        assert!(is_valid_turn_boundary(Some(sid), "a1_p2"));

        // Compaction seals prior turn boundaries and clears the leaf.
        p2.frame(
            json!({
                "type": "system",
                "subtype": "compact_boundary",
                "session_id": sid
            }),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!is_valid_turn_boundary(Some(sid), "_p1"));
        assert!(!is_valid_turn_boundary(Some(sid), "a1_p2"));
        assert!(is_valid_turn_boundary(Some("other-session"), "a1_p2"));

        let mut p3 = claude_protocol();
        p3.request.provider_id = Some(sid.into());
        p3.claude_init_turn(None);
        p3.claude.prompt_sent = true;
        let events = p3
            .frame(
                json!({
                    "type": "user",
                    "isReplay": true,
                    "uuid": "p3",
                    "session_id": sid,
                    "parent_tool_use_id": null,
                    "message": {"role": "user", "content": [{"type": "text", "text": "after"}]}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(!events.iter().any(|e| matches!(e, Event::TurnId(_))));
        forget_session(
            sid,
            &crate::accounts::Profile::default().id,
            Path::new("/tmp"),
        );
    }

    #[test]
    fn claude_error_max_turns_and_tool_result_message_separation() {
        let mut claude = claude_protocol();
        let mut events = Vec::new();
        for frame in [
            json!({
                "type": "stream_event",
                "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Let me check."}}
            }),
            json!({
                "type": "assistant",
                "message": {"content": [{"type": "text", "text": "Let me check."}]}
            }),
            json!({
                "type": "stream_event",
                "event": {"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Grep"}}
            }),
            json!({
                "type": "user",
                "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "src/auth.ts"}]}
            }),
            json!({
                "type": "stream_event",
                "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Auth is in src/auth.ts."}}
            }),
        ] {
            events.extend(claude.frame(frame, &mut Vec::new()).unwrap());
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::BeginAssistant))
                .count(),
            2
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Tool(tool) if tool.id == "toolu_1" && tool.state == ToolState::Completed
        )));
        let err = claude
            .frame(
                json!({"type": "result", "subtype": "error_max_turns"}),
                &mut Vec::new(),
            )
            .unwrap_err();
        assert_eq!(err, "Claude used too many tool steps to answer.");
    }

    #[test]
    fn result_reports_total_cost_and_cache_ttl() {
        let mut claude = claude_protocol();
        let events = claude
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "total_cost_usd": 0.42,
                    "usage": {
                        "input_tokens": 200,
                        "output_tokens": 50,
                        "cache_creation": {
                            "ephemeral_5m_input_tokens": 1_000
                        }
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Metrics(metrics) if metrics.total_cost_usd == Some(0.42)
        )));
        assert!(events.contains(&Event::CacheTtl(5 * 60_000)));

        let mut hourly = claude_protocol();
        let events = hourly
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {
                        "input_tokens": 100,
                        "iterations": [{
                            "input_tokens": 100,
                            "cache_creation": {
                                "ephemeral_1h_input_tokens": 5_000
                            }
                        }]
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::CacheTtl(60 * 60_000)));
    }

    #[test]
    fn compaction_window_from_context_usage_validates_payloads() {
        assert_eq!(
            compaction_window_from_context_usage(&json!({
                "rawMaxTokens": 400_000,
                "maxTokens": 400_000,
                "autoCompactThreshold": 367_000,
                "isAutoCompactEnabled": true
            })),
            Some(400_000)
        );
        for invalid in [
            json!({"rawMaxTokens": 400_000, "isAutoCompactEnabled": false}),
            json!({"rawMaxTokens": 400_000}),
            json!({"isAutoCompactEnabled": true}),
            json!({"rawMaxTokens": "400000", "isAutoCompactEnabled": true}),
            json!({"rawMaxTokens": 0, "isAutoCompactEnabled": true}),
            json!({"rawMaxTokens": -1, "isAutoCompactEnabled": true}),
            json!(null),
        ] {
            assert_eq!(
                compaction_window_from_context_usage(&invalid),
                None,
                "expected None for {invalid}"
            );
        }
    }

    #[test]
    fn context_usage_tracker_handles_replies_timeouts_and_errors() {
        let native_payload = json!({
            "rawMaxTokens": 400_000,
            "isAutoCompactEnabled": true
        });
        let reply = |id: &str, payload: Value| {
            json!({
                "type": "control_response",
                "response": { "subtype": "success", "request_id": id, "response": payload }
            })
        };
        let failure = |id: &str, error: &str| {
            json!({
                "type": "control_response",
                "response": { "subtype": "error", "request_id": id, "error": error }
            })
        };
        let parse_sent = |buf: &[u8]| -> Vec<Value> {
            String::from_utf8_lossy(buf)
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };

        // Asks before prompt without blocking, publishes window, ignores stale/unrelated replies.
        let mut claude = claude_protocol();
        let mut out = Vec::new();
        let events = claude
            .frame(
                json!({
                    "type": "control_response",
                    "response": { "subtype": "success", "request_id": "native-init" }
                }),
                &mut out,
            )
            .unwrap();
        assert!(events.is_empty());
        let sent = parse_sent(&out);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["type"], "control_request");
        assert_eq!(sent[0]["request"]["subtype"], "get_context_usage");
        assert_eq!(sent[1]["type"], "user");
        let first_id = sent[0]["request_id"].as_str().unwrap().to_owned();
        assert!(first_id.starts_with(CONTEXT_USAGE_PREFIX));

        // Unrelated response is not claimed; matching response publishes window; duplicate is ignored.
        let events = claude
            .frame(reply(&first_id, native_payload.clone()), &mut out)
            .unwrap();
        assert_eq!(events, vec![Event::CompactionWindow(Some(400_000))]);
        let dup = claude
            .frame(reply(&first_id, native_payload.clone()), &mut out)
            .unwrap();
        assert!(dup.is_empty());

        // Subagent result does not refresh; main result does refresh and disabled turns it off.
        out.clear();
        let _ = claude
            .frame(
                json!({
                    "type": "result",
                    "subtype": "success",
                    "parent_tool_use_id": "toolu_agent",
                    "num_turns": 1
                }),
                &mut out,
            )
            .unwrap();
        assert!(out.is_empty());
        let _ = claude
            .frame(
                json!({
                    "type": "result",
                    "subtype": "success",
                    "num_turns": 1
                }),
                &mut out,
            )
            .unwrap();
        let sent = parse_sent(&out);
        assert_eq!(sent.len(), 1);
        let second_id = sent[0]["request_id"].as_str().unwrap().to_owned();
        assert_ne!(first_id, second_id);
        let events = claude
            .frame(
                reply(
                    &second_id,
                    json!({"rawMaxTokens": 400_000, "isAutoCompactEnabled": false}),
                ),
                &mut out,
            )
            .unwrap();
        assert_eq!(events, vec![Event::CompactionWindow(None)]);

        // Timeout ignores late reply and keeps last window; a later refresh succeeds.
        let t0 = Instant::now();
        let mut tracker = ContextUsageTracker::default();
        let mut buf = Vec::new();
        tracker.refresh_at(&mut buf, t0);
        let id1 = parse_sent(&buf)[0]["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            tracker.handle_response_at(&reply(&id1, native_payload.clone()), t0),
            ContextResponse::Publish(Some(400_000))
        );
        buf.clear();
        tracker.refresh_at(&mut buf, t0);
        let id2 = parse_sent(&buf)[0]["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            tracker.handle_response_at(
                &reply(&id2, native_payload.clone()),
                t0 + CONTEXT_USAGE_TIMEOUT
            ),
            ContextResponse::Ignored
        );
        assert_eq!(tracker.last_window(), Some(400_000));

        // Transient errors keep the last window and allow retry.
        for error in ["temporarily busy", "Unknown error while reading context"] {
            buf.clear();
            tracker.refresh_at(&mut buf, t0);
            let id = parse_sent(&buf)[0]["request_id"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(
                tracker.handle_response_at(&failure(&id, error), t0),
                ContextResponse::Ignored
            );
            assert_eq!(tracker.last_window(), Some(400_000));
        }

        // Explicit unsupported errors clear the window and stop further requests (even after carry_over).
        for error in [
            "Unknown request subtype",
            "Unsupported control request: get_context_usage",
            "Unrecognized subtype",
        ] {
            let mut t = ContextUsageTracker::default();
            let mut b = Vec::new();
            t.refresh_at(&mut b, t0);
            let id = parse_sent(&b)[0]["request_id"].as_str().unwrap().to_owned();
            assert_eq!(
                t.handle_response_at(&failure(&id, error), t0),
                ContextResponse::Publish(None)
            );
            b.clear();
            t.refresh_at(&mut b, t0);
            assert!(b.is_empty(), "must stop asking after: {error}");

            let mut next = ContextUsageTracker::default();
            next.carry_over(&t);
            next.refresh_at(&mut b, t0);
            assert!(b.is_empty(), "unsupported state must survive warm reuse");
        }
    }
}
