//! Context-window accounting.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub used: u64,
    pub window: Option<u64>,
    /// Prompt-cache lifetime the provider last reported, when it reports one.
    #[serde(default)]
    pub cache_ttl_ms: Option<u64>,
    /// Running cost total last seen from the provider, the baseline for the next turn's cost.
    #[serde(default)]
    pub cost_total_usd: Option<f64>,
    /// Live auto-compaction window reported by Claude (`rawMaxTokens`), display-only
    /// and never persisted across sessions.
    #[serde(default, skip_serializing)]
    pub compaction_window: Option<u64>,
}

/// Text shown in the context meter tooltip and accessible label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextTooltip {
    pub headline: String,
    pub detail: String,
    pub capacity: Option<String>,
}

impl Usage {
    /// Fills in a turn's cost from the provider's running total. A total that
    /// drops means the CLI restarted its counter, so all of it is new spend.
    /// `spent` is what an earlier result in the same turn already accounted for.
    pub fn apply_cost(&mut self, metrics: &mut crate::agent::TurnMetrics, spent: f64) {
        let Some(total) = metrics.total_cost_usd.filter(|t| t.is_finite() && *t >= 0.) else {
            return;
        };
        let baseline = self.cost_total_usd.unwrap_or(0.);
        let delta = if total >= baseline {
            total - baseline
        } else {
            total
        };
        metrics.cost_usd = Some(spent + delta);
        self.cost_total_usd = Some(total);
    }
    /// Full-capacity fraction (`used / window`), preserved for accounting and Mono rotation.
    pub fn ratio(self) -> Option<f32> {
        self.window
            .filter(|w| *w > 0)
            .map(|w| (self.used as f64 / w as f64).min(1.) as f32)
    }
    /// Auto-compaction window clamped to full model capacity for display.
    pub fn effective_compaction_window(self) -> Option<u64> {
        let compaction = self.compaction_window.filter(|w| *w > 0)?;
        Some(match self.window.filter(|w| *w > 0) {
            Some(window) => compaction.min(window),
            None => compaction,
        })
    }
    /// Fraction shown by the context meter ring: measured against the
    /// auto-compaction window when active, else full model capacity.
    pub fn meter_ratio(self) -> Option<f32> {
        let denominator = self
            .effective_compaction_window()
            .or_else(|| self.window.filter(|w| *w > 0))?;
        Some((self.used as f64 / denominator as f64).min(1.) as f32)
    }
    /// Tooltip copy for the context meter, showing the auto-compaction window
    /// with full model capacity on a separate line when reported.
    pub fn tooltip(self) -> ContextTooltip {
        if let Some(compaction) = self.effective_compaction_window() {
            let ratio = (self.used as f64 / compaction as f64).min(1.);
            let percent = (ratio * 100.).round() as u64;
            return ContextTooltip {
                headline: format!("{percent}% of auto-compaction window"),
                detail: format!(
                    "{} / {} tokens",
                    format_tokens(self.used),
                    format_tokens(compaction)
                ),
                capacity: self
                    .window
                    .filter(|w| *w > 0)
                    .map(|w| format!("Full model capacity: {} tokens", format_tokens(w))),
            };
        }
        let headline = self
            .ratio()
            .map(|r| format!("{}% context used", ((r as f64) * 100.).round() as u64))
            .unwrap_or_else(|| "No context used yet".into());
        let detail = match self.window.filter(|w| *w > 0) {
            Some(window) => format!(
                "{} / {} tokens",
                format_tokens(self.used),
                format_tokens(window)
            ),
            None => format!("{} / 0 tokens", format_tokens(self.used)),
        };
        ContextTooltip {
            headline,
            detail,
            capacity: None,
        }
    }
    pub fn merge_cache_ttl(&mut self, ttl_ms: u64) {
        self.cache_ttl_ms = Some(ttl_ms);
    }
    pub fn set_compaction_window(&mut self, window: Option<u64>) {
        self.compaction_window = window.filter(|w| *w > 0);
    }
    pub fn merge(&mut self, used: Option<u64>, window: Option<u64>) {
        if let Some(used) = used {
            self.used = used;
        }
        if let Some(window) = window.filter(|w| *w > 0) {
            self.window = Some(window);
        }
    }
}

pub fn claude_used(usage: &Value) -> Option<u64> {
    let used = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens",
    ]
    .iter()
    .map(|key| usage[key].as_u64().unwrap_or(0))
    .sum();
    (used > 0).then_some(used)
}

/// Tokens in the transcript Claude Code rebuilt after a compaction.
///
/// A `system` `compact_boundary` frame carries `compact_metadata.post_tokens`,
/// the only reading that describes the post-compaction window: the turn's
/// `result` reports the summarizer request, which read the conversation that
/// was just dropped.
pub fn claude_compacted(value: &Value) -> Option<u64> {
    // The stream names it snake_case; stored transcripts keep camelCase.
    let metadata = value
        .get("compact_metadata")
        .or_else(|| value.get("compactMetadata"))
        .filter(|metadata| metadata.is_object())?;
    let used = metadata["post_tokens"]
        .as_u64()
        .or_else(|| metadata["postTokens"].as_u64())?;
    (used > 0).then_some(used)
}

pub fn format_tokens(count: u64) -> String {
    let (value, suffix) = if count >= 1_000_000 {
        (count as f64 / 1_000_000., "M")
    } else if count >= 1000 {
        (count as f64 / 1000., "K")
    } else {
        return count.to_string();
    };
    if value < 10. {
        format!(
            "{}{suffix}",
            format!("{value:.1}")
                .trim_end_matches('0')
                .trim_end_matches('.')
        )
    } else {
        format!("{value:.0}{suffix}")
    }
}

/// Claude reports which cache tier it wrote: 1h on a subscription, 5m on an API key.
pub fn claude_cache_ttl_ms(usage: &Value) -> Option<u64> {
    let creation = &usage["cache_creation"];
    if creation["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0) > 0 {
        Some(60 * 60_000)
    } else if creation["ephemeral_5m_input_tokens"].as_u64().unwrap_or(0) > 0 {
        Some(5 * 60_000)
    } else {
        None
    }
}

/// Below this, re-reading the history after the prompt cache expires costs too
/// little to be worth a summarising turn.
const CACHE_COMPACT_MIN_TOKENS: u64 = 100_000;
/// Claude's subscription cache lasts an hour; the extra ten minutes are slack.
const CLAUDE_CACHE_TTL_MS: u64 = 70 * 60_000;

/// Claude Code's own auto-compact preferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaudeAutoCompact {
    pub enabled: bool,
    pub window: Option<u64>,
}
impl Default for ClaudeAutoCompact {
    fn default() -> Self {
        Self {
            enabled: true,
            window: None,
        }
    }
}
impl ClaudeAutoCompact {
    /// `read` parses ~/.claude.json, which can be large, so renders share a
    /// result for a few seconds.
    pub fn cached(home: &std::path::Path, model: Option<&str>) -> Self {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        type Entry = (Instant, Option<String>, ClaudeAutoCompact);
        static CACHE: Mutex<Option<Entry>> = Mutex::new(None);
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, cached_model, value)) = cache.as_ref() {
            if at.elapsed() < Duration::from_secs(5) && cached_model.as_deref() == model {
                return *value;
            }
        }
        let value = Self::read(home, model);
        *cache = Some((Instant::now(), model.map(str::to_owned), value));
        value
    }

    /// `autoCompactEnabled` lives in ~/.claude.json; `autoCompactWindow` in
    /// ~/.claude/settings.json, optionally per model.
    pub fn read(home: &std::path::Path, model: Option<&str>) -> Self {
        let load = |path: std::path::PathBuf| {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        };
        let enabled = load(home.join(".claude.json"))
            .and_then(|config| config["autoCompactEnabled"].as_bool())
            .unwrap_or(true);
        let window = load(home.join(".claude/settings.json")).and_then(|settings| {
            model
                .and_then(|model| settings["modelSettings"][model]["autoCompactWindow"].as_u64())
                .or_else(|| settings["autoCompactWindow"].as_u64())
        });
        Self { enabled, window }
    }
}

/// A turn after the prompt cache lapsed re-bills the whole history at the full
/// input price, so a large thread is summarised first. Claude Code's configured
/// window can only lower the token floor.
pub fn compact_before_send(
    preferences: ClaudeAutoCompact,
    used: u64,
    cache_ttl_ms: Option<u64>,
    last_activity_ms: u64,
    now_ms: u64,
) -> bool {
    // The reported TTL gets a minute of slack, the fallback ten minutes beyond the hour.
    let ttl = cache_ttl_ms.map_or(CLAUDE_CACHE_TTL_MS, |ttl| ttl + 60_000);
    let floor = preferences
        .window
        .filter(|window| *window > 0)
        .map_or(CACHE_COMPACT_MIN_TOKENS, |window| {
            window.min(CACHE_COMPACT_MIN_TOKENS)
        });
    preferences.enabled
        && last_activity_ms > 0
        && used >= floor
        && now_ms.saturating_sub(last_activity_ms) >= ttl
}

/// What the next message will cost, from a session's turns (`session_meter`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SessionStats {
    /// Session spend; absent when no turn reported a cost.
    pub cost_usd: Option<f64>,
    /// Some finished turns reported no cost, so `cost_usd` is a lower bound.
    pub cost_partial: bool,
    pub started_at: Option<u64>,
    pub working_ms: u64,
    pub last_turn_ended_at: Option<u64>,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub session_hit_percent: Option<f64>,
    pub last_hit_percent: Option<f64>,
}

impl SessionStats {
    pub fn from_turns<'a>(turns: impl IntoIterator<Item = &'a crate::agent::TurnInfo>) -> Self {
        let mut turns: Vec<_> = turns.into_iter().collect();
        turns.sort_by_key(|t| t.started_at);
        let mut stats = Self::default();
        let (mut input, mut reported) = (0, false);
        for turn in turns {
            let Some(started) = turn.started_at else {
                continue;
            };
            stats.started_at.get_or_insert(started);
            let done = turn.has_duration();
            if done {
                stats.working_ms += turn.duration_ms;
                stats.last_turn_ended_at =
                    Some(turn.completed_at.unwrap_or(started + turn.duration_ms));
            }
            let metrics = turn.metrics.unwrap_or_default();
            match metrics.cost_usd {
                Some(cost) => *stats.cost_usd.get_or_insert(0.) += cost,
                None if done => stats.cost_partial = true,
                None => {}
            }
            if let Some(hit) = metrics.cache_hit_percent {
                reported = true;
                stats.last_hit_percent = Some(hit);
            }
            stats.cache_read_tokens += metrics.cache_read_tokens;
            stats.cache_write_tokens += metrics.cache_write_tokens;
            input += metrics.input_tokens;
        }
        let cacheable = input + stats.cache_read_tokens + stats.cache_write_tokens;
        if reported && cacheable > 0 {
            stats.session_hit_percent =
                Some(stats.cache_read_tokens as f64 / cacheable as f64 * 100.);
        }
        stats.cost_partial &= stats.cost_usd.is_some();
        stats
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CacheState {
    Live,
    Cold,
    Warm { remaining_ms: u64, warning: bool },
}

/// `None` when the provider never reported a lifetime or no turn has finished.
pub fn cache_state(
    stats: &SessionStats,
    ttl_ms: Option<u64>,
    now_ms: u64,
    busy: bool,
) -> Option<CacheState> {
    if busy {
        return Some(CacheState::Live);
    }
    let (ttl, ended) = (ttl_ms.filter(|t| *t > 0)?, stats.last_turn_ended_at?);
    let expires = ended + ttl;
    if now_ms >= expires {
        return Some(CacheState::Cold);
    }
    let remaining_ms = expires - now_ms;
    Some(CacheState::Warm {
        remaining_ms,
        warning: remaining_ms * 5 <= ttl,
    })
}

pub fn format_cost(usd: f64) -> String {
    if usd > 0. && usd < 0.01 {
        "<$0.01".into()
    } else {
        format!("${usd:.2}")
    }
}

pub fn format_countdown(ms: u64) -> String {
    let total = ms.div_ceil(1000);
    format!("{}:{:02}", total / 60, total % 60)
}

/// 45s, 14m, 2h 5m.
pub fn format_span(ms: u64) -> String {
    let minutes = ms / 60_000;
    match (minutes, minutes % 60) {
        (0, _) => format!("{}s", ms / 1000),
        (m, _) if m < 60 => format!("{m}m"),
        (m, 0) => format!("{}h", m / 60),
        (m, rest) => format!("{}h {rest}m", m / 60),
    }
}

#[cfg(test)]
mod cache_compaction_tests {
    use super::*;

    const HOUR: u64 = 60 * 60_000;

    #[test]
    fn waits_for_the_cache_to_lapse_and_the_thread_to_be_large() {
        let on = ClaudeAutoCompact::default();
        assert!(compact_before_send(on, 150_000, None, 1, 1 + 71 * 60_000));
        assert!(!compact_before_send(on, 150_000, None, 1, 1 + HOUR / 2));
        assert!(!compact_before_send(on, 50_000, None, 1, 1 + 2 * HOUR));
        assert!(!compact_before_send(on, 150_000, None, 0, 2 * HOUR));
    }

    #[test]
    fn a_reported_five_minute_cache_expires_early() {
        let on = ClaudeAutoCompact::default();
        assert!(compact_before_send(
            on,
            150_000,
            Some(5 * 60_000),
            1,
            1 + 7 * 60_000
        ));
        assert!(!compact_before_send(
            on,
            150_000,
            Some(5 * 60_000),
            1,
            1 + 3 * 60_000
        ));
    }

    #[test]
    fn honours_claude_codes_switch_and_lower_window() {
        let off = ClaudeAutoCompact {
            enabled: false,
            window: None,
        };
        assert!(!compact_before_send(off, 900_000, None, 1, 1 + 2 * HOUR));
        let low = ClaudeAutoCompact {
            enabled: true,
            window: Some(60_000),
        };
        assert!(compact_before_send(low, 70_000, None, 1, 1 + 2 * HOUR));
        let high = ClaudeAutoCompact {
            enabled: true,
            window: Some(400_000),
        };
        assert!(!compact_before_send(high, 90_000, None, 1, 1 + 2 * HOUR));
    }

    #[test]
    fn reads_the_per_model_window_before_the_global_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(
            dir.path().join(".claude/settings.json"),
            r#"{"autoCompactWindow":300000,"modelSettings":{"m":{"autoCompactWindow":120000}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".claude.json"),
            r#"{"autoCompactEnabled":false}"#,
        )
        .unwrap();
        let read = ClaudeAutoCompact::read(dir.path(), Some("m"));
        assert_eq!((read.enabled, read.window), (false, Some(120_000)));
        assert_eq!(
            ClaudeAutoCompact::read(dir.path(), None).window,
            Some(300_000)
        );
    }
}

#[cfg(test)]
mod session_stats_tests {
    use super::*;
    use crate::agent::{TurnInfo, TurnMetrics};

    fn turn(started: u64, duration: u64, cost: Option<f64>) -> TurnInfo {
        TurnInfo {
            started_at: Some(started),
            duration_ms: duration,
            duration_known: true,
            metrics: Some(TurnMetrics {
                cost_usd: cost,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn cost_is_partial_when_a_finished_turn_has_none() {
        let turns = [turn(1000, 500, Some(0.5)), turn(3000, 500, None)];
        let stats = SessionStats::from_turns(&turns);
        assert_eq!(stats.cost_usd, Some(0.5));
        assert!(stats.cost_partial);
        assert_eq!(stats.working_ms, 1000);
        assert_eq!(SessionStats::from_turns(&[turn(1, 1, None)]).cost_usd, None);
    }

    #[test]
    fn apply_cost_takes_deltas_and_handles_resets() {
        let mut usage = Usage::default();
        let total = |t| TurnMetrics {
            total_cost_usd: Some(t),
            ..Default::default()
        };
        let (mut a, mut b, mut c) = (total(0.5), total(0.8), total(0.2));
        usage.apply_cost(&mut a, 0.);
        usage.apply_cost(&mut b, 0.);
        usage.apply_cost(&mut c, 0.);
        assert_eq!(a.cost_usd, Some(0.5));
        assert!((b.cost_usd.unwrap() - 0.3).abs() < 1e-9);
        assert_eq!(c.cost_usd, Some(0.2));
        // A second result in the same turn adds to what the turn already spent.
        let mut d = total(0.3);
        usage.apply_cost(&mut d, 0.2);
        assert!((d.cost_usd.unwrap() - 0.3).abs() < 1e-9);
    }

    #[test]
    fn cache_counts_down_warns_then_goes_cold() {
        let stats = SessionStats::from_turns(&[turn(0, 0, None)]);
        let ttl = Some(300_000);
        assert!(matches!(
            cache_state(&stats, ttl, 100_000, false),
            Some(CacheState::Warm { warning: false, .. })
        ));
        assert!(matches!(
            cache_state(&stats, ttl, 250_000, false),
            Some(CacheState::Warm { warning: true, .. })
        ));
        assert_eq!(
            cache_state(&stats, ttl, 300_000, false),
            Some(CacheState::Cold)
        );
        assert_eq!(cache_state(&stats, ttl, 0, true), Some(CacheState::Live));
        assert_eq!(cache_state(&stats, None, 0, false), None);
        assert_eq!(format_countdown(252_000), "4:12");
    }

    #[test]
    fn compaction_window_drives_meter_and_tooltip_while_keeping_full_capacity_ratio() {
        let usage = Usage {
            used: 234_000,
            window: Some(1_000_000),
            compaction_window: Some(400_000),
            ..Default::default()
        };
        assert!((usage.ratio().unwrap() - 0.234).abs() < 1e-6);
        assert!((usage.meter_ratio().unwrap() - 0.585).abs() < 1e-6);
        assert_eq!(
            usage.tooltip(),
            ContextTooltip {
                headline: "59% of auto-compaction window".into(),
                detail: "234K / 400K tokens".into(),
                capacity: Some("Full model capacity: 1M tokens".into()),
            }
        );

        // Plain readings without a compaction window remain untouched.
        let plain = Usage {
            used: 176_000,
            window: Some(256_000),
            ..Default::default()
        };
        assert!((plain.meter_ratio().unwrap() - 0.6875).abs() < 1e-6);
        assert_eq!(
            plain.tooltip(),
            ContextTooltip {
                headline: "69% context used".into(),
                detail: "176K / 256K tokens".into(),
                capacity: None,
            }
        );

        // Works when full model capacity is unknown.
        let partial = Usage {
            used: 200_000,
            compaction_window: Some(400_000),
            ..Default::default()
        };
        assert!((partial.meter_ratio().unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(
            partial.tooltip(),
            ContextTooltip {
                headline: "50% of auto-compaction window".into(),
                detail: "200K / 400K tokens".into(),
                capacity: None,
            }
        );

        // Clamps a compaction window wider than full capacity for display, without mutating stored value.
        let mut wide = Usage {
            used: 500_000,
            window: Some(1_000_000),
            ..Default::default()
        };
        wide.set_compaction_window(Some(2_000_000));
        assert_eq!(wide.compaction_window, Some(2_000_000));
        assert_eq!(wide.effective_compaction_window(), Some(1_000_000));
        assert!((wide.meter_ratio().unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(wide.tooltip().detail, "500K / 1M tokens");

        // Caps meter ratio at 1.0 when usage overruns the compaction window.
        let overrun = Usage {
            used: 450_000,
            window: Some(1_000_000),
            compaction_window: Some(400_000),
            ..Default::default()
        };
        assert_eq!(overrun.meter_ratio(), Some(1.));

        // Survives used/window merge, clears on None or 0, never serializes.
        let mut merged = usage;
        merged.merge(Some(250_000), Some(1_200_000));
        assert_eq!(merged.compaction_window, Some(400_000));
        let json = serde_json::to_value(merged).unwrap();
        assert!(json.get("compaction_window").is_none());
        merged.set_compaction_window(Some(0));
        assert_eq!(merged.compaction_window, None);
        merged.set_compaction_window(Some(400_000));
        merged.set_compaction_window(None);
        assert_eq!(merged.compaction_window, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_compacted_reads_snake_and_camel_case_post_tokens() {
        assert_eq!(
            claude_compacted(&json!({
                "type": "system",
                "subtype": "compact_boundary",
                "compact_metadata": {
                    "trigger": "manual",
                    "pre_tokens": 149_697,
                    "post_tokens": 6_316
                }
            })),
            Some(6_316)
        );
        assert_eq!(
            claude_compacted(&json!({
                "type": "system",
                "subtype": "compact_boundary",
                "compactMetadata": {
                    "trigger": "auto",
                    "preTokens": 197_378,
                    "postTokens": 19_436
                }
            })),
            Some(19_436)
        );
        assert_eq!(
            claude_compacted(&json!({
                "type": "system",
                "subtype": "compact_boundary",
                "compact_metadata": { "trigger": "manual", "pre_tokens": 1000, "post_tokens": 0 }
            })),
            None
        );
        assert_eq!(
            claude_compacted(&json!({ "type": "system", "subtype": "compact_boundary" })),
            None
        );
    }
}
