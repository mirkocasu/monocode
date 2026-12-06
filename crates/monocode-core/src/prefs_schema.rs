//! The persisted preferences schema: field names, defaults, value lists and
//! the one-time migrations of older saves. The native app reads and writes it
//! and the desktop import fills it, so both sides name every field once.
use crate::{project_appearance::ProjectTheme, provider::Kind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    // General
    pub sounds: bool,
    pub notifications: bool,
    pub project_notifications: Value,
    pub notification_projects: Value,
    pub file_tabs: String,
    pub file_word_wrap: bool,
    pub file_view_mode: String,
    pub tab_animations: bool,
    pub notes: bool,
    pub quick_composer: bool,
    /// Global search floats as a command panel instead of opening a page.
    pub search_panel: bool,
    pub working_agents: bool,
    pub close_to_tray: bool,
    /// Running an action shows the terminal it runs in.
    pub action_opens_terminal: bool,
    /// Where terminals open: "bottom" (the dock), "panel" (the right panel's
    /// Terminal tab) or "title" (their own title bar tabs).
    pub terminal_placement: String,
    // Appearance
    pub theme: String,
    pub wayland_window_decorations: bool,
    pub workspace_theme: String,
    pub accent_color: Option<String>,
    pub diff_palette: String,
    pub theme_hue: u32,
    pub theme_saturation: u32,
    pub theme_dark_lightness: u32,
    pub sidebar_opacity: u32,
    pub body_glass: bool,
    pub chat_background: Option<String>,
    pub chat_background_effect: String,
    pub chat_background_scope: String,
    pub chat_background_empty: u32,
    pub chat_background_session: u32,
    pub ui_scale: u32,
    pub show_excluded_files: bool,
    // Chat
    pub transcript_layout: String,
    pub anchor_prompts: bool,
    pub paced_reveal: bool,
    /// Tool groups stay closed, even while they run, until clicked open.
    pub collapse_tool_groups: bool,
    /// A finished reply folds its work under "worked for"; off keeps the
    /// text and tool groups inline.
    pub fold_finished_work: bool,
    pub follow_up: String,
    pub model_controls: String,
    pub autocorrect: bool,
    pub format_on_save: bool,
    pub autosave: bool,
    pub diff_view: String,
    pub composer_mascot: bool,
    /// What fills an empty session: "ink", "games" or "none".
    pub empty_session: String,
    // Providers
    pub show_remaining_usage: bool,
    pub mask_emails: bool,
    pub idle_agents: u32,
    pub claude_hooks: bool,
    /// Experimental: report Monocode instead of `sdk-cli` as Claude's entrypoint.
    pub claude_entrypoint: bool,
    pub binary_paths: HashMap<String, String>,
    pub disabled_skill_paths: Vec<String>,
    pub default_provider: Option<String>,
    pub default_models: HashMap<String, String>,
    pub hidden_providers: Vec<String>,
    pub project_providers: HashMap<String, ProviderDefaults>,
    pub favorite_models: Vec<ModelChoice>,
    pub recent_models: Vec<ModelChoice>,
    pub model_picker_tab: Option<String>,
    /// The last access mode picked in a composer; new chats start with it.
    pub default_access: Option<String>,
    /// Last explicit effort choice for each provider, shared across projects.
    pub provider_efforts: HashMap<String, String>,
    /// The model for session titles, branch names, commit messages and pull
    /// requests; `None` lets each use its own harness's quick model.
    pub background_model: Option<ModelChoice>,
    // Monos
    pub monos: bool,
    pub rail_monos_pinned: bool,
    pub mono_menu_bar_icon: bool,
    // Archive
    pub show_archived: bool,
    // Keybindings: a changed shortcut, or `None` for a disabled one.
    pub keybindings: HashMap<String, Option<String>>,
}

pub const UI_SCALE_PERCENTS: [u32; 16] = [
    50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150, 160, 170, 180, 190, 200,
];

pub const THEME_MODES: [&str; 3] = ["dark", "light", "system"];
pub const FILE_TAB_MODES: [&str; 2] = ["pane", "workspace"];
pub const FILE_VIEW_MODES: [&str; 2] = ["preview", "source"];
pub const FOLLOW_UP_MODES: [&str; 2] = ["steer", "queue"];
pub const DIFF_VIEWS: [&str; 2] = ["editor", "unified"];
pub const TRANSCRIPT_LAYOUTS: [&str; 2] = ["chat", "full"];
pub const DIFF_PALETTES: [&str; 3] = ["default", "colorblind", "high-contrast"];
pub const TERMINAL_PLACEMENTS: [&str; 3] = ["bottom", "panel", "title"];
pub const WORKSPACE_THEMES: [&str; 11] = [
    "default", "harbor", "moss", "ember", "orchid", "tidepool", "dune", "rosewood", "glacier",
    "arcade", "ink",
];

/// Chat background opacity bounds and default, as fractions.
pub const BACKGROUND_OPACITY: (f64, f64, f64) = (0.05, 0.65, 0.24);

impl Default for Preferences {
    fn default() -> Self {
        Self {
            sounds: true,
            notifications: false,
            project_notifications: json!({}),
            notification_projects: json!([]),
            file_tabs: "pane".into(),
            file_word_wrap: true,
            file_view_mode: "preview".into(),
            tab_animations: false,
            notes: true,
            quick_composer: true,
            search_panel: false,
            working_agents: true,
            close_to_tray: true,
            action_opens_terminal: true,
            terminal_placement: "bottom".into(),
            theme: "dark".into(),
            wayland_window_decorations: true,
            workspace_theme: "default".into(),
            accent_color: None,
            diff_palette: "default".into(),
            theme_hue: 240,
            theme_saturation: 0,
            theme_dark_lightness: 9,
            sidebar_opacity: 85,
            body_glass: true,
            chat_background: None,
            chat_background_effect: "none".into(),
            chat_background_scope: "all".into(),
            chat_background_empty: 24,
            chat_background_session: 24,
            ui_scale: 100,
            show_excluded_files: false,
            transcript_layout: "chat".into(),
            anchor_prompts: true,
            paced_reveal: true,
            collapse_tool_groups: false,
            fold_finished_work: true,
            follow_up: "steer".into(),
            model_controls: "menu".into(),
            autocorrect: false,
            format_on_save: true,
            autosave: false,
            diff_view: "editor".into(),
            composer_mascot: true,
            empty_session: "ink".into(),
            show_remaining_usage: false,
            mask_emails: true,
            idle_agents: 3,
            claude_hooks: true,
            claude_entrypoint: false,
            binary_paths: HashMap::new(),
            disabled_skill_paths: Vec::new(),
            default_provider: None,
            default_models: HashMap::new(),
            hidden_providers: Vec::new(),
            project_providers: HashMap::new(),
            favorite_models: Vec::new(),
            recent_models: Vec::new(),
            model_picker_tab: None,
            default_access: None,
            provider_efforts: HashMap::new(),
            background_model: None,
            monos: true,
            rail_monos_pinned: false,
            mono_menu_bar_icon: true,
            show_archived: false,
            keybindings: HashMap::new(),
        }
    }
}

impl Preferences {
    /// Minimum and maximum UI scale percentage from `UI_SCALE_PERCENTS`.
    pub const fn ui_scale_bounds() -> (u32, u32) {
        (
            UI_SCALE_PERCENTS[0],
            UI_SCALE_PERCENTS[UI_SCALE_PERCENTS.len() - 1],
        )
    }

    pub fn zoom_scale(&self) -> f32 {
        let (min, max) = Self::ui_scale_bounds();
        self.ui_scale.clamp(min, max) as f32 / 100.
    }

    /// "bottom", "panel" or "title".
    pub fn terminal_placement(&self) -> &str {
        TERMINAL_PLACEMENTS
            .into_iter()
            .find(|placement| *placement == self.terminal_placement)
            .unwrap_or(TERMINAL_PLACEMENTS[0])
    }

    pub fn set_terminal_placement(&mut self, placement: &str) {
        self.terminal_placement = placement.to_owned();
    }

    /// The color settings a project copies when it gets its own theme.
    pub fn project_theme(&self) -> ProjectTheme {
        ProjectTheme {
            workspace_theme: self.workspace_theme.clone(),
            accent_color: self.accent_color.clone(),
            hue: self.theme_hue,
            saturation: self.theme_saturation,
            dark_lightness: self.theme_dark_lightness,
        }
    }

    /// Restore defaults: the Appearance page only.
    pub fn restore_appearance(&mut self) {
        let d = Self::default();
        self.theme = d.theme;
        self.wayland_window_decorations = d.wayland_window_decorations;
        self.accent_color = d.accent_color;
        self.workspace_theme = d.workspace_theme;
        self.sidebar_opacity = d.sidebar_opacity;
        self.theme_hue = d.theme_hue;
        self.theme_saturation = d.theme_saturation;
        self.theme_dark_lightness = d.theme_dark_lightness;
        self.body_glass = d.body_glass;
        self.show_excluded_files = d.show_excluded_files;
        self.chat_background_empty = d.chat_background_empty;
        self.chat_background_session = d.chat_background_session;
        self.chat_background_scope = d.chat_background_scope;
        self.diff_palette = d.diff_palette;
        self.chat_background_effect = d.chat_background_effect;
        self.chat_background = d.chat_background;
        self.ui_scale = d.ui_scale;
    }

    /// The background model picked in Settings, if any.
    pub fn background_text_model(&self) -> Option<(Kind, Option<String>)> {
        let choice = self.background_model.as_ref()?;
        Some((Kind::parse(&choice.provider)?, choice.model.clone()))
    }

    pub fn hidden_for(&self, project: &str) -> Vec<String> {
        let mut hidden = self.hidden_providers.clone();
        if let Some(settings) = self.project_providers.get(project) {
            hidden.extend(settings.hidden.clone());
        }
        hidden.sort();
        hidden.dedup();
        hidden
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderDefaults {
    pub provider: Option<String>,
    pub models: HashMap<String, String>,
    pub hidden: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub provider: String,
    pub model: Option<String>,
}

/// A named group of projects on the project rail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectRailGroup {
    pub id: String,
    pub name: String,
    pub collapsed: bool,
    pub color_index: Option<usize>,
    pub custom_color: Option<String>,
    pub mascot: Option<String>,
}

/// Whether `id` names a chat background effect.
pub fn is_background_effect(id: &str) -> bool {
    serde_json::from_value::<crate::project_appearance::Effect>(Value::from(id)).is_ok()
}

/// Whether `id` names a chat background scope.
pub fn is_background_scope(id: &str) -> bool {
    serde_json::from_value::<crate::project_appearance::Scope>(Value::from(id)).is_ok()
}

/// Bring a saved workspace JSON, as the store holds it, to the current
/// schema. Every step is idempotent, so a second pass changes nothing, and it
/// runs before the desktop import so imported values never meet a legacy
/// field.
pub fn migrate_workspace(workspace: &mut Value) {
    let Some(root) = workspace.as_object_mut() else {
        return;
    };
    // Before the project rail returned, "classic" meant the boxy version of
    // the single-sidebar layout.
    if !root.contains_key("new_layout_boxy") {
        let boxy = root.get("classic_layout").and_then(Value::as_bool);
        root.insert("new_layout_boxy".into(), json!(boxy.unwrap_or(false)));
        root.insert("classic_layout".into(), json!(false));
    }
    let legacy_skill_sources = root
        .get_mut("preferences")
        .and_then(Value::as_object_mut)
        .and_then(|preferences| {
            let paths = preferences
                .remove("skill_source_paths")
                .and_then(|value| match value {
                    Value::Array(items) => Some(
                        items
                            .into_iter()
                            .filter(|item| item.is_string())
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                });
            migrate_preferences(preferences);
            paths
        });
    if let Some(paths) = legacy_skill_sources {
        root.entry("skill_source_paths")
            .or_insert_with(|| Value::Array(paths));
    }
    if let Some(baseline) = root
        .get_mut("desktop_project_preferences")
        .and_then(Value::as_object_mut)
    {
        if let Some(games) = baseline
            .remove("empty_session_games")
            .and_then(|value| value.as_bool())
        {
            baseline
                .entry("empty_session")
                .or_insert_with(|| json!(if games { "ink" } else { "none" }));
        }
        for dead in DEAD_FIELDS {
            baseline.remove(dead);
        }
        // Earlier imports recorded a Changes tab the native panel never shows;
        // left in, the baseline would differ from every new import and reset
        // a panel order chosen in the native app.
        if let Some(tabs) = baseline
            .get_mut("workspace")
            .and_then(|workspace| workspace.get_mut("right_panel_tabs"))
            .and_then(Value::as_array_mut)
        {
            tabs.retain(|tab| tab != "changes");
        }
    }
}

const DEAD_FIELDS: [&str; 3] = ["sidebar_blur", "inset_glass", "collapsed_project_rail"];

fn migrate_preferences(preferences: &mut Map<String, Value>) {
    if let Some(games) = preferences
        .remove("empty_session_games")
        .and_then(|value| value.as_bool())
    {
        preferences
            .entry("empty_session")
            .or_insert_with(|| json!(if games { "games" } else { "none" }));
    }
    let in_panel = preferences
        .remove("terminal_in_panel")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let placed = preferences
        .get("terminal_placement")
        .and_then(Value::as_str)
        .is_some_and(|placement| TERMINAL_PLACEMENTS.contains(&placement));
    if !placed {
        let placement = if in_panel { "panel" } else { "bottom" };
        preferences.insert("terminal_placement".into(), json!(placement));
    }
    for dead in DEAD_FIELDS {
        preferences.remove(dead);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy() -> Value {
        json!({
            "classic_layout": true,
            "preferences": {
                "empty_session_games": false,
                "terminal_in_panel": true,
                "terminal_placement": "",
                "sidebar_blur": 24,
                "inset_glass": true,
                "collapsed_project_rail": "hidden",
            },
            "desktop_project_preferences": {
                "empty_session_games": true,
                "collapsed_project_rail": "compact",
                "workspace": {"right_panel_tabs": ["files", "changes", "graph"]},
            },
        })
    }

    #[test]
    fn legacy_fields_become_their_replacements() {
        let mut workspace = legacy();
        migrate_workspace(&mut workspace);
        assert_eq!(workspace["classic_layout"], false);
        assert_eq!(workspace["new_layout_boxy"], true);
        let preferences = workspace["preferences"].as_object().unwrap();
        assert_eq!(preferences["empty_session"], "none");
        assert_eq!(preferences["terminal_placement"], "panel");
        for gone in [
            "empty_session_games",
            "terminal_in_panel",
            "sidebar_blur",
            "inset_glass",
            "collapsed_project_rail",
        ] {
            assert!(!preferences.contains_key(gone), "{gone}");
        }
        let baseline = workspace["desktop_project_preferences"]
            .as_object()
            .unwrap();
        assert_eq!(baseline["empty_session"], "ink");
        assert!(!baseline.contains_key("collapsed_project_rail"));
        assert_eq!(
            baseline["workspace"]["right_panel_tabs"],
            json!(["files", "graph"])
        );
    }

    #[test]
    fn a_second_pass_changes_nothing() {
        let mut workspace = legacy();
        migrate_workspace(&mut workspace);
        let once = workspace.clone();
        migrate_workspace(&mut workspace);
        assert_eq!(workspace, once);
    }

    #[test]
    fn explicit_choices_beat_the_legacy_fields_they_replace() {
        let mut workspace = json!({
            "new_layout_boxy": false,
            "classic_layout": true,
            "preferences": {
                "empty_session_games": true,
                "empty_session": "none",
                "terminal_in_panel": true,
                "terminal_placement": "title",
            },
        });
        migrate_workspace(&mut workspace);
        assert_eq!(workspace["classic_layout"], true);
        assert_eq!(workspace["new_layout_boxy"], false);
        assert_eq!(workspace["preferences"]["empty_session"], "none");
        assert_eq!(workspace["preferences"]["terminal_placement"], "title");
    }

    #[test]
    fn terminal_placement_ignores_unknown_values() {
        let mut p = Preferences::default();
        assert_eq!(p.terminal_placement(), "bottom");
        p.set_terminal_placement("panel");
        assert_eq!(p.terminal_placement(), "panel");
        p.set_terminal_placement("floating");
        assert_eq!(p.terminal_placement(), "bottom");
    }

    #[test]
    fn value_lists_follow_the_enums_they_mirror() {
        for effect in crate::project_appearance::Effect::ALL {
            let id = serde_json::to_value(effect).unwrap();
            assert!(is_background_effect(id.as_str().unwrap()));
        }
        assert!(!is_background_effect("sepia"));
        assert!(is_background_scope("empty") && is_background_scope("all"));
        assert!(!is_background_scope("some"));
    }

    #[test]
    fn legacy_skill_source_paths_migrate_to_workspace() {
        let mut workspace = json!({
            "preferences": {
                "skill_source_paths": ["/skills/review/SKILL.md", 42],
            },
        });
        migrate_workspace(&mut workspace);
        assert_eq!(
            workspace["skill_source_paths"],
            json!(["/skills/review/SKILL.md"])
        );
        assert!(!workspace["preferences"]
            .as_object()
            .unwrap()
            .contains_key("skill_source_paths"));
        let once = workspace.clone();
        migrate_workspace(&mut workspace);
        assert_eq!(workspace, once);

        let mut explicit = json!({
            "skill_source_paths": [],
            "preferences": {
                "skill_source_paths": ["/skills/old/SKILL.md"],
            },
        });
        migrate_workspace(&mut explicit);
        assert_eq!(explicit["skill_source_paths"], json!([]));
        assert!(!explicit["preferences"]
            .as_object()
            .unwrap()
            .contains_key("skill_source_paths"));
    }
}
