//! Every provider deadline, so they can be reviewed side by side. A deadline
//! bounds one handshake, configuration or probe request; a turn itself (a
//! prompt request, or the drain that follows it) never has one, so only the
//! provider or the user's Stop ends it.
use super::acp::Stage;
use super::*;

/// A background text job (a title, a commit message) gives up after this.
pub(super) const TEXT_ONLY: Duration = Duration::from_secs(45);
pub(super) const COMMAND_DISCOVERY: Duration = Duration::from_secs(45);
/// Older Claude CLIs never acknowledge `initialize`; the prompt is sent after
/// this anyway.
pub(super) const CLAUDE_INITIALIZE: Duration = Duration::from_secs(8);
/// After a background task reports, Claude wakes itself to continue the
/// yielded turn. Its first frame follows within tens of milliseconds, but a
/// busy machine or a slow session load can delay it, and a turn closed early
/// loses that query, so the window errs long: it only costs time when no
/// wake comes.
pub(super) const CLAUDE_SELF_WAKE: Duration = Duration::from_secs(15);
pub(super) const ACP_BACKGROUND_POLL: Duration = Duration::from_millis(500);
/// An OpenCode helper command, the server's startup and the event stream's
/// connection each get this long.
pub(super) const OPENCODE_STARTUP: Duration = Duration::from_secs(30);
/// How often the OpenCode event reader looks up from a quiet stream to see
/// whether the turn has stopped.
pub(super) const OPENCODE_STREAM_POLL: Duration = Duration::from_secs(3);
pub(super) const OPENCODE_COMPACTION: Duration = Duration::from_secs(30 * 60);
/// Pi keeps adding models while its providers load; the catalog probe keeps
/// what it has after this, and fails only if it has nothing.
pub(super) const PI_MODEL_CATALOG: Duration = Duration::from_secs(45);
/// Devin's catalog probe asks each model for its thought levels until this
/// budget runs out.
pub(super) const DEVIN_THOUGHT_PROBES: Duration = Duration::from_secs(20);

/// A model catalog probe gives up after this; Antigravity's has no limit.
pub(super) fn model_discovery(kind: Kind) -> Option<Duration> {
    let seconds = match kind {
        Kind::Cursor | Kind::Grok => 15,
        Kind::Hermes => 30,
        Kind::Pi | Kind::Omp => 45,
        Kind::Antigravity => return None,
        _ => 60,
    };
    Some(Duration::from_secs(seconds))
}

/// How long a follow-up may wait for the provider to accept it. Codex's
/// JSON-RPC steer request deliberately waits without one.
pub(super) fn steer_acknowledgement(kind: Kind) -> Option<Duration> {
    match kind {
        Kind::Pi | Kind::Omp => Some(Duration::from_secs(15)),
        Kind::Hermes => Some(Duration::from_secs(20)),
        _ => None,
    }
}

/// One ACP request at `stage`. Devin's browser sign-in waits for the user.
pub(super) fn acp_request(
    kind: Kind,
    stage: Stage,
    probe: bool,
    api_key: bool,
) -> Option<Duration> {
    let seconds = if probe {
        match (kind, stage) {
            (Kind::Devin, Stage::ThoughtProbe) => 5,
            (Kind::Cursor | Kind::Grok | Kind::Antigravity, _) => 12,
            (Kind::Hermes, _) => 20,
            (Kind::Devin, _) => 30,
            _ => return None,
        }
    } else {
        match (kind, stage) {
            (Kind::Cursor, _) => return None,
            (Kind::Grok | Kind::Fx | Kind::Antigravity, Stage::Initialize) => 12,
            (Kind::Hermes | Kind::Devin, Stage::Initialize) => 20,
            (Kind::Grok, Stage::Authenticate) => 15,
            (Kind::Devin, Stage::Authenticate) if api_key => 20,
            (Kind::Devin, Stage::Authenticate) => 300,
            (_, Stage::New | Stage::Load | Stage::Resume) => 45,
            (Kind::Grok | Kind::Fx | Kind::Antigravity, Stage::Configure) => 15,
            (Kind::Hermes | Kind::Devin, Stage::Configure) => 20,
            (Kind::Devin, Stage::ThoughtProbe) => 5,
            (Kind::Devin, Stage::DeleteProbe) => 30,
            _ => return None,
        }
    };
    Some(Duration::from_secs(seconds))
}

/// One Pi or omp RPC, by its request id. omp runs a prompt to completion
/// before it answers, so that prompt has no deadline; Pi acknowledges it at
/// once.
pub(super) fn pi_request(kind: Kind, id: &str) -> Option<Duration> {
    let seconds = match id {
        "native-stats" => 4,
        "native-abort" => 5,
        "native-state" | "native-models" => 45,
        "native-compact" => 30 * 60,
        "native-prompt" if kind == Kind::Omp => return None,
        _ => 15,
    };
    Some(Duration::from_secs(seconds))
}

/// One rewind RPC. A Codex thread can take a while to load from its store.
pub(super) fn rewind_request(kind: Kind, method: &str) -> Duration {
    Duration::from_secs(match (kind.is_pi(), method) {
        (true, "get_state") => 45,
        (true, _) => 15,
        (false, _) => 45,
    })
}
