//! Subscription usage.
//! Blocking probes belong on a worker. Credentials are read only, never rotated.
pub mod antigravity;
pub(crate) mod claude;
mod devin;
mod opencode;
mod pi;

use crate::{catalog, provider::Kind, time::duration};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime},
};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Window {
    pub used_percent: f64,
    pub minutes: u64,
    pub resets_at: Option<i64>,
}
impl Window {
    pub fn label(&self) -> String {
        match self.minutes {
            300 => "5h".into(),
            1_440 => "1d".into(),
            10_080 => "wk".into(),
            43_200 => "mo".into(),
            n if n % 60 == 0 => format!("{}h", n / 60),
            n => format!("{n}m"),
        }
    }
    pub fn effective_used_percent(&self, now: i64) -> f64 {
        if self.resets_at.is_some_and(|at| at <= now) {
            0.
        } else {
            self.used_percent.clamp(0., 100.)
        }
    }
    pub fn title(&self) -> String {
        match self.minutes {
            300 => "5-hour limit".into(),
            1_440 => "Daily limit".into(),
            10_080 => "Weekly limit".into(),
            43_200 => "Monthly limit".into(),
            _ => format!("{} limit", self.label()),
        }
    }
    pub fn short_title(&self) -> String {
        match self.minutes {
            300 => "5h".into(),
            1_440 => "Daily".into(),
            10_080 => "Weekly".into(),
            43_200 => "Monthly".into(),
            _ => self.label(),
        }
    }
    pub fn countdown(&self, now: i64) -> String {
        self.resets_at
            .map(|at| duration(at.saturating_sub(now)))
            .unwrap_or_else(|| self.label())
    }
    pub fn reset_label(&self, now: i64) -> String {
        match self.resets_at {
            Some(at) if at <= now => "Resets now".into(),
            Some(at) => format!("Resets in {}", duration(at - now)),
            None => format!("{} window", self.label()),
        }
    }
    /// Percent of the window that should be used by `now` if spending were even.
    pub fn pace(&self, now: i64) -> Option<f64> {
        let at = self.resets_at?;
        let span = self.minutes as i64 * 60_000;
        if span == 0 || at <= now {
            return None;
        }
        let left = (at - now).min(span) as f64 / span as f64;
        Some((1. - left) * 100.)
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QuotaGroup {
    pub id: String,
    pub label: String,
    pub windows: Vec<Window>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub windows: Vec<Window>,
    /// Independent quota buckets (e.g. Antigravity's Gemini vs Claude/GPT groups);
    /// `windows` stays the active model's limits for the compact footer bar.
    #[serde(default)]
    pub groups: Vec<QuotaGroup>,
    pub updated_at: i64,
    #[serde(default)]
    pub reset_credits: Option<ResetCredits>,
    #[serde(default)]
    pub extra_usage_balance: Option<f64>,
    #[serde(default)]
    pub identity: Option<crate::accounts::Identity>,
}
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ResetCredits {
    pub available_count: u64,
    pub credits: Vec<ResetCredit>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResetCreditStatus {
    Available,
    Redeeming,
    Redeemed,
    #[serde(other)]
    Unknown,
}
impl ResetCreditStatus {
    pub fn is_claimable(self) -> bool {
        matches!(self, Self::Available | Self::Unknown)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetOutcome {
    Reset,
    NothingToReset,
    NoCredit,
    AlreadyRedeemed,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ResetCredit {
    pub id: String,
    pub status: ResetCreditStatus,
    pub reset_type: String,
    pub granted_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub title: Option<String>,
    pub description: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Limit {
    pub resets_at: Option<i64>,
    /// Armed by default; the user cancels it explicitly.
    pub resume_at_reset: bool,
}
impl Default for Limit {
    fn default() -> Self {
        Self {
            resets_at: None,
            resume_at_reset: true,
        }
    }
}
impl Limit {
    /// Manual continuation becomes available when the reported reset passes.
    pub fn waiting(&self, now: i64) -> bool {
        self.resets_at.is_some_and(|at| at > now)
    }
    pub fn from_error(message: &str) -> Option<Self> {
        // Claude's synthetic assistant errors use this code before the result
        // frame arrives. Ordinary transient HTTP 429s must remain retryable.
        if message.trim().eq_ignore_ascii_case("rate_limit") {
            return Some(Self::default());
        }
        static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let pattern=PATTERN.get_or_init(||regex::Regex::new(r"(?i)(?:usage|spending|monthly|weekly|daily)[ _]limit[ _](?:reached|exceeded)|(?:quota|credits?) (?:exceeded|exhausted|depleted)|insufficient[_ ](?:quota|credits)|hit your (?:(?:usage|session) )?limit|credit balance is too low|reached (?:its|your) usage limit").unwrap());
        pattern.is_match(message).then(Self::default)
    }
    /// Extra-usage refusals fall back to the subscription and do not stop a turn.
    pub fn from_claude_info(info: &Value) -> Option<Self> {
        (info["status"] == "rejected"
            && info["isUsingOverage"] != true
            && info["rateLimitType"] != "overage")
            .then(|| Self {
                resets_at: timestamp(&info["resetsAt"]),
                resume_at_reset: true,
            })
    }
    pub fn resume_due(&self, now: i64, busy: bool) -> bool {
        !busy
            && self.resume_at_reset
            && self
                .resets_at
                .is_some_and(|at| now >= at.saturating_add(30_000))
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchError {
    pub message: String,
    pub unavailable: bool,
    pub auth_required: bool,
}
impl FetchError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unavailable: true,
            auth_required: false,
        }
    }
    pub fn not_signed_in(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unavailable: true,
            auth_required: true,
        }
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unavailable: false,
            auth_required: false,
        }
    }
}

pub fn fetch(kind: Kind) -> Result<Snapshot, FetchError> {
    fetch_for(kind, &Default::default(), None)
}
pub fn fetch_for(
    kind: Kind,
    profile: &crate::accounts::Profile,
    model: Option<&str>,
) -> Result<Snapshot, FetchError> {
    match kind {
        Kind::Antigravity => return antigravity::fetch(model),
        Kind::Devin => return fetch_devin(),
        Kind::OpenCode => return opencode::fetch(),
        Kind::Pi => return fetch_pi(model),
        Kind::Claude => return claude::fetch_for(profile),
        Kind::Codex => {}
        _ => {
            return Err(FetchError::unavailable(format!(
                "No subscription usage is available for {}.",
                kind.label()
            )))
        }
    }
    let value =
        catalog::codex_request_blocking(profile, "account/rateLimits/read", serde_json::json!({}))
            .map_err(|message| {
                let lower = message.to_lowercase();
                if [
                    "not signed in",
                    "not authenticated",
                    "authentication required",
                ]
                .iter()
                .any(|s| lower.contains(s))
                {
                    FetchError::not_signed_in("Sign in with codex login, then refresh usage.")
                } else if lower.contains("not installed") {
                    FetchError::unavailable(message)
                } else {
                    FetchError::failed(message)
                }
            })?;
    let snapshot = parse_codex(&value);
    if snapshot.windows.is_empty() && snapshot.reset_credits.is_none() {
        return Err(FetchError::unavailable(
            "No Codex subscription usage available for this account.",
        ));
    }
    Ok(snapshot)
}

/// The installed Devin CLI's version, asked again only when the binary changes.
fn devin_version() -> Result<String, FetchError> {
    static VERSION: Mutex<Option<(PathBuf, Option<SystemTime>, String)>> = Mutex::new(None);
    let binary = crate::provider::resolve(Kind::Devin)
        .ok_or_else(|| FetchError::unavailable("Devin CLI not found"))?;
    cached_version(&VERSION, &binary, devin_version_blocking).map_err(FetchError::unavailable)
}

fn cached_version(
    cache: &Mutex<Option<(PathBuf, Option<SystemTime>, String)>>,
    binary: &Path,
    probe: impl FnOnce(&Path) -> Result<String, String>,
) -> Result<String, String> {
    let modified = std::fs::metadata(binary).and_then(|m| m.modified()).ok();
    if let Some((path, at, version)) = &*cache.lock().unwrap() {
        if path == binary && *at == modified && modified.is_some() {
            return Ok(version.clone());
        }
    }
    let version = probe(binary)?;
    *cache.lock().unwrap() = Some((binary.to_path_buf(), modified, version.clone()));
    Ok(version)
}

fn devin_version_blocking(binary: &Path) -> Result<String, String> {
    use crate::util::run::{Failure, Keep, Run};
    let output = Run::gui(binary)
        .arg("--version")
        .stdout(Keep::Head(1024 * 1024))
        .stderr(Keep::Nothing)
        .deadline(std::time::Duration::from_secs(15))
        .supervised()
        .run_blocking()
        .map_err(|failure| match failure {
            Failure::TimedOut => "Provider request timed out".to_owned(),
            failure => failure.to_string(),
        })?;
    if output.truncated {
        return Err("Provider output exceeded its limit".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn fetch_devin() -> Result<Snapshot, FetchError> {
    static VERSION: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\d+(?:\.\d+)+").unwrap());
    let output = devin_version()?;
    let version = VERSION
        .find(&output)
        .ok_or_else(|| FetchError::failed("Devin CLI version unknown"))?
        .as_str();
    devin::fetch(env!("CARGO_PKG_VERSION"), version)
}
pub fn scope(kind: Kind, model: Option<&str>) -> Option<&'static str> {
    match kind {
        Kind::Pi => pi::provider_for_model(model).map(pi::PiUsageProvider::key),
        Kind::Antigravity => Some(antigravity::quota_group(model)),
        _ => None,
    }
}

fn fetch_pi(model: Option<&str>) -> Result<Snapshot, FetchError> {
    let billing = pi::provider_for_model(model).ok_or_else(|| {
        FetchError::unavailable("Subscription usage is unavailable for this Pi model")
    })?;
    pi::fetch(billing)
}
pub fn consume_reset(
    profile: &crate::accounts::Profile,
    credit: Option<&str>,
) -> Result<ResetOutcome, String> {
    let mut params = serde_json::json!({"idempotencyKey": uuid::Uuid::new_v4().to_string()});
    if let Some(credit) = credit {
        params["creditId"] = credit.into();
    }
    let result =
        catalog::codex_request_blocking(profile, "account/rateLimitResetCredit/consume", params)?;
    match result["outcome"].as_str() {
        Some("reset") => Ok(ResetOutcome::Reset),
        Some("nothingToReset") => Ok(ResetOutcome::NothingToReset),
        Some("noCredit") => Ok(ResetOutcome::NoCredit),
        Some("alreadyRedeemed") => Ok(ResetOutcome::AlreadyRedeemed),
        _ => Err("Codex returned an unknown reset result".into()),
    }
}
impl Snapshot {
    pub const REFRESH_INTERVAL: Duration = Duration::from_secs(900);
    pub const RESET_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

    pub fn has_passed_reset(&self, now_ms: i64) -> bool {
        self.windows.iter().any(|w| {
            w.resets_at
                .is_some_and(|at| at > self.updated_at && at <= now_ms)
        })
    }

    pub fn refresh_interval(&self, now_ms: i64) -> Duration {
        if self.has_passed_reset(now_ms) {
            Self::RESET_REFRESH_INTERVAL
        } else {
            Self::REFRESH_INTERVAL
        }
    }

    pub fn refresh_due(
        snapshot: Option<&Self>,
        elapsed_since_attempt: Option<Duration>,
        now_ms: i64,
    ) -> bool {
        let interval = snapshot.map_or(Self::REFRESH_INTERVAL, |s| s.refresh_interval(now_ms));
        elapsed_since_attempt.is_none_or(|elapsed| elapsed >= interval)
    }

    pub fn headroom(&self, now: i64) -> Option<f64> {
        self.windows
            .iter()
            .map(|w| 100. - w.effective_used_percent(now))
            .reduce(f64::min)
    }
    pub fn exhausted_reset(&self) -> Option<i64> {
        let exhausted: Vec<_> = self
            .windows
            .iter()
            .filter(|w| w.used_percent >= 100.)
            .collect();
        if exhausted.is_empty() || exhausted.iter().any(|w| w.resets_at.is_none()) {
            None
        } else {
            exhausted.iter().filter_map(|w| w.resets_at).max()
        }
    }
}

fn number(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| value[*key].as_f64().filter(|v| v.is_finite()))
}
fn timestamp(value: &Value) -> Option<i64> {
    let numeric = value
        .as_f64()
        .or_else(|| value.as_str()?.parse::<f64>().ok());
    if let Some(n) = numeric.filter(|n| n.is_finite() && *n > 0.) {
        return Some(if n > 10_000_000_000. { n } else { n * 1000. } as i64);
    }
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|d| d.timestamp_millis())
}
fn window(value: &Value, minutes: u64, percent_keys: &[&str]) -> Option<Window> {
    Some(Window {
        used_percent: number(value, percent_keys)?.clamp(0., 100.),
        minutes,
        resets_at: timestamp(&value["resetsAt"]).or_else(|| timestamp(&value["resets_at"])),
    })
}
fn parse_codex(value: &Value) -> Snapshot {
    let wrapper = value.get("rateLimits").unwrap_or(value);
    let mut windows: Vec<Window> = Vec::new();
    // An explicitly identified window always wins over a positional fallback.
    for fallback_pass in [false, true] {
        for (key, fallback) in [("primary", 300), ("secondary", 10_080)] {
            let raw = &wrapper[key];
            let classified =
                number(raw, &["windowDurationMins", "window_duration_mins"]).and_then(|n| {
                    [300_u64, 10_080, 43_200]
                        .into_iter()
                        .find(|m| (n - *m as f64).abs() <= 1.)
                });
            if classified.is_none() != fallback_pass {
                continue;
            }
            let minutes = classified.unwrap_or(fallback);
            if !windows.iter().any(|w| w.minutes == minutes) {
                if let Some(w) = window(
                    raw,
                    minutes,
                    &["usedPercent", "used_percent", "used_percentage"],
                ) {
                    windows.push(w);
                }
            }
        }
    }
    windows.sort_by_key(|w| w.minutes);
    Snapshot {
        windows,
        updated_at: crate::time::now_ms() as i64,
        reset_credits: parse_reset_credits(value),
        ..Default::default()
    }
}
fn parse_claude(value: &Value) -> Result<Snapshot, FetchError> {
    if !value.is_object() {
        return Err(FetchError::failed("Claude usage response was unexpected."));
    }
    let windows = [("five_hour", 300), ("seven_day", 10_080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            window(
                &value[key],
                minutes,
                &["utilization", "used_percentage", "usedPercent"],
            )
        })
        .collect::<Vec<_>>();
    if windows.is_empty() {
        return Err(FetchError::unavailable(
            "No Claude subscription usage available for this account.",
        ));
    }
    Ok(Snapshot {
        windows,
        updated_at: crate::time::now_ms() as i64,
        ..Default::default()
    })
}

fn parse_reset_credits(value: &Value) -> Option<ResetCredits> {
    let raw = value
        .get("rateLimitResetCredits")
        .or_else(|| value.get("rate_limit_reset_credits"))?;
    let count = number(raw, &["availableCount", "available_count"])?;
    let credits = raw["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row["id"].as_str().filter(|s| !s.trim().is_empty())?;
            Some(ResetCredit {
                id: id.into(),
                status: match row["status"].as_str() {
                    Some("available") => ResetCreditStatus::Available,
                    Some("redeeming") => ResetCreditStatus::Redeeming,
                    Some("redeemed") => ResetCreditStatus::Redeemed,
                    _ => ResetCreditStatus::Unknown,
                },
                reset_type: if row["resetType"] == "codexRateLimits" {
                    "codexRateLimits"
                } else {
                    "unknown"
                }
                .into(),
                granted_at: timestamp(
                    row.get("grantedAt")
                        .or_else(|| row.get("granted_at"))
                        .unwrap_or(&Value::Null),
                ),
                expires_at: timestamp(
                    row.get("expiresAt")
                        .or_else(|| row.get("expires_at"))
                        .unwrap_or(&Value::Null),
                ),
                title: row["title"].as_str().map(str::to_owned),
                description: row["description"].as_str().map(str::to_owned),
            })
        })
        .collect();
    Some(ResetCredits {
        available_count: count.max(0.).floor() as u64,
        credits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_codex_windows_win_before_positional_fallbacks() {
        let snapshot = parse_codex(
            &json!({"primary":{"usedPercent":99},"secondary":{"usedPercent":12,"windowDurationMins":300}}),
        );
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].used_percent, 12.);
        let snapshot = parse_codex(
            &json!({"primary":{"usedPercent":44,"windowDurationMins":10080},"secondary":{"usedPercent":88}}),
        );
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].used_percent, 44.);
    }
    #[test]
    fn reset_credit_details_keep_aliases_and_unknown_statuses() {
        let credits = parse_reset_credits(&json!({"rate_limit_reset_credits":{"available_count":2.9,"credits":[
            {"id":"a","status":"available","resetType":"codexRateLimits","expires_at":1800000000},
            {"id":"b","status":"future-status","resetType":"future-type","grantedAt":"2026-10-18T12:30:00Z"},
            {"id":""}
        ]}})).unwrap();
        assert_eq!(credits.available_count, 2);
        assert_eq!(credits.credits.len(), 2);
        assert_eq!(credits.credits[0].expires_at, Some(1_800_000_000_000));
        assert_eq!(credits.credits[1].status, ResetCreditStatus::Unknown);
        assert_eq!(credits.credits[1].reset_type, "unknown");
        assert!(parse_reset_credits(&json!({"rateLimitResetCredits":{"credits":[]}})).is_none());
    }
    #[test]
    fn exhausted_accounts_wait_for_all_windows_and_resume_only_when_armed() {
        let mut snapshot = Snapshot {
            windows: vec![
                Window {
                    used_percent: 100.,
                    minutes: 300,
                    resets_at: Some(100_000),
                },
                Window {
                    used_percent: 100.,
                    minutes: 10080,
                    resets_at: Some(200_000),
                },
            ],
            ..Default::default()
        };
        assert_eq!(snapshot.headroom(99_000), Some(0.));
        assert_eq!(snapshot.headroom(150_000), Some(0.));
        assert_eq!(snapshot.headroom(200_000), Some(100.));
        assert_eq!(snapshot.exhausted_reset(), Some(200_000));
        snapshot.windows[1].resets_at = None;
        assert_eq!(snapshot.exhausted_reset(), None);
        let mut limit = Limit {
            resets_at: Some(200_000),
            resume_at_reset: false,
        };
        assert!(!limit.resume_due(230_000, false));
        limit.resume_at_reset = true;
        assert!(!limit.resume_due(229_999, false));
        assert!(!limit.resume_due(230_000, true));
        assert!(limit.resume_due(230_000, false));
        assert!(Limit::from_error("usage_limit_reached").is_some());
        assert!(Limit::from_error("insufficient_quota").is_some());
        assert!(Limit::from_error("rate_limit").is_some());
        assert!(Limit::from_error("You've hit your session limit · resets 5:30pm").is_some());
        assert!(Limit::from_error("429: rate limit exceeded, retry in 3 seconds").is_none());
        assert!(Limit::from_error("Network timeout").is_none());
    }
    #[test]
    fn a_cli_version_is_asked_again_only_when_the_binary_changes() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("devin");
        std::fs::write(&binary, "1").unwrap();
        let cache = Mutex::new(None);
        let probes = std::cell::Cell::new(0);
        let probe = |_: &Path| {
            probes.set(probes.get() + 1);
            Ok(format!("devin {}", probes.get()))
        };
        assert_eq!(cached_version(&cache, &binary, probe).unwrap(), "devin 1");
        assert_eq!(cached_version(&cache, &binary, probe).unwrap(), "devin 1");
        assert_eq!(probes.get(), 1);
        let file = std::fs::File::options().write(true).open(&binary).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(cached_version(&cache, &binary, probe).unwrap(), "devin 2");
    }

    #[test]
    fn codex_classifies_swapped_and_monthly_windows() {
        let snapshot = parse_codex(&json!({"rateLimits": {
            "primary": {"usedPercent": 35, "windowDurationMins": 10080, "resetsAt": 1800000000},
            "secondary": {"used_percent": 105, "window_duration_mins": 300, "resets_at": 1800000000000_i64}
        }}));
        assert_eq!(snapshot.windows.len(), 2);
        assert_eq!(snapshot.windows[0].minutes, 300);
        assert_eq!(snapshot.windows[0].used_percent, 100.);
        assert_eq!(snapshot.windows[1].minutes, 10_080);
        assert_eq!(snapshot.windows[0].resets_at, snapshot.windows[1].resets_at);
        let monthly =
            parse_codex(&json!({"primary": {"usedPercent": 12, "windowDurationMins": 43200}}));
        assert_eq!(monthly.windows[0].label(), "mo");
        assert!(parse_codex(&json!({"primary": {"usedPercent": "bad"}}))
            .windows
            .is_empty());
    }
    #[test]
    fn claude_parses_iso_resets_and_rejects_empty_responses() {
        let snapshot = parse_claude(&json!({
            "five_hour": {"utilization": 23.4, "resets_at": "2026-10-18T12:30:00Z"},
            "seven_day": {"utilization": -2, "resets_at": null}
        }))
        .unwrap();
        assert_eq!(snapshot.windows[0].used_percent, 23.4);
        assert_eq!(snapshot.windows[0].resets_at, Some(1792326600000));
        assert_eq!(snapshot.windows[1].used_percent, 0.);
        assert!(parse_claude(&json!({})).unwrap_err().unavailable);
        assert!(!parse_claude(&json!(null)).unwrap_err().unavailable);
    }
    #[test]
    fn a_window_without_a_reset_time_counts_down_its_length() {
        let w = Window {
            used_percent: 4.,
            minutes: 300,
            resets_at: None,
        };
        assert_eq!(w.countdown(0), "5h");
    }

    #[test]
    fn refresh_due_uses_shorter_interval_after_a_reset_passes() {
        let base = 1_000_000;
        let snapshot = Snapshot {
            updated_at: base,
            windows: vec![Window {
                used_percent: 90.,
                minutes: 300,
                resets_at: Some(base + 60_000),
            }],
            ..Default::default()
        };
        assert!(Snapshot::refresh_due(Some(&snapshot), None, base));
        assert!(!Snapshot::refresh_due(
            Some(&snapshot),
            Some(Duration::from_secs(400)),
            base + 30_000,
        ));
        assert!(Snapshot::refresh_due(
            Some(&snapshot),
            Some(Duration::from_secs(300)),
            base + 60_000,
        ));
        assert!(Snapshot::refresh_due(
            None,
            Some(Duration::from_secs(900)),
            base,
        ));
        assert!(!Snapshot::refresh_due(
            None,
            Some(Duration::from_secs(899)),
            base,
        ));
    }

    #[test]
    fn pi_scope_uses_catalog_model_normalization() {
        assert_eq!(
            scope(Kind::Pi, Some("pi:anthropic/claude-opus-4[thinking=high]")),
            Some("anthropic")
        );
        assert_eq!(
            scope(Kind::Pi, Some("openai-codex/gpt-5")),
            Some("openai-codex")
        );
        assert_eq!(scope(Kind::Pi, Some("openrouter/model")), None);
        assert_eq!(scope(Kind::Codex, Some("anthropic/model")), None);
    }

    #[test]
    fn unsupported_providers_return_unavailable_without_requiring_auth() {
        for kind in [Kind::Cursor, Kind::Grok, Kind::Fx] {
            let err = fetch_for(kind, &Default::default(), None).unwrap_err();
            assert!(err.unavailable);
            assert!(!err.auth_required);
        }
        assert!(FetchError::not_signed_in("sign in").auth_required);
        assert!(FetchError::not_signed_in("sign in").unavailable);
    }

    #[test]
    fn window_effective_used_and_titles_handle_resets_and_custom_durations() {
        let expired = Window {
            used_percent: 95.,
            minutes: 300,
            resets_at: Some(1_000),
        };
        assert_eq!(expired.effective_used_percent(1_000), 0.);
        assert_eq!(expired.effective_used_percent(999), 95.);
        assert_eq!(expired.short_title(), "5h");
        assert_eq!(expired.title(), "5-hour limit");
        let daily = Window {
            used_percent: 120.,
            minutes: 1_440,
            resets_at: None,
        };
        assert_eq!(daily.effective_used_percent(1_000), 100.);
        assert_eq!(daily.short_title(), "Daily");
        assert_eq!(daily.title(), "Daily limit");
        let custom = Window {
            used_percent: 10.,
            minutes: 120,
            resets_at: None,
        };
        assert_eq!(custom.short_title(), "2h");
        assert_eq!(custom.title(), "2h limit");
    }

    #[test]
    fn continuing_after_the_reset_is_on_by_default() {
        assert!(Limit::default().resume_at_reset);
        let parsed: Limit = serde_json::from_str(r#"{"resets_at":5}"#).unwrap();
        assert!(parsed.resume_at_reset);
    }

    #[test]
    fn pace_tracks_elapsed_share_of_the_window() {
        let at = |resets_at| Window {
            used_percent: 0.,
            minutes: 300,
            resets_at,
        };
        let pace = at(Some(270 * 60_000)).pace(0).unwrap();
        assert!((pace - 10.).abs() < 1e-9);
        assert_eq!(at(None).pace(0), None);
        assert_eq!(at(Some(0)).pace(0), None);
        assert_eq!(at(Some(-1)).pace(0), None);
        assert_eq!(at(Some(600 * 60_000)).pace(0), Some(0.));
    }
}
