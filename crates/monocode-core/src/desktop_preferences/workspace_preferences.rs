//! Desktop localStorage settings expressed in native workspace field names.
use super::{reconcile_preference, DesktopPreferences};
use crate::prefs_schema::{
    self as schema, ModelChoice, Preferences, ProjectRailGroup, ProviderDefaults,
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// The native preferences the desktop settings describe, and which of their
/// fields the desktop sets. A value the desktop does not carry keeps the
/// schema's default, so the two apps never disagree about one.
struct Import<'a> {
    source: &'a DesktopPreferences,
    prefs: Preferences,
    fields: Vec<&'static str>,
}

macro_rules! import {
    ($import:ident.$field:ident = $value:expr) => {{
        let value = $value;
        $import.prefs.$field = value;
        $import.fields.push(stringify!($field));
    }};
}

macro_rules! import_flags {
    ($import:ident; $($field:ident = $key:literal),* $(,)?) => {
        $(import!($import.$field = $import.flag($key, $import.prefs.$field));)*
    };
}

impl Import<'_> {
    fn flag(&self, key: &str, default: bool) -> bool {
        self.source.flag(key).unwrap_or(default)
    }

    fn choice(&self, key: &str, allowed: impl Fn(&str) -> bool, default: &str) -> String {
        self.source
            .get(&format!("monocode.{key}"))
            .filter(|value| allowed(value))
            .unwrap_or(default)
            .to_owned()
    }

    fn limited(&self, key: &str, current: u32, (min, max, scale): (f64, f64, f64)) -> u32 {
        let number = self
            .source
            .number(key)
            .unwrap_or(f64::from(current) / scale);
        (number.clamp(min, max) * scale).round() as u32
    }

    fn opacity(&self, key: &str) -> u32 {
        (self.source.chat_background_opacity(key) * 100.).round() as u32
    }
}

impl DesktopPreferences {
    fn imported_preferences(&self, baseline: &Value) -> Import<'_> {
        let mut i = Import {
            source: self,
            prefs: Preferences::default(),
            fields: Vec::new(),
        };
        import_flags!(i;
            sounds = "sounds",
            notifications = "notifications",
            tab_animations = "tabAnimationsEnabled",
            quick_composer = "quickComposerEnabled",
            working_agents = "liveAgentsEnabled",
            close_to_tray = "closeToTray",
            body_glass = "bodyGlass",
            show_excluded_files = "showExcludedFiles",
            anchor_prompts = "transcriptAnchor",
            paced_reveal = "pacedReveal",
            autocorrect = "composerAutocorrect",
            format_on_save = "formatOnSave",
            autosave = "autosave",
            composer_mascot = "composerRunner",
            show_remaining_usage = "showRemainingUsage",
            mask_emails = "maskEmails",
            claude_hooks = "claudeHooks",
            claude_entrypoint = "claudeEntrypoint",
            monos = "monosEnabled",
            rail_monos_pinned = "railMonosPinned",
            mono_menu_bar_icon = "monoMenuBarIcon",
        );
        let default = Preferences::default();
        import!(
            i.theme = i.choice(
                "colorScheme",
                |v| schema::THEME_MODES.contains(&v),
                &default.theme
            )
        );
        import!(
            i.file_tabs = i.choice(
                "fileTabMode",
                |v| schema::FILE_TAB_MODES.contains(&v),
                &default.file_tabs
            )
        );
        import!(
            i.file_view_mode = i.choice(
                "fileViewMode",
                |v| schema::FILE_VIEW_MODES.contains(&v),
                &default.file_view_mode
            )
        );
        import!(
            i.follow_up = i.choice(
                "followUpBehavior",
                |v| schema::FOLLOW_UP_MODES.contains(&v),
                &default.follow_up
            )
        );
        import!(
            i.diff_view = i.choice(
                "diffViewer",
                |v| schema::DIFF_VIEWS.contains(&v),
                &default.diff_view
            )
        );
        import!(
            i.transcript_layout = i.choice(
                "transcriptLayout",
                |v| schema::TRANSCRIPT_LAYOUTS.contains(&v),
                &default.transcript_layout
            )
        );
        import!(
            i.diff_palette = i.choice(
                "diffPalette",
                |v| schema::DIFF_PALETTES.contains(&v),
                &default.diff_palette
            )
        );
        import!(
            i.chat_background_scope = i.choice(
                "chatBackgroundScope",
                schema::is_background_scope,
                &default.chat_background_scope
            )
        );
        import!(
            i.chat_background_effect = i.choice(
                "newThreadBackgroundEffect",
                schema::is_background_effect,
                &default.chat_background_effect
            )
        );
        import!(
            i.workspace_theme = i.choice(
                "workspaceTheme",
                |v| schema::WORKSPACE_THEMES.contains(&v),
                &default.workspace_theme
            )
        );
        import!(i.theme_hue = i.limited("themeHue", i.prefs.theme_hue, (0., 360., 1.)));
        import!(
            i.theme_saturation =
                i.limited("themeSaturation", i.prefs.theme_saturation, (0., 100., 1.))
        );
        import!(
            i.theme_dark_lightness = i.limited(
                "themeDarkLightness",
                i.prefs.theme_dark_lightness,
                (0., 30., 1.)
            )
        );
        import!(
            i.sidebar_opacity =
                i.limited("sidebarOpacity", i.prefs.sidebar_opacity, (0.15, 1., 100.))
        );
        // Whole tenths of the desktop's zoom factor.
        import!(
            i.ui_scale = {
                let scale = self
                    .number("uiScale")
                    .unwrap_or(f64::from(i.prefs.ui_scale) / 100.);
                ((scale.clamp(0.5, 2.) * 10.).round() * 10.) as u32
            }
        );
        import!(i.chat_background_empty = i.opacity("chatBackgroundEmptyOpacity"));
        import!(i.chat_background_session = i.opacity("chatBackgroundSessionOpacity"));
        import!(
            i.accent_color = self
                .get("monocode.accentColor")
                .filter(|v| valid_hex(v))
                .map(str::to_owned)
        );
        import!(
            i.chat_background = self
                .get("monocode.chatBackgroundPath")
                .filter(|v| !v.trim().is_empty())
                .map(str::to_owned)
        );
        import!(
            i.idle_agents = self
                .number("idleAgentLimit")
                .filter(|v| [0., 1., 2., 3., 5.].contains(v))
                .map_or(i.prefs.idle_agents, |v| v as u32)
        );
        import!(
            i.project_notifications = self
                .json("monocode.projectNotifications.v1")
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or(default.project_notifications)
        );
        import!(
            i.notification_projects = self
                .json("monocode.notificationProjects.v2")
                .filter(|value| value.is_array())
                .cloned()
                .unwrap_or(default.notification_projects)
        );
        import!(
            i.binary_paths = self
                .json("monocode.providerBinaryPaths.v1")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter(|(provider, _)| crate::provider::Kind::parse(provider).is_some())
                .filter_map(|(provider, value)| {
                    value
                        .as_str()
                        .filter(|path| !path.trim().is_empty())
                        .map(|path| (provider.clone(), path.trim().to_owned()))
                })
                .collect()
        );
        import!(
            i.disabled_skill_paths = self
                .json("monocode.disabledSkillPaths")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        );
        import!(
            i.default_models =
                native_models(self.json("monocode.defaultModels").unwrap_or(&Value::Null))
        );
        import!(
            i.hidden_providers = providers(
                self.json("monocode.hiddenPickerProviders")
                    .unwrap_or(&Value::Null)
            )
        );
        import!(
            i.show_archived = self
                .json("monocode.sessionSidebarFilters")
                .map(|filters| filters["showArchived"] == true)
                .unwrap_or_else(|| self
                    .flag("sessionsShowArchived")
                    .unwrap_or(i.prefs.show_archived))
        );
        import!(
            i.keybindings = self
                .json("monocode.keybindingOverrides")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(command, value)| {
                    if let Some(shortcut) = value["shortcut"].as_str().and_then(shortcut) {
                        Some((command.clone(), Some(shortcut)))
                    } else if value["disabled"] == true {
                        Some((command.clone(), None))
                    } else {
                        None
                    }
                })
                .collect()
        );
        import!(
            i.favorite_models = {
                let mut choices = Vec::new();
                for id in self
                    .json("monocode.favoriteModels")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let Some((provider, model)) = id.split_once(':') else {
                        continue;
                    };
                    if let Some(choice) =
                        model_choice(provider, model).filter(|choice| !choices.contains(choice))
                    {
                        choices.push(choice);
                    }
                }
                choices
            }
        );
        import!(
            i.recent_models = {
                let mut choices = Vec::new();
                for choice in self
                    .json("monocode.recentModels")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let (Some(provider), Some(model)) =
                        (choice["harness"].as_str(), choice["model"].as_str())
                    else {
                        continue;
                    };
                    if let Some(choice) =
                        model_choice(provider, model).filter(|choice| !choices.contains(choice))
                    {
                        choices.push(choice);
                    }
                    if choices.len() == 6 {
                        break;
                    }
                }
                choices
            }
        );
        // The desktop's picker opens on favorites; the native one on the
        // current provider unless a tab was chosen.
        import!(
            i.model_picker_tab =
                Some(
                    self.get("monocode.modelPickerTab")
                        .filter(|tab| *tab == "favorites"
                            || crate::provider::Kind::parse(tab).is_some())
                        .unwrap_or("favorites")
                        .to_owned()
                )
        );
        import!(
            i.model_controls = match self.get("monocode.modelControls") {
                Some("beside") => "beside",
                None if matches!(
                    self.get("monocode.composerEffortVisible"),
                    Some("1" | "true")
                ) =>
                    "beside",
                _ => "menu",
            }
            .to_owned()
        );
        let provider = self
            .json("monocode.lastModel")
            .and_then(|last| last["harness"].as_str().map(str::to_owned))
            .filter(|id| crate::provider::Kind::parse(id).is_some());
        if provider.is_some() || baseline.get("default_provider").is_some() {
            import!(i.default_provider = provider);
        }
        // Convert desktop model IDs before they reach native launch controls.
        let projects = self.json("monocode.projectProviderSettings.v1");
        if projects.is_some() || baseline.get("project_providers").is_some() {
            let empty = Map::new();
            let projects = projects.and_then(Value::as_object).unwrap_or(&empty);
            import!(
                i.project_providers = projects
                    .iter()
                    .map(|(path, settings)| {
                        let provider = settings["defaultHarness"]
                            .as_str()
                            .filter(|id| crate::provider::Kind::parse(id).is_some());
                        let mut models = native_models(&settings["models"]);
                        if let Some(provider) = provider {
                            if let Some(model) = settings["defaultModel"]
                                .as_str()
                                .and_then(|model| crate::catalog::native_model(model, provider))
                            {
                                models.entry(provider.to_owned()).or_insert(model);
                            }
                        }
                        (
                            crate::util::paths::path_key(path),
                            ProviderDefaults {
                                provider: provider.map(str::to_owned),
                                models,
                                hidden: providers(&settings["hidden"]),
                            },
                        )
                    })
                    .collect()
            );
        }
        i
    }

    pub(super) fn apply_preferences(
        &self,
        target: &mut Map<String, Value>,
        baseline: &Value,
        next: &mut Map<String, Value>,
    ) {
        let imported = self.imported_preferences(baseline);
        let values = serde_json::to_value(&imported.prefs).unwrap_or_default();
        for field in imported.fields {
            reconcile_preference(target, baseline, next, field, values[field].clone());
        }
        let source = json!(if self.flag("gridArcadeEnabled") == Some(false) {
            "none"
        } else {
            "ink"
        });
        let previous = baseline.get("empty_session").cloned();
        if previous.is_none() && target.contains_key("empty_session") {
            // First import of this field: retain the saved native choice and
            // record the desktop baseline for subsequent deliberate changes.
            next.insert("empty_session".into(), source);
        } else {
            let baseline = json!({"empty_session":previous});
            reconcile_preference(target, &baseline, next, "empty_session", source);
        }
    }

    pub(super) fn apply_view_preferences(
        &self,
        target: &mut Map<String, Value>,
        baseline: &Value,
        next: &mut Map<String, Value>,
    ) {
        let old = baseline.get("workspace").unwrap_or(&Value::Null);
        // A fresh desktop import names the actual navigation layout. Old
        // native sidecars used classic_layout solely for the boxy frame and
        // are migrated by `prefs_schema::migrate_workspace`.
        if !target.contains_key("classic_layout") {
            target.insert("new_layout_boxy".into(), json!(false));
        }
        let mut source = Map::new();
        reconcile_preference(
            target,
            old,
            &mut source,
            "new_layout_prompt_dismissed",
            json!(self.flag("newLayoutPromptDismissed").unwrap_or(false)),
        );
        reconcile_preference(
            target,
            old,
            &mut source,
            "classic_layout",
            json!(!self.flag("insetLayout").unwrap_or(false)),
        );
        reconcile_preference(
            target,
            old,
            &mut source,
            "sidebar_visible",
            json!(self.flag("sessionSidebarOpen").unwrap_or(true)),
        );
        reconcile_preference(
            target,
            old,
            &mut source,
            "project_rail_open",
            json!(self.flag("projectRailOpen").unwrap_or(true)),
        );
        reconcile_preference(
            target,
            old,
            &mut source,
            "project_rail_width",
            json!(self
                .number("projectRailWidth")
                .unwrap_or(220.)
                .clamp(176., 360.)
                .round()),
        );
        reconcile_preference(
            target,
            old,
            &mut source,
            "right_panel_open",
            json!(self.flag("rightPanelOpen").unwrap_or(false)),
        );
        reconcile_preference(
            target,
            old,
            &mut source,
            "right_panel_width",
            json!(self
                .number("rightPanelWidth")
                .unwrap_or(288.)
                .clamp(220., 640.)
                .round()),
        );
        let tab = self
            .get("monocode.rightPanelTab")
            .filter(|s| ["files", "changes", "graph"].contains(s))
            .unwrap_or("files");
        reconcile_preference(target, old, &mut source, "right_panel_tab", json!(tab));
        // The native panel has no Changes tab; the title bar's diff stat opens it.
        let order = self
            .json("monocode.rightPanelTabOrder")
            .or_else(|| self.json("monocode.sidebarTabOrder"));
        let mut tabs = Vec::new();
        for tab in order
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .chain(["files", "graph"])
        {
            if ["files", "graph"].contains(&tab) && !tabs.contains(&tab) {
                tabs.push(tab);
            }
        }
        reconcile_preference(target, old, &mut source, "right_panel_tabs", json!(tabs));
        reconcile_preference(
            target,
            old,
            &mut source,
            "changes_view",
            json!(if self.get("monocode.changesView") == Some("tree") {
                "tree"
            } else {
                "list"
            }),
        );
        let collapsed = self
            .json("monocode:tab-groups:collapsed")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        reconcile_preference(target, old, &mut source, "collapsed", json!(collapsed));
        let filters = self
            .json("monocode.sessionSidebarFilters")
            .unwrap_or(&Value::Null);
        let time = filters["time"]
            .as_str()
            .filter(|s| ["all", "today", "7d", "30d"].contains(s))
            .unwrap_or("all");
        reconcile_preference(
            target,
            old,
            &mut source,
            "session_filters",
            json!({"hidden_providers":providers(&filters["hiddenHarnesses"]), "time":time, "status":{"working":filters["status"]["working"] == true, "needs_approval":filters["status"]["needsApproval"] == true, "done":filters["status"]["done"] == true}}),
        );
        next.insert("workspace".into(), json!(source));
        self.seed_project_rail(target);
    }

    /// The desktop app's rail pins, groups, tab choices and order, for a
    /// workspace that never saved its own rail state. Once the native app
    /// saves, `project_rail_pinned` exists and these are left alone.
    fn seed_project_rail(&self, target: &mut Map<String, Value>) {
        if target.contains_key("project_rail_pinned") {
            return;
        }
        let tabs = ["sessions", "files", "changes"];
        let read = |key: &str| self.json(&format!("monocode.{key}")).cloned();
        if let Some(pinned) = self.flag("railMonosPinned") {
            target.insert("project_rail_monos_pinned".into(), json!(pinned));
        }
        let empty = |target: &Map<String, Value>, field: &str| {
            target.get(field).is_none_or(|value| {
                value.as_array().is_some_and(Vec::is_empty)
                    || value.as_object().is_some_and(Map::is_empty)
            })
        };
        if empty(target, "classic_sidebar_tab_order") {
            if let Some(value) = read("sidebarTabOrder") {
                let order: Vec<String> = serde_json::from_value(value).unwrap_or_default();
                let order: Vec<_> = order
                    .into_iter()
                    .filter(|tab| tabs.contains(&tab.as_str()))
                    .collect();
                target.insert("classic_sidebar_tab_order".into(), json!(order));
            }
        }
        if empty(target, "classic_sidebar_tabs") {
            if let Some(value) = read("projectSidebarTabs.v1") {
                let chosen: HashMap<String, String> =
                    serde_json::from_value(value).unwrap_or_default();
                let chosen: HashMap<_, _> = chosen
                    .into_iter()
                    .filter(|(_, tab)| tabs.contains(&tab.as_str()))
                    .collect();
                target.insert("classic_sidebar_tabs".into(), json!(chosen));
            }
        }
        if let Some(value) = read("projectRailPinned") {
            let pinned: HashSet<String> = serde_json::from_value(value).unwrap_or_default();
            target.insert("project_rail_pinned".into(), json!(pinned));
        }
        if let Some(value) = read("projectGroups") {
            let groups: Vec<ProjectRailGroup> = serde_json::from_value(value).unwrap_or_default();
            target.insert("project_rail_groups".into(), json!(groups));
        }
        if let Some(value) = read("projectGroupAssignments") {
            let assignments: HashMap<String, String> =
                serde_json::from_value(value).unwrap_or_default();
            target.insert("project_rail_assignments".into(), json!(assignments));
        }
        if let Some((order, projects)) = read("projectRailOrder")
            .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
            .zip(
                target
                    .get("projects")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok()),
            )
        {
            let mut ordered: Vec<_> = order
                .into_iter()
                .filter(|path| projects.contains(path))
                .collect();
            let rest: Vec<_> = projects
                .iter()
                .filter(|path| !ordered.contains(path))
                .cloned()
                .collect();
            ordered.extend(rest);
            target.insert("projects".into(), json!(ordered));
        }
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.get(&format!("monocode.{key}"))
            .map(|value| matches!(value, "1" | "true"))
    }
    /// A chat background opacity, falling back to the single legacy setting.
    pub(super) fn chat_background_opacity(&self, key: &str) -> f64 {
        let (min, max, default) = schema::BACKGROUND_OPACITY;
        self.number(key)
            .or_else(|| self.number("chatBackgroundOpacity"))
            .unwrap_or(default)
            .clamp(min, max)
    }
    pub(super) fn number(&self, key: &str) -> Option<f64> {
        self.get(&format!("monocode.{key}"))?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
    }
}

fn model_choice(provider: &str, model: &str) -> Option<ModelChoice> {
    crate::provider::Kind::parse(provider)?;
    if model.split_once(':').is_some_and(|(prefix, _)| {
        crate::provider::Kind::parse(prefix).is_some() && prefix != provider
    }) {
        return None;
    }
    Some(ModelChoice {
        provider: provider.to_owned(),
        model: crate::catalog::native_model(model, provider),
    })
}

pub(super) fn valid_hex(color: &str) -> bool {
    color.len() == 7 && color.starts_with('#') && color[1..].bytes().all(|b| b.is_ascii_hexdigit())
}
pub(super) fn providers(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for provider in value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| crate::provider::Kind::parse(id).is_some())
    {
        if !out.iter().any(|id| id == provider) {
            out.push(provider.to_owned());
        }
    }
    out
}
pub(super) fn native_models(value: &Value) -> HashMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(provider, model)| {
            crate::provider::Kind::parse(provider)?;
            Some((
                provider.clone(),
                crate::catalog::native_model(model.as_str()?, provider)?,
            ))
        })
        .collect()
}

// Desktop chords use DOM physical codes. Native keymaps use GPUI key names.
fn shortcut(value: &str) -> Option<String> {
    let mut parts = value.split('+').collect::<Vec<_>>();
    let code = parts.pop()?;
    if parts.is_empty() {
        return None;
    }
    let mut modifiers = Vec::new();
    for part in parts {
        let native = match part {
            "Command" => "cmd",
            "Control" => "ctrl",
            "Option" => "alt",
            "Shift" => "shift",
            _ => return None,
        };
        if modifiers.contains(&native) {
            return None;
        }
        modifiers.push(native);
    }
    let key = match code {
        "Space" => "space",
        "Enter" | "NumpadEnter" => "enter",
        "Tab" => "tab",
        "Backspace" => "backspace",
        "Delete" => "delete",
        "ArrowUp" => "up",
        "ArrowDown" => "down",
        "ArrowLeft" => "left",
        "ArrowRight" => "right",
        "Home" => "home",
        "End" => "end",
        "PageUp" => "pageup",
        "PageDown" => "pagedown",
        "Backquote" => "`",
        "Backslash" => "\\",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Comma" => ",",
        "Equal" => "=",
        "Minus" => "-",
        "Period" => ".",
        "Quote" => "'",
        "Semicolon" => ";",
        "Slash" => "/",
        _ if code
            .strip_prefix("Key")
            .is_some_and(|v| v.len() == 1 && v.bytes().all(|b| b.is_ascii_uppercase())) =>
        {
            &code[3..]
        }
        _ if code
            .strip_prefix("Digit")
            .is_some_and(|v| v.len() == 1 && v.bytes().all(|b| b.is_ascii_digit())) =>
        {
            &code[5..]
        }
        _ if code
            .strip_prefix('F')
            .and_then(|v| v.parse::<u8>().ok())
            .is_some_and(|n| (1..=24).contains(&n)) =>
        {
            code
        }
        _ => return None,
    };
    Some(format!(
        "{}-{}",
        modifiers.join("-"),
        key.to_ascii_lowercase()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(entries: &[(&str, &str)]) -> DesktopPreferences {
        DesktopPreferences::new(
            entries
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect(),
            true,
        )
    }

    #[test]
    fn empty_session_migration_precedes_desktop_reconciliation() {
        let enabled = source(&[("monocode.gridArcadeEnabled", "1")]);
        let disabled = source(&[("monocode.gridArcadeEnabled", "0")]);
        for (preferences, expected) in [
            (json!({}), "ink"),
            (json!({"empty_session_games":false}), "none"),
            (json!({"empty_session_games":true}), "games"),
            (
                json!({"empty_session_games":false,"empty_session":"games"}),
                "games",
            ),
            (
                json!({"empty_session_games":true,"empty_session":"none"}),
                "none",
            ),
        ] {
            let mut workspace = json!({
                "preferences":preferences,
                "desktop_project_preferences":{"empty_session_games":true}
            });
            crate::prefs_schema::migrate_workspace(&mut workspace);
            for _ in 0..2 {
                enabled.apply_workspace(&mut workspace);
                assert_eq!(workspace["preferences"]["empty_session"], expected);
                assert!(workspace["preferences"]
                    .get("empty_session_games")
                    .is_none());
            }
            disabled.apply_workspace(&mut workspace);
            assert_eq!(workspace["preferences"]["empty_session"], "none");
            enabled.apply_workspace(&mut workspace);
            assert_eq!(workspace["preferences"]["empty_session"], "ink");
        }
    }

    #[test]
    fn desktop_empty_session_changes_during_upgrade_still_apply() {
        for (before, value, expected) in [(true, "0", "none"), (false, "1", "ink")] {
            let mut workspace = json!({
                "preferences":{"empty_session_games":before},
                "desktop_project_preferences":{"empty_session_games":before}
            });
            crate::prefs_schema::migrate_workspace(&mut workspace);
            source(&[("monocode.gridArcadeEnabled", value)]).apply_workspace(&mut workspace);
            assert_eq!(workspace["preferences"]["empty_session"], expected);
        }
    }

    #[test]
    fn desktop_settings_and_sidebar_filters_use_native_names_units_and_enums() {
        let preferences = source(&[
            ("monocode.sounds", "0"),
            ("monocode.colorScheme", "light"),
            ("monocode.workspaceTheme", "tidepool"),
            ("monocode.insetLayout", "1"),
            ("monocode.sessionSidebarOpen", "0"),
            ("monocode.projectRailOpen", "1"),
            ("monocode.projectRailWidth", "248"),
            ("monocode.sidebarOpacity", "0.42"),
            ("monocode.uiScale", "1.4"),
            ("monocode.chatBackgroundSessionOpacity", "0.31"),
            (
                "monocode.rightPanelTabOrder",
                "[\"changes\",\"files\",\"changes\"]",
            ),
            ("monocode.changesView", "tree"),
            (
                "monocode.sessionSidebarFilters",
                r#"{"showArchived":true,"hiddenHarnesses":["codex","unknown","codex"],"time":"7d","status":{"needsApproval":true}}"#,
            ),
            (
                "monocode.defaultModels",
                r#"{"codex":"codex:gpt-6.1-sol","claude":"claude:opus-4.8"}"#,
            ),
            (
                "monocode.keybindingOverrides",
                r#"{"App: Search":{"shortcut":"Command+KeyJ"},"App: Settings":{"disabled":true}}"#,
            ),
        ]);
        let mut workspace = json!({});
        preferences.apply_workspace(&mut workspace);
        let settings = &workspace["preferences"];
        assert_eq!(settings["sounds"], false);
        assert_eq!(settings["theme"], "light");
        assert_eq!(settings["workspace_theme"], "tidepool");
        assert_eq!(settings["sidebar_opacity"], 42);
        assert_eq!(settings["ui_scale"], 140);
        assert_eq!(settings["chat_background_session"], 31);
        assert_eq!(settings["show_archived"], true);
        assert_eq!(settings["default_models"]["codex"], "gpt-6.1-sol");
        assert_eq!(settings["default_models"]["claude"], "claude-opus-4-8");
        assert_eq!(settings["keybindings"]["App: Search"], "cmd-j");
        assert!(settings["keybindings"]["App: Settings"].is_null());
        assert_eq!(workspace["classic_layout"], false);
        assert_eq!(workspace["sidebar_visible"], false);
        assert_eq!(workspace["new_layout_boxy"], false);
        assert_eq!(workspace["project_rail_open"], true);
        assert_eq!(workspace["project_rail_width"], 248.);
        assert!(settings.get("collapsed_project_rail").is_none());
        assert_eq!(workspace["right_panel_tabs"], json!(["files", "graph"]));
        assert_eq!(workspace["changes_view"], "tree");
        let filters: crate::session_filters::Filters =
            serde_json::from_value(workspace["session_filters"].clone()).unwrap();
        assert_eq!(filters.hidden_providers, ["codex"]);
        assert_eq!(filters.time, crate::session_filters::TimeFilter::Week);
        assert!(filters.status.needs_approval);
    }

    #[test]
    fn unrelated_desktop_map_edits_preserve_native_model_choices_and_added_keys() {
        let initial = source(&[(
            "monocode.defaultModels",
            r#"{"codex":"codex:gpt-old","claude":"claude:opus-4.8"}"#,
        )]);
        let mut workspace = json!({});
        initial.apply_workspace(&mut workspace);
        workspace["preferences"]["default_models"]["codex"] = json!("gpt-native");
        workspace["preferences"]["default_models"]["cursor"] = json!("native-added");
        workspace["preferences"]["sounds"] = json!(false);
        let changed = source(&[(
            "monocode.defaultModels",
            r#"{"codex":"codex:gpt-old","claude":"claude:sonnet-4.8"}"#,
        )]);
        changed.apply_workspace(&mut workspace);
        assert_eq!(
            workspace["preferences"]["default_models"]["codex"],
            "gpt-native"
        );
        assert_eq!(
            workspace["preferences"]["default_models"]["cursor"],
            "native-added"
        );
        assert_eq!(
            workspace["preferences"]["default_models"]["claude"],
            "claude-sonnet-4-8"
        );
        assert_eq!(workspace["preferences"]["sounds"], false);
    }

    #[test]
    fn project_backgrounds_keep_independent_opacities_and_native_overrides() {
        let source = source(&[(
            "monocode:project-chat-backgrounds",
            r#"{"/work":{"path":"/images/background.png","emptyOpacity":0.2,"sessionOpacity":0.4,"scope":"empty","effect":"ascii"}}"#,
        )]);
        let mut workspace = json!({});
        source.apply_workspace(&mut workspace);
        let appearance: crate::project_appearance::ProjectAppearance =
            serde_json::from_value(workspace["project_appearance"]["/work"].clone()).unwrap();
        let background = appearance.background.unwrap();
        assert!((background.empty_opacity - 0.2).abs() < 1e-6);
        assert!((background.session_opacity - 0.4).abs() < 1e-6);
        assert_eq!(background.scope, crate::project_appearance::Scope::Empty);
        assert_eq!(background.effect, crate::project_appearance::Effect::Ascii);
        workspace["project_appearance"]["/work"]["background"]["empty_opacity"] = json!(0.3);
        source.apply_workspace(&mut workspace);
        assert_eq!(
            workspace["project_appearance"]["/work"]["background"]["empty_opacity"],
            0.3
        );
    }

    #[test]
    fn desktop_chords_translate_without_interpreting_unknown_codes() {
        assert_eq!(
            shortcut("Command+Shift+KeyP").as_deref(),
            Some("cmd-shift-p")
        );
        assert_eq!(
            shortcut("Control+Option+ArrowLeft").as_deref(),
            Some("ctrl-alt-left")
        );
        assert!(shortcut("Command+Invalid").is_none());
    }

    #[test]
    fn source_picker_choices_and_file_mode_reconcile_and_rail_tab_choices_seed_the_workspace() {
        let source = source(&[
            (
                "monocode.favoriteModels",
                r#"["claude:opus-4.8","codex:gpt-6.1-sol","claude:opus-4.8","unknown:model"]"#,
            ),
            (
                "monocode.recentModels",
                r#"[{"harness":"codex","model":"codex:gpt-6.1-sol"},{"harness":"claude","model":"claude:opus-4.8"}]"#,
            ),
            ("monocode.modelPickerTab", "codex"),
            ("monocode.fileViewMode", "source"),
            ("monocode.projectSidebarTabs.v1", r#"{"/work":"sessions"}"#),
        ]);
        let mut workspace = json!({});
        source.apply_workspace(&mut workspace);
        assert_eq!(
            workspace["preferences"]["favorite_models"],
            json!([
                {"provider":"claude", "model":"claude-opus-4-8"},
                {"provider":"codex", "model":"gpt-6.1-sol"}
            ])
        );
        assert_eq!(
            workspace["preferences"]["recent_models"][0]["provider"],
            "codex"
        );
        assert_eq!(workspace["preferences"]["model_picker_tab"], "codex");
        assert_eq!(workspace["preferences"]["file_view_mode"], "source");
        assert_eq!(
            workspace["classic_sidebar_tabs"],
            json!({"/work":"sessions"})
        );
        assert!(workspace.get("desktop_preferences_metadata").is_none());
        workspace["preferences"]["model_picker_tab"] = json!("favorites");
        workspace["preferences"]["file_view_mode"] = json!("preview");
        source.apply_workspace(&mut workspace);
        assert_eq!(workspace["preferences"]["model_picker_tab"], "favorites");
        assert_eq!(workspace["preferences"]["file_view_mode"], "preview");
    }

    #[test]
    fn absent_desktop_settings_import_the_schema_defaults() {
        let mut workspace = json!({});
        source(&[]).apply_workspace(&mut workspace);
        let mut defaults = serde_json::to_value(Preferences::default()).unwrap();
        // The desktop's model picker opens on favorites.
        defaults["model_picker_tab"] = json!("favorites");
        let imported = workspace["preferences"].as_object().unwrap();
        assert!(imported.len() > 40);
        for (field, value) in imported {
            assert_eq!(value, &defaults[field], "{field}");
        }
    }

    #[test]
    fn imported_preferences_are_exactly_the_schema_fields() {
        let mut workspace = json!({});
        source(&[
            ("monocode.sounds", "0"),
            ("monocode.uiScale", "1.4"),
            ("monocode.chatBackgroundPath", "/images/a.png"),
            ("monocode.favoriteModels", r#"["codex:gpt-6.1-sol"]"#),
            ("monocode.lastModel", r#"{"harness":"claude"}"#),
            (
                "monocode.projectProviderSettings.v1",
                r#"{"/work":{"defaultHarness":"codex","hidden":["claude"]}}"#,
            ),
        ])
        .apply_workspace(&mut workspace);
        let imported = workspace["preferences"].clone();
        let typed: Preferences = serde_json::from_value(imported.clone()).unwrap();
        assert_eq!(serde_json::to_value(&typed).unwrap()["sounds"], false);
        assert_eq!(typed.ui_scale, 140);
        assert_eq!(typed.chat_background.as_deref(), Some("/images/a.png"));
        assert_eq!(typed.default_provider.as_deref(), Some("claude"));
        assert_eq!(typed.project_providers["/work"].hidden, ["claude"]);
        let retained = serde_json::to_value(&typed).unwrap();
        for (field, value) in imported.as_object().unwrap() {
            assert_eq!(&retained[field], value, "{field} is not a schema field");
        }
    }

    #[test]
    fn a_native_panel_order_survives_the_upgrade_from_a_baseline_with_changes() {
        let mut workspace = json!({
            "right_panel_tabs": ["graph", "files"],
            "desktop_project_preferences": {
                "workspace": {"right_panel_tabs": ["files", "changes", "graph"]}
            },
        });
        crate::prefs_schema::migrate_workspace(&mut workspace);
        source(&[]).apply_workspace(&mut workspace);
        assert_eq!(workspace["right_panel_tabs"], json!(["graph", "files"]));
    }

    #[test]
    fn retired_settings_are_not_imported() {
        let mut workspace = json!({});
        source(&[
            ("monocode.insetGlass", "0"),
            ("monocode.sidebarBlur", "40"),
            ("monocode.collapsedProjectRailMode", "hidden"),
        ])
        .apply_workspace(&mut workspace);
        let imported = workspace["preferences"].as_object().unwrap();
        for field in ["inset_glass", "sidebar_blur", "collapsed_project_rail"] {
            assert!(!imported.contains_key(field), "{field}");
        }
        assert!(!workspace["desktop_project_preferences"]
            .as_object()
            .unwrap()
            .contains_key("collapsed_project_rail"));
    }

    #[test]
    fn the_original_rail_seeds_a_workspace_only_until_the_native_app_saves() {
        let source = source(&[
            (
                "monocode.recentProjects",
                r#"[{"path":"/a"},{"path":"/b"}]"#,
            ),
            ("monocode.railMonosPinned", "true"),
            (
                "monocode.sidebarTabOrder",
                r#"["files","bogus","sessions"]"#,
            ),
            ("monocode.projectRailPinned", r#"["/b"]"#),
            ("monocode.projectRailOrder", r#"["/b","/a"]"#),
            (
                "monocode.projectGroups",
                r#"[{"id":"g","name":"Group","colorIndex":2}]"#,
            ),
            ("monocode.projectGroupAssignments", r#"{"/a":"g"}"#),
        ]);
        let mut workspace = json!({});
        source.apply_workspace(&mut workspace);
        assert_eq!(workspace["project_rail_monos_pinned"], true);
        assert_eq!(
            workspace["classic_sidebar_tab_order"],
            json!(["files", "sessions"])
        );
        assert_eq!(workspace["project_rail_pinned"], json!(["/b"]));
        assert_eq!(workspace["projects"], json!(["/b", "/a"]));
        assert_eq!(workspace["project_rail_groups"][0]["name"], "Group");
        assert_eq!(workspace["project_rail_assignments"], json!({"/a":"g"}));
        workspace["project_rail_pinned"] = json!([]);
        workspace["project_rail_groups"] = json!([]);
        workspace["projects"] = json!(["/a", "/b"]);
        source.apply_workspace(&mut workspace);
        assert_eq!(workspace["project_rail_pinned"], json!([]));
        assert_eq!(workspace["project_rail_groups"], json!([]));
        assert_eq!(workspace["projects"], json!(["/a", "/b"]));
    }

    #[test]
    fn the_rail_monos_pin_reads_the_same_in_the_workspace_and_the_preference() {
        for (value, expected) in [("1", true), ("true", true), ("0", false)] {
            let mut workspace = json!({});
            source(&[("monocode.railMonosPinned", value)]).apply_workspace(&mut workspace);
            assert_eq!(workspace["preferences"]["rail_monos_pinned"], expected);
            assert_eq!(workspace["project_rail_monos_pinned"], expected, "{value}");
        }
    }

    #[test]
    fn the_desktops_seen_record_reads_as_text_or_as_an_object() {
        let expected = vec![("abc".to_string(), 1_700_000_000_000)];
        let seen =
            |value: &str| source(&[("monocode.linkedSessionSeen", value)]).linked_session_seen();
        assert_eq!(seen(r#"{"abc":1700000000000}"#), expected);
        assert_eq!(seen(r#""{\"abc\":1700000000000}""#), expected);
        assert!(seen(r#"{"abc":"yesterday"}"#).is_empty());
        assert!(source(&[]).linked_session_seen().is_empty());
    }

    #[test]
    fn absent_desktop_inset_setting_uses_the_desktop_classic_default() {
        let mut workspace = json!({});
        source(&[]).apply_workspace(&mut workspace);
        assert_eq!(workspace["classic_layout"], true);
        let mut isolated = json!({"classic_layout":false});
        DesktopPreferences::default().apply_workspace(&mut isolated);
        assert_eq!(isolated["classic_layout"], false);
    }
}
