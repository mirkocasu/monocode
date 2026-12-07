//! Sidecar keys that belong to one session. `Store::delete` removes every key
//! listed here, so a new per-session key is added here, never spelled by hand.

pub const AGENT: &str = "agent:";
pub const FOLLOW_UP: &str = "follow-up:";
pub const IN_FLIGHT: &str = "in-flight:";
pub const REMOTE_AGENT: &str = "remote-agent:";
pub const STARTED_BY: &str = "started-by:";
pub const ORCHESTRATION: &str = "orchestration:";
pub const EDIT_RECOVERY: &str = "edit-recovery:";
pub const MONO_CONTEXT: &str = "mono-context:";
/// A body a Mono wrote; one row per Mono and document, kept out of the roster.
pub const MONO_DOCUMENT: &str = "mono-document:";
/// Counts the writes that changed a Mono session's cards, launches or visuals.
pub const WORK_STAMP: &str = "mono-work-stamp:";
pub const APP_RECEIPT: &str = "mono-app-receipt:";
pub const OPERATOR_RECEIPT: &str = "operator-app-receipt:";
pub const APP_LAUNCH: &str = "operator-app-launch:";
pub const SIDE_QUESTIONS: &str = "btw:";
pub const VISUAL_DISCOVERY: &str = "visual-discovery:";
pub const CONTRIBUTIONS_SCANNED: &str = crate::contributions::SCANNED;
pub const LEGACY_CONTRIBUTIONS_SCANNED: &str = "contributions-scanned:";
pub const SESSION_EDITS: &str = "session-edits:";
pub const COMPOSER_DRAFT: &str = "composer-draft:";
pub const CACHE_TTL: &str = "cache-ttl:";

/// Each is `<prefix><session>` alone, or `<prefix><session>:<rest>`.
pub(super) const OWNED: [&str; 19] = [
    AGENT,
    FOLLOW_UP,
    IN_FLIGHT,
    REMOTE_AGENT,
    STARTED_BY,
    ORCHESTRATION,
    EDIT_RECOVERY,
    MONO_CONTEXT,
    APP_RECEIPT,
    OPERATOR_RECEIPT,
    APP_LAUNCH,
    SIDE_QUESTIONS,
    VISUAL_DISCOVERY,
    CONTRIBUTIONS_SCANNED,
    LEGACY_CONTRIBUTIONS_SCANNED,
    WORK_STAMP,
    SESSION_EDITS,
    COMPOSER_DRAFT,
    CACHE_TTL,
];

pub fn agent(session: i64) -> String {
    format!("{AGENT}{session}")
}
pub fn follow_up(session: i64) -> String {
    format!("{FOLLOW_UP}{session}")
}
pub fn in_flight(session: i64) -> String {
    format!("{IN_FLIGHT}{session}")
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
/// `<count>:<fingerprint of the work blocks last written>`.
pub fn work_stamp(session: i64) -> String {
    format!("{WORK_STAMP}{session}")
}
pub fn mono_context(session: i64) -> String {
    format!("{MONO_CONTEXT}{session}")
}
pub fn mono_document(mono: &str, id: &str) -> String {
    format!("{MONO_DOCUMENT}{mono}:{id}")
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
pub fn side_questions(session: i64) -> String {
    format!("{SIDE_QUESTIONS}{session}")
}
pub fn composer_draft(session: i64) -> String {
    format!("{COMPOSER_DRAFT}{session}")
}
pub fn cache_ttl(session: i64) -> String {
    format!("{CACHE_TTL}{session}")
}
/// The provider session a visual discovery last ran for, per provider and account.
pub fn visual_discovery(session: i64, provider: &str, account: &str) -> String {
    format!("{VISUAL_DISCOVERY}{session}:{provider}:{account}")
}
/// The files the session's edit tools changed, as a JSON list.
pub fn session_edits(session: i64) -> String {
    format!("{SESSION_EDITS}{session}")
}
/// Marks a session whose saved history was already scanned for contributions.
pub fn contributions_scanned(session: i64) -> String {
    format!("{CONTRIBUTIONS_SCANNED}{session}")
}
