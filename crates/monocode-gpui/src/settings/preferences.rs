//! App-wide preferences the Settings pages edit. The fields and defaults
//! live in `monocode_core::prefs_schema`, which the desktop import fills too.
use crate::theme::{DiffPalette, ThemeInput, ThemeMode};
use monocode_core::{catalog, prefs_schema, provider::Kind};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
};

pub(crate) use prefs_schema::{ModelChoice, UI_SCALE_PERCENTS};

macro_rules! pref_enum {
    ($name:ident { $($variant:ident => $id:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub(crate) enum $name {
            #[default]
            $($variant,)+
        }
        impl $name {
            pub(crate) fn parse(id: &str) -> Self {
                match id {
                    $($id => Self::$variant,)+
                    _ => Self::default(),
                }
            }
            pub(crate) const fn id(self) -> &'static str {
                match self {
                    $(Self::$variant => $id,)+
                }
            }
        }
    };
}

// Keep the first variant as each enum's default so `parse` falls back cleanly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TranscriptLayout {
    #[default]
    Chat,
    Full,
}
impl TranscriptLayout {
    pub(crate) fn parse(id: &str) -> Self {
        match id {
            "full" => Self::Full,
            _ => Self::Chat,
        }
    }
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Full => "full",
        }
    }
}

pref_enum!(FollowUpMode { Steer => "steer", Queue => "queue" });
pref_enum!(ModelControls { Menu => "menu", Beside => "beside" });
pref_enum!(FileViewMode { Preview => "preview", Source => "source" });
pref_enum!(FileTabMode { Pane => "pane", Workspace => "workspace" });
pref_enum!(DiffViewMode { Editor => "editor", Unified => "unified" });
pref_enum!(EmptySession { Ink => "ink", Games => "games", None => "none" });
pref_enum!(TerminalPlacement { Bottom => "bottom", Panel => "panel", Title => "title" });

/// The schema as a GPUI global; the orphan rule keeps `Global` off the
/// core type.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Preferences {
    #[serde(flatten)]
    schema: prefs_schema::Preferences,
    /// Notices to paired phones wait until this Mac has sat idle, or locked.
    pub phone_alerts_when_away: bool,
    /// How long the Mac sits idle before it counts as away, in minutes.
    pub phone_away_minutes: u32,
    /// Models left out of the model picker unless a search names them.
    pub hidden_models: Vec<ModelChoice>,
    /// Project-scoped hidden models, keyed by project cwd.
    pub project_hidden_models: HashMap<String, Vec<ModelChoice>>,
    /// How new chats pick a model when the project names none: "last",
    /// "default" or "pinned". `None` predates the setting; see `new_chat_mode`.
    pub new_chat_model: Option<String>,
    /// The last model picked for each provider, `None` for its default.
    pub last_models: HashMap<String, Option<String>>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            schema: prefs_schema::Preferences::default(),
            phone_alerts_when_away: true,
            phone_away_minutes: 3,
            hidden_models: Vec::new(),
            project_hidden_models: HashMap::new(),
            new_chat_model: None,
            last_models: HashMap::new(),
        }
    }
}

impl From<prefs_schema::Preferences> for Preferences {
    fn from(schema: prefs_schema::Preferences) -> Self {
        Self {
            schema,
            phone_alerts_when_away: true,
            phone_away_minutes: 3,
            hidden_models: Vec::new(),
            project_hidden_models: HashMap::new(),
            new_chat_model: None,
            last_models: HashMap::new(),
        }
    }
}

impl Deref for Preferences {
    type Target = prefs_schema::Preferences;
    fn deref(&self) -> &Self::Target {
        &self.schema
    }
}

impl DerefMut for Preferences {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.schema
    }
}

impl gpui::Global for Preferences {}

impl Preferences {
    /// Set the global preferences only when they changed, returning whether
    /// observers were notified.
    pub(crate) fn set(prefs: Self, cx: &mut gpui::App) -> bool {
        if cx.try_global::<Self>() == Some(&prefs) {
            return false;
        }
        cx.set_global(prefs);
        true
    }

    /// Single mutating entry point for widget and view writes to global preferences.
    pub(crate) fn update(cx: &mut gpui::App, change: impl FnOnce(&mut Self)) -> bool {
        let Some(current) = cx.try_global::<Self>() else {
            return false;
        };
        let mut next = current.clone();
        change(&mut next);
        if &next == current {
            return false;
        }
        cx.set_global(next);
        true
    }

    pub(crate) fn apply_workspace_theme(&mut self, id: String) {
        (
            self.theme_hue,
            self.theme_saturation,
            self.theme_dark_lightness,
        ) = crate::theme::preset_tint(&id);
        self.workspace_theme = id;
    }

    pub(crate) fn theme_mode(&self) -> ThemeMode {
        ThemeMode::parse(&self.theme)
    }
    pub(crate) fn diff_palette_mode(&self) -> DiffPalette {
        DiffPalette::parse(&self.diff_palette)
    }
    pub(crate) fn transcript_layout_mode(&self) -> TranscriptLayout {
        TranscriptLayout::parse(&self.transcript_layout)
    }
    pub(crate) fn follow_up_mode(&self) -> FollowUpMode {
        FollowUpMode::parse(&self.follow_up)
    }
    pub(crate) fn model_controls_mode(&self) -> ModelControls {
        ModelControls::parse(&self.model_controls)
    }
    pub(crate) fn file_view_mode_kind(&self) -> FileViewMode {
        FileViewMode::parse(&self.file_view_mode)
    }
    pub(crate) fn file_tab_mode(&self) -> FileTabMode {
        FileTabMode::parse(&self.file_tabs)
    }
    pub(crate) fn diff_view_mode(&self) -> DiffViewMode {
        DiffViewMode::parse(&self.diff_view)
    }
    pub(crate) fn empty_session_fill(&self) -> EmptySession {
        EmptySession::parse(&self.empty_session)
    }
    pub(crate) fn terminal_placement_kind(&self) -> TerminalPlacement {
        TerminalPlacement::parse(&self.terminal_placement)
    }

    pub(crate) fn theme_input(&self) -> ThemeInput<'_> {
        ThemeInput {
            theme: self.theme_mode(),
            workspace_theme: &self.workspace_theme,
            accent_color: self.accent_color.as_deref(),
            hue: self.theme_hue,
            saturation: self.theme_saturation,
            dark_lightness: self.theme_dark_lightness,
            sidebar_opacity: self.sidebar_opacity,
            body_glass: self.body_glass,
            diff_palette: self.diff_palette_mode(),
        }
    }

    pub(crate) fn wayland_decorations(&self, compositor: &str) -> Option<gpui::WindowDecorations> {
        (compositor == "Wayland").then_some(if self.wayland_window_decorations {
            gpui::WindowDecorations::Server
        } else {
            gpui::WindowDecorations::Client
        })
    }

    pub(crate) fn autocorrect_in(cx: &gpui::App) -> bool {
        cx.try_global::<Self>().is_some_and(|p| p.autocorrect)
    }
    pub(crate) fn word_wrap_in(cx: &gpui::App) -> bool {
        cx.try_global::<Self>().is_none_or(|p| p.file_word_wrap)
    }
    pub(crate) fn set_word_wrap(wrap: bool, cx: &mut gpui::App) {
        Self::update(cx, |p| p.file_word_wrap = wrap);
    }
    pub(crate) fn autosave_in(cx: &gpui::App) -> bool {
        cx.try_global::<Self>().is_some_and(|p| p.autosave)
    }
    pub(crate) fn format_on_save_in(cx: &gpui::App) -> bool {
        cx.try_global::<Self>().is_none_or(|p| p.format_on_save)
    }
    pub(crate) fn view_mode_in(cx: &gpui::App) -> FileViewMode {
        cx.try_global::<Self>()
            .map_or(FileViewMode::Preview, Self::file_view_mode_kind)
    }
    pub(crate) fn set_view_mode(mode: FileViewMode, cx: &mut gpui::App) {
        Self::update(cx, |p| p.file_view_mode = mode.id().into());
    }
    pub(crate) fn disabled_skills_in(cx: &gpui::App) -> Vec<String> {
        cx.try_global::<Self>()
            .map(|p| p.disabled_skill_paths.clone())
            .unwrap_or_default()
    }
    pub(crate) fn follow_up_in(cx: &gpui::App) -> FollowUpMode {
        cx.try_global::<Self>()
            .map_or(FollowUpMode::Steer, Self::follow_up_mode)
    }
    pub(crate) fn model_controls_in(cx: &gpui::App) -> ModelControls {
        cx.try_global::<Self>()
            .map_or(ModelControls::Menu, Self::model_controls_mode)
    }
    pub(crate) fn empty_session_in(cx: &gpui::App) -> EmptySession {
        cx.try_global::<Self>().map_or(EmptySession::Ink, |p| {
            if p.chat_background.is_some() {
                EmptySession::None
            } else {
                p.empty_session_fill()
            }
        })
    }
    pub(crate) fn composer_mascot_in(cx: &gpui::App) -> bool {
        cx.try_global::<Self>().is_none_or(|p| p.composer_mascot)
    }
    pub(crate) fn claude_hooks_in(cx: &gpui::App) -> bool {
        cx.try_global::<Self>().is_none_or(|p| p.claude_hooks)
    }
    pub(crate) fn diff_view_in(cx: &gpui::App) -> DiffViewMode {
        cx.try_global::<Self>()
            .map_or(DiffViewMode::Editor, Self::diff_view_mode)
    }
    pub(crate) fn picker_tab_in(cx: &gpui::App) -> Option<&str> {
        cx.try_global::<Self>()
            .and_then(|p| p.model_picker_tab.as_deref())
    }
    pub(crate) fn set_picker_tab(tab: Option<String>, cx: &mut gpui::App) {
        Self::update(cx, |p| p.model_picker_tab = tab);
    }
    pub(crate) fn favorites_in(cx: &gpui::App) -> &[ModelChoice] {
        cx.try_global::<Self>()
            .map_or(&[], |p| p.favorite_models.as_slice())
    }
    pub(crate) fn recents_in(cx: &gpui::App) -> &[ModelChoice] {
        cx.try_global::<Self>()
            .map_or(&[], |p| p.recent_models.as_slice())
    }
    pub(crate) fn default_access_id_in(cx: &gpui::App) -> Option<&str> {
        cx.try_global::<Self>()
            .and_then(|p| p.default_access.as_deref())
    }
    pub(crate) fn provider_effort_in(provider: &str, cx: &gpui::App) -> Option<String> {
        cx.try_global::<Self>()
            .and_then(|p| p.provider_efforts.get(provider).cloned())
    }
    pub(crate) fn set_provider_effort(
        provider: String,
        effort: Option<String>,
        cx: &mut gpui::App,
    ) {
        Self::update(cx, |p| {
            if let Some(value) = effort {
                p.provider_efforts.insert(provider, value);
            } else {
                p.provider_efforts.remove(&provider);
            }
        });
    }
    pub(crate) fn hidden_for_cwd_in(cwd: &str, cx: &gpui::App) -> Vec<String> {
        cx.try_global::<Self>()
            .map(|p| p.hidden_for(cwd))
            .unwrap_or_default()
    }
    /// The models hidden globally and for this project.
    pub(crate) fn hidden_models_for(&self, project: &str) -> Vec<ModelChoice> {
        let mut hidden = self.hidden_models.clone();
        if let Some(choices) = self.project_hidden_models.get(project) {
            for choice in choices {
                if !hidden.contains(choice) {
                    hidden.push(choice.clone());
                }
            }
        }
        hidden
    }
    pub(crate) fn hidden_models_for_cwd_in(cwd: &str, cx: &gpui::App) -> Vec<ModelChoice> {
        cx.try_global::<Self>()
            .map(|p| p.hidden_models_for(cwd))
            .unwrap_or_default()
    }
    /// Before the setting existed a chosen default model was the only way to
    /// steer new chats, so keep honoring it for anyone who set one.
    pub(crate) fn new_chat_mode(&self) -> &str {
        match self.new_chat_model.as_deref() {
            Some(mode @ ("last" | "default" | "pinned")) => mode,
            _ if !self.default_models.is_empty() => "pinned",
            _ => "last",
        }
    }
    /// The model a new chat starts on; `None` leaves it to the provider.
    /// The project's model wins, then the mode's choice. Last used skips a
    /// model hidden since, and with no history falls back to the first favorite.
    pub(crate) fn model_for_new_chat(&self, provider: &str, project: &str) -> Option<String> {
        if let Some(model) = self.project_model(provider, project) {
            return Some(model);
        }
        match self.new_chat_mode() {
            "pinned" => self.default_models.get(provider).cloned(),
            "default" => None,
            _ => {
                let kind = Kind::from_id(provider);
                let hidden = self.hidden_models_for(project);
                let shown = |model: &Option<String>| {
                    model
                        .as_deref()
                        .is_none_or(|id| !model_is_hidden(&hidden, kind, id))
                };
                // Recents seed the choice for picks made before `last_models`.
                let last = self.last_models.get(provider).or_else(|| {
                    self.recent_models
                        .iter()
                        .find(|c| c.provider == provider)
                        .map(|c| &c.model)
                });
                match last.filter(|model| shown(model)) {
                    Some(model) => model.clone(),
                    None => self
                        .favorite_models
                        .iter()
                        .find(|c| c.provider == provider && c.model.is_some() && shown(&c.model))
                        .and_then(|c| c.model.clone()),
                }
            }
        }
    }
    /// The model for unattended runs (automations, Monos), which should not
    /// drift with whatever was last tried in a chat.
    pub(crate) fn stable_model(&self, provider: &str, project: &str) -> Option<String> {
        self.project_model(provider, project).or_else(|| {
            (self.new_chat_mode() == "pinned")
                .then(|| self.default_models.get(provider).cloned())
                .flatten()
        })
    }
    fn project_model(&self, provider: &str, project: &str) -> Option<String> {
        self.project_providers
            .get(project)
            .and_then(|p| p.models.get(provider))
            .cloned()
    }
}

/// Whether `model` matches any hidden entry for `kind`, honoring normalized
/// provider spellings and cached alias targets.
pub(crate) fn model_is_hidden(hidden: &[ModelChoice], kind: Kind, model: &str) -> bool {
    hidden.iter().any(|choice| {
        choice.provider == kind.id()
            && choice
                .model
                .as_deref()
                .is_some_and(|hidden_id| catalog::same_cached_model(kind, hidden_id, model))
    })
}

#[cfg(test)]
mod tests {
    use super::Preferences;
    use crate::settings::PALETTES;

    #[test]
    fn decoration_requests_are_scoped_to_the_wayland_backend() {
        for enabled in [true, false] {
            let prefs = Preferences::from(monocode_core::prefs_schema::Preferences {
                wayland_window_decorations: enabled,
                ..Default::default()
            });
            for compositor in ["X11", "Headless", ""] {
                assert_eq!(prefs.wayland_decorations(compositor), None);
            }
            assert_eq!(
                prefs.wayland_decorations("Wayland"),
                Some(if enabled {
                    gpui::WindowDecorations::Server
                } else {
                    gpui::WindowDecorations::Client
                })
            );
        }
    }

    #[test]
    fn decorations_default_persist_and_restore() {
        let mut prefs: Preferences = serde_json::from_str("{}").unwrap();
        assert!(prefs.wayland_window_decorations);
        prefs.wayland_window_decorations = false;
        let saved = serde_json::to_string(&prefs).unwrap();
        let mut restored: Preferences = serde_json::from_str(&saved).unwrap();
        assert!(!restored.wayland_window_decorations);
        restored.restore_appearance();
        assert!(restored.wayland_window_decorations);
    }

    #[test]
    fn the_import_accepts_exactly_the_themes_the_palettes_define() {
        let palettes: Vec<_> = PALETTES.iter().map(|(id, ..)| *id).collect();
        assert_eq!(palettes, monocode_core::prefs_schema::WORKSPACE_THEMES);
    }

    #[test]
    fn typed_enums_parse_known_values_and_fall_back_to_default() {
        use super::*;
        use crate::theme::{DiffPalette, ThemeMode};
        assert_eq!(ThemeMode::parse("light"), ThemeMode::Light);
        assert_eq!(ThemeMode::parse("system"), ThemeMode::System);
        assert_eq!(ThemeMode::parse("unknown"), ThemeMode::Dark);
        assert_eq!(DiffPalette::parse("colorblind"), DiffPalette::Colorblind);
        assert_eq!(
            DiffPalette::parse("high-contrast"),
            DiffPalette::HighContrast
        );
        assert_eq!(DiffPalette::parse("unknown"), DiffPalette::Default);
        assert_eq!(TranscriptLayout::parse("full"), TranscriptLayout::Full);
        assert_eq!(TranscriptLayout::parse("unknown"), TranscriptLayout::Chat);
        assert_eq!(FollowUpMode::parse("queue"), FollowUpMode::Queue);
        assert_eq!(FollowUpMode::parse("unknown"), FollowUpMode::Steer);
        assert_eq!(ModelControls::parse("beside"), ModelControls::Beside);
        assert_eq!(ModelControls::parse("unknown"), ModelControls::Menu);
        assert_eq!(FileViewMode::parse("source"), FileViewMode::Source);
        assert_eq!(FileViewMode::parse("unknown"), FileViewMode::Preview);
        assert_eq!(FileTabMode::parse("workspace"), FileTabMode::Workspace);
        assert_eq!(FileTabMode::parse("unknown"), FileTabMode::Pane);
        assert_eq!(DiffViewMode::parse("unified"), DiffViewMode::Unified);
        assert_eq!(DiffViewMode::parse("unknown"), DiffViewMode::Editor);
        assert_eq!(EmptySession::parse("games"), EmptySession::Games);
        assert_eq!(EmptySession::parse("none"), EmptySession::None);
        assert_eq!(EmptySession::parse("unknown"), EmptySession::Ink);
        assert_eq!(TerminalPlacement::parse("panel"), TerminalPlacement::Panel);
        assert_eq!(TerminalPlacement::parse("title"), TerminalPlacement::Title);
        assert_eq!(
            TerminalPlacement::parse("unknown"),
            TerminalPlacement::Bottom
        );
    }

    #[test]
    fn zoom_scale_clamps_to_ui_scale_percent_bounds() {
        let min = super::UI_SCALE_PERCENTS[0];
        let max = *super::UI_SCALE_PERCENTS.last().unwrap();
        let low = Preferences::from(monocode_core::prefs_schema::Preferences {
            ui_scale: 1,
            ..Default::default()
        });
        let high = Preferences::from(monocode_core::prefs_schema::Preferences {
            ui_scale: 999,
            ..Default::default()
        });
        assert_eq!(low.zoom_scale(), min as f32 / 100.);
        assert_eq!(high.zoom_scale(), max as f32 / 100.);
    }

    #[gpui::test]
    fn preferences_update_is_a_noop_when_nothing_changes(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            assert!(!Preferences::update(cx, |_| {}));
            assert!(Preferences::set(Preferences::default(), cx));
            assert!(!Preferences::set(Preferences::default(), cx));
            assert!(!Preferences::update(cx, |_| {}));
            assert!(Preferences::update(cx, |p| p.sounds = false));
        });
    }

    #[test]
    fn phone_presence_preferences_round_trip_and_default_on_legacy_json() {
        let legacy: Preferences = serde_json::from_str(r#"{"sounds":false}"#).unwrap();
        assert!(!legacy.sounds);
        assert!(legacy.phone_alerts_when_away);
        assert_eq!(legacy.phone_away_minutes, 3);

        let custom = Preferences {
            phone_alerts_when_away: false,
            phone_away_minutes: 10,
            ..Default::default()
        };
        let json = serde_json::to_string(&custom).unwrap();
        let restored: Preferences = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, custom);
    }

    fn choice(provider: &str, model: &str) -> super::ModelChoice {
        super::ModelChoice {
            provider: provider.into(),
            model: Some(model.into()),
        }
    }

    #[test]
    fn a_default_model_set_before_the_setting_keeps_new_chats_pinned() {
        let mut prefs = Preferences::default();
        assert_eq!(prefs.new_chat_mode(), "last");
        prefs
            .default_models
            .insert("claude".into(), "sonnet".into());
        assert_eq!(prefs.new_chat_mode(), "pinned");
        assert_eq!(
            prefs.model_for_new_chat("claude", "/work").as_deref(),
            Some("sonnet")
        );
        prefs.new_chat_model = Some("last".into());
        assert_eq!(prefs.new_chat_mode(), "last");
    }

    #[test]
    fn last_used_is_per_provider_and_the_project_model_wins() {
        let mut prefs = Preferences::from(monocode_core::prefs_schema::Preferences {
            recent_models: vec![choice("codex", "gpt-mini"), choice("claude", "opus")],
            ..Default::default()
        });
        // Recents answer until a pick records the provider's last model.
        assert_eq!(
            prefs.model_for_new_chat("claude", "/work").as_deref(),
            Some("opus")
        );
        prefs
            .last_models
            .insert("claude".into(), Some("sonnet".into()));
        prefs.last_models.insert("codex".into(), None);
        assert_eq!(
            prefs.model_for_new_chat("claude", "/work").as_deref(),
            Some("sonnet")
        );
        assert_eq!(prefs.model_for_new_chat("codex", "/work"), None);
        prefs
            .project_providers
            .entry("/work".into())
            .or_default()
            .models
            .insert("claude".into(), "haiku".into());
        assert_eq!(
            prefs.model_for_new_chat("claude", "/work").as_deref(),
            Some("haiku")
        );
        assert_eq!(
            prefs.model_for_new_chat("claude", "/other").as_deref(),
            Some("sonnet")
        );
    }

    #[test]
    fn a_hidden_or_missing_last_model_falls_back_to_a_favorite() {
        let mut prefs = Preferences::from(monocode_core::prefs_schema::Preferences {
            favorite_models: vec![choice("codex", "gpt-big"), choice("claude", "sonnet")],
            ..Default::default()
        });
        assert_eq!(
            prefs.model_for_new_chat("claude", "/work").as_deref(),
            Some("sonnet")
        );
        assert_eq!(prefs.model_for_new_chat("grok", "/work"), None);
        prefs
            .last_models
            .insert("claude".into(), Some("opus".into()));
        prefs.hidden_models.push(choice("claude", "opus"));
        assert_eq!(
            prefs.model_for_new_chat("claude", "/work").as_deref(),
            Some("sonnet")
        );
    }

    #[test]
    fn provider_default_and_unattended_runs_ignore_the_last_pick() {
        let mut prefs = Preferences::from(monocode_core::prefs_schema::Preferences {
            default_models: std::collections::HashMap::from([("claude".into(), "sonnet".into())]),
            ..Default::default()
        });
        prefs.new_chat_model = Some("default".into());
        prefs.last_models =
            std::collections::HashMap::from([("claude".into(), Some("opus".into()))]);
        assert_eq!(prefs.model_for_new_chat("claude", "/work"), None);
        assert_eq!(prefs.stable_model("claude", "/work"), None);
        prefs.new_chat_model = Some("last".into());
        assert_eq!(prefs.stable_model("claude", "/work"), None);
        prefs.new_chat_model = Some("pinned".into());
        assert_eq!(
            prefs.stable_model("claude", "/work").as_deref(),
            Some("sonnet")
        );
    }

    #[test]
    fn hidden_models_match_normalized_provider_spellings() {
        let mut prefs = Preferences::default();
        prefs
            .last_models
            .insert("claude".into(), Some("claude-opus-4-6".into()));
        prefs
            .project_hidden_models
            .insert("/work".into(), vec![choice("claude", "claude:opus-4.6")]);
        assert_eq!(prefs.model_for_new_chat("claude", "/work"), None);
        assert_eq!(
            prefs.model_for_new_chat("claude", "/other").as_deref(),
            Some("claude-opus-4-6")
        );
    }
}
