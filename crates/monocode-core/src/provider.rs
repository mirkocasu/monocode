//! Native provider transports.
//! Blocking work belongs to a worker; never call `run` from a render/input handler.
use crate::agent::{
    AccessMode, Approval, Control, Decision, Effort, Settings, TurnMetrics, TurnRequest,
};
use crate::process;
use crate::tool::{ToolCall, ToolState};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

mod access;
mod acp;
mod agy_trail;
mod antigravity;
mod commands;
pub use commands::{
    compact, discover_commands, is_raw_command, native_prompt, prepare_prompt, supports_compact,
    NativeCommand,
};
mod attachments;
mod batch;
mod claude;
mod codex;
mod compaction;
mod deadlines;
pub(crate) mod devin;
mod discovery;
mod follow_up;
mod grants;
mod kind;
mod launch;
mod lifecycle;
mod limits;
mod opencode;
mod parked;
mod pi;
/// The folder the app keeps its own files in, which Devin's supervised config
/// copy goes under.
pub fn set_data_dir(dir: PathBuf) {
    devin::set_data_dir(dir);
}
pub fn configure_idle_agents(limit: usize) {
    parked::configure(limit);
}
pub fn keep_idle_agents(ids: Vec<i64>) {
    parked::keep(ids);
}
pub fn discard_worktree(path: &Path) {
    parked::discard_worktree(path);
}
pub fn forget_session(kind: Kind, provider_id: &str, account_id: &str, cwd: &Path) {
    if kind == Kind::Claude {
        claude::forget_session(provider_id, account_id, cwd);
    }
    if kind == Kind::OpenCode {
        opencode::forget_session(provider_id, account_id, cwd);
    } else {
        parked::forget(&parked::Binding::session(
            kind,
            provider_id,
            account_id,
            cwd,
        ));
    }
}
mod questions;
mod rewind;
mod shown;
mod tasks;
pub use claude::is_valid_turn_boundary as is_valid_claude_turn_boundary;
pub use rewind::{rewind_last_turn, supports_rewind, RewindError};
#[cfg(all(test, unix))]
mod text_tests;
pub use kind::{Facts, Kind, UpdateFeed, VisualTools, Wire};

/// Provider launch and frame tracing on stderr, for local diagnosis. Builds
/// without the `trace` feature never read the switch.
fn tracing() -> bool {
    #[cfg(feature = "trace")]
    return std::env::var_os("MONOCODE_NATIVE_TRACE").is_some();
    #[cfg(not(feature = "trace"))]
    false
}

/// What a provider run fails with once the caller cancelled it.
pub const STOPPED: &str = "Stopped";

pub fn is_stopped(error: &str) -> bool {
    error == STOPPED
}

#[derive(Clone, Debug)]
pub struct Request {
    pub kind: Kind,
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub prompt: String,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub settings: Settings,
    pub turn: TurnRequest,
    /// The session the provider process works for: the running-work list
    /// shows it there, and a warm process is reused only for the same one.
    pub owner: Option<i64>,
}

/// What a provider run is for. Besides a user turn, the transport runs three
/// one-off jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Turn,
    /// Summarize the provider's own context, without a user prompt.
    Compact,
    /// Read the model catalog from a throwaway session.
    Models,
    /// Read Pi's slash commands from a throwaway session.
    Commands,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Ready,
    Commands(Vec<NativeCommand>),
    FollowUp(crate::follow_up::Message),
    FollowUpRefused {
        id: String,
        error: String,
    },
    FollowUpFailed {
        id: String,
        error: String,
    },
    SessionId(String),
    TurnId(String),
    Model(String),
    Context {
        used: Option<u64>,
        window: Option<u64>,
    },
    CacheTtl(u64),
    CompactionWindow(Option<u64>),
    Metrics(TurnMetrics),
    Approval(Approval),
    ApprovalResolved(String),
    ApprovalSaveFailed {
        id: String,
        error: String,
    },
    Question(crate::agent::Question),
    QuestionResolved(String),
    BeginAssistant,
    Text(String),
    Reasoning(String),
    /// A call's whole current state. A later snapshot with the same id
    /// supersedes earlier ones, so consumers keep the latest per id and a
    /// batch carries only the latest.
    Tool(ToolCall),
    Status(String),
    /// The background tasks running right now, whether or not the provider has
    /// yielded; empty clears it.
    Background(Vec<BackgroundTask>),
    /// Whether the provider has ended its answer and the turn only waits on
    /// background work (true), or has picked the work back up (false).
    Yielded(bool),
    UsageLimited(crate::usage::Limit),
    Interjection {
        text: String,
        custom_type: String,
        severity: Option<String>,
    },
    ConfigChanged {
        model: Option<String>,
        model_settings: HashMap<String, String>,
    },
    Done,
}

/// A command or subagent left running after the provider yielded its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundTask {
    pub id: String,
    pub description: String,
    pub agent: bool,
    /// The shell command behind a backgrounded Bash call, when known.
    pub command: Option<String>,
    /// Unix milliseconds.
    pub started_at: u64,
}

fn codex_error(error: &Value, fallback: &str) -> String {
    let message = error["message"].as_str().unwrap_or(fallback);
    if error["codexErrorInfo"] == "usageLimitExceeded" {
        format!("Usage limit reached: {message}")
    } else {
        message.into()
    }
}

/// GUI apps may not inherit the login shell PATH. Try the common user and
/// system install locations, plus Claude's versioned native install.
/// An explicit override wins and errors at launch rather than silently falling back.
pub fn resolve(kind: Kind) -> Option<PathBuf> {
    if kind == Kind::Unknown {
        return None;
    }
    if let Some(path) = crate::cli::configured(kind) {
        return Some(path);
    }
    resolve_auto(kind)
}
/// The environment variable that overrides the CLI path, ahead of PATH.
pub fn binary_override_var(kind: Kind) -> String {
    format!("MONOCODE_{}_BINARY", kind.id().to_uppercase())
}
pub fn resolve_auto(kind: Kind) -> Option<PathBuf> {
    if kind == Kind::Unknown {
        return None;
    }
    if let Some(path) = std::env::var_os(binary_override_var(kind)).filter(|s| !s.is_empty()) {
        return Some(path.into());
    }
    let mut candidates: Vec<PathBuf> =
        Some(std::ffi::OsString::from(crate::util::env::gui_search_path()))
            .into_iter()
            .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join(kind.binary_name()))
            .collect();
    if let Some(home) = crate::util::env::home() {
        for dir in kind.install_dirs().iter().copied().chain([
            ".local/bin",
            ".bun/bin",
            ".npm-global/bin",
            ".cargo/bin",
            "n/bin",
        ]) {
            candidates.push(home.join(dir).join(kind.binary_name()));
        }
        if kind == Kind::Claude {
            candidates.push(home.join(".claude/local/claude"));
            let dir = home.join(".local/share/claude/versions");
            let mut versions: Vec<_> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .collect();
            versions.sort_by_key(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .split('.')
                    .map(|s| s.parse::<u32>().unwrap_or(0))
                    .collect::<Vec<_>>()
            });
            candidates.extend(versions.into_iter().rev());
        }
        #[cfg(windows)]
        candidates.push(home.join("AppData/Roaming/npm").join(kind.binary_name()));
    }
    for dir in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/snap/bin",
    ] {
        candidates.push(Path::new(dir).join(kind.binary_name()));
    }
    if matches!(kind, Kind::Cursor | Kind::Pi) {
        let alias = if kind == Kind::Cursor {
            "agent"
        } else {
            "pi-coding-agent"
        };
        let paths: Vec<_> = candidates
            .iter()
            .filter_map(|p| p.parent().map(|dir| dir.join(alias)))
            .collect();
        candidates.extend(paths);
    }
    if kind == Kind::Antigravity {
        let local = if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        } else {
            None
        };
        antigravity::extend_candidates(&mut candidates, local.as_deref());
    }
    resolve_candidates(kind, candidates)
}

/// Choose the first executable matching the provider, including Windows launcher extensions.
fn resolve_candidates(kind: Kind, candidates: Vec<PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find_map(|p| {
        #[cfg(windows)]
        for ext in ["exe", "cmd", "bat", "com"] {
            let candidate = p.with_extension(ext);
            if executable(&candidate) && discovery::matches(kind, &candidate) {
                return Some(candidate);
            }
        }
        (executable(&p) && discovery::matches(kind, &p)).then_some(p)
    })
}
fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[cfg(windows)]
pub(crate) const AGY_BINARY: &str = "agy.exe";
#[cfg(not(windows))]
pub(crate) const AGY_BINARY: &str = "agy";

fn is_agy_binary(path: &Path) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("agy"))
}

/// Resolves the `agy` CLI binary backing Antigravity so subcommands like
/// `agy --version`, `agy update` and `agy usage --json` never invoke a wrapper
/// that hardcodes `agy acp`.
pub(crate) fn resolve_agy_from(resolved: &Path, extra_candidates: &[PathBuf]) -> Option<PathBuf> {
    if !resolved.is_file() {
        return None;
    }
    if is_agy_binary(resolved) {
        return Some(resolved.to_path_buf());
    }
    if let Some(sibling) = resolved.parent().map(|dir| dir.join(AGY_BINARY)) {
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    extra_candidates.iter().find(|p| p.is_file()).cloned()
}

pub(crate) fn resolve_agy_binary() -> Option<PathBuf> {
    let resolved = resolve(Kind::Antigravity)?;
    let mut extras = Vec::new();
    if let Some(found) = crate::util::env::resolve_gui_binary("agy") {
        extras.push(found);
    }
    if let Some(home) = crate::util::env::home() {
        extras.push(home.join(".local/bin").join(AGY_BINARY));
        extras.push(home.join(".gemini/bin").join(AGY_BINARY));
        #[cfg(windows)]
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            extras.push(PathBuf::from(local).join("agy/bin").join(AGY_BINARY));
        }
    }
    resolve_agy_from(&resolved, &extras)
}

/// On resume, Claude Code replays a background-task notification from the
/// earlier session and answers it with an empty result before the real turn.
fn claude_turn_result(value: &Value) -> bool {
    value["type"] == "result"
        && !(value["origin"]["kind"] == "task-notification" && value["num_turns"] == 0)
}

fn write_json(out: &mut impl Write, value: Value) -> Result<(), String> {
    let mut frame = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
    frame.push(b'\n');
    out.write_all(&frame)
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}

/// How a pending approval is answered on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApprovalReply {
    Claude,
    Acp,
    Pi,
    /// A confirmation form an MCP server asked Codex for.
    CodexMcp,
    Codex(CodexApproval),
}

/// The Codex server request an approval answers, by its method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodexApproval {
    Command,
    FileChange,
    Permissions,
    /// `execCommandApproval` from older app-servers.
    LegacyCommand,
    /// `applyPatchApproval` from older app-servers.
    LegacyPatch,
}

impl CodexApproval {
    fn from_method(method: &str) -> Self {
        match method {
            "execCommandApproval" => Self::LegacyCommand,
            "applyPatchApproval" => Self::LegacyPatch,
            method if method.contains("fileChange") => Self::FileChange,
            method if method.contains("permissions") => Self::Permissions,
            _ => Self::Command,
        }
    }
    fn changes_files(self) -> bool {
        matches!(self, Self::FileChange | Self::LegacyPatch)
    }
}

/// How a pending question is answered on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuestionReply {
    Codex,
    /// Asked by an async Codex agent message; answered with `turn/steer`.
    CodexAsync,
    /// Asked by Antigravity's `ask_question` tool; answered with the next prompt.
    Antigravity,
    Claude,
    Cursor,
    Grok,
    Pi,
}

/// State machine is deliberately testable without spawning a provider.
struct Protocol {
    initialized: bool,
    operation: Operation,
    compact_confirmed: bool,
    codex: codex::State,
    claude: claude::State,
    interrupt_id: Option<String>,
    follow_up_ready: bool,
    steering: HashMap<String, (crate::follow_up::Message, Instant)>,
    request: Request,
    shown: HashMap<String, shown::Shown>,
    begun: bool,
    done: bool,
    tools: HashMap<String, ToolCall>,
    active_compaction: Option<String>,
    activities: tasks::Activities,
    text_key: Option<String>,
    approvals: HashMap<String, (Value, ApprovalReply, Value, u64)>,
    permissions: crate::permissions::Store,
    /// What Always allow would save, by approval id.
    offers: HashMap<String, Vec<crate::permissions::Grant>>,
    metrics: TurnMetrics,
    acp: acp::State,
    pi: pi::State,
    catalog_result: Option<Value>,
    questions: HashMap<String, (Value, QuestionReply, Value, crate::agent::Question)>,
    question_order: std::collections::VecDeque<String>,
    visible_question: Option<String>,
    async_question_items: std::collections::HashSet<String>,
}
impl Protocol {
    fn new(request: Request) -> Self {
        Self {
            request,
            initialized: false,
            operation: Operation::Turn,
            compact_confirmed: false,
            codex: Default::default(),
            claude: Default::default(),
            interrupt_id: None,
            follow_up_ready: false,
            steering: HashMap::new(),
            shown: HashMap::new(),
            begun: false,
            done: false,
            tools: HashMap::new(),
            active_compaction: None,
            activities: tasks::Activities::default(),
            text_key: None,
            approvals: HashMap::new(),
            permissions: Default::default(),
            offers: HashMap::new(),
            metrics: TurnMetrics::default(),
            acp: Default::default(),
            pi: Default::default(),
            catalog_result: None,
            questions: HashMap::new(),
            question_order: Default::default(),
            visible_question: None,
            async_question_items: Default::default(),
        }
    }
    fn text(&mut self, key: &str, text: &str, snapshot: bool, events: &mut Vec<Event>) {
        let text = match self.shown.get(key) {
            Some(shown) if snapshot => shown.remainder(text),
            _ => text,
        };
        if text.is_empty() {
            return;
        }
        match self.shown.get_mut(key) {
            Some(shown) => shown.push(text),
            None => {
                let mut shown = shown::Shown::default();
                shown.push(text);
                self.shown.insert(key.to_owned(), shown);
            }
        }
        let text = text.to_owned();
        if self.text_key.as_deref() != Some(key) {
            events.push(Event::BeginAssistant);
            self.begun = true;
            self.text_key = Some(key.to_owned());
        }
        events.push(Event::Text(text));
    }
    /// Text after this starts a new assistant answer, even when the provider
    /// keeps the same message id.
    fn end_answer(&mut self) {
        self.text_key = None;
    }
    /// `event` sits between two answers in the transcript: a delivered
    /// follow-up, an interjection, a compaction.
    fn between_answers(&mut self, event: Event) -> Event {
        self.end_answer();
        event
    }
    fn frame(&mut self, v: Value, stdin: &mut impl Write) -> Result<Vec<Event>, String> {
        let wire = self.request.kind.wire();
        let answered = match wire {
            Wire::Codex => self.codex_intercept(&v, stdin)?,
            Wire::Claude => self.claude_intercept(&v, stdin)?,
            _ => None,
        };
        if let Some(events) = answered {
            return Ok(events);
        }
        let mut events = Vec::new();
        if wire == Wire::Claude {
            // A frame that wakes the turn reports it before that query's text.
            self.sync_yielded(&mut events);
        }
        if self.activity(&v, &mut events) {
            return Ok(events);
        }
        if let Some(events) = self.steer_response(&v) {
            return Ok(events);
        }
        match wire {
            Wire::Codex => {
                if let Some(id) = self.codex_started_turn(&v) {
                    events.push(Event::TurnId(id));
                }
            }
            Wire::Claude => self.claude_system(&v, &mut events),
            Wire::Pi if v["type"] == "agent_start" => self.follow_up_ready = true,
            _ => {}
        }
        if let Some(commands) = self.command_updates(&v) {
            events.push(Event::Commands(commands));
        }
        match wire {
            Wire::Codex => self.codex_frame(v, events, stdin),
            Wire::Claude => {
                let mut events = self.claude_frame(v, events, stdin)?;
                self.sync_yielded(&mut events);
                Ok(events)
            }
            Wire::Pi => {
                events.extend(self.pi_frame(v, stdin)?);
                Ok(events)
            }
            Wire::Acp | Wire::OpenCode | Wire::None => {
                events.extend(self.acp_frame(v, stdin)?);
                Ok(events)
            }
        }
    }
    fn approval(
        &mut self,
        wire: Value,
        reply: ApprovalReply,
        request: Value,
        detail: String,
        stdin: &mut impl Write,
        events: &mut Vec<Event>,
    ) -> Result<(), String> {
        let id = wire.to_string();
        let codex = match reply {
            ApprovalReply::Codex(codex) => Some(codex),
            _ => None,
        };
        let title = match codex {
            None => format!("Allow {}?", request["tool_name"].as_str().unwrap_or("tool")),
            Some(codex) if codex.changes_files() => "Allow file changes?".into(),
            Some(CodexApproval::Permissions) => "Allow additional permissions?".into(),
            Some(_) => "Allow this command?".into(),
        };
        let mut detail =
            if let Some(tool) = request["itemId"].as_str().and_then(|id| self.tools.get(id)) {
                let detail = if detail.is_empty() {
                    tool.summary().1
                } else {
                    detail
                };
                if tool.output.is_empty() {
                    detail
                } else {
                    format!("{detail}\n\n{}", tool.output)
                }
            } else {
                detail
            };
        if detail.is_empty() {
            detail = request
                .get("permissions")
                .and_then(|p| serde_json::to_string_pretty(p).ok())
                .unwrap_or_else(|| "The agent is requesting permission to continue.".into());
        }
        let subjects = self.approval_subjects(reply, &request);
        let instance = crate::agent::next_approval_instance();
        self.approvals
            .insert(id.clone(), (wire, reply, request, instance));
        let asked = access::Asked::Native(codex);
        if let Some(decision) = access::decide(self.request.kind, &self.request.settings, asked) {
            return self.respond(
                Control {
                    approval_instance: None,
                    id,
                    decision,
                },
                stdin,
            );
        }
        if self.offer(&id, subjects, &title) {
            return self.respond(
                Control {
                    approval_instance: None,
                    id,
                    decision: Decision::Allow,
                },
                stdin,
            );
        }
        events.push(Event::Approval(Approval {
            instance,
            remember_scope: self.remember_scope(&id),
            id,
            title,
            detail,
            can_remember: self.request.kind != Kind::Codex
                && !codex.is_some_and(CodexApproval::changes_files),
        }));
        Ok(())
    }
    fn respond(&mut self, control: Control, stdin: &mut impl Write) -> Result<(), String> {
        // A provider may replace an ID before its new event reaches the UI.
        // Check the reviewed instance before consuming any pending request.
        if control.approval_instance.is_some_and(|instance| {
            self.approvals
                .get(&control.id)
                .is_none_or(|pending| pending.3 != instance)
        }) {
            return Ok(());
        }
        if matches!(control.decision, Decision::KeepOpen) {
            if let Some((_, _, _, question)) = self.questions.get_mut(&control.id) {
                question.auto_resolve_at = None;
            }
            return Ok(());
        }
        if let Some((wire, reply, request, mut question)) = self.questions.remove(&control.id) {
            if self.visible_question.as_deref() == Some(control.id.as_str()) {
                self.visible_question = None;
            }
            if reply == QuestionReply::Antigravity {
                return self.acp_answer_question(&wire, &question, control.decision, stdin);
            }
            if reply == QuestionReply::CodexAsync {
                if let Decision::Answer(answers) = &control.decision {
                    let text = question
                        .items
                        .iter()
                        .zip(answers)
                        .filter(|(_, a)| !a.is_empty())
                        .map(|(q, a)| format!("{}\n{}", q.prompt, a.join("\n")))
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    if !text.is_empty()
                        && request["turnId"].as_str() == self.codex.active_turn.as_deref()
                    {
                        question.auto_resolve_at = None;
                        let id = format!("native-answer-{}-{}", question.id, crate::time::now_ms());
                        write_json(
                            stdin,
                            json!({"id":id,"method":"turn/steer","params":{"threadId":request["threadId"],"expectedTurnId":request["turnId"],"input":[{"type":"text","text":text}]}}),
                        )?;
                        self.codex
                            .async_answers
                            .insert(id, (wire, reply, request, question));
                    }
                }
                return Ok(());
            }
            return questions::respond(stdin, wire, reply, &request, &question, control.decision);
        }
        self.offers.remove(&control.id);
        let Some((wire, reply, request, _)) = self.approvals.remove(&control.id) else {
            return Ok(());
        };
        let allow = matches!(control.decision, Decision::Allow | Decision::Session);
        let session = matches!(control.decision, Decision::Session);
        let codex = match reply {
            ApprovalReply::Acp => return acp::respond(stdin, wire, &request, control.decision),
            ApprovalReply::CodexMcp => {
                return write_json(
                    stdin,
                    json!({"id":wire,"result":{"action":if allow {"accept"} else {"decline"},"content":if allow {request["nativeContent"].clone()} else {Value::Null},"_meta":null}}),
                );
            }
            ApprovalReply::Pi => {
                return write_json(
                    stdin,
                    json!({"type":"extension_ui_response","id":wire,"confirmed":allow,"cancelled":!allow}),
                );
            }
            ApprovalReply::Claude => None,
            ApprovalReply::Codex(codex) => Some(codex),
        };
        if let Some(codex) = codex {
            let result = match codex {
                CodexApproval::Permissions => {
                    json!({"permissions": if allow { request["permissions"].clone() } else { json!({}) }, "scope":if self.request.settings.access == AccessMode::FullAccess { "session" } else { "turn" }})
                }
                CodexApproval::LegacyCommand | CodexApproval::LegacyPatch => {
                    json!({"decision":if !allow { "denied" } else if session { "approved_for_session" } else { "approved" }})
                }
                CodexApproval::Command | CodexApproval::FileChange => {
                    json!({"decision":if !allow { "decline" } else { "accept" }})
                }
            };
            write_json(stdin, json!({"id":wire,"result":result}))
        } else {
            let mut response = if allow {
                json!({"behavior":"allow","updatedInput":request["input"]})
            } else {
                json!({"behavior":"deny","message":"Denied by the user"})
            };
            if session && allow {
                if let Some(suggestions) = request.get("permission_suggestions") {
                    response["updatedPermissions"] = suggestions.clone();
                }
            }
            write_json(
                stdin,
                json!({"type":"control_response","response":{"subtype":"success","request_id":wire,"response":response}}),
            )
        }
    }
}

/// Whether a text-only turn has exceeded its configured background deadline.
pub(super) fn text_deadline_exceeded(turn: &TurnRequest, elapsed: Duration) -> bool {
    turn.text_deadline.is_some_and(|limit| elapsed >= limit)
}

/// Stream at bounded memory cost. `emit` implements backpressure and must observe
/// cancellation while waiting for the viewport. Errors are returned after reaping.
pub fn run(
    request: Request,
    cancel: Arc<AtomicBool>,
    emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<(), String> {
    run_with_controls(request, cancel, None, emit)
}
pub fn run_with_controls(
    request: Request,
    cancel: Arc<AtomicBool>,
    controls: Option<mpsc::Receiver<Control>>,
    emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<(), String> {
    run_operation(request, cancel, controls, Operation::Turn, emit).map(|_| ())
}

/// A bounded, separate conversation for titles and other background text work.
/// Never resume the user's conversation or inherit its app capabilities/tools.
pub fn run_text(mut request: Request, cancel: Arc<AtomicBool>) -> Result<String, String> {
    request.provider_id = None;
    request.settings = Settings {
        account: request.settings.account.clone(),
        access: AccessMode::ReadOnly,
        effort: (request.kind == Kind::Codex).then(|| "low".into()),
        ..Default::default()
    };
    request.turn = TurnRequest {
        text_only: true,
        text_deadline: Some(deadlines::TEXT_ONLY),
        ..Default::default()
    };
    let mut output = String::new();
    run(request, cancel, |events| {
        for event in events {
            match event {
                Event::Text(text) if output.len() + text.len() <= 64 * 1024 => {
                    output.push_str(&text)
                }
                Event::Text(_) => return Err("Background text response exceeded its limit".into()),
                Event::Tool(tool) if tool.is_compaction() => {}
                Event::Tool(_) | Event::Approval(_) | Event::Question(_) => {
                    return Err(
                        "Background text request attempted to use tools or request input".into(),
                    );
                }
                _ => {}
            }
        }
        Ok(())
    })?;
    Ok(output)
}

pub(crate) fn catalog_for(kind: Kind, account: crate::accounts::Profile) -> Result<Value, String> {
    let binary = resolve(kind).ok_or_else(|| kind.unavailable_hint())?;
    let cwd = catalog_dir(crate::util::env::home(), std::env::current_dir)?;
    run_operation(
        Request {
            owner: None,
            kind,
            binary,
            cwd,
            prompt: String::new(),
            provider_id: None,
            model: None,
            settings: Settings {
                account,
                access: AccessMode::ReadOnly,
                ..Default::default()
            },
            turn: Default::default(),
        },
        Arc::new(AtomicBool::new(false)),
        None,
        Operation::Models,
        |_| Ok(()),
    )?
    .ok_or_else(|| format!("{} returned no model catalog", kind.label()))
}

/// The throwaway session's directory: home, or else the working directory,
/// which is not worth asking for (and can be gone) while home is known.
fn catalog_dir(
    home: Option<PathBuf>,
    current: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<PathBuf, String> {
    match home {
        Some(home) => Ok(home),
        None => current().map_err(|e| e.to_string()),
    }
}

/// How long an unexpected exit waits for `stderr_reader` to drain. Returns
/// immediately once the child closes stderr; only reaches this bound if a
/// grandchild inherited the pipe.
const STDERR_DRAIN: Duration = Duration::from_millis(200);

enum AttemptError {
    Message(String),
    RecoverableClaudeResume,
}

impl AttemptError {
    fn into_message(self) -> String {
        match self {
            Self::Message(message) => message,
            Self::RecoverableClaudeResume => {
                "Claude Code could not resume the saved conversation".into()
            }
        }
    }
}

impl From<String> for AttemptError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

fn run_operation(
    mut request: Request,
    cancel: Arc<AtomicBool>,
    controls: Option<mpsc::Receiver<Control>>,
    operation: Operation,
    mut emit: impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<Option<Value>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(STOPPED.into());
    }
    match request.kind.wire() {
        Wire::None => return Err(request.kind.unavailable_hint()),
        Wire::OpenCode => return opencode::run(request, cancel, controls, operation, emit),
        Wire::Codex | Wire::Claude | Wire::Acp | Wire::Pi => {}
    }
    let can_recover_claude = request.kind == Kind::Claude
        && request
            .provider_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
        && !request.turn.text_only
        && operation == Operation::Turn
        && claude::pending_rewind(&request).is_none();
    match run_operation_once(
        request.clone(),
        cancel.clone(),
        controls.as_ref(),
        operation,
        &mut emit,
    ) {
        Err(AttemptError::RecoverableClaudeResume) if can_recover_claude => {
            if cancel.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            request.provider_id = None;
            run_operation_once(request, cancel, controls.as_ref(), operation, &mut emit)
                .map_err(AttemptError::into_message)
        }
        other => other.map_err(AttemptError::into_message),
    }
}

fn run_operation_once(
    request: Request,
    cancel: Arc<AtomicBool>,
    controls: Option<&mpsc::Receiver<Control>>,
    operation: Operation,
    emit: &mut impl FnMut(Vec<Event>) -> Result<(), String>,
) -> Result<Option<Value>, AttemptError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(STOPPED.to_owned().into());
    }
    let claude_new_session = (request.kind == Kind::Claude
        && request
            .provider_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        && !request.turn.text_only)
        .then(lifecycle::claude_session_id);
    #[cfg(unix)]
    if tracing() {
        unsafe {
            let mut signals = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut signals);
            eprintln!(
                "provider-launch sigchld_blocked={}",
                libc::sigismember(&signals, libc::SIGCHLD)
            );
        }
    }
    let mut command = launch::command(&request)?;
    match request.kind {
        Kind::Codex => {
            command.arg("app-server");
            crate::visual_bridge::configure_codex(&mut command, &request.turn.environment);
            crate::mono::bridge::configure_codex(
                &mut command,
                request
                    .turn
                    .mono
                    .as_ref()
                    .map(|mono| mono.executable.as_path()),
                &request.turn.environment,
            );
            codex::use_mono_home(&mut command, &request)?;
        }
        Kind::Claude => {
            let rewind = (!request.turn.text_only)
                .then(|| claude::pending_rewind(&request))
                .flatten();
            claude::configure(
                &mut command,
                &request,
                claude_new_session.as_deref(),
                rewind.as_ref(),
            );
        }
        kind if kind.is_pi() => pi::configure(&mut command, &request, operation),
        _ => acp::configure(&mut command, &request)?,
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(STOPPED.to_owned().into());
    }
    let eligible =
        matches!(operation, Operation::Turn | Operation::Compact) && !request.turn.text_only;
    let cached = eligible
        .then(|| parked::take(&parked::key(&request)))
        .flatten()
        .and_then(|warm| match warm {
            parked::Warm::Stdio(wire, cached) => {
                if request.kind == Kind::Claude {
                    // Discard any stale frames that arrived while the Claude
                    // child sat idle in the warm pool (for example, a late
                    // result from a steered or woken turn) so they can never
                    // complete the new turn prematurely. If the pipe already
                    // closed, drop the dead process and cold-spawn cleanly.
                    loop {
                        match wire.rx.try_recv() {
                            Ok(_) => continue,
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => return None,
                        }
                    }
                }
                Some(parked::Warm::Stdio(wire, cached))
            }
            other => Some(other),
        });
    let (mut wire, mut protocol, warm) = if let Some(parked::Warm::Stdio(wire, cached)) = cached {
        let mut protocol = Protocol::new(request);
        protocol.acp = cached.acp;
        protocol.pi = cached.pi;
        protocol.codex.previous_turn = cached.codex.active_turn;
        protocol
            .claude
            .context_usage
            .carry_over(&cached.claude.context_usage);
        (wire, protocol, true)
    } else {
        if eligible {
            // A new process supersedes older warm launch configurations and
            // any cancelled process still draining for this provider binding.
            parked::forget(&parked::Binding::request(&request));
        }
        (
            parked::Wire::spawn(&mut command, &request)?,
            Protocol::new(request),
            false,
        )
    };
    let rx = &wire.rx;
    let tail = &wire.tail;
    let stderr_done = &wire.stderr_done;
    let mut stdin = &mut wire.stdin;
    let mut pending = batch::Batch::new();
    // Hold a newly minted Claude `--session-id` until Claude initializes so a
    // startup crash never persists a dead id that wedges future `--resume`s.
    protocol.claude.pending_session_id = claude_new_session.clone();
    if protocol.request.kind == Kind::Claude && !protocol.request.turn.text_only {
        protocol.claude_init_turn(claude_new_session.as_deref());
    }
    let mut stop_confirmed = false;
    let result: Result<Option<Value>, AttemptError> = (|| {
        protocol.operation = operation;
        if protocol.request.kind == Kind::Claude
            && !protocol.request.turn.text_only
            && matches!(operation, Operation::Turn | Operation::Compact)
        {
            if !warm {
                pending.push(Event::CompactionWindow(None));
            } else if let Some(window) = protocol.claude.context_usage.last_window() {
                pending.push(Event::CompactionWindow(Some(window)));
            }
        }
        if warm {
            if protocol.request.kind.is_acp() {
                protocol.acp_resume_warm(&mut stdin)?;
            } else if protocol.request.kind.is_pi() {
                protocol.pi_start(&mut stdin)?;
            } else if protocol.request.kind == Kind::Codex {
                protocol.initialized = true;
                protocol.frame(json!({"id":1,"result":{}}), &mut stdin)?;
            } else {
                protocol.initialized = true;
                protocol.follow_up_ready = true;
                protocol.frame(
                    json!({"type":"control_response","response":{"request_id":"native-init"}}),
                    &mut stdin,
                )?;
            }
        } else if protocol.request.kind.is_acp() {
            protocol.acp_start(&mut stdin)?;
        } else if protocol.request.kind.is_pi() {
            protocol.pi_start(&mut stdin)?;
        } else if protocol.request.kind == Kind::Codex {
            write_json(
                &mut stdin,
                json!({"id":1,"method":"initialize","params":codex::initialize_params()}),
            )?;
        } else if let Err(error) = write_json(
            &mut stdin,
            json!({"type":"control_request","request_id":"native-init","request":{"subtype":"initialize"}}),
        ) {
            let stderr = parked::drain_stderr(stderr_done, tail, STDERR_DRAIN);
            if !cancel.load(Ordering::Relaxed)
                && protocol.request.provider_id.is_some()
                && lifecycle::recoverable_claude_resume(&stderr)
            {
                return Err(AttemptError::RecoverableClaudeResume);
            }
            return Err(AttemptError::Message(if stderr.trim().is_empty() {
                error
            } else {
                format!("{error}. {}", stderr.trim())
            }));
        }
        let started = Instant::now();
        let trace = tracing();
        let mut ready_emitted = false;
        let mut interrupted = false;
        loop {
            if cancel.load(Ordering::Relaxed) && !interrupted {
                interrupted = true;
                if protocol.request.kind == Kind::Claude {
                    // The interrupt stores entries the muted stream never shows.
                    protocol.claude_clear_leaf();
                }
                if let lifecycle::Stop::Return = protocol.interrupt(&mut stdin)? {
                    return Err(STOPPED.to_owned().into());
                }
            }
            if !interrupted {
                if let Some(controls) = controls {
                    while let Ok(control) = controls.try_recv() {
                        if let Decision::Steer(message) = control.decision {
                            let id = message.id.clone();
                            match protocol.steer(message, &mut stdin) {
                                Ok(events) => pending.extend(events),
                                Err(error) => pending.extend([Event::FollowUpFailed { id, error }]),
                            }
                        } else if matches!(control.decision, Decision::StopTask) {
                            protocol.stop_background_task(&control.id, &mut stdin)?;
                        } else if matches!(control.decision, Decision::Always) {
                            pending.extend(protocol.remember_approval(
                                &control.id,
                                control.approval_instance,
                                &mut stdin,
                            )?);
                        } else {
                            protocol.respond(control, &mut stdin)?;
                        }
                    }
                }
                pending.extend(protocol.expire_steering());
                pending.extend(protocol.lifecycle_tick(started, &mut stdin)?);
                if protocol.ready() && !ready_emitted {
                    ready_emitted = true;
                    pending.extend([Event::Ready]);
                }
            }
            if interrupted && protocol.request.kind.is_pi() {
                let _ = protocol.pi_tick(&mut stdin);
            }
            if interrupted && protocol.done {
                stop_confirmed = true;
                return Err(STOPPED.to_owned().into());
            }
            if text_deadline_exceeded(&protocol.request.turn, started.elapsed()) {
                return Err("Background text request timed out".to_owned().into());
            }
            match rx.recv_timeout(pending.wait()) {
                Ok(Ok(line)) => {
                    // Cancellation can arrive while blocked in recv_timeout.
                    // Interrupt BEFORE passing the incoming frame to protocol
                    // so a arriving init/control_response cannot write a
                    // cancelled prompt to stdin.
                    if cancel.load(Ordering::Relaxed) && !interrupted {
                        interrupted = true;
                        if protocol.request.kind == Kind::Claude {
                            protocol.claude_clear_leaf();
                        }
                        if let lifecycle::Stop::Return = protocol.interrupt(&mut stdin)? {
                            return Err(STOPPED.to_owned().into());
                        }
                    }
                    let value: Value = match serde_json::from_slice(&line) {
                        Ok(value) => value,
                        // Some CLIs print startup banners before their NDJSON stream.
                        Err(_)
                            if !line
                                .iter()
                                .copied()
                                .find(|b| !b.is_ascii_whitespace())
                                .is_some_and(|b| b == b'{') =>
                        {
                            continue;
                        }
                        Err(e) => return Err(format!("Invalid provider JSON: {e}").into()),
                    };
                    if trace {
                        let method = value["method"].as_str().unwrap_or("");
                        let item = &value["params"]["item"];
                        if !method.is_empty()
                            && !method.ends_with("Delta")
                            && !method.ends_with("/delta")
                        {
                            eprintln!(
                                "provider-frame method={method} type={} status={} id={} output_bytes={} keys={:?} legacy={}",
                                item["type"],
                                item["status"],
                                item["id"],
                                item["aggregatedOutput"].as_str().map_or(0, str::len),
                                value["params"]
                                    .as_object()
                                    .map(|o| o.keys().collect::<Vec<_>>()),
                                value["params"]["msg"]["type"]
                            );
                        }
                    }
                    if interrupted {
                        let reply_id = value["id"].as_str();
                        let turn_id = value["params"]["turnId"]
                            .as_str()
                            .or_else(|| value["params"]["turn"]["id"].as_str());
                        let terminal = matches!(
                            value["method"].as_str(),
                            Some("turn/completed" | "turn/aborted")
                        ) && (turn_id.is_some()
                            && turn_id == protocol.codex.active_turn.as_deref()
                            || turn_id.is_none() && protocol.codex.previous_turn.is_none());
                        let codex_ack = protocol.request.kind == Kind::Codex
                            && (reply_id.is_some() && reply_id == protocol.interrupt_id.as_deref()
                                || terminal);
                        let claude_end =
                            protocol.request.kind == Kind::Claude && claude_turn_result(&value);
                        if codex_ack || claude_end {
                            stop_confirmed = value.get("error").is_none_or(Value::is_null);
                            if terminal || claude_end {
                                protocol.done = true;
                            }
                            return Err(STOPPED.to_owned().into());
                        }
                    }
                    let events = match protocol.frame(value, &mut stdin) {
                        Ok(events) => events,
                        Err(_) if interrupted => return Err(STOPPED.to_owned().into()),
                        Err(error) => return Err(error.into()),
                    };
                    for event in events {
                        if controls.is_none() || interrupted {
                            if let Event::Approval(approval) = &event {
                                protocol.respond(
                                    Control {
                                        approval_instance: None,
                                        id: approval.id.clone(),
                                        decision: Decision::Deny,
                                    },
                                    &mut stdin,
                                )?;
                            }
                            if let Event::Question(question) = &event {
                                protocol.respond(
                                    Control {
                                        approval_instance: None,
                                        id: question.id.clone(),
                                        decision: Decision::Deny,
                                    },
                                    &mut stdin,
                                )?;
                            }
                        }
                        if interrupted {
                            continue;
                        }
                        if let Event::SessionId(id) = &event {
                            protocol.request.provider_id = Some(id.clone());
                        }
                        pending.push(event);
                    }
                }
                Ok(Err(error)) => return Err(error.into()),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if interrupted || cancel.load(Ordering::Relaxed) {
                        return Err(STOPPED.to_owned().into());
                    }
                    let stderr = parked::drain_stderr(stderr_done, tail, STDERR_DRAIN);
                    if !warm
                        && protocol.request.kind == Kind::Claude
                        && !protocol.initialized
                        && protocol.request.provider_id.is_some()
                        && lifecycle::recoverable_claude_resume(&stderr)
                    {
                        return Err(AttemptError::RecoverableClaudeResume);
                    }
                    return Err(
                        format!("Provider exited before completing the turn. {stderr}").into(),
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if protocol.done {
                // A written steer without a reply may already have reached the
                // provider. Report it before the view pumps the next turn.
                pending.extend(protocol.steering.drain().map(|(_, (message, _))| {
                    Event::FollowUpFailed {
                        id: message.id,
                        error: "The turn ended without confirming delivery of this message".into(),
                    }
                }));
            }
            if pending.due() || (protocol.done && !pending.is_empty()) {
                emit(pending.take())?;
            }
            // A visual publication may arrive while the provider is waiting
            // for its tool result and therefore emits no stream events.
            if crate::visual_bridge::pending(&protocol.request.turn.environment) {
                emit(Vec::new())?;
            }
            if protocol.done {
                if interrupted {
                    stop_confirmed = true;
                    return Err(STOPPED.to_owned().into());
                }
                return Ok(protocol.catalog_result.take());
            }
            if operation == Operation::Commands && started.elapsed() > deadlines::COMMAND_DISCOVERY
            {
                return Err("Command discovery timed out".to_owned().into());
            }
            if operation == Operation::Models
                && deadlines::model_discovery(protocol.request.kind)
                    .is_some_and(|limit| started.elapsed() > limit)
            {
                return Err("Model discovery timed out".to_owned().into());
            }
        }
    })();
    // Cancellation can arrive while publishing an event batch. Its callback
    // then returns Stopped before the next receive-loop iteration can interrupt.
    if cancel.load(Ordering::Relaxed) && protocol.interrupt_id.is_none() {
        if protocol.request.kind == Kind::Claude {
            protocol.claude_clear_leaf();
        }
        let _ = protocol.interrupt(&mut wire.stdin);
    }
    if cancel.load(Ordering::Relaxed) && protocol.done {
        stop_confirmed = true;
    }
    if result.is_err() && !cancel.load(Ordering::Relaxed) {
        if let Some(limit) = protocol.claude.usage_limit.take() {
            pending.extend([Event::UsageLimited(limit)]);
        }
    }
    if !pending.is_empty() {
        let _ = emit(pending.take());
    }
    if eligible
        && cancel.load(Ordering::Relaxed)
        && !protocol.done
        && protocol.request.kind.reusable_after_stop()
        && protocol.interrupt_id.is_some()
    {
        parked::settle_cancelled(wire, protocol);
    } else if eligible
        && !protocol.claude_steer_unechoed()
        && ((result.is_ok() && !cancel.load(Ordering::Relaxed))
            || (stop_confirmed && protocol.request.kind.reusable_after_stop()))
    {
        parked::park(wire, protocol);
    }
    result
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
    fn the_catalog_runs_from_home_even_when_the_working_directory_is_gone() {
        let gone = || Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(
            catalog_dir(Some("/home/me".into()), gone).unwrap(),
            PathBuf::from("/home/me")
        );
        assert!(catalog_dir(None, gone).is_err());
        assert_eq!(
            catalog_dir(None, || Ok("/work".into())).unwrap(),
            PathBuf::from("/work")
        );
    }
    #[test]
    fn restart_continuation_never_falls_back_to_a_fresh_codex_thread() {
        let missing = json!({"id":2,"error":{"message":"thread not found: saved"}});
        let mut p = protocol(Kind::Codex);
        p.request.provider_id = Some("saved".into());
        let mut out = Vec::new();
        assert!(p.frame(missing.clone(), &mut out).is_ok());
        assert_eq!(p.request.provider_id, None);

        let mut p = protocol(Kind::Codex);
        p.request.provider_id = Some("saved".into());
        p.request.turn.restart_continuation = true;
        let error = p.frame(missing, &mut Vec::new()).unwrap_err();
        assert!(error.contains("Codex thread was not found"));
        assert_eq!(p.request.provider_id.as_deref(), Some("saved"));
    }
    #[test]
    fn codex_file_changes_retain_every_edited_path() {
        let mut protocol = protocol(Kind::Codex);
        let mut events = Vec::new();
        protocol.codex_tool(&json!({
            "type":"fileChange", "id":"edit", "status":"completed",
            "changes":[{"path":"/repo/a.rs", "diff":"first"}, {"path":"/repo/b.rs", "diff":"second"}]
        }), true, &mut events);
        let Event::Tool(tool) = &events[0] else {
            panic!("missing edit tool")
        };
        let input: Value = serde_json::from_str(&tool.input).unwrap();
        assert_eq!(tool.state, ToolState::Completed);
        assert_eq!(input["path"], "/repo/a.rs");
        assert_eq!(input["paths"], json!(["/repo/a.rs", "/repo/b.rs"]));
    }
    #[test]
    fn a_monos_rules_reach_codex_as_developer_instructions() {
        let mut p = protocol(Kind::Codex);
        p.request.turn.mono = Some(crate::agent::MonoContext {
            mono: crate::mono::Mono {
                projects: vec!["/repo".into()],
                ..Default::default()
            },
            root: "/monos".into(),
            executable: "/bin/monocode-gpui".into(),
        });
        let mut out = Vec::new();
        p.frame(json!({"id":1,"result":{}}), &mut out).unwrap();
        let started: Value = String::from_utf8_lossy(&out)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|message| message["method"] == "thread/start")
            .unwrap();
        let instructions = started["params"]["developerInstructions"].as_str().unwrap();
        assert!(instructions.starts_with("You are the coding agent in Monocode."));
        assert!(instructions.contains("## Be quick"));
        assert!(instructions.contains("- /repo"));
    }
    #[test]
    fn operator_thread_access_keeps_the_codex_app_bridge_reachable_on_later_turns() {
        for plan in [false, true] {
            let mut p = protocol(Kind::Codex);
            p.request.settings.operator_enabled = true;
            p.request.settings.plan = plan;
            assert!(!p.request.settings.operator);
            assert_eq!(p.codex_access(false).2["networkAccess"], true);
            let mut out = Vec::new();
            p.frame(json!({"id":1,"result":{}}), &mut out).unwrap();
            p.frame(json!({"id":2,"result":{"thread":{"id":"saved"}}}), &mut out)
                .unwrap();
            let started: Value = String::from_utf8_lossy(&out)
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|message| message["method"] == "turn/start")
                .unwrap();
            assert_eq!(started["params"]["sandboxPolicy"]["networkAccess"], true);
            if plan {
                assert_eq!(started["params"]["sandboxPolicy"]["type"], "readOnly");
            }
        }
    }
    #[test]
    fn context_reports_use_the_latest_request_and_include_cached_tokens() {
        let mut codex = protocol(Kind::Codex);
        let events = codex.frame(json!({"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"totalTokens":4200},"total":{"totalTokens":99000},"modelContextWindow":272000}}}),&mut Vec::new()).unwrap();
        assert_eq!(
            events,
            vec![Event::Context {
                used: Some(4200),
                window: Some(272000)
            }]
        );
        let mut claude = protocol(Kind::Claude);
        let events = claude.frame(json!({"type":"assistant","message":{"content":[],"usage":{"input_tokens":100,"cache_read_input_tokens":9000,"cache_creation_input_tokens":500,"output_tokens":25}}}),&mut Vec::new()).unwrap();
        assert_eq!(
            events,
            vec![Event::Context {
                used: Some(9625),
                window: None
            }]
        );
        assert!(claude.frame(json!({"type":"assistant","parent_tool_use_id":"subagent","message":{"content":[],"usage":{"input_tokens":999999}}}),&mut Vec::new()).unwrap().is_empty());
        let events = claude.frame(json!({"type":"result","usage":{"input_tokens":90000,"iterations":[{"input_tokens":1000},{"input_tokens":2000,"output_tokens":50}]},"modelUsage":{"model":{"contextWindow":200000}}}),&mut Vec::new()).unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(2050),
            window: Some(200000)
        }));
    }
    #[test]
    fn claude_replayed_task_notification_result_does_not_end_the_turn() {
        let mut claude = protocol(Kind::Claude);
        let replayed = json!({"type":"result","subtype":"success","is_error":false,"num_turns":0,"result":"","origin":{"kind":"task-notification"}});
        assert!(!claude_turn_result(&replayed));
        let events = claude.frame(replayed, &mut Vec::new()).unwrap();
        assert!(!events.contains(&Event::Done));
        assert!(!claude.done);
        // A task that finishes during the session wakes a real turn, which ends.
        let woken = json!({"type":"result","num_turns":1,"result":"Done.","origin":{"kind":"task-notification"}});
        assert!(claude
            .frame(woken, &mut Vec::new())
            .unwrap()
            .contains(&Event::Done));
    }
    #[test]
    fn claude_replayed_task_notification_result_drops_its_usage_limit() {
        let mut claude = protocol(Kind::Claude);
        claude.frame(json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1}}), &mut Vec::new()).unwrap();
        assert!(claude.claude.usage_limit.is_some());
        claude.frame(json!({"type":"result","num_turns":0,"result":"","origin":{"kind":"task-notification"}}), &mut Vec::new()).unwrap();
        assert!(claude.claude.usage_limit.is_none());
        let error = claude.frame(json!({"type":"result","is_error":true,"num_turns":1,"result":"Something else went wrong"}), &mut Vec::new()).unwrap_err();
        assert_eq!(error, "Something else went wrong");
    }
    #[test]
    fn codex_handshake_stream_snapshot_and_resume() {
        let mut p = protocol(Kind::Codex);
        p.request.provider_id = Some("saved".into());
        let mut out = Vec::new();
        p.frame(json!({"id":1,"result":{}}), &mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("thread/resume"));
        let resumed: Value = String::from_utf8_lossy(&out)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|message| message["method"] == "thread/resume")
            .unwrap();
        assert_eq!(resumed["params"]["threadId"], "saved");
        assert_eq!(resumed["params"]["excludeTurns"], true);
        p.frame(json!({"id":2,"result":{"thread":{"id":"saved"}}}), &mut out)
            .unwrap();
        let e = p
            .frame(
                json!({"method":"item/agentMessage/delta","params":{"itemId":"a","delta":"Hi\n"}}),
                &mut out,
            )
            .unwrap();
        assert_eq!(e, vec![Event::BeginAssistant, Event::Text("Hi\n".into())]);
        assert_eq!(p.frame(json!({"method":"item/completed","params":{"item":{"type":"agentMessage","id":"a","text":"Hi\n\n"}}}), &mut out).unwrap(),vec![Event::Text("\n".into())]);
        assert_eq!(
            p.frame(
                json!({"method":"turn/completed","params":{"turn":{"status":"completed"}}}),
                &mut out
            )
            .unwrap(),
            vec![Event::Done]
        );
    }
    #[test]
    fn claude_stream_and_completed_snapshot_do_not_duplicate() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(
            json!({"type":"stream_event","event":{"type":"message_start"}}),
            &mut out,
        )
        .unwrap();
        p.frame(json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello 🙂"}}}), &mut out).unwrap();
        assert!(p.frame(json!({"type":"assistant","message":{"content":[{"type":"text","text":"Hello 🙂"}]}}), &mut out).unwrap().is_empty());
        assert!(p
            .frame(
                json!({"type":"result","is_error":true,"result":"Login required"}),
                &mut out
            )
            .unwrap_err()
            .contains("Login"));
    }
    #[test]
    fn unknown_server_requests_are_resolved_and_errors_surface() {
        let mut p = protocol(Kind::Codex);
        let mut out = Vec::new();
        p.frame(
            json!({"id":"req-1","method":"unsupported/request","params":{}}),
            &mut out,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("req-1"));
        assert!(p
            .frame(
                json!({"id":2,"error":{"message":"Resume failed"}}),
                &mut out
            )
            .unwrap_err()
            .contains("Resume failed"));
    }
    #[test]
    fn stale_approval_decisions_cannot_answer_reused_provider_ids() {
        for (kind, frame) in [
            (
                Kind::Codex,
                json!({"id":"same", "method":"item/commandExecution/requestApproval", "params":{"command":"git status"}}),
            ),
            (
                Kind::Claude,
                json!({"type":"control_request", "request_id":"same", "request":{"subtype":"can_use_tool", "tool_name":"Bash", "input":{"command":"git status"}}}),
            ),
            (
                Kind::Pi,
                json!({"type":"extension_ui_request", "id":"same", "method":"confirm", "title":"Run?", "message":"git status"}),
            ),
            (
                Kind::Codex,
                json!({"id":"same", "method":"mcpServer/elicitation/request", "params":{"mode":"form", "requestedSchema":{"type":"object", "properties":{}}}}),
            ),
        ] {
            let mut p = protocol(kind);
            let mut out = Vec::new();
            let first = p
                .frame(frame.clone(), &mut out)
                .unwrap()
                .into_iter()
                .find_map(|event| {
                    if let Event::Approval(approval) = event {
                        Some(approval)
                    } else {
                        None
                    }
                })
                .expect("first approval");
            // Even an identical request is a new instance. The UI still shows `first`.
            let replacement = p
                .frame(frame, &mut out)
                .unwrap()
                .into_iter()
                .find_map(|event| {
                    if let Event::Approval(approval) = event {
                        Some(approval)
                    } else {
                        None
                    }
                })
                .expect("replacement approval");
            assert_eq!(first.id, replacement.id);
            assert_ne!(first.instance, replacement.instance);
            assert!(out.is_empty());
            for decision in [Decision::Allow, Decision::Session, Decision::Deny] {
                p.respond(
                    Control {
                        id: first.id.clone(),
                        approval_instance: Some(first.instance),
                        decision,
                    },
                    &mut out,
                )
                .unwrap();
                assert!(
                    out.is_empty(),
                    "a stale decision must never reach the provider"
                );
                assert!(p.approvals.contains_key(&replacement.id));
            }
            p.respond(
                Control {
                    id: replacement.id.clone(),
                    approval_instance: Some(replacement.instance),
                    decision: Decision::Allow,
                },
                &mut out,
            )
            .unwrap();
            assert!(!out.is_empty(), "the current instance remains answerable");
            assert!(!p.approvals.contains_key(&replacement.id));
            out.clear();
            p.respond(
                Control {
                    id: replacement.id,
                    approval_instance: Some(replacement.instance),
                    decision: Decision::Allow,
                },
                &mut out,
            )
            .unwrap();
            assert!(
                out.is_empty(),
                "duplicate delivery is ignored after resolution"
            );
        }
    }

    #[test]
    fn approvals_wait_for_a_decision_and_keep_the_requested_input() {
        let mut codex = protocol(Kind::Codex);
        let mut out = Vec::new();
        let events = codex.frame(json!({"id":"permission-1","method":"item/commandExecution/requestApproval","params":{"command":"cargo build","itemId":"c1"}}), &mut out).unwrap();
        let Event::Approval(approval) = &events[0] else {
            panic!("expected an approval")
        };
        assert!(
            out.is_empty(),
            "never answer an approval before a native decision"
        );
        codex
            .respond(
                Control {
                    approval_instance: Some(approval.instance),
                    id: approval.id.clone(),
                    decision: Decision::Deny,
                },
                &mut out,
            )
            .unwrap();
        let response: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(response["id"], "permission-1");
        assert_eq!(response["result"]["decision"], "decline");
        let mut claude = protocol(Kind::Claude);
        out.clear();
        let input = json!({"file_path":"/work/example.rs","content":"approved"});
        let events = claude.frame(json!({"type":"control_request","request_id":"permission-2","request":{"subtype":"can_use_tool","tool_name":"Write","input":input}}), &mut out).unwrap();
        let Event::Approval(approval) = &events[0] else {
            panic!("expected an approval")
        };
        assert!(out.is_empty());
        claude
            .respond(
                Control {
                    approval_instance: Some(approval.instance),
                    id: approval.id.clone(),
                    decision: Decision::Allow,
                },
                &mut out,
            )
            .unwrap();
        let response: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(response["response"]["request_id"], "permission-2");
        assert_eq!(response["response"]["response"]["behavior"], "allow");
        assert_eq!(response["response"]["response"]["updatedInput"], input);
    }
    #[test]
    fn selected_model_effort_and_access_reach_the_codex_turn() {
        let mut p = protocol(Kind::Codex);
        p.request.model = Some("selected-model".into());
        p.request.settings.effort = Some("high".into());
        p.request.settings.access = AccessMode::AutoAcceptEdits;
        let mut out = Vec::new();
        p.frame(json!({"id":1,"result":{}}), &mut out).unwrap();
        let rows: Vec<Value> = String::from_utf8_lossy(&out)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows[1]["params"]["sandbox"], "workspace-write");
        out.clear();
        p.frame(
            json!({"id":2,"result":{"thread":{"id":"thread"},"model":"selected-model"}}),
            &mut out,
        )
        .unwrap();
        let row: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(row["params"]["model"], "selected-model");
        assert_eq!(row["params"]["effort"], "high");
        assert_eq!(row["params"]["sandboxPolicy"]["type"], "workspaceWrite");
        assert_eq!(row["params"]["approvalsReviewer"], "user");
    }
    #[test]
    fn a_batch_carries_only_the_latest_snapshot_of_each_call() {
        let mut p = protocol(Kind::Codex);
        let mut out = Vec::new();
        let item = |id: &str, status: &str| json!({"id":id,"type":"commandExecution","command":format!("run {id}"),"status":status});
        let lines: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let mut frames =
            vec![json!({"method":"item/started","params":{"item":item("cmd-1", "inProgress")}})];
        frames.extend((0..200).map(|i| {
            json!({"method":"item/commandExecution/outputDelta","params":{"itemId":"cmd-1","delta":format!("line {i}\n")}})
        }));
        frames.push(json!({"method":"item/started","params":{"item":item("cmd-2", "inProgress")}}));
        let mut done = item("cmd-1", "completed");
        done["aggregatedOutput"] = json!(lines);
        frames.push(json!({"method":"item/completed","params":{"item":done}}));

        let mut batch = batch::Batch::new();
        batch.push(Event::BeginAssistant);
        let mut snapshots = 0;
        for frame in frames {
            for event in p.frame(frame, &mut out).unwrap() {
                snapshots += usize::from(matches!(event, Event::Tool(_)));
                batch.push(event);
            }
        }
        let pending = batch.take();
        assert!(snapshots > 200, "{snapshots}");
        assert_eq!(pending.len(), 3);
        assert_eq!(pending[0], Event::BeginAssistant);
        let (Event::Tool(first), Event::Tool(second)) = (&pending[1], &pending[2]) else {
            panic!("{pending:?}")
        };
        assert_eq!(
            (first.id.as_str(), &first.state),
            ("cmd-1", &ToolState::Completed)
        );
        assert_eq!(first.output, lines.as_str());
        assert_eq!(
            (second.id.as_str(), &second.state),
            ("cmd-2", &ToolState::Running)
        );
    }
    #[test]
    fn codex_tool_deltas_settle_to_one_completed_snapshot() {
        let mut p = protocol(Kind::Codex);
        let mut out = Vec::new();
        let started = p.frame(json!({"method":"item/started","params":{"item":{"id":"cmd-1","type":"commandExecution","command":"cargo check","status":"inProgress"}}}), &mut out).unwrap();
        assert!(
            matches!(&started[0], Event::Tool(t) if t.state == ToolState::Running && t.summary() == (crate::tool::ToolAction::Run, "cargo check".into()))
        );
        p.frame(json!({"method":"item/commandExecution/outputDelta","params":{"itemId":"cmd-1","delta":"Checking 🙂"}}), &mut out).unwrap();
        let completed = p.frame(json!({"method":"item/completed","params":{"item":{"id":"cmd-1","type":"commandExecution","command":"cargo check","status":"completed","aggregatedOutput":"Checking 🙂\nFinished"}}}), &mut out).unwrap();
        assert!(
            matches!(&completed[0], Event::Tool(t) if t.id == "cmd-1" && t.state == ToolState::Completed && t.output == "Checking 🙂\nFinished")
        );
        assert_eq!(p.tools.len(), 1);
    }
    #[test]
    fn codex_live_tool_preserves_argv_and_semantic_rollout_metadata() {
        let mut protocol = protocol(Kind::Codex);
        let mut out = Vec::new();
        let command = json!(["/bin/zsh", "-lc", "sed -n '8,20p' 'src/my file.rs'"]);
        let events = protocol.frame(json!({"method":"item/started","params":{"item":{"id":"read","type":"commandExecution","command":command,"parsed_cmd":[{"type":"read","path":"/repo/src/my file.rs"}],"cwd":"/repo","status":"inProgress"}}}), &mut out).unwrap();
        let Event::Tool(call) = &events[0] else {
            panic!()
        };
        assert_eq!(
            call.summary(),
            (crate::tool::ToolAction::Read, "src/my file.rs".into())
        );
        assert_eq!(
            call.presentation().command.as_deref(),
            Some("sed -n '8,20p' 'src/my file.rs'")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&call.input).unwrap()["command"],
            command
        );
        let events = protocol.frame(json!({"method":"item/completed","params":{"item":{"id":"read","type":"commandExecution","status":"failed","aggregatedOutput":"permission denied","exitCode":1}}}), &mut out).unwrap();
        let Event::Tool(call) = &events[0] else {
            panic!()
        };
        assert_eq!(call.summary().0, crate::tool::ToolAction::Read);
        assert_eq!(call.output, "permission denied");
        assert_eq!(call.state, ToolState::Failed);
        assert_eq!(
            serde_json::from_str::<Value>(&call.input).unwrap()["command"],
            command
        );
    }
    #[test]
    fn claude_tool_input_and_result_keep_identity_and_failure() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(json!({"type":"stream_event","event":{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"read-1","name":"Read"}}}), &mut out).unwrap();
        p.frame(json!({"type":"stream_event","event":{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"src/main.rs\"}"}}}), &mut out).unwrap();
        let input = p.tools["read-1"].summary();
        assert_eq!(input, (crate::tool::ToolAction::Read, "src/main.rs".into()));
        p.frame(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"read-1","name":"Read","input":{"file_path":"src/main.rs"}}]}}), &mut out).unwrap();
        let events = p.frame(json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"read-1","is_error":true,"content":[{"type":"text","text":"File missing"}]}]}}), &mut out).unwrap();
        assert!(
            matches!(&events[0], Event::Tool(t) if t.id == "read-1" && t.state == ToolState::Failed && t.output == "File missing")
        );
        assert_eq!(p.tools.len(), 1);
    }
    #[test]
    fn claude_partial_tool_input_waits_until_it_parses() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"sh","name":"Bash"}}}), &mut out).unwrap();
        let events = p.frame(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\": \"git status"}}}), &mut out).unwrap();
        assert!(events.is_empty());
        assert_eq!(p.tools["sh"].input, "");
        let events = p.frame(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":" --short\"}"}}}), &mut out).unwrap();
        let Event::Tool(call) = &events[0] else {
            panic!()
        };
        assert_eq!(call.input, r#"{"command": "git status --short"}"#);
    }
    #[test]
    fn claude_text_blocks_around_a_tool_are_shown_once() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        let mut shown = String::new();
        let delta = |index: u64, text: &str| json!({"type":"stream_event","event":{"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}});
        let block = |content: Value| json!({"type":"assistant","message":{"content":[content]}});
        for frame in [
            json!({"type":"stream_event","event":{"type":"message_start"}}),
            delta(0, "Looking."),
            block(json!({"type":"text","text":"Looking."})),
            block(json!({"type":"tool_use","id":"t","name":"Read","input":{}})),
            delta(2, "Found it."),
            block(json!({"type":"text","text":"Found it."})),
        ] {
            for event in p.frame(frame, &mut out).unwrap() {
                if let Event::Text(text) = event {
                    shown.push_str(&text);
                }
            }
        }
        assert_eq!(shown, "Looking.Found it.");
    }
    fn shown_text(p: &mut Protocol, frames: impl IntoIterator<Item = Value>) -> String {
        let mut out = Vec::new();
        let mut shown = String::new();
        for frame in frames {
            for event in p.frame(frame, &mut out).unwrap() {
                if let Event::Text(text) = event {
                    shown.push_str(&text);
                }
            }
        }
        shown
    }
    fn long_answer() -> (String, Vec<String>) {
        let answer = "A paragraph of the streamed answer, é漢字🙂.\n".repeat(200);
        let chars: Vec<char> = answer.chars().collect();
        let pieces = chars.chunks(7).map(|c| c.iter().collect()).collect();
        (answer, pieces)
    }
    #[test]
    fn codex_resent_and_lagging_snapshots_of_a_long_answer_add_only_new_text() {
        let (answer, pieces) = long_answer();
        let completed = |id: &str, text: &str| json!({"method":"item/completed","params":{"item":{"type":"agentMessage","id":id,"text":text}}});
        let mut p = protocol(Kind::Codex);
        let shown = shown_text(
            &mut p,
            pieces
                .iter()
                .map(|delta| json!({"method":"item/agentMessage/delta","params":{"itemId":"a","delta":delta}}))
                .chain([
                    completed("a", answer.trim_end()),
                    completed("a", &answer[..answer.floor_char_boundary(answer.len() - 40)]),
                    completed("a", &answer),
                    completed("a", &format!("{answer}Done.")),
                    completed("b", "Next."),
                ]),
        );
        assert_eq!(shown, format!("{answer}Done.Next."));
        assert!(p.shown["a"].kept_bytes() <= 4096);
    }
    #[test]
    fn claude_long_blocks_resent_by_frames_are_shown_once() {
        let (answer, pieces) = long_answer();
        let delta = |index: u64, text: &str| json!({"type":"stream_event","event":{"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}});
        let block = |content: Value| json!({"type":"assistant","message":{"content":[content]}});
        let text = |text: &str| json!({"type":"text","text":text});
        let mut p = protocol(Kind::Claude);
        let shown = shown_text(
            &mut p,
            [json!({"type":"stream_event","event":{"type":"message_start"}})]
                .into_iter()
                .chain(pieces.iter().map(|piece| delta(0, piece)))
                .chain([
                    block(text(&answer)),
                    block(json!({"type":"tool_use","id":"t","name":"Read","input":{}})),
                    delta(2, "Found it."),
                    block(text("Found it.")),
                    json!({"type":"assistant","message":{"content":[text(&answer), text("Found it."), text("Done.")]}}),
                    block(text("Done.")),
                ]),
        );
        assert_eq!(shown, format!("{answer}Found it.Done."));
    }
    #[test]
    fn claude_an_unstreamed_block_inside_an_earlier_one_is_still_shown() {
        let block = |text: &str| json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}});
        let mut p = protocol(Kind::Claude);
        let shown = shown_text(
            &mut p,
            [
                block("Run the tests again."),
                block("tests"),
                block("Run the tests again."),
            ],
        );
        assert_eq!(shown, "Run the tests again.tests");
    }
    #[test]
    fn pi_message_end_after_a_long_stream_adds_only_its_new_text() {
        let (answer, pieces) = long_answer();
        let end = json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":format!("{answer}!")}]}});
        let mut p = protocol(Kind::Pi);
        let shown = shown_text(
            &mut p,
            [json!({"type":"message_start","message":{"role":"assistant"}})]
                .into_iter()
                .chain(pieces.iter().map(|delta| json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":delta}})))
                .chain([end.clone(), end]),
        );
        assert_eq!(shown, format!("{answer}!"));
    }
    #[test]
    fn acp_whole_messages_append_and_a_resent_message_adds_nothing() {
        let (answer, pieces) = long_answer();
        let mut p = protocol(Kind::Cursor);
        let mut events = Vec::new();
        p.text("acp-0", "First answer. ", true, &mut events);
        p.text("acp-0", "OK", true, &mut events);
        for piece in &pieces {
            p.text("acp-1", piece, false, &mut events);
        }
        p.text("acp-1", &answer, true, &mut events);
        let shown: String = events
            .into_iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(shown, format!("First answer. OK{answer}"));
    }
    #[test]
    fn the_trace_switch_needs_the_trace_feature() {
        const PROBE: &str = "MONOCODE_TRACE_PROBE";
        if std::env::var_os(PROBE).is_some() {
            assert_eq!(tracing(), cfg!(feature = "trace"));
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "provider::tests::the_trace_switch_needs_the_trace_feature",
            ])
            .env("MONOCODE_NATIVE_TRACE", "1")
            .env(PROBE, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
}

#[cfg(all(test, unix))]
mod process_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn fixture(script: &str) -> (tempfile::TempDir, Request) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("provider");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let request = Request {
            owner: None,
            kind: Kind::Codex,
            binary: path,
            cwd: tmp.path().into(),
            prompt: "hello".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        (tmp, request)
    }
    #[test]
    fn a_quiet_turn_hands_the_consumer_no_empty_batches() {
        let (_tmp, mut request) = fixture(
            r#"#!/usr/bin/env python3
import json,sys,time
def send(v): print(json.dumps(v),flush=True)
for line in sys.stdin:
    v=json.loads(line)
    if v.get('id')==1: send({'id':1,'result':{}})
    elif v.get('id')==2: send({'id':2,'result':{'thread':{'id':'thread'}}})
    elif v.get('id')==3:
        send({'id':3,'result':{'turn':{'id':'turn'}}})
        time.sleep(0.5)
        send({'method':'turn/completed','params':{'turn':{'id':'turn','status':'completed'}}})
"#,
        );
        let bridge = crate::visual_bridge::Server::start(9_001).unwrap();
        request.turn.environment = bridge.environment(std::path::Path::new("/test/monocode"));
        let mut empty = 0;
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            empty += usize::from(events.is_empty());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            empty, 0,
            "a configured bridge with nothing queued is not polled through the consumer"
        );
    }
    fn alive(pid: i32) -> bool {
        // A killed child that nobody waited for is still a zombie and answers.
        unsafe { libc::kill(pid, 0) == 0 }
    }
    fn wait_until_gone(pid: i32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        !alive(pid)
    }
    #[test]
    fn cancellation_reaps_the_child_and_its_descendant() {
        // The provider gets a grace period before it is killed, so every kind
        // is stopped first and the processes are checked together after.
        let mut left = Vec::new();
        for kind in Kind::ALL {
            let (tmp, mut request) = fixture(
                "#!/bin/sh\nsleep 30 &\nprintf '%s' $$ > pids.tmp\nprintf ' %s' $! >> pids.tmp\nmv pids.tmp pids\nwait\n",
            );
            request.kind = kind;
            request.settings.access = AccessMode::ReadOnly;
            let pids = request.cwd.join("pids");
            let cancel = Arc::new(AtomicBool::new(false));
            let (done, result) = mpsc::channel();
            let stop = cancel.clone();
            thread::spawn(move || {
                let _ = done.send(run(request, stop, |_| Ok(())));
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while !pids.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let written = std::fs::read_to_string(&pids)
                .unwrap_or_else(|_| panic!("{} fixture did not start", kind.label()));
            cancel.store(true, Ordering::Relaxed);
            let outcome = result
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| {
                    panic!("{} cancellation waited on provider output", kind.label())
                });
            assert_eq!(outcome.unwrap_err(), "Stopped");
            for pid in written.split(' ') {
                left.push((kind, pid.parse::<i32>().unwrap()));
            }
            drop(tmp);
        }
        for (kind, pid) in left {
            assert!(
                wait_until_gone(pid),
                "{} left process {pid} running after cancellation",
                kind.label()
            );
        }
    }
    #[test]
    fn perf_replay_streams_a_whole_claude_turn() {
        // scripts/perf/fake-claude-stream.py stands in for `claude` when
        // profiling; it has to keep speaking the protocol this parser reads.
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/perf/fake-claude-stream.py");
        let tmp = tempfile::tempdir().unwrap();
        let mut request = Request {
            owner: None,
            kind: Kind::Claude,
            binary: script,
            cwd: tmp.path().into(),
            prompt: "stream".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        request
            .turn
            .environment
            .insert("REPLAY_SECONDS".into(), "0.4".into());
        request
            .turn
            .environment
            .insert("REPLAY_INTERVAL_MS".into(), "10".into());
        let (mut text, mut done) = (String::new(), false);
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                match event {
                    Event::Text(t) => text.push_str(&t),
                    Event::Done => done = true,
                    _ => {}
                }
            }
            Ok(())
        })
        .unwrap();
        assert!(done, "the replay's result must end the turn");
        assert_eq!(text.chars().count(), 40 * 16);
        assert!(text.starts_with("## Step 1: tighten the frame loop"));
    }
    #[test]
    fn crash_preserves_coalesced_partial_text() {
        // Read initialization before exiting so startup cannot race a closed stdin.
        let (_tmp, request) = fixture(
            "#!/bin/sh\nIFS= read -r init\nprintf '%s\\n' '{\"method\":\"item/agentMessage/delta\",\"params\":{\"itemId\":\"a\",\"delta\":\"partial\"}}'\n",
        );
        let mut text = String::new();
        let result = run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                if let Event::Text(t) = event {
                    text.push_str(&t);
                }
            }
            Ok(())
        });
        assert!(result.unwrap_err().contains("exited"));
        assert_eq!(text, "partial");
    }
    #[test]
    fn large_history_and_tool_frames_complete_the_turn() {
        let (_tmp, mut request) = fixture(
            r#"#!/usr/bin/env python3
import json, sys
payload = 'x' * (3 * 1024 * 1024) + 'end'
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    value = json.loads(line)
    if value.get('id') == 1:
        send({'id': 1, 'result': {}})
    elif value.get('id') == 2:
        assert value['method'] == 'thread/resume'
        send({'id': 2, 'result': {'thread': {'id': 'large-thread', 'turns': [
            {'items': [{'id': 'history', 'type': 'agentMessage', 'text': payload}]}
        ]}}})
    elif value.get('id') == 3:
        send({'method': 'item/started', 'params': {'item': {
            'id': 'large-tool', 'type': 'commandExecution', 'command': 'large output', 'status': 'inProgress'
        }}})
        send({'method': 'item/completed', 'params': {'item': {
            'id': 'large-tool', 'type': 'commandExecution', 'status': 'completed', 'aggregatedOutput': payload
        }}})
        send({'method': 'item/agentMessage/delta', 'params': {'itemId': 'answer', 'delta': 'Complete'}})
        send({'method': 'turn/completed', 'params': {'turn': {'status': 'completed'}}})
"#,
        );
        request.provider_id = Some("large-thread".into());
        let mut text = String::new();
        let mut output = String::new();
        let mut done = false;
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                match event {
                    Event::Text(delta) => text.push_str(&delta),
                    Event::Tool(tool)
                        if tool.id == "large-tool" && tool.state == ToolState::Completed =>
                    {
                        output = tool.output.into_string();
                    }
                    Event::Done => done = true,
                    _ => {}
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(text, "Complete");
        assert!(output.ends_with("end"));
        assert!(done);
    }

    #[test]
    fn malformed_provider_json_fails() {
        // Exercise JSON parsing after startup, rather than a broken initialization pipe.
        let (_tmp, request) = fixture("#!/bin/sh\nIFS= read -r init\nprintf '{invalid json\\n'\n");
        let error = run(request, Arc::new(AtomicBool::new(false)), |_| Ok(())).unwrap_err();
        assert!(error.starts_with("Invalid provider JSON:"), "{error}");
    }

    #[test]
    fn claude_startup_failure_does_not_emit_poisoned_session_id_and_drains_stderr() {
        // Close stdout before writing stderr to exercise the stderr drain race.
        let (_tmp, mut request) = fixture(
            r#"#!/usr/bin/env python3
import os, sys, time
sys.stdout.close()
os.close(1)
time.sleep(0.03)
sys.stderr.write("Claude startup exploded\n")
sys.stderr.flush()
sys.exit(1)
"#,
        );
        request.kind = Kind::Claude;
        request.provider_id = None;
        let mut session_ids = Vec::new();
        let error = run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                if let Event::SessionId(id) = event {
                    session_ids.push(id);
                }
            }
            Ok(())
        })
        .unwrap_err();
        assert!(
            session_ids.is_empty(),
            "startup failure must not persist an uninitialized session id: {session_ids:?}"
        );
        assert!(
            error.contains("Claude startup exploded"),
            "stderr must be drained before failing: {error}"
        );
    }

    #[test]
    fn claude_missing_resume_session_recovers_once_as_fresh_conversation() {
        let (_tmp, mut request) = fixture(
            r#"#!/usr/bin/env python3
import json, pathlib, sys
log = pathlib.Path(sys.argv[0]).with_suffix('.log')
with log.open('a') as f:
    f.write(json.dumps(sys.argv[1:]) + '\n')
if '--resume' in sys.argv:
    sys.stderr.write("No conversation found with session ID: dead-session\n")
    sys.stderr.flush()
    sys.exit(1)
session_id = sys.argv[sys.argv.index('--session-id') + 1]
for line in sys.stdin:
    frame = json.loads(line)
    if frame.get('type') == 'control_request' and frame.get('request', {}).get('subtype') == 'initialize':
        print(json.dumps({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': frame['request_id']}}), flush=True)
    elif frame.get('type') == 'user':
        print(json.dumps({'type': 'assistant', 'session_id': session_id, 'message': {'content': [{'type': 'text', 'text': 'Recovered!'}]}}), flush=True)
        print(json.dumps({'type': 'result', 'subtype': 'success', 'num_turns': 1, 'session_id': session_id, 'result': 'Recovered!'}), flush=True)
        break
"#,
        );
        request.kind = Kind::Claude;
        request.provider_id = Some("dead-session".into());
        let log_path = request.binary.with_extension("log");
        let mut session_ids = Vec::new();
        let mut text = String::new();
        let mut done = false;
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                match event {
                    Event::SessionId(id) => session_ids.push(id),
                    Event::Text(delta) => text.push_str(&delta),
                    Event::Done => done = true,
                    _ => {}
                }
            }
            Ok(())
        })
        .unwrap();
        assert!(done);
        assert_eq!(text, "Recovered!");
        assert!(!session_ids.is_empty());
        assert!(session_ids.iter().all(|id| id != "dead-session"));
        let invocations: Vec<Vec<String>> = std::fs::read_to_string(log_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(invocations.len(), 2);
        assert!(invocations[0].iter().any(|arg| arg == "--resume"));
        assert!(!invocations[1].iter().any(|arg| arg == "--resume"));
        assert!(invocations[1].iter().any(|arg| arg == "--session-id"));
    }

    #[test]
    fn claude_init_error_control_response_fails_without_sending_prompt() {
        let mut p = Protocol::new(Request {
            owner: None,
            kind: Kind::Claude,
            binary: "unused".into(),
            cwd: "/tmp".into(),
            prompt: "Hello".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        });
        let mut out = Vec::new();
        let err = p
            .frame(
                json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "error",
                        "request_id": "native-init",
                        "error": "auth expired"
                    }
                }),
                &mut out,
            )
            .unwrap_err();
        assert_eq!(err, "auth expired");
        assert!(out.is_empty(), "must not send prompt on init error");
        assert!(!p.initialized);
    }

    #[test]
    fn claude_cancel_during_init_wait_does_not_write_prompt() {
        let (_tmp, mut request) = fixture(
            r#"#!/usr/bin/env python3
import json, pathlib, sys, time
log = pathlib.Path(sys.argv[0]).with_suffix('.frames')
for line in sys.stdin:
    frame = json.loads(line)
    with log.open('a') as f:
        f.write(json.dumps(frame) + '\n')
    if frame.get('type') == 'control_request' and frame.get('request', {}).get('subtype') == 'initialize':
        time.sleep(0.15)
        print(json.dumps({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': frame['request_id']}}), flush=True)
    elif frame.get('type') == 'control_request' and frame.get('request', {}).get('subtype') == 'interrupt':
        break
"#,
        );
        request.kind = Kind::Claude;
        let log_path = request.binary.with_extension("frames");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let err = run(request, cancel, |_| Ok(())).unwrap_err();
        trigger.join().unwrap();
        assert_eq!(err, STOPPED);
        let frames: Vec<Value> = std::fs::read_to_string(log_path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            !frames.iter().any(|frame| frame["type"] == "user"),
            "cancelled turn must never write user prompt: {frames:?}"
        );
    }

    #[test]
    fn claude_warm_reuse_drains_stale_buffered_result_before_next_turn() {
        parked::configure(4);
        let (_tmp, mut request) = fixture(
            r#"#!/usr/bin/env python3
import json, sys, time
turn = 0
for line in sys.stdin:
    frame = json.loads(line)
    if frame.get('type') == 'control_request' and frame.get('request', {}).get('subtype') == 'initialize':
        print(json.dumps({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': frame['request_id']}}), flush=True)
    elif frame.get('type') == 'user':
        turn += 1
        if turn == 1:
            print(json.dumps({'type': 'assistant', 'session_id': 'warm-sess', 'message': {'content': [{'type': 'text', 'text': 'First'}]}}), flush=True)
            print(json.dumps({'type': 'result', 'subtype': 'success', 'num_turns': 1, 'session_id': 'warm-sess', 'result': 'First'}), flush=True)
            # Emit a stale stray result right after the turn finishes so it sits
            # buffered in wire.rx while parked.
            print(json.dumps({'type': 'result', 'subtype': 'success', 'num_turns': 1, 'session_id': 'warm-sess', 'result': 'Stale'}), flush=True)
        else:
            print(json.dumps({'type': 'assistant', 'session_id': 'warm-sess', 'message': {'content': [{'type': 'text', 'text': 'Second'}]}}), flush=True)
            print(json.dumps({'type': 'result', 'subtype': 'success', 'num_turns': 1, 'session_id': 'warm-sess', 'result': 'Second'}), flush=True)
            break
"#,
        );
        request.kind = Kind::Claude;
        request.provider_id = Some("warm-sess".into());

        let mut first_text = String::new();
        run(
            request.clone(),
            Arc::new(AtomicBool::new(false)),
            |events| {
                for event in events {
                    if let Event::Text(delta) = event {
                        first_text.push_str(&delta);
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(first_text, "First");

        // Give the stdout reader thread a moment to buffer the stale result.
        thread::sleep(Duration::from_millis(50));

        let mut second_text = String::new();
        run(request, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                if let Event::Text(delta) = event {
                    second_text.push_str(&delta);
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(second_text, "Second");
    }

    #[test]
    fn interactive_text_only_turns_do_not_enforce_background_text_deadline() {
        let (_tmp, mut request) = fixture(
            r#"#!/usr/bin/env python3
import json, sys, time
for line in sys.stdin:
    frame = json.loads(line)
    if frame.get('type') == 'control_request' and frame.get('request', {}).get('subtype') == 'initialize':
        print(json.dumps({'type': 'control_response', 'response': {'subtype': 'success', 'request_id': frame['request_id']}}), flush=True)
    elif frame.get('type') == 'user':
        time.sleep(0.25)
        print(json.dumps({'type': 'assistant', 'session_id': 'btw-sess', 'message': {'content': [{'type': 'text', 'text': 'Thoughtful answer'}]}}), flush=True)
        print(json.dumps({'type': 'result', 'subtype': 'success', 'num_turns': 1, 'session_id': 'btw-sess', 'result': 'Thoughtful answer'}), flush=True)
        break
"#,
        );
        request.kind = Kind::Claude;

        // With a deadline (background text chore), a slow response times out.
        let mut bounded = request.clone();
        bounded.turn = TurnRequest {
            text_only: true,
            text_deadline: Some(Duration::from_millis(80)),
            ..Default::default()
        };
        let err = run(bounded, Arc::new(AtomicBool::new(false)), |_| Ok(())).unwrap_err();
        assert_eq!(err, "Background text request timed out");

        // Without a deadline (interactive /btw), the same text_only turn completes.
        let mut interactive = request;
        interactive.turn = TurnRequest {
            text_only: true,
            text_deadline: None,
            ..Default::default()
        };
        let mut answer = String::new();
        run(interactive, Arc::new(AtomicBool::new(false)), |events| {
            for event in events {
                if let Event::Text(delta) = event {
                    answer.push_str(&delta);
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(answer, "Thoughtful answer");

        // Verify the 45s default deadline behavior directly.
        let background = TurnRequest {
            text_only: true,
            text_deadline: Some(deadlines::TEXT_ONLY),
            ..Default::default()
        };
        assert!(!text_deadline_exceeded(
            &background,
            deadlines::TEXT_ONLY - Duration::from_secs(1)
        ));
        assert!(text_deadline_exceeded(&background, deadlines::TEXT_ONLY));
        let unbounded = TurnRequest {
            text_only: true,
            text_deadline: None,
            ..Default::default()
        };
        assert!(!text_deadline_exceeded(
            &unbounded,
            deadlines::TEXT_ONLY + Duration::from_secs(60)
        ));
    }
}
