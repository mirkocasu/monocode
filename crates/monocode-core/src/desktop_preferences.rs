//! Read desktop webview preferences without modifying WebKit storage or its schema.
mod session_defaults;
mod webview;
mod workspace_preferences;
mod workspace_snapshot;

pub use workspace_snapshot::workspace_from_snapshot;

use crate::util::paths::normalize;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

/// The Tauri desktop app's bundle identifier, which names the folders its
/// WebKit, WebView2 and app data live in.
pub const DESKTOP_BUNDLE_ID: &str = "com.monocode.desktop";

/// Tauri's application-data location, keyed by its bundle identifier.
pub fn monocode_database() -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    let base = crate::util::env::home()
        .unwrap_or_default()
        .join("Library/Application Support");
    #[cfg(windows)]
    let base = std::path::PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default());
    #[cfg(not(any(target_os = "macos", windows)))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            crate::util::env::home()
                .unwrap_or_default()
                .join(".local/share")
        });
    base.join(DESKTOP_BUNDLE_ID).join("monocode.db")
}

#[derive(Clone, Debug, Default)]
pub struct DesktopPreferences {
    values: BTreeMap<String, String>,
    /// Every value that holds JSON, parsed once when loaded.
    parsed: HashMap<String, Value>,
    available: bool,
}

impl DesktopPreferences {
    fn new(values: BTreeMap<String, String>, available: bool) -> Self {
        let parsed = values
            .iter()
            .filter_map(|(key, value)| Some((key.clone(), serde_json::from_str(value).ok()?)))
            .collect();
        Self {
            values,
            parsed,
            available,
        }
    }

    /// A snapshot of the desktop's localStorage entries, as it stored them.
    pub fn from_entries(entries: impl IntoIterator<Item = (String, String)>) -> Self {
        Self::new(entries.into_iter().collect(), true)
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }

    #[cfg(test)]
    pub(crate) fn from_values(values: &[(&str, Value)]) -> Self {
        Self::new(
            values
                .iter()
                .map(|(key, value)| ((*key).into(), value.to_string()))
                .collect(),
            true,
        )
    }
    /// Only the actual desktop data directory may read the desktop webview.
    /// Isolated development databases and copies never inherit personal settings.
    /// Read committed SQLite/WAL data once when opening a store. The store owns
    /// the verified snapshot so session reads never rescan WebKit directories.
    pub fn load(data_dir: &Path) -> Self {
        let desktop = monocode_database();
        if data_dir
            .canonicalize()
            .ok()
            .zip(desktop.parent().and_then(|p| p.canonicalize().ok()))
            .is_none_or(|(actual, expected)| actual != expected)
        {
            return Self::default();
        }
        Self::load_installed(data_dir)
    }

    pub fn is_available(&self) -> bool {
        self.available
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }
    pub fn json(&self, key: &str) -> Option<&Value> {
        self.parsed.get(key)
    }

    /// The desktop app's own record of what the user has seen in linked
    /// activity: its session ids with the millisecond timestamp of the
    /// activity last seen there. The record is stored as a JSON object, or as
    /// that object's JSON text.
    pub fn linked_session_seen(&self) -> Vec<(String, i64)> {
        let raw = self.json("monocode.linkedSessionSeen");
        let decoded = raw
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        decoded
            .as_ref()
            .or(raw)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(id, at)| Some((id.clone(), at.as_i64()?)))
            .collect()
    }

    /// Reconcile current desktop project settings on every workspace read.
    /// Baselines distinguish deliberate native changes from stale sidecar data.
    pub fn apply_workspace(&self, workspace: &mut Value) {
        if !self.available {
            return;
        }
        let Some(object) = workspace.as_object_mut() else {
            return;
        };
        let baseline = object
            .get("desktop_project_preferences")
            .cloned()
            .unwrap_or(Value::Null);
        let mut next = Map::new();
        let projects = self.projects();
        if let Some(projects) = &projects {
            let source = json!(projects);
            let current = object.get("projects").cloned().unwrap_or(json!([]));
            let merged = merge_projects(baseline.get("projects"), &current, &source);
            object.insert("projects".into(), merged.clone());
            next.insert("projects".into(), source);
            // A stale sidecar selection may point at an internal Mono chat.
            if !merged
                .as_array()
                .is_some_and(|paths| paths.iter().any(|p| Some(p) == object.get("project")))
            {
                if let Some(project) = merged.as_array().and_then(|paths| paths.first()) {
                    object.insert("project".into(), project.clone());
                    object.insert("active".into(), Value::Null);
                }
            }
        }
        let source = self.appearances(projects.as_deref().unwrap_or_default());
        let previous = baseline.get("appearance").and_then(Value::as_object);
        if !source.is_empty() || previous.is_some() {
            let current = object
                .entry("project_appearance")
                .or_insert_with(|| json!({}));
            if !current.is_object() {
                *current = json!({});
            }
            let current = current.as_object_mut().unwrap();
            let projects: HashSet<_> = source
                .keys()
                .chain(previous.into_iter().flat_map(|v| v.keys()))
                .cloned()
                .collect();
            for project in projects {
                let record = current.entry(project.clone()).or_insert_with(|| json!({}));
                if !record.is_object() {
                    *record = json!({});
                }
                let record = record.as_object_mut().unwrap();
                for (field, default) in [
                    ("name", json!("")),
                    ("color", Value::Null),
                    ("mascot", Value::Null),
                    ("logo", Value::Null),
                    ("background", Value::Null),
                ] {
                    let new = source
                        .get(&project)
                        .and_then(|v| v.get(field))
                        .unwrap_or(&default);
                    let old = previous
                        .and_then(|p| p.get(&project))
                        .and_then(|v| v.get(field));
                    if field == "background" && old.is_none() && new.is_null() {
                        continue;
                    }
                    if old.is_some_and(|old| {
                        old == new && record.get(field).is_some_and(|current| current != old)
                    }) {
                        continue;
                    }
                    if let Some(value) = reconcile_value(old, record.get(field), Some(new)) {
                        record.insert(field.into(), value);
                    }
                }
            }
            next.insert("appearance".into(), Value::Object(source));
        }
        let preferences = object.entry("preferences").or_insert_with(|| json!({}));
        if !preferences.is_object() {
            *preferences = json!({});
        }
        let preferences = preferences.as_object_mut().unwrap();
        self.apply_preferences(preferences, &baseline, &mut next);
        self.apply_view_preferences(object, &baseline, &mut next);
        if !next.is_empty() {
            object.insert("desktop_project_preferences".into(), Value::Object(next));
        }
    }

    fn projects(&self) -> Option<Vec<String>> {
        let array = |key: &str| {
            self.json(key)
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
        };
        let recents = self.json("monocode.recentProjects")?.as_array()?;
        let archived: HashSet<String> = array("monocode.archivedProjects")
            .iter()
            .filter_map(|v| v["path"].as_str().map(crate::util::paths::path_key))
            .collect();
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for item in recents {
            if let Some(path) = item["path"].as_str().filter(|p| project_path(p)) {
                let path = normalize(path);
                if !archived.contains(&crate::util::paths::path_key(&path))
                    && seen.insert(path.clone())
                {
                    candidates.push(path);
                }
            }
        }
        let pinned: HashSet<String> = array("monocode.projectRailPinned")
            .iter()
            .filter_map(Value::as_str)
            .map(crate::util::paths::path_key)
            .collect();
        let mut ordered = Vec::new();
        for path in array("monocode.projectRailOrder")
            .iter()
            .filter_map(Value::as_str)
            .map(normalize)
            .chain(candidates)
        {
            if seen.remove(&path) {
                ordered.push(path);
            }
        }
        ordered.sort_by_key(|path| !pinned.contains(&crate::util::paths::path_key(path)));
        Some(ordered)
    }

    fn appearances(&self, projects: &[String]) -> Map<String, Value> {
        let mut out = Map::new();
        for (key, field) in [
            ("labels", "name"),
            ("logos", "logo"),
            ("mascots", "mascot"),
            ("colors", "color"),
            ("custom-colors", "color"),
        ] {
            let Some(values) = self.json(&format!("monocode:tab-group:{key}")) else {
                continue;
            };
            let Some(values) = values.as_object() else {
                continue;
            };
            for (path, value) in values {
                let Some(value) = value.as_str() else {
                    continue;
                };
                let value = if key == "colors" {
                    let Some(color) = value
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| crate::project_appearance::COLORS.get(i))
                    else {
                        continue;
                    };
                    json!(color)
                } else if key == "custom-colors" {
                    let Some(color) = value
                        .strip_prefix('#')
                        .filter(|s| s.len() == 6)
                        .and_then(|s| u32::from_str_radix(s, 16).ok())
                    else {
                        continue;
                    };
                    json!(color)
                } else {
                    json!(value)
                };
                let matching: Vec<String> = if path.contains('/') || path.contains('\\') {
                    vec![normalize(path)]
                } else {
                    projects
                        .iter()
                        .filter(|p| {
                            Path::new(p)
                                .file_name()
                                .is_some_and(|name| name == path.as_str())
                        })
                        .cloned()
                        .collect()
                };
                for path in matching {
                    out.entry(path)
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .unwrap()
                        .insert(field.into(), value.clone());
                }
            }
        }
        for record in out.values_mut().filter_map(Value::as_object_mut) {
            for (field, default) in [
                ("name", json!("")),
                ("color", Value::Null),
                ("mascot", Value::Null),
                ("logo", Value::Null),
            ] {
                record.entry(field).or_insert(default);
            }
        }
        if let Some(backgrounds) = self.json("monocode:project-chat-backgrounds") {
            for (path, settings) in backgrounds.as_object().into_iter().flatten() {
                let Some(path_value) = settings["path"]
                    .as_str()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                else {
                    continue;
                };
                let (min, max, _) = crate::prefs_schema::BACKGROUND_OPACITY;
                let default_empty = self.chat_background_opacity("chatBackgroundEmptyOpacity");
                let opacity = |name: &str| {
                    settings[name]
                        .as_f64()
                        .filter(|v| v.is_finite())
                        .map(|v| v.clamp(min, max))
                };
                let legacy = opacity("opacity").unwrap_or(default_empty);
                let empty = opacity("emptyOpacity").unwrap_or(legacy);
                let session = opacity("sessionOpacity").unwrap_or_else(|| {
                    if opacity("emptyOpacity").is_some() {
                        empty
                    } else if opacity("opacity").is_some() {
                        legacy
                    } else {
                        self.chat_background_opacity("chatBackgroundSessionOpacity")
                    }
                });
                let scope = settings["scope"]
                    .as_str()
                    .filter(|s| crate::prefs_schema::is_background_scope(s))
                    .or_else(|| {
                        self.get("monocode.chatBackgroundScope")
                            .filter(|s| crate::prefs_schema::is_background_scope(s))
                    })
                    .unwrap_or("all");
                let effect = settings["effect"]
                    .as_str()
                    .filter(|s| crate::prefs_schema::is_background_effect(s))
                    .unwrap_or("none");
                out.entry(normalize(path)).or_insert_with(|| json!({})).as_object_mut().unwrap().insert("background".into(), json!({"path":path_value, "empty_opacity":empty, "session_opacity":session, "scope":scope, "effect":effect}));
            }
        }
        out
    }
}

fn reconcile_preference(
    preferences: &mut Map<String, Value>,
    baseline: &Value,
    next: &mut Map<String, Value>,
    field: &str,
    source: Value,
) {
    let merged = reconcile_value(baseline.get(field), preferences.get(field), Some(&source));
    preferences.insert(field.into(), merged.unwrap_or(Value::Null));
    next.insert(field.into(), source);
}

// Preserve native edits at individual map keys when an unrelated desktop key
// changes. A desktop edit to the same scalar wins on the next store open.
fn reconcile_value(
    old: Option<&Value>,
    current: Option<&Value>,
    source: Option<&Value>,
) -> Option<Value> {
    if old == source && current.is_some() {
        return current.cloned();
    }
    if old.is_none() || current == old || current.is_none() {
        return source.cloned();
    }
    if let (Some(old), Some(current), Some(source)) = (
        old.and_then(Value::as_object),
        current.and_then(Value::as_object),
        source.and_then(Value::as_object),
    ) {
        let keys: HashSet<_> = old
            .keys()
            .chain(current.keys())
            .chain(source.keys())
            .collect();
        return Some(Value::Object(
            keys.into_iter()
                .filter_map(|key| {
                    reconcile_value(old.get(key), current.get(key), source.get(key))
                        .map(|value| (key.clone(), value))
                })
                .collect(),
        ));
    }
    source.cloned()
}

fn project_path(path: &str) -> bool {
    let path = normalize(path);
    !path.is_empty()
        && path != "/"
        && path != "~"
        && !path.contains(".app/")
        && !(path.len() == 2 && path.ends_with(':'))
        && crate::util::env::home().is_none_or(|home| Path::new(&path) != home)
}
fn merge_projects(old: Option<&Value>, current: &Value, source: &Value) -> Value {
    let Some(old) = old.and_then(Value::as_array) else {
        return source.clone();
    };
    let current = current.as_array().cloned().unwrap_or_default();
    // An unchanged desktop list keeps the native order the user arranged.
    if Some(old) == source.as_array() {
        return Value::Array(
            current
                .into_iter()
                .filter(|path| old.contains(path) || path.as_str().is_some_and(project_path))
                .collect(),
        );
    }
    let mut merged: Vec<Value> = source
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|path| !old.contains(path) || current.contains(path))
        .collect();
    for path in current {
        if path.as_str().is_some_and(project_path)
            && !old.contains(&path)
            && !merged.contains(&path)
        {
            merged.push(path);
        }
    }
    Value::Array(merged)
}

#[cfg(test)]
mod tests {
    use super::webview::{decode_webkit_value, desktop_origin};
    use super::*;
    use rusqlite::Connection;

    fn prefs(entries: &[(&str, Value)]) -> DesktopPreferences {
        DesktopPreferences::from_values(entries)
    }
    fn origin(scheme: &str, host: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        for value in [scheme, host] {
            bytes.extend((value.len() as u32).to_le_bytes());
            bytes.push(1);
            bytes.extend(value.as_bytes());
        }
        bytes
    }

    #[test]
    fn reads_webkit_utf16_and_excludes_development_origins() {
        let root = tempfile::tempdir().unwrap();
        for (name, scheme, label) in [
            ("production", "tauri", "Monocode 🦀"),
            ("development", "http", "Stale name"),
        ] {
            let path = root.path().join(name).join(name);
            std::fs::create_dir_all(path.join("LocalStorage")).unwrap();
            std::fs::write(path.join("origin"), origin(scheme, "localhost")).unwrap();
            let conn = Connection::open(path.join("LocalStorage/localstorage.sqlite3")).unwrap();
            conn.execute_batch("CREATE TABLE ItemTable(key TEXT,value BLOB)")
                .unwrap();
            let value: Vec<u8> = label.encode_utf16().flat_map(u16::to_le_bytes).collect();
            conn.execute(
                "INSERT INTO ItemTable VALUES(?1,?2)",
                rusqlite::params!["monocode.test", value],
            )
            .unwrap();
        }
        let preferences = DesktopPreferences::load_webkit(root.path());
        assert_eq!(preferences.get("monocode.test"), Some("Monocode 🦀"));
        assert!(!desktop_origin(&origin("http", "localhost")));
        assert!(desktop_origin(&origin("https", "tauri.localhost")));
        assert!(!desktop_origin(b"tauri localhost"));
        assert_eq!(decode_webkit_value(&[0]), None);
    }

    #[test]
    fn canonical_preferences_replace_stale_sidecar_projects_and_appearance() {
        let preferences = prefs(&[
            (
                "monocode.recentProjects",
                json!([{"path":"/code/agent-terminal"},{"path":"/code/noodle"},{"path":"/code/archived"}]),
            ),
            (
                "monocode.projectRailOrder",
                json!(["/code/noodle", "/code/agent-terminal"]),
            ),
            (
                "monocode.projectRailPinned",
                json!(["/code/agent-terminal"]),
            ),
            (
                "monocode.archivedProjects",
                json!([{"path":"/code/archived"}]),
            ),
            (
                "monocode:tab-group:labels",
                json!({"/code/agent-terminal":"Monocode"}),
            ),
            (
                "monocode:tab-group:logos",
                json!({"/code/agent-terminal":"/logos/saved.png"}),
            ),
        ]);
        let mut workspace = json!({"projects":["/tmp/mono","/code/agent-terminal"],"project":"/tmp/mono","active":123,
            "project_appearance":{"/code/agent-terminal":{"name":"stale","background":{"path":"/background.png"}}}});
        preferences.apply_workspace(&mut workspace);
        // The rail's own order, not pinned-first, until the native app saves.
        assert_eq!(
            workspace["projects"],
            json!(["/code/noodle", "/code/agent-terminal"])
        );
        assert_eq!(
            workspace["project_rail_pinned"],
            json!(["/code/agent-terminal"])
        );
        assert_eq!(workspace["project"], "/code/agent-terminal");
        assert!(workspace["active"].is_null());
        assert_eq!(
            workspace["project_appearance"]["/code/agent-terminal"]["name"],
            "Monocode"
        );
        assert_eq!(
            workspace["project_appearance"]["/code/agent-terminal"]["logo"],
            "/logos/saved.png"
        );
        assert_eq!(
            workspace["project_appearance"]["/code/agent-terminal"]["background"]["path"],
            "/background.png"
        );
    }

    #[test]
    fn native_edits_survive_until_the_corresponding_desktop_setting_changes() {
        let initial = prefs(&[
            (
                "monocode.recentProjects",
                json!([{"path":"/code/a"},{"path":"/code/b"}]),
            ),
            ("monocode:tab-group:labels", json!({"/code/a":"Desktop"})),
        ]);
        let mut workspace = json!({});
        initial.apply_workspace(&mut workspace);
        workspace["projects"] = json!(["/code/a", "/code/native"]);
        workspace["project_appearance"]["/code/a"]["name"] = json!("Native");
        workspace["project_appearance"]["/code/a"]["mascot"] = json!("cat");
        initial.apply_workspace(&mut workspace);
        assert_eq!(workspace["projects"], json!(["/code/a", "/code/native"]));
        workspace["projects"] = json!(["/code/native", "/code/b", "/code/a"]);
        initial.apply_workspace(&mut workspace);
        assert_eq!(
            workspace["projects"],
            json!(["/code/native", "/code/b", "/code/a"]),
            "a native reorder survives while the desktop list is unchanged"
        );
        workspace["projects"] = json!(["/code/a", "/code/native"]);
        assert_eq!(workspace["project_appearance"]["/code/a"]["name"], "Native");
        assert_eq!(workspace["project_appearance"]["/code/a"]["mascot"], "cat");
        let changed = prefs(&[
            (
                "monocode.recentProjects",
                json!([{"path":"/code/a"},{"path":"/code/new"}]),
            ),
            (
                "monocode:tab-group:labels",
                json!({"/code/a":"Renamed in desktop"}),
            ),
        ]);
        changed.apply_workspace(&mut workspace);
        assert_eq!(
            workspace["projects"],
            json!(["/code/a", "/code/new", "/code/native"])
        );
        assert_eq!(
            workspace["project_appearance"]["/code/a"]["name"],
            "Renamed in desktop"
        );
        assert_eq!(workspace["project_appearance"]["/code/a"]["mascot"], "cat");
    }

    #[test]
    fn model_control_placement_matches_desktop_and_retains_explicit_native_edits() {
        let beside = DesktopPreferences::new(
            BTreeMap::from([("monocode.modelControls".into(), "beside".into())]),
            true,
        );
        let mut workspace = json!({"preferences":{"model_controls":"menu"}});
        beside.apply_workspace(&mut workspace);
        assert_eq!(workspace["preferences"]["model_controls"], "beside");
        workspace["preferences"]["model_controls"] = json!("menu");
        beside.apply_workspace(&mut workspace);
        assert_eq!(workspace["preferences"]["model_controls"], "menu");
        let defaults = DesktopPreferences::new(BTreeMap::new(), true);
        defaults.apply_workspace(&mut workspace);
        assert_eq!(workspace["preferences"]["model_controls"], "menu");
        let legacy = DesktopPreferences::new(
            BTreeMap::from([("monocode.composerEffortVisible".into(), "1".into())]),
            true,
        );
        legacy.apply_workspace(&mut workspace);
        assert_eq!(workspace["preferences"]["model_controls"], "beside");
    }

    #[test]
    fn desktop_provider_choices_seed_defaults_and_preserve_explicit_native_edits() {
        let source = prefs(&[
            (
                "monocode.lastModel",
                json!({"harness":"claude","model":"claude:opus-4.8"}),
            ),
            (
                "monocode.projectProviderSettings.v1",
                json!({"/project":{"defaultHarness":"codex"}}),
            ),
        ]);
        let mut workspace = json!({});
        source.apply_workspace(&mut workspace);
        assert_eq!(workspace["preferences"]["default_provider"], "claude");
        assert_eq!(
            workspace["preferences"]["project_providers"]["/project"]["provider"],
            "codex"
        );
        workspace["preferences"]["default_provider"] = json!("codex");
        source.apply_workspace(&mut workspace);
        assert_eq!(workspace["preferences"]["default_provider"], "codex");
        // Removing a desktop override clears its old source-backed value.
        prefs(&[]).apply_workspace(&mut workspace);
        assert!(workspace["preferences"]["default_provider"].is_null());
        assert_eq!(workspace["preferences"]["project_providers"], json!({}));
    }

    #[test]
    fn json_values_are_parsed_once_when_loaded() {
        let preferences = prefs(&[
            ("monocode.recentProjects", json!([{"path": "/code/a"}])),
            ("monocode.changesView", json!("tree")),
        ]);
        let first = preferences.json("monocode.recentProjects").unwrap();
        assert!(std::ptr::eq(
            first,
            preferences.json("monocode.recentProjects").unwrap()
        ));
        assert_eq!(preferences.get("monocode.changesView"), Some("\"tree\""));
        assert!(
            DesktopPreferences::new(BTreeMap::from([("plain".into(), "beside".into())]), true)
                .json("plain")
                .is_none()
        );
    }

    #[test]
    fn unavailable_preferences_preserve_the_entire_workspace() {
        let mut workspace = json!({
            "projects": ["/code/native"],
            "project_appearance": {"/code/a":{"name":"Saved"}},
            "desktop_project_preferences": {"appearance":{"/code/a":{"name":"Saved"}}}
        });
        let original = workspace.clone();
        DesktopPreferences::default().apply_workspace(&mut workspace);
        assert_eq!(workspace, original);
    }

    #[test]
    fn isolated_data_directory_cannot_read_desktop_preferences() {
        let directory = tempfile::tempdir().unwrap();
        assert!(DesktopPreferences::load(directory.path()).values.is_empty());
    }

    #[test]
    #[ignore = "manual integration check: reads the installed desktop profile"]
    fn installed_desktop_dir_reads_packaged_webview_preferences_when_present() {
        let desktop = monocode_database();
        let Some(dir) = desktop.parent() else {
            return;
        };
        let linux = dir.join("localstorage/tauri_localhost_0.localstorage");
        let macos = crate::util::env::home().map(|home| {
            home.join("Library/WebKit")
                .join(DESKTOP_BUNDLE_ID)
                .join("WebsiteData/Default")
        });
        if !linux.is_file() && macos.as_ref().is_none_or(|root| !root.is_dir()) {
            return;
        }
        let preferences = DesktopPreferences::load(dir);
        assert!(
            preferences.is_available(),
            "installed desktop webview storage was not read from {}",
            dir.display()
        );
        assert!(
            preferences
                .entries()
                .any(|(key, _)| key.starts_with("monocode")),
            "desktop webview storage had no monocode keys"
        );
    }
}
