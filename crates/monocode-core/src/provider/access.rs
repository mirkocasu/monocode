//! The access and plan policy: how each access mode is expressed to the CLIs
//! that take one at launch, and which requests are answered without asking.
use super::{CodexApproval, Kind};
use crate::agent::{AccessMode, Decision, Settings};
use serde_json::{json, Value};

/// A turn that only plans, through the plan toggle or read-only access.
pub(super) fn planning(settings: &Settings) -> bool {
    settings.plan || settings.access == AccessMode::ReadOnly
}

/// A permission request, in the words its provider uses for it.
pub(super) enum Asked<'a> {
    /// A Codex app-server or Claude Code approval.
    Native(Option<CodexApproval>),
    /// A confirmation form an MCP server asked Codex for.
    CodexMcp,
    /// An ACP `session/request_permission`, by its tool kind.
    Acp { tool: Option<&'a str>, probe: bool },
    /// An OpenCode permission, by its action name.
    OpenCode { action: &'a str, interactive: bool },
}

/// The answer `asked` gets without the user, or None to ask them. Providers
/// differ in what planning may still do: Codex and Claude deny everything,
/// ACP allows its read and search tools, OpenCode actions that only read.
pub(super) fn decide(kind: Kind, settings: &Settings, asked: Asked) -> Option<Decision> {
    let access = settings.access;
    let planning = planning(settings);
    match asked {
        Asked::Native(codex) => {
            let file_change = codex.is_some_and(CodexApproval::changes_files);
            let permissions = codex == Some(CodexApproval::Permissions);
            if planning {
                Some(Decision::Deny)
            } else if access == AccessMode::FullAccess
                || (kind == Kind::Codex && access == AccessMode::AutoAcceptEdits && file_change)
                || (kind == Kind::Codex
                    && permissions
                    && matches!(access, AccessMode::Auto | AccessMode::AutoAcceptEdits))
            {
                Some(Decision::Allow)
            } else {
                None
            }
        }
        Asked::CodexMcp => {
            (!settings.plan && access == AccessMode::FullAccess).then_some(Decision::Allow)
        }
        Asked::Acp { tool, probe } => {
            let planning = probe || planning;
            // Auto leaves approvals to the provider's own reviewer (Grok's
            // classifier, Devin's smart mode); whatever it still asks about
            // reaches the user rather than being silently auto-approved.
            let auto = kind == Kind::Fx
                || access == AccessMode::FullAccess
                || (access == AccessMode::AutoAcceptEdits
                    && if kind == Kind::Antigravity {
                        tool == Some("edit")
                    } else {
                        kind != Kind::Devin && !matches!(tool, Some("execute" | "other" | "fetch"))
                    });
            if !planning && !auto {
                None
            } else if (planning && !matches!(tool, Some("read" | "search"))) || probe {
                Some(Decision::Deny)
            } else if kind == Kind::Fx && !planning {
                Some(Decision::Session)
            } else {
                Some(Decision::Allow)
            }
        }
        Asked::OpenCode {
            action,
            interactive,
        } => {
            if !planning && access != AccessMode::FullAccess && interactive {
                return None;
            }
            let action = action.to_lowercase();
            let writing = ["bash", "command", "shell", "edit", "write", "patch"]
                .iter()
                .any(|kind| action.contains(kind));
            let reading = ["read", "grep", "glob", "search", "find"]
                .iter()
                .any(|kind| action.contains(kind));
            let allow = if planning {
                !writing && reading
            } else {
                interactive && access == AccessMode::FullAccess
            };
            Some(if allow {
                Decision::Allow
            } else {
                Decision::Deny
            })
        }
    }
}

/// The access mode as Codex config: approval policy, sandbox, sandbox policy
/// and approvals reviewer.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planning_lets_each_provider_read_only_in_its_own_terms() {
        let settings = Settings {
            plan: true,
            access: AccessMode::FullAccess,
            ..Default::default()
        };
        let decide = |kind, asked| decide(kind, &settings, asked);
        let allowed = |decision: Option<Decision>| matches!(decision, Some(Decision::Allow));
        assert!(!allowed(decide(Kind::Claude, Asked::Native(None))));
        assert!(decide(Kind::Codex, Asked::CodexMcp).is_none());
        let acp = |tool| Asked::Acp { tool, probe: false };
        assert!(allowed(decide(Kind::Cursor, acp(Some("search")))));
        assert!(!allowed(decide(Kind::Cursor, acp(Some("edit")))));
        let opencode = |action| Asked::OpenCode {
            action,
            interactive: true,
        };
        assert!(allowed(decide(Kind::OpenCode, opencode("Grep"))));
        assert!(!allowed(decide(Kind::OpenCode, opencode("bash"))));
    }

    #[test]
    fn acp_auto_mode_never_blindly_approves_grok_cursor_or_hermes() {
        let settings = Settings {
            access: AccessMode::Auto,
            ..Default::default()
        };
        for kind in [Kind::Grok, Kind::Cursor, Kind::Hermes] {
            for tool in [Some("edit"), Some("execute"), Some("read")] {
                assert!(
                    decide(kind, &settings, Asked::Acp { tool, probe: false }).is_none(),
                    "{kind:?} Auto mode must surface {tool:?} approval to user"
                );
            }
        }
    }
}
