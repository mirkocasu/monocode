//! Sidecar keys that belong to one session. `Store::delete` removes every key
//! listed here, so a new per-session key is added here, never spelled by hand.

pub const AGENT: &str = "agent:";
pub const FOLLOW_UP: &str = "follow-up:";
pub const REMOTE_AGENT: &str = "remote-agent:";
pub const STARTED_BY: &str = "started-by:";
pub const ORCHESTRATION: &str = "orchestration:";
pub const EDIT_RECOVERY: &str = "edit-recovery:";
pub const MONO_CONTEXT: &str = "mono-context:";
pub const APP_RECEIPT: &str = "mono-app-receipt:";
pub const OPERATOR_RECEIPT: &str = "operator-app-receipt:";
pub const APP_LAUNCH: &str = "operator-app-launch:";

/// Each is `<prefix><session>` alone, or `<prefix><session>:<request>`.
pub(super) const OWNED: [&str; 10] = [
    AGENT,
    FOLLOW_UP,
    REMOTE_AGENT,
    STARTED_BY,
    ORCHESTRATION,
    EDIT_RECOVERY,
    MONO_CONTEXT,
    APP_RECEIPT,
    OPERATOR_RECEIPT,
    APP_LAUNCH,
];

pub fn agent(session: i64) -> String {
    format!("{AGENT}{session}")
}
pub fn follow_up(session: i64) -> String {
    format!("{FOLLOW_UP}{session}")
}
pub fn remote_agent(session: i64) -> String {
    format!("{REMOTE_AGENT}{session}")
}
pub fn started_by(session: i64) -> String {
    format!("{STARTED_BY}{session}")
}
pub fn orchestration(session: i64) -> String {
    format!("{ORCHESTRATION}{session}")
}
pub fn edit_recovery(session: i64) -> String {
    format!("{EDIT_RECOVERY}{session}")
}
pub fn mono_context(session: i64) -> String {
    format!("{MONO_CONTEXT}{session}")
}
/// The saved result of a Mono's app request, found again by its request id.
pub fn app_receipt(session: i64, request: &str) -> String {
    format!(
        "{APP_RECEIPT}{session}:{}",
        crate::util::ids::content_hash(request)
    )
}
/// The saved result of an operator's app request, found again by its request id.
pub fn operator_receipt(caller: i64, request: &str) -> String {
    format!(
        "{OPERATOR_RECEIPT}{caller}:{}",
        crate::util::ids::content_hash(request)
    )
}
/// The session an operator's app request started, found again by its request id.
pub fn app_launch(caller: i64, request: &str) -> String {
    format!(
        "{APP_LAUNCH}{caller}:{}",
        crate::util::ids::content_hash(request)
    )
}
