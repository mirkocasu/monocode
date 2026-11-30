//! How each access mode is expressed to the CLIs that take one at launch.
use crate::agent::AccessMode;
use serde_json::{json, Value};

/// codexProtocol.ts::runtimeModeToCodexConfig: approval policy, sandbox,
/// sandbox policy and approvals reviewer.
pub(super) fn codex(mode: AccessMode) -> (Value, &'static str, Value, &'static str) {
    match mode {
        AccessMode::ReadOnly => (
            json!("never"),
            "read-only",
            json!({"type":"readOnly"}),
            "user",
        ),
        AccessMode::Supervised => (
            json!("untrusted"),
            "read-only",
            json!({"type":"readOnly"}),
            "user",
        ),
        AccessMode::AutoAcceptEdits => (
            json!("on-request"),
            "workspace-write",
            json!({"type":"workspaceWrite"}),
            "user",
        ),
        AccessMode::Auto => (
            json!("on-request"),
            "workspace-write",
            json!({"type":"workspaceWrite"}),
            "auto_review",
        ),
        AccessMode::FullAccess => (
            json!("on-request"),
            "danger-full-access",
            json!({"type":"dangerFullAccess"}),
            "user",
        ),
    }
}

/// Claude Code's `--permission-mode`.
pub(super) fn claude(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::ReadOnly => "plan",
        AccessMode::Supervised => "default",
        AccessMode::Auto => "auto",
        AccessMode::AutoAcceptEdits => "acceptEdits",
        AccessMode::FullAccess => "bypassPermissions",
    }
}
