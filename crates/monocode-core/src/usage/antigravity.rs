//! Antigravity subscription usage via the official `agy usage --json` CLI
//! command. Never reads OAuth tokens or contacts internal endpoints directly.
use super::{FetchError, QuotaGroup, Snapshot, Window};
use crate::util::run::{Failure, Keep, Run};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const STDOUT_LIMIT: usize = 512 * 1024;
const STDERR_LIMIT: usize = 64 * 1024;

/// Antigravity separates Gemini/Orchestrator quotas from third-party
/// (Claude & GPT) quotas.
pub fn quota_group(model: Option<&str>) -> &'static str {
    let raw = model
        .unwrap_or("")
        .trim()
        .trim_start_matches("antigravity:")
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if raw == "3p"
        || raw.starts_with("claude")
        || raw.starts_with("gpt")
        || raw.starts_with("o1")
        || raw.starts_with("o3")
        || raw.starts_with("o4")
        || raw.starts_with("openai")
        || raw.starts_with("anthropic")
    {
        "3p"
    } else {
        "gemini"
    }
}

pub(super) fn fetch(model: Option<&str>) -> Result<Snapshot, FetchError> {
    let binary = crate::provider::resolve_agy_binary()
        .ok_or_else(|| FetchError::unavailable("Antigravity CLI (agy) not found."))?;
    fetch_with_binary(&binary, model, crate::time::now_ms() as i64)
}

fn fetch_with_binary(binary: &Path, model: Option<&str>, now: i64) -> Result<Snapshot, FetchError> {
    let cwd = crate::util::env::home().unwrap_or_else(|| PathBuf::from("/"));
    let output = Run::gui(binary)
        .args(["usage", "--json"])
        .current_dir(&cwd)
        .stdout(Keep::Head(STDOUT_LIMIT))
        .stderr(Keep::Tail(STDERR_LIMIT))
        .deadline(PROBE_TIMEOUT)
        .supervised()
        .run_blocking()
        .map_err(|failure| match failure {
            Failure::TimedOut => FetchError::failed("Antigravity usage request timed out."),
            failure => FetchError::failed(failure.to_string()),
        })?;
    if output.truncated {
        return Err(FetchError::failed(
            "Antigravity usage output exceeded its limit.",
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let message = first_non_empty(&stderr)
            .or_else(|| first_non_empty(&stdout))
            .unwrap_or("Antigravity usage command failed.");
        return Err(classify_error(message));
    }
    parse_json(&stdout, model, now)
}

fn first_non_empty(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn classify_error(message: &str) -> FetchError {
    let lower = message.to_ascii_lowercase();
    if [
        "not signed in",
        "not authenticated",
        "authentication required",
        "sign in",
        "login",
        "unauthorized",
        "unauthenticated",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        FetchError::not_signed_in("Sign in with agy, then refresh usage.")
    } else {
        FetchError::failed(message)
    }
}

fn extract_json(raw: &str) -> Result<Value, FetchError> {
    let trimmed = raw.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return Ok(value);
    }
    // Fall back to the last complete JSON object line if any status text preceded it.
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if line.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                return Ok(value);
            }
        }
    }
    Err(FetchError::failed(
        "Antigravity usage response was unexpected.",
    ))
}

fn window_minutes(bucket: &Value) -> Option<u64> {
    let kind = bucket["window"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let id = bucket["id"].as_str().unwrap_or("").to_ascii_lowercase();
    match kind.as_str() {
        "5h" | "five_hour" => Some(300),
        "1d" | "24h" | "daily" => Some(1_440),
        "weekly" | "7d" => Some(10_080),
        "monthly" | "30d" => Some(43_200),
        _ if id.ends_with("-5h") => Some(300),
        _ if id.ends_with("-daily") || id.ends_with("-1d") => Some(1_440),
        _ if id.ends_with("-weekly") || id.ends_with("-7d") => Some(10_080),
        _ if id.ends_with("-monthly") || id.ends_with("-30d") => Some(43_200),
        _ => None,
    }
}

fn group_id(name: &str, buckets: &[Value]) -> String {
    for bucket in buckets {
        if let Some(id) = bucket["id"].as_str() {
            let lower = id.to_ascii_lowercase();
            if lower.starts_with("3p-") {
                return "3p".into();
            }
            if lower.starts_with("gemini-") {
                return "gemini".into();
            }
        }
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("claude") || lower.contains("gpt") || lower.contains("3p") {
        "3p".into()
    } else if lower.contains("gemini") {
        "gemini".into()
    } else {
        lower
    }
}

pub(crate) fn parse_json(raw: &str, model: Option<&str>, now: i64) -> Result<Snapshot, FetchError> {
    let value = extract_json(raw)?;
    if let Some(status) = value["status"].as_str() {
        if !status.eq_ignore_ascii_case("SUCCESS") {
            let message = value["error"]
                .as_str()
                .or_else(|| value["response"].as_str())
                .unwrap_or("Antigravity usage request failed.");
            return Err(classify_error(message));
        }
    }
    let raw_groups = value["command"]["data"]["groups"]
        .as_array()
        .ok_or_else(|| {
            FetchError::unavailable("No Antigravity subscription usage available for this account.")
        })?;

    let mut groups = Vec::new();
    for group in raw_groups {
        let label = group["name"].as_str().unwrap_or("").trim();
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        let mut windows = Vec::new();
        for bucket in buckets {
            if bucket["disabled"] == true {
                continue;
            }
            let Some(minutes) = window_minutes(bucket) else {
                continue;
            };
            let Some(remaining) = bucket["remaining_fraction"]
                .as_f64()
                .filter(|v| v.is_finite() && (0. ..=1.).contains(v))
            else {
                continue;
            };
            // `agy` reports Unix epoch (`1970-01-01T00:00:00Z`) for an unused
            // 5-hour bucket; treat non-positive timestamps as having no reset yet.
            let resets_at = super::timestamp(&bucket["reset_time"]).filter(|&at| at > 0);
            if !windows.iter().any(|w: &Window| w.minutes == minutes) {
                windows.push(Window {
                    used_percent: ((1. - remaining) * 100.).clamp(0., 100.),
                    minutes,
                    resets_at,
                });
            }
        }
        if windows.is_empty() {
            continue;
        }
        windows.sort_by_key(|w| w.minutes);
        let id = group_id(label, buckets);
        groups.push(QuotaGroup {
            id,
            label: if label.is_empty() {
                "Antigravity".into()
            } else {
                label.to_owned()
            },
            windows,
        });
    }

    if groups.is_empty() {
        return Err(FetchError::unavailable(
            "No Antigravity subscription usage available for this account.",
        ));
    }

    let active_id = quota_group(model);
    if let Some(pos) = groups.iter().position(|g| g.id == active_id) {
        if pos > 0 {
            let active = groups.remove(pos);
            groups.insert(0, active);
        }
    }
    let windows = groups[0].windows.clone();
    Ok(Snapshot {
        windows,
        groups,
        updated_at: now,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_USAGE_JSON: &str = r#"{
        "conversation_id": "",
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "window": "weekly",
                                "remaining_fraction": 0.59,
                                "reset_time": "2026-12-12T22:15:38Z"
                            },
                            {
                                "id": "gemini-5h",
                                "window": "5h",
                                "remaining_fraction": 0.97,
                                "reset_time": "2026-12-06T14:54:56Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "window": "weekly",
                                "remaining_fraction": 0.61,
                                "reset_time": "2026-12-09T13:42:04Z"
                            },
                            {
                                "id": "3p-5h",
                                "window": "5h",
                                "remaining_fraction": 1,
                                "reset_time": "1970-01-01T00:00:00Z"
                            }
                        ]
                    }
                ]
            }
        }
    }"#;

    #[test]
    fn parses_antigravity_usage_json_for_gemini_and_3p_models() {
        let now = 1_796_550_000_000;
        let gemini = parse_json(SAMPLE_USAGE_JSON, Some("gemini-4-neon-high"), now).unwrap();
        assert_eq!(gemini.groups.len(), 2);
        assert_eq!(gemini.groups[0].id, "gemini");
        assert_eq!(gemini.groups[1].id, "3p");
        // Windows are sorted shortest first (5h then weekly), matching Claude & Codex.
        assert_eq!(gemini.windows.len(), 2);
        assert_eq!(gemini.windows[0].minutes, 300);
        assert!((gemini.windows[0].used_percent - 3.0).abs() < 1e-6);
        assert!(gemini.windows[0].resets_at.is_some());
        assert_eq!(gemini.windows[1].minutes, 10_080);
        assert!((gemini.windows[1].used_percent - 41.0).abs() < 1e-6);

        // Switching to a Claude model (or `accounts::Key::model()`'s `"3p/"`) promotes 3p.
        let claude = parse_json(SAMPLE_USAGE_JSON, Some("claude-opus-5-5-high"), now).unwrap();
        assert_eq!(claude.groups[0].id, "3p");
        assert_eq!(claude.windows[0].minutes, 300);
        assert!((claude.windows[0].used_percent - 0.0).abs() < 1e-6);
        // Unix epoch reset_time means unused bucket -> None, not "Resets now".
        assert_eq!(claude.windows[0].resets_at, None);
        assert_eq!(claude.windows[1].minutes, 10_080);
        assert!((claude.windows[1].used_percent - 39.0).abs() < 1e-6);

        let scoped = parse_json(SAMPLE_USAGE_JSON, Some("3p/"), now).unwrap();
        assert_eq!(scoped.groups[0].id, "3p");
        assert_eq!(scoped.windows, claude.windows);
    }

    #[test]
    fn quota_group_classifies_antigravity_models_and_scope_keys() {
        assert_eq!(quota_group(None), "gemini");
        assert_eq!(quota_group(Some("gemini-4-hydrogen-high")), "gemini");
        assert_eq!(quota_group(Some("gemini-pro-orchestrator-neon")), "gemini");
        assert_eq!(quota_group(Some("gemini/")), "gemini");
        assert_eq!(quota_group(Some("claude-opus-5-5-high")), "3p");
        assert_eq!(
            quota_group(Some("antigravity:claude-sonnet-5-5-medium")),
            "3p"
        );
        assert_eq!(quota_group(Some("gpt-5")), "3p");
        assert_eq!(quota_group(Some("3p/")), "3p");
    }

    #[test]
    fn non_success_and_auth_errors_are_classified() {
        let auth = parse_json(
            r#"{"status":"ERROR","response":"Not signed in. Run agy login."}"#,
            None,
            0,
        )
        .unwrap_err();
        assert!(auth.auth_required);
        assert!(auth.unavailable);

        let empty = parse_json(
            r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#,
            None,
            0,
        )
        .unwrap_err();
        assert!(empty.unavailable);
        assert!(!empty.auth_required);
    }

    #[cfg(unix)]
    #[test]
    fn fetch_with_binary_invokes_usage_json_and_parses_snapshot() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let agy = dir.path().join("agy");
        let payload = dir.path().join("usage.json");
        std::fs::write(&payload, SAMPLE_USAGE_JSON).unwrap();
        std::fs::write(
            &agy,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"usage\" ] && [ \"$2\" = \"--json\" ]; then cat \"{}\"; exit 0; fi\nexit 2\n",
                payload.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o700)).unwrap();

        let snap = fetch_with_binary(&agy, Some("gemini-4-neon-high"), 1234).unwrap();
        assert_eq!(snap.updated_at, 1234);
        assert_eq!(snap.groups.len(), 2);
        assert_eq!(snap.windows.len(), 2);
    }
}
