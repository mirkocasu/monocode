//! Composer settings and approval decisions shared by the native view and transports.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccessMode {
    ReadOnly,
    #[default]
    Supervised,
    AutoAcceptEdits,
    Auto,
    FullAccess,
}
impl AccessMode {
    pub const ALL: [Self; 5] = [
        Self::ReadOnly,
        Self::Supervised,
        Self::AutoAcceptEdits,
        Self::Auto,
        Self::FullAccess,
    ];
    /// The modes a quick launch, an automation or the phone can pick; only
    /// the conversation's own access menu also offers Read-only.
    pub const CHOOSABLE: [Self; 4] = [
        Self::Supervised,
        Self::AutoAcceptEdits,
        Self::Auto,
        Self::FullAccess,
    ];
    pub fn id(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Supervised => "supervised",
            Self::AutoAcceptEdits => "auto-accept-edits",
            Self::Auto => "auto",
            Self::FullAccess => "full-access",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read-only",
            Self::Supervised => "Supervised",
            Self::AutoAcceptEdits => "Auto-accept edits",
            Self::Auto => "Auto",
            Self::FullAccess => "Full access",
        }
    }
    /// What `models.list` tells an agent about the mode.
    pub fn description(self) -> &'static str {
        match self {
            Self::ReadOnly => "Inspect without changing files",
            Self::Supervised => "Ask before changes requiring approval",
            Self::AutoAcceptEdits => "Allow file edits with approval for other actions",
            Self::Auto => "Review approvals automatically",
            Self::FullAccess => "Allow actions with full access",
        }
    }
    /// The copy the composer's access menus show under the label.
    pub fn hint(self) -> &'static str {
        match self {
            Self::ReadOnly => "Inspect without changing files.",
            Self::Supervised => "Ask before commands and file changes.",
            Self::AutoAcceptEdits => "Auto-approve edits, ask before other actions.",
            Self::Auto => "An AI reviewer can approve or deny actions.",
            Self::FullAccess => {
                "Allow commands, edits, and supported MCP confirmations in non-plan turns without prompts."
            }
        }
    }
    /// The asset name of the mode's icon.
    pub fn icon(self) -> &'static str {
        match self {
            Self::ReadOnly | Self::Supervised => "square-lock",
            Self::AutoAcceptEdits => "pencil-edit",
            Self::Auto => "sparkles",
            Self::FullAccess => "shield-alert",
        }
    }
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.id() == id)
    }
    /// Stored modes this build does not know fall back to asking first.
    pub fn from_id(id: &str) -> Self {
        Self::parse(id).unwrap_or_default()
    }
}

/// The effort ladder most providers share, weakest first. Providers may
/// advertise other values, so a session's effort stays the provider's own string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}
impl Effort {
    pub const ALL: [Self; 7] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    pub fn id(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Minimal => "Minimal",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::XHigh => "Extra High",
            Self::Max => "Max",
        }
    }
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|effort| effort.id() == id)
    }
    /// The offered level closest to `wanted`, the weaker one on a tie.
    pub fn nearest(wanted: &str, offered: &[String]) -> Option<Self> {
        let wanted = Self::parse(wanted)? as usize;
        Self::ALL
            .into_iter()
            .filter(|effort| offered.iter().any(|choice| choice == effort.id()))
            .min_by_key(|effort| (*effort as usize).abs_diff(wanted))
    }
}

/// The controls every provider shares, as they are keyed in a session's
/// stored `model_settings`.
pub mod control {
    use crate::provider::Kind;
    use std::collections::HashMap;

    pub const FAST: &str = "fast";
    pub const SERVICE_TIER: &str = "serviceTier";
    pub const THINKING: &str = "thinking";
    /// The service tier value that selects no tier.
    pub const DEFAULT_TIER: &str = "default";
    /// Every key a provider is known to keep its effort under.
    pub const EFFORT_KEYS: [&str; 7] = [
        "effort",
        "reasoning",
        "reasoningEffort",
        "reasoning_effort",
        "thought_level",
        "thinking_level",
        "variant",
    ];
    pub fn is_effort(key: &str) -> bool {
        EFFORT_KEYS.contains(&key)
    }
    /// A control that sets how hard the model thinks, whatever its shape:
    /// an effort level or Pi's thinking level.
    pub fn is_effort_control(key: &str) -> bool {
        is_effort(key) || key == THINKING
    }
    /// Every key a service tier is kept under.
    pub const SERVICE_TIER_KEYS: [&str; 2] = [SERVICE_TIER, "service_tier"];
    pub fn is_service_tier(key: &str) -> bool {
        SERVICE_TIER_KEYS.contains(&key)
    }
    /// The effort kept under any of the effort keys, the first of
    /// [`EFFORT_KEYS`] that is present.
    pub fn stored_effort(controls: &HashMap<String, String>) -> Option<&str> {
        EFFORT_KEYS
            .iter()
            .find_map(|key| controls.get(*key).map(String::as_str))
    }
    /// The service tier kept under either spelling, the first of
    /// [`SERVICE_TIER_KEYS`] that is present.
    pub fn stored_service_tier(controls: &HashMap<String, String>) -> Option<&str> {
        SERVICE_TIER_KEYS
            .iter()
            .find_map(|key| controls.get(*key).map(String::as_str))
    }
    /// Moves `controls` to `effort`. A control the provider's catalog keeps
    /// its effort under takes the new level, since some providers read it only
    /// there (OpenCode's variant); every other spelling is dropped so no stale
    /// level survives under another name.
    pub fn replace_effort(kind: Kind, controls: &mut HashMap<String, String>, effort: &str) {
        let own = kind.facts().catalog_effort_keys;
        controls.retain(|key, _| !is_effort(key) || own.contains(&key.as_str()));
        for (key, value) in controls.iter_mut() {
            if is_effort(key) {
                effort.clone_into(value);
            }
        }
    }
    /// How an effort level reads in menus. A level the app has no name for
    /// shows as the provider spelled it.
    pub fn effort_label(value: &str) -> String {
        match value {
            "default" => "Default".into(),
            "ultra" => "Ultra".into(),
            "ultracode" => "Ultracode".into(),
            "ultrathink" => "Ultrathink".into(),
            other => super::Effort::parse(other)
                .map_or_else(|| other.to_owned(), |effort| effort.label().to_owned()),
        }
    }
    /// Whether `key` is the effort control of some provider's host adapter.
    pub fn is_host_effort(key: &str) -> bool {
        Kind::ALL
            .into_iter()
            .any(|kind| kind.facts().effort_key == key)
    }
    /// The key holding this session's effort: the provider's own when it is
    /// stored, then any other known one, so a value is read where it was written.
    pub fn effort_key(kind: Kind, controls: &HashMap<String, String>) -> &'static str {
        let own = kind.facts().effort_key;
        std::iter::once(own)
            .chain(EFFORT_KEYS)
            .find(|key| controls.contains_key(*key))
            .unwrap_or(own)
    }
}
/// A session's persisted choices. Nothing that belongs to one turn lives here
/// (see [`TurnRequest`]), nor does the per-turn history ([`TurnReceipts`]), so
/// cloning, saving or deriving a child session never carries them along.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub account: crate::accounts::Profile,
    pub usage_limit: Option<crate::usage::Limit>,
    pub revision: u64,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access: AccessMode,
    pub fast: bool,
    pub service_tier: Option<String>,
    pub thinking: Option<bool>,
    /// Provider-advertised controls beyond the common effort/speed switches.
    pub model_settings: std::collections::HashMap<String, String>,
    pub plan: bool,
    pub operator: bool,
    /// A submitted /operator grants this thread access independently of its next draft.
    pub operator_enabled: bool,
    pub orchestrator: bool,
    pub orchestration_worker: Option<crate::orchestration::Worker>,
    pub new_worktree: bool,
    pub worktree_base: Option<String>,
    pub worktree_cwd: Option<String>,
    pub worktree_removed: bool,
    pub handoff: Option<Handoff>,
    pub pending_provider_switch: Option<ProviderSwitch>,
}

/// What each finished turn recorded about itself, keyed by the row after its
/// prompt. They live with the transcript, not with [`Settings`].
pub type TurnReceipts = std::collections::HashMap<usize, TurnInfo>;

/// What one turn needs besides the session's [`Settings`]: built for each
/// launch and never persisted, so a field added here cannot reach a saved
/// conversation, a child session or a warm-process key by accident.
#[derive(Clone, Debug, Default)]
pub struct TurnRequest {
    /// Native remote control invocation.
    pub remote_action: Option<serde_json::Value>,
    /// Isolated text-only jobs (background chores and `/btw` side questions).
    pub text_only: bool,
    /// Optional wall-clock timeout for text-only jobs. Background chores
    /// (`provider::run_text`) set `deadlines::TEXT_ONLY`; interactive `/btw`
    /// turns leave it `None` because the user can cancel them directly.
    pub text_deadline: Option<std::time::Duration>,
    /// Transport-only context (for example selected MCP servers). The raw user
    /// message remains the transcript and queue label.
    pub prepared_prompt: Option<String>,
    /// Immutable identity captured for this newly submitted turn.
    pub turn_model: Option<TurnInfo>,
    pub disable_claude_hooks: bool,
    /// The user's disabled skills, never expanded into this turn's prompt.
    pub disabled_skill_paths: Vec<String>,
    /// Credentials and endpoints of the app bridges the turn may call.
    pub environment: std::collections::HashMap<String, String>,
    pub mono: Option<MonoContext>,
    pub mono_message_id: Option<String>,
    pub mono_sent_at: Option<u64>,
    pub internal_message: bool,
    /// The app action that sent the prompt, which its row records.
    pub action: Option<String>,
    pub attachments: Vec<std::path::PathBuf>,
    /// A relaunch may continue this turn if MonoCode stops while it runs.
    pub resume_after_restart: bool,
    /// This turn continues one a restart cut short. It must keep the saved
    /// provider context rather than start a fresh session without it.
    pub restart_continuation: bool,
}

impl TurnRequest {
    /// Starts the message that opens the turn, in `transcript`.
    pub fn begin_prompt(
        &self,
        transcript: &mut crate::transcript::Transcript,
        prompt: &str,
    ) -> usize {
        let at = transcript.begin_prompt(self.prompt_role(), self.prompt_sent_at(), prompt);
        transcript.rows[at].action.clone_from(&self.action);
        at
    }
    /// The role of the message that opens the turn.
    pub fn prompt_role(&self) -> crate::transcript::Role {
        if self.internal_message {
            crate::transcript::Role::MonoSystem
        } else {
            crate::transcript::Role::User
        }
    }
    /// When the prompt was sent, if the turn knows: a Mono's queued message
    /// keeps the time it was written, else the turn's own start.
    pub fn prompt_sent_at(&self) -> Option<u64> {
        self.mono
            .as_ref()
            .and(self.mono_sent_at)
            .or(self.turn_model.as_ref().and_then(|info| info.started_at))
    }
}

/// Where a provider run's reported value belongs.
pub enum Landing<'a> {
    /// The switch armed away from the run's provider and account.
    Outgoing(&'a mut ProviderSwitch),
    /// The run's provider and account are still the selected ones.
    Selected,
    /// The conversation has moved on from the run's provider or account.
    Elsewhere,
}
impl Settings {
    /// These choices for a new session on `account`: what the old session had
    /// run into, or been granted, does not follow.
    pub fn for_new_session(&self, account: crate::accounts::Profile) -> Settings {
        Settings {
            account,
            usage_limit: None,
            handoff: None,
            operator_enabled: false,
            revision: 0,
            ..self.clone()
        }
    }
    /// Where something a run on `run_provider` and `run_account` reports lands,
    /// given the provider the session is on now.
    pub fn landing(
        &mut self,
        session_provider: &str,
        run_provider: &str,
        run_account: &str,
    ) -> Landing<'_> {
        let selected = session_provider == run_provider && self.account.id == run_account;
        match self
            .pending_provider_switch
            .as_mut()
            .filter(|pending| pending.from == run_provider && pending.account.id == run_account)
        {
            Some(pending) => Landing::Outgoing(pending),
            None if selected => Landing::Selected,
            None => Landing::Elsewhere,
        }
    }
    /// Adopt stored controls, filling the common switches from their keys.
    pub fn set_controls(
        &mut self,
        kind: crate::provider::Kind,
        controls: std::collections::HashMap<String, String>,
    ) {
        self.effort = controls.get(control::effort_key(kind, &controls)).cloned();
        self.fast = controls.get(control::FAST).is_some_and(|v| v == "true");
        self.service_tier = controls.get(control::SERVICE_TIER).cloned();
        self.thinking = controls
            .get(control::THINKING)
            .and_then(|value| value.parse().ok());
        self.model_settings = controls;
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSwitch {
    pub from: String,
    /// The outgoing model's display name, for the transfer status.
    pub model_label: String,
    pub cwd: String,
    pub model: Option<String>,
    pub model_settings: std::collections::HashMap<String, String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub service_tier: Option<String>,
    pub thinking: Option<bool>,
    pub skip_outgoing_recap: bool,
    pub usage_limit: Option<crate::usage::Limit>,
    pub account: crate::accounts::Profile,
    pub provider_id: Option<String>,
}
#[derive(Clone, Debug)]
pub struct MonoContext {
    pub mono: crate::mono::Mono,
    pub root: std::path::PathBuf,
    pub executable: std::path::PathBuf,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnInfo {
    /// An accepted steer belongs to the provider run that opened this receipt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub joined_turn: Option<usize>,
    pub provider_turn_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub model_id: Option<String>,
    pub duration_ms: u64,
    /// Distinguishes a measured zero from a legacy turn without timing.
    pub duration_known: bool,
    pub started_at: Option<u64>,
    pub completed_at: Option<u64>,
    pub metrics: Option<TurnMetrics>,
}
impl TurnInfo {
    pub fn has_duration(&self) -> bool {
        self.duration_known || self.duration_ms > 0
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Handoff {
    pub from: String,
    pub brief: String,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnMetrics {
    #[serde(alias = "inputTokens")]
    pub input_tokens: u64,
    #[serde(alias = "outputTokens")]
    pub output_tokens: u64,
    #[serde(alias = "cacheReadTokens")]
    pub cache_read_tokens: u64,
    #[serde(alias = "cacheWriteTokens")]
    pub cache_write_tokens: u64,
    #[serde(alias = "cacheHitPercent")]
    pub cache_hit_percent: Option<f64>,
    #[serde(
        default,
        alias = "apiDurationMs",
        skip_serializing_if = "Option::is_none"
    )]
    pub api_duration_ms: Option<u64>,
    /// API list-price cost of this turn, from the provider's running total.
    #[serde(default, alias = "costUsd", skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Provider's running session total after this turn; `cost_usd` is its delta.
    #[serde(
        default,
        alias = "totalCostUsd",
        skip_serializing_if = "Option::is_none"
    )]
    pub total_cost_usd: Option<f64>,
}
impl TurnMetrics {
    pub fn reported(self) -> bool {
        self.input_tokens > 0
            || self.output_tokens > 0
            || self.cache_read_tokens > 0
            || self.cache_write_tokens > 0
            || self.cache_hit_percent.is_some()
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct Approval {
    /// Provider-created identity, distinct from the provider's reusable request ID.
    pub instance: u64,
    pub id: String,
    pub title: String,
    pub detail: String,
    pub can_remember: bool,
    pub remember_scope: Option<String>,
}
pub fn next_approval_instance() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
#[derive(Clone, Debug)]
pub enum Decision {
    Steer(crate::follow_up::Message),
    Allow,
    Session,
    Always,
    Deny,
    Answer(Vec<Vec<String>>),
    KeepOpen,
    /// Stop the one background task whose id is the control's `id`.
    StopTask,
}
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    pub description: String,
    pub preview: Option<String>,
}
impl QuestionOption {
    /// Trims leading blank newlines and trailing whitespace while preserving
    /// leading indentation (for ASCII mockups and code snippets).
    pub fn normalize_preview(raw: Option<&str>) -> Option<String> {
        let raw = raw?;
        if raw.trim().is_empty() {
            return None;
        }
        let trimmed = raw.trim_start_matches('\n').trim_end();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionItem {
    pub id: String,
    pub prompt: String,
    pub multiple: bool,
    pub allow_custom: bool,
    pub options: Vec<QuestionOption>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub id: String,
    pub title: String,
    pub items: Vec<QuestionItem>,
    pub auto_resolve_at: Option<u64>,
}
pub struct Control {
    /// Bind a displayed approval decision to the instance the user reviewed.
    /// Protocol-owned actions and question responses do not bind an approval.
    pub approval_instance: Option<u64>,
    pub id: String,
    pub decision: Decision,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Kind;
    use std::collections::HashMap;

    #[test]
    fn a_turns_prompt_takes_its_role_and_send_time_from_the_turn() {
        use crate::transcript::Role;
        let mut turn = TurnRequest::default();
        assert_eq!(
            (turn.prompt_role(), turn.prompt_sent_at()),
            (Role::User, None)
        );
        turn.turn_model = Some(TurnInfo {
            started_at: Some(5),
            ..Default::default()
        });
        assert_eq!(turn.prompt_sent_at(), Some(5));
        turn.mono_sent_at = Some(9);
        assert_eq!(
            turn.prompt_sent_at(),
            Some(5),
            "only a Mono's turn takes it"
        );
        turn.mono = Some(MonoContext {
            mono: Default::default(),
            root: "/root".into(),
            executable: "/bin/app".into(),
        });
        turn.internal_message = true;
        assert_eq!(
            (turn.prompt_role(), turn.prompt_sent_at()),
            (Role::MonoSystem, Some(9))
        );
    }

    #[test]
    fn access_modes_parse_their_own_ids_and_nothing_else() {
        for mode in AccessMode::ALL {
            assert_eq!(AccessMode::parse(mode.id()), Some(mode));
            assert_eq!(serde_json::to_value(mode).unwrap(), mode.id());
            assert!(!mode.label().is_empty() && !mode.description().is_empty());
        }
        assert_eq!(AccessMode::parse("Supervised"), None);
        assert_eq!(AccessMode::from_id("newer-mode"), AccessMode::Supervised);
    }

    #[test]
    fn nearest_effort_picks_an_offered_level_and_the_weaker_on_a_tie() {
        let offered = |levels: &[&str]| levels.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        assert_eq!(
            Effort::nearest("xhigh", &offered(&["low", "high", "max"])),
            Some(Effort::High)
        );
        assert_eq!(
            Effort::nearest("none", &offered(&["medium", "high"])),
            Some(Effort::Medium)
        );
        assert_eq!(Effort::nearest("ultrathink", &offered(&["low"])), None);
        assert_eq!(Effort::nearest("low", &offered(&["turbo"])), None);
    }

    #[test]
    fn a_new_session_keeps_the_choices_but_not_what_the_old_one_ran_into() {
        let old = Settings {
            usage_limit: Some(Default::default()),
            handoff: Some(Handoff {
                from: "claude".into(),
                brief: "carry on".into(),
            }),
            operator_enabled: true,
            revision: 7,
            model: Some("kept".into()),
            plan: true,
            ..Default::default()
        };
        let account = crate::accounts::Profile {
            id: "other".into(),
            root: None,
        };
        let fresh = old.for_new_session(account.clone());
        assert_eq!(fresh.account, account);
        assert_eq!(fresh.model.as_deref(), Some("kept"));
        assert!(fresh.plan);
        assert!(fresh.usage_limit.is_none() && fresh.handoff.is_none());
        assert!(!fresh.operator_enabled);
        assert_eq!(fresh.revision, 0);
    }

    #[test]
    fn a_runs_reports_land_on_the_switch_armed_away_from_it_or_on_the_selection() {
        let mut settings = Settings::default();
        assert!(matches!(
            settings.landing("codex", "codex", crate::accounts::DEFAULT),
            Landing::Selected
        ));
        assert!(matches!(
            settings.landing("codex", "claude", crate::accounts::DEFAULT),
            Landing::Elsewhere
        ));
        assert!(matches!(
            settings.landing("codex", "codex", "other-account"),
            Landing::Elsewhere
        ));
        settings.pending_provider_switch = Some(ProviderSwitch {
            from: "claude".into(),
            ..Default::default()
        });
        assert!(matches!(
            settings.landing("codex", "claude", crate::accounts::DEFAULT),
            Landing::Outgoing(_)
        ));
        assert!(
            matches!(
                settings.landing("codex", "codex", crate::accounts::DEFAULT),
                Landing::Selected
            ),
            "the incoming provider's own run is the selection"
        );
        assert!(matches!(
            settings.landing("codex", "claude", "other-account"),
            Landing::Elsewhere
        ));
    }

    #[test]
    fn effort_round_trips_through_stored_controls_for_every_provider() {
        for kind in Kind::ALL.into_iter().chain([Kind::Unknown]) {
            let key = control::effort_key(kind, &HashMap::new());
            assert_eq!(key, kind.facts().effort_key);
            assert!(control::is_effort(key), "{key} is not a known effort key");
            let mut settings = Settings::default();
            settings.set_controls(kind, [(key.to_owned(), "high".to_owned())].into());
            assert_eq!(settings.effort.as_deref(), Some("high"), "{}", kind.id());
        }
    }

    #[test]
    fn stored_controls_fill_the_common_switches() {
        let mut settings = Settings::default();
        settings.set_controls(
            Kind::Cursor,
            [
                ("reasoning", "low"),
                ("fast", "true"),
                ("serviceTier", "priority"),
                ("thinking", "false"),
                ("context", "1m"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .into(),
        );
        assert_eq!(settings.effort.as_deref(), Some("low"));
        assert!(settings.fast);
        assert_eq!(settings.service_tier.as_deref(), Some("priority"));
        assert_eq!(settings.thinking, Some(false));
        assert_eq!(settings.model_settings["context"], "1m");
    }

    #[test]
    fn a_provider_reads_its_own_effort_key_before_a_stale_generic_one() {
        let controls: HashMap<String, String> = [("effort", "low"), ("reasoningEffort", "xhigh")]
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .into();
        assert_eq!(
            control::effort_key(Kind::Codex, &controls),
            "reasoningEffort"
        );
        assert_eq!(control::effort_key(Kind::Claude, &controls), "effort");
        let variant: HashMap<String, String> = [("variant".to_owned(), "max".to_owned())].into();
        assert_eq!(control::effort_key(Kind::OpenCode, &variant), "variant");
    }

    #[test]
    fn every_access_mode_and_effort_reads_the_same_everywhere() {
        for mode in AccessMode::ALL {
            assert!(!mode.hint().is_empty() && !mode.icon().is_empty());
            assert_eq!(AccessMode::parse(mode.id()), Some(mode));
        }
        assert_eq!(AccessMode::FullAccess.icon(), "shield-alert");
        for effort in Effort::ALL {
            assert_eq!(control::effort_label(effort.id()), effort.label());
        }
        assert_eq!(control::effort_label("xhigh"), "Extra High");
        assert_eq!(control::effort_label("default"), "Default");
        assert_eq!(control::effort_label("ultrathink"), "Ultrathink");
        assert_eq!(control::effort_label("custom-tier"), "custom-tier");
    }

    #[test]
    fn the_service_tier_is_read_under_either_spelling() {
        let stored = |key: &str| HashMap::from([(key.to_owned(), "priority".to_owned())]);
        assert_eq!(
            control::stored_service_tier(&stored("serviceTier")),
            Some("priority")
        );
        assert_eq!(
            control::stored_service_tier(&stored("service_tier")),
            Some("priority")
        );
        assert_eq!(control::stored_service_tier(&stored("fast")), None);
    }

    #[test]
    fn a_replaced_effort_stays_where_the_provider_reads_it_and_nowhere_stale() {
        let stored = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect()
        };
        let mut opencode = stored(&[("variant", "low"), ("reasoning", "low"), ("agent", "build")]);
        assert_eq!(control::stored_effort(&opencode), Some("low"));
        control::replace_effort(Kind::OpenCode, &mut opencode, "max");
        assert_eq!(opencode, stored(&[("variant", "max"), ("agent", "build")]));

        let mut claude = stored(&[
            ("variant", "low"),
            ("reasoning_effort", "low"),
            ("fast", "true"),
        ]);
        control::replace_effort(Kind::Claude, &mut claude, "high");
        assert_eq!(claude, stored(&[("fast", "true")]));
        assert_eq!(control::stored_effort(&claude), None);

        let mut pi = stored(&[("thinking", "low")]);
        control::replace_effort(Kind::Pi, &mut pi, "high");
        assert_eq!(pi, stored(&[("thinking", "low")]));

        assert!(control::is_effort_control("thinking") && !control::is_effort("thinking"));
        assert!(control::is_service_tier("service_tier"));
    }
}
