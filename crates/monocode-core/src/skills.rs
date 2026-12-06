//! Skill discovery. No UI or transport dependencies.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::provider::Kind;
use crate::util::env::{expand_home, home};

const MAX_SKILLS: usize = 5_000;
const MAX_FRONTMATTER_BYTES: usize = 16 * 1024;
const CODEX_PLUGIN_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredSkill {
    pub name: String,
    pub description: String,
    pub path: String,
    pub scope: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<&'static str>,
}

struct DisabledFilter {
    normalized: HashSet<String>,
    canonical: HashSet<PathBuf>,
}

impl DisabledFilter {
    fn new(paths: Option<&[String]>) -> Option<Self> {
        let paths = paths?;
        if paths.is_empty() {
            return None;
        }
        let normalized = paths
            .iter()
            .map(|p| normalize_path_for_compare(p))
            .collect();
        let canonical = paths
            .iter()
            .filter_map(|p| std::fs::canonicalize(expand_home(p)).ok())
            .collect();
        Some(Self {
            normalized,
            canonical,
        })
    }

    fn is_disabled(&self, path: &str) -> bool {
        let normalized = normalize_path_for_compare(path);
        if self.normalized.contains(&normalized) {
            return true;
        }
        if !self.canonical.is_empty() {
            if let Ok(canon) = std::fs::canonicalize(path) {
                if self.canonical.contains(&canon) {
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(windows)]
fn normalize_path_for_compare(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    if let Some(stripped) = s.strip_prefix("//?/") {
        s = stripped.to_string();
    }
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    s.to_lowercase()
}

#[cfg(not(windows))]
fn normalize_path_for_compare(path: &str) -> String {
    path.to_string()
}

/// Skills visible for the open project: `.agents/skills` first, then native
/// harness folders. Same name: earlier roots win.
/// Excludes disabled paths before deduplication so lower-priority enabled
/// same-name files can fall through.
pub fn list_skills(
    cwd: String,
    disabled_paths: Option<Vec<String>>,
) -> Result<Vec<DiscoveredSkill>, String> {
    let project = expand_home(&cwd);
    let home = home();
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".codex")));
    let mut skills = list_skills_from(
        &project,
        home.as_deref(),
        codex_home.as_deref(),
        disabled_paths.as_deref(),
    );
    let cached = cached_codex_plugin_skills(&project);
    if !cached.is_empty() {
        merge_extra_skills(&mut skills, cached, disabled_paths.as_deref());
    }
    Ok(skills)
}

/// Lists filesystem skills plus enabled Codex plugin skills discovered from
/// `codex app-server`'s `skills/list` (cached per project). Callers on
/// background threads (picker / Settings) use this so `list_skills` itself
/// stays instant for synchronous composer expansion.
pub fn list_skills_with_codex_plugins(
    cwd: String,
    disabled_paths: Option<Vec<String>>,
) -> Result<Vec<DiscoveredSkill>, String> {
    let project = expand_home(&cwd);
    let home = home();
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".codex")));
    let mut skills = list_skills_from(
        &project,
        home.as_deref(),
        codex_home.as_deref(),
        disabled_paths.as_deref(),
    );
    let plugins = discover_codex_plugin_skills(&project);
    if !plugins.is_empty() {
        merge_extra_skills(&mut skills, plugins, disabled_paths.as_deref());
    }
    Ok(skills)
}

fn codex_plugin_cache() -> &'static Mutex<HashMap<PathBuf, (Instant, Vec<DiscoveredSkill>)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Instant, Vec<DiscoveredSkill>)>>> =
        OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn codex_plugin_cache_key(project: &Path) -> PathBuf {
    std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf())
}

fn cached_codex_plugin_skills(project: &Path) -> Vec<DiscoveredSkill> {
    let key = codex_plugin_cache_key(project);
    codex_plugin_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .map(|(_, skills)| skills.clone())
        .unwrap_or_default()
}

fn discover_codex_plugin_skills(project: &Path) -> Vec<DiscoveredSkill> {
    if !project.is_dir() || crate::provider::resolve(Kind::Codex).is_none() {
        return Vec::new();
    }
    let key = codex_plugin_cache_key(project);
    {
        let cache = codex_plugin_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((at, skills)) = cache.get(&key) {
            if at.elapsed() < CODEX_PLUGIN_CACHE_TTL {
                return skills.clone();
            }
        }
    }
    let cwd_str = project.to_string_lossy().into_owned();
    let account = crate::accounts::Profile::default();
    let response = crate::catalog::codex_request_in_cwd_blocking(
        &account,
        project,
        "skills/list",
        serde_json::json!({ "cwds": [cwd_str], "forceReload": true }),
    );
    match response {
        Ok(result) => {
            let parsed = parse_codex_plugin_skills(&result, project);
            codex_plugin_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, (Instant::now(), parsed.clone()));
            parsed
        }
        Err(_) => cached_codex_plugin_skills(project),
    }
}

fn merge_extra_skills(
    base: &mut Vec<DiscoveredSkill>,
    extra: Vec<DiscoveredSkill>,
    disabled_paths: Option<&[String]>,
) {
    let disabled = DisabledFilter::new(disabled_paths);
    let mut seen_names: HashSet<String> = base.iter().map(|s| s.name.clone()).collect();
    let mut seen_paths: HashSet<String> = base
        .iter()
        .map(|s| normalize_path_for_compare(&s.path))
        .collect();
    for skill in extra {
        if base.len() >= MAX_SKILLS {
            break;
        }
        if disabled
            .as_ref()
            .is_some_and(|filter| filter.is_disabled(&skill.path))
        {
            continue;
        }
        let path_key = normalize_path_for_compare(&skill.path);
        if seen_names.contains(&skill.name) || seen_paths.contains(&path_key) {
            continue;
        }
        seen_names.insert(skill.name.clone());
        seen_paths.insert(path_key);
        base.push(skill);
    }
    base.sort_by(|a, b| a.name.cmp(&b.name));
}

fn is_valid_codex_plugin_skill_name(name: &str) -> bool {
    let Some((namespace, skill)) = name.split_once(':') else {
        return false;
    };
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment.split('-').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
    };
    valid_segment(namespace) && valid_segment(skill)
}

fn is_absolute_skill_md_path(path: &str) -> bool {
    let is_abs = path.starts_with('/')
        || path.starts_with("\\\\")
        || (path.len() >= 3
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':'
            && matches!(path.as_bytes()[2], b'/' | b'\\'));
    is_abs && (path.ends_with("/SKILL.md") || path.ends_with("\\SKILL.md"))
}

fn same_cwd(entry_cwd: &str, requested: &Path) -> bool {
    if entry_cwd == requested.to_string_lossy() {
        return true;
    }
    match (
        std::fs::canonicalize(entry_cwd),
        std::fs::canonicalize(requested),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Parse Codex `app-server` `skills/list` response into enabled, namespaced
/// plugin skills for `cwd`.
pub(crate) fn parse_codex_plugin_skills(
    response: &serde_json::Value,
    cwd: &Path,
) -> Vec<DiscoveredSkill> {
    let Some(data) = response["data"].as_array() else {
        return Vec::new();
    };
    let mut by_name: HashMap<String, DiscoveredSkill> = HashMap::new();
    for entry in data {
        let Some(entry_cwd) = entry["cwd"].as_str() else {
            continue;
        };
        if !same_cwd(entry_cwd, cwd) {
            continue;
        }
        let Some(rows) = entry["skills"].as_array() else {
            continue;
        };
        for skill in rows {
            if skill["enabled"] != true {
                continue;
            }
            let Some(plugin_id) = skill["pluginId"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let _ = plugin_id;
            let Some(name) = skill["name"]
                .as_str()
                .map(str::trim)
                .filter(|name| is_valid_codex_plugin_skill_name(name))
            else {
                continue;
            };
            let Some(path) = skill["path"]
                .as_str()
                .map(str::trim)
                .filter(|path| is_absolute_skill_md_path(path))
            else {
                continue;
            };
            if by_name.contains_key(name) {
                continue;
            }
            let scope = match skill["scope"].as_str() {
                Some("repo" | "project") => "project",
                _ => "user",
            };
            by_name.insert(
                name.into(),
                DiscoveredSkill {
                    name: name.into(),
                    description: skill["description"]
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .into(),
                    path: path.into(),
                    scope: scope.into(),
                    source: "codex".into(),
                    origin: Some("plugin"),
                },
            );
        }
    }
    let mut skills: Vec<_> = by_name.into_values().collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

pub(crate) fn list_skills_from(
    project: &Path,
    home: Option<&Path>,
    codex_home: Option<&Path>,
    disabled_paths: Option<&[String]>,
) -> Vec<DiscoveredSkill> {
    list_skills_with(
        project,
        home,
        codex_home,
        disabled_paths,
        managed_settings_root().as_deref(),
    )
}

fn list_skills_with(
    project: &Path,
    home: Option<&Path>,
    codex_home: Option<&Path>,
    disabled_paths: Option<&[String]>,
    managed_settings: Option<&Path>,
) -> Vec<DiscoveredSkill> {
    let disabled_filter = DisabledFilter::new(disabled_paths);
    let mut by_name: HashMap<String, DiscoveredSkill> = HashMap::new();
    let mut seen_roots: HashSet<PathBuf> = HashSet::new();

    let mut add_root = |root: PathBuf, scope: &str, source: &str| {
        if by_name.len() >= MAX_SKILLS {
            return;
        }
        let key = std::fs::canonicalize(&root).unwrap_or(root.clone());
        if !seen_roots.insert(key) {
            return;
        }
        for skill in scan_root(&root, scope, source) {
            if disabled_filter
                .as_ref()
                .is_some_and(|f| f.is_disabled(&skill.path))
            {
                continue;
            }
            if by_name.len() >= MAX_SKILLS {
                break;
            }
            by_name.entry(skill.name.clone()).or_insert(skill);
        }
    };

    // Highest priority first so later roots cannot replace a name.
    add_root(project.join(".agents/skills"), "project", "agents");
    if let Some(home) = home {
        add_root(home.join(".agents/skills"), "user", "agents");
    }

    // A name found under an earlier provider is kept, so this order is the
    // priority between providers and differs from the picker order.
    for kind in [
        Kind::Claude,
        Kind::Cursor,
        Kind::Codex,
        Kind::OpenCode,
        Kind::Pi,
        Kind::Omp,
        Kind::Fx,
        Kind::Grok,
        Kind::Hermes,
    ] {
        let Some(dir) = kind.facts().skills_dir else {
            continue;
        };
        add_root(project.join(dir), "project", kind.id());
        if let Some(home) = home {
            add_root(home.join(dir), "user", kind.id());
        }
    }
    if let Some(home) = home {
        add_root(home.join(".pi/agent/skills"), "user", "pi");
        add_root(home.join(".omp/agent/skills"), "user", "omp");
        // New-provider roots come after every pre-existing root so an
        // identically named skill can never shadow an established provider.
        let root = home.join(".gemini/antigravity/skills");
        if root.is_dir() {
            add_root(root, "user", "antigravity");
        }
        add_root(home.join(".config/devin/skills"), "user", "devin");
        // Windows keeps Devin's user config under %APPDATA% instead.
        #[cfg(windows)]
        add_root(
            std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("AppData/Roaming"))
                .join("devin/skills"),
            "user",
            "devin",
        );
        add_root(project.join(".devin/skills"), "project", "devin");
    }
    // CODEX_HOME can move Codex's skills away from ~/.codex; they rank after
    // every other plain name. Plugin skills are namespaced and never collide.
    if let Some(codex_home) = codex_home {
        add_root(codex_home.join("skills"), "user", "codex");
        add_root(codex_home.join("skills/.system"), "user", "codex");
    }
    if let Some(home) = home {
        let plugin_roots = claude_plugin_skill_roots(home, project, managed_settings);
        let claimed: HashSet<String> = plugin_roots
            .iter()
            .flat_map(|(root, _, namespace)| {
                let manifest = root.parent().and_then(plugin_manifest_name);
                std::iter::once(namespace.clone()).chain(manifest)
            })
            .collect();
        for (root, scope, namespace) in plugin_roots {
            add_namespaced_root(
                &mut by_name,
                root,
                scope,
                "claude",
                &namespace,
                "plugin",
                disabled_filter.as_ref(),
            );
        }
        for (root, namespace) in claude_synced_plugin_roots(home, project, managed_settings) {
            if claimed.contains(&namespace) {
                continue;
            }
            add_namespaced_root(
                &mut by_name,
                root,
                "user",
                "claude",
                &namespace,
                "plugin",
                disabled_filter.as_ref(),
            );
        }
        if let Some(root) = claude_synced_skills_root(home) {
            add_namespaced_root(
                &mut by_name,
                root,
                "user",
                "claude",
                CLAUDE_SYNCED_SKILLS_NAMESPACE,
                "synced",
                disabled_filter.as_ref(),
            );
        }
    }

    let mut out: Vec<DiscoveredSkill> = by_name.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn add_namespaced_root(
    by_name: &mut HashMap<String, DiscoveredSkill>,
    root: PathBuf,
    scope: &str,
    source: &str,
    namespace: &str,
    origin: &'static str,
    disabled_filter: Option<&DisabledFilter>,
) {
    if by_name.len() >= MAX_SKILLS {
        return;
    }
    for mut skill in scan_root(&root, scope, source) {
        if disabled_filter.is_some_and(|f| f.is_disabled(&skill.path)) {
            continue;
        }
        if by_name.len() >= MAX_SKILLS {
            break;
        }
        skill.name = format!("{namespace}:{}", skill.name);
        skill.origin = Some(origin);
        by_name.entry(skill.name.clone()).or_insert(skill);
    }
}

fn claude_plugin_skill_roots(
    home: &Path,
    project: &Path,
    managed_settings: Option<&Path>,
) -> Vec<(PathBuf, &'static str, String)> {
    let registry = home.join(".claude/plugins/installed_plugins.json");
    let Ok(raw) = std::fs::read_to_string(registry) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(plugins) = value.get("plugins").and_then(|value| value.as_object()) else {
        return Vec::new();
    };

    let mut roots = Vec::new();
    for (plugin_id, installed) in plugins {
        if !claude_plugin_enabled(home, project, managed_settings, plugin_id) {
            continue;
        }
        let namespace = plugin_id
            .rsplit_once('@')
            .map(|(name, _)| name)
            .unwrap_or(plugin_id);
        if !is_valid_skill_name(namespace) {
            continue;
        }
        let entries: Vec<&serde_json::Value> = match installed.as_array() {
            Some(entries) => entries.iter().collect(),
            None if installed.is_object() => vec![installed],
            None => continue,
        };
        for entry in entries {
            let Some(install_path) = entry.get("installPath").and_then(|value| value.as_str())
            else {
                continue;
            };
            let scope = match entry.get("scope").and_then(|value| value.as_str()) {
                Some("project" | "local") => {
                    let Some(project_path) =
                        entry.get("projectPath").and_then(|value| value.as_str())
                    else {
                        continue;
                    };
                    if !path_is_within(project, &resolve_home_path(project_path, home)) {
                        continue;
                    }
                    "project"
                }
                Some("user") | None => "user",
                Some(_) => continue,
            };
            roots.push((
                resolve_home_path(install_path, home).join("skills"),
                scope,
                namespace.to_string(),
            ));
        }
    }
    roots.sort_by_key(|(_, scope, _)| if *scope == "project" { 0 } else { 1 });
    roots
}

/// Claude Code exposes skills synced from the claude.ai account under this
/// namespace, e.g. `/anthropic-skills:pdf`.
const CLAUDE_SYNCED_SKILLS_NAMESPACE: &str = "anthropic-skills";

/// `~/.claude/skills/synced/<organizationUuid>_<accountUuid>` for the signed-in
/// account; folders left by other accounts are ignored.
fn claude_synced_skills_root(home: &Path) -> Option<PathBuf> {
    let folder = claude_account_folder(home)?;
    Some(home.join(".claude/skills/synced").join(folder))
}

/// Plugins synced from the claude.ai account load as `<name>@synced` from
/// `~/.claude/plugins/synced/<organizationUuid>_<accountUuid>/<plugin>/`.
/// They have no install record; the sync deletes plugins that were turned off.
fn claude_synced_plugin_roots(
    home: &Path,
    project: &Path,
    managed_settings: Option<&Path>,
) -> Vec<(PathBuf, String)> {
    let Some(folder) = claude_account_folder(home) else {
        return Vec::new();
    };
    let root = home.join(".claude/plugins/synced").join(folder);
    let Ok(reader) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for ent in reader.flatten() {
        let dir = ent.path();
        let Some(folder) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if folder.starts_with('.') || !dir.is_dir() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(dir.join(".claude-plugin/plugin.json")) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let name = manifest
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or(folder)
            .to_string();
        if !is_valid_skill_name(&name) {
            continue;
        }
        let default_enabled = manifest
            .get("defaultEnabled")
            .and_then(|value| value.as_bool())
            .unwrap_or(true);
        let enabled =
            claude_plugin_setting(home, project, managed_settings, &format!("{name}@synced"))
                .unwrap_or(default_enabled);
        if enabled {
            roots.push((dir.join("skills"), name));
        }
    }
    roots.sort();
    roots
}

fn plugin_manifest_name(plugin: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(plugin.join(".claude-plugin/plugin.json")).ok()?;
    let manifest = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
    Some(manifest.get("name")?.as_str()?.to_string())
}

/// `<organizationUuid>_<accountUuid>` of the signed-in claude.ai account; the
/// folder name Claude Code syncs skills and plugins into.
fn claude_account_folder(home: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(home.join(".claude.json")).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
    let account = value.get("oauthAccount")?;
    let org = account.get("organizationUuid")?.as_str()?;
    let user = account.get("accountUuid")?.as_str()?;
    let folder = format!("{org}_{user}");
    if org.is_empty()
        || user.is_empty()
        || folder.contains(['/', '\\'])
        || folder.starts_with('.')
        || folder.contains("..")
    {
        return None;
    }
    Some(folder)
}

fn resolve_home_path(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        home.join(path)
    }
}

fn claude_plugin_enabled(
    home: &Path,
    project: &Path,
    managed_settings: Option<&Path>,
    plugin_id: &str,
) -> bool {
    claude_plugin_setting(home, project, managed_settings, plugin_id).unwrap_or(true)
}

fn claude_plugin_setting(
    home: &Path,
    project: &Path,
    managed_settings: Option<&Path>,
    plugin_id: &str,
) -> Option<bool> {
    if let Some(enabled) =
        managed_settings.and_then(|root| managed_plugin_setting_from_root(root, plugin_id))
    {
        return Some(enabled);
    }
    let project_root = claude_settings_project_root(project);
    [
        project_root.join(".claude/settings.local.json"),
        project_root.join(".claude/settings.json"),
        home.join(".claude/settings.json"),
    ]
    .iter()
    .find_map(|settings| plugin_setting(settings, plugin_id))
}

fn claude_settings_project_root(project: &Path) -> PathBuf {
    for candidate in project.ancestors() {
        let claude = candidate.join(".claude");
        if claude.join("settings.local.json").is_file() || claude.join("settings.json").is_file() {
            return candidate.to_path_buf();
        }
    }
    project.to_path_buf()
}

fn plugin_setting(path: &Path, plugin_id: &str) -> Option<bool> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
    value.get("enabledPlugins")?.get(plugin_id)?.as_bool()
}

fn managed_plugin_setting_from_root(root: &Path, plugin_id: &str) -> Option<bool> {
    let mut value = plugin_setting(&root.join("managed-settings.json"), plugin_id);
    let dir = root.join("managed-settings.d");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|ext| ext.to_str()) == Some("json")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| !name.starts_with('.'))
        })
        .collect();
    files.sort();
    for file in files {
        if let Some(enabled) = plugin_setting(&file, plugin_id) {
            value = Some(enabled);
        }
    }
    value
}

fn managed_settings_root() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        return Some(PathBuf::from("/Library/Application Support/ClaudeCode"));
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        return Some(PathBuf::from("/etc/claude-code"));
    }
    #[cfg(target_os = "windows")]
    {
        return Some(PathBuf::from(r"C:\Program Files\ClaudeCode"));
    }
    #[allow(unreachable_code)]
    None
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    let Ok(path) = std::fs::canonicalize(path) else {
        return false;
    };
    let Ok(root) = std::fs::canonicalize(root) else {
        return false;
    };
    path == root || path.starts_with(root)
}

#[cfg(test)]
thread_local! {
    static SCANNED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn scan_root(root: &Path, scope: &str, source: &str) -> Vec<DiscoveredSkill> {
    let Ok(reader) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    #[cfg(test)]
    SCANNED.with(|scanned| scanned.borrow_mut().push(root.to_path_buf()));
    let mut out = Vec::new();
    for ent in reader.flatten() {
        let dir = ent.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(folder) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if folder.starts_with('.') || folder == "skills-cursor" {
            continue;
        }
        let skill_md = skill_md_path(&dir);
        let Some(skill_md) = skill_md else { continue };
        let Ok(bytes) = read_prefix(&skill_md, MAX_FRONTMATTER_BYTES) else {
            continue;
        };
        let Some(text) = utf8_prefix(bytes) else {
            continue;
        };
        let fallback = slug_name(folder);
        if fallback.is_empty() {
            continue;
        }
        let (name, description) = parse_frontmatter(&text, &fallback);
        if name.is_empty() {
            continue;
        }
        out.push(DiscoveredSkill {
            name,
            description,
            path: crate::util::paths::path_to_js(&skill_md),
            scope: scope.to_string(),
            source: source.to_string(),
            origin: None,
        });
    }
    out
}

fn skill_md_path(dir: &Path) -> Option<PathBuf> {
    let upper = dir.join("SKILL.md");
    if upper.is_file() {
        return Some(upper);
    }
    let lower = dir.join("skill.md");
    if lower.is_file() {
        return Some(lower);
    }
    None
}

fn read_prefix(path: &Path, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(max.min(4096));
    file.take(max as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Decodes the bytes from `read_prefix`, which can stop in the middle of a
/// multi-byte character. Removes an incomplete character at the end.
/// Rejects other invalid UTF-8.
fn utf8_prefix(bytes: Vec<u8>) -> Option<String> {
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) if err.utf8_error().error_len().is_none() => {
            let valid = err.utf8_error().valid_up_to();
            let mut bytes = err.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).ok()
        }
        Err(_) => None,
    }
}

/// The front matter that opens a skill file, and the body after it. A block
/// closes at a line that is `---` or `...`; a file read only as far as a
/// prefix can end inside it, which leaves the body out.
pub fn split_frontmatter(text: &str) -> Option<(&str, Option<&str>)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let first_end = text.find('\n').unwrap_or(text.len());
    if text[..first_end].trim_end_matches('\r') != "---" {
        return None;
    }
    let start = (first_end + 1).min(text.len());
    let mut at = start;
    for line in text[start..].split_inclusive('\n') {
        if matches!(line.trim_end_matches(['\r', '\n']), "---" | "...") {
            let yaml = text[start..at].trim_end_matches(['\r', '\n']);
            return Some((yaml, Some(&text[at + line.len()..])));
        }
        at += line.len();
    }
    Some((text[start..].trim_end_matches(['\r', '\n']), None))
}

fn parse_frontmatter(text: &str, fallback: &str) -> (String, String) {
    let Some((yaml, _)) = split_frontmatter(text) else {
        return (fallback.to_string(), String::new());
    };

    let mut name: Option<String> = None;
    let mut description = String::new();
    let mut in_desc = false;
    let mut fold_desc = false;

    for raw in yaml.lines() {
        if in_desc {
            if is_yaml_indent(raw) {
                let piece = raw.trim();
                if piece.is_empty() {
                    continue;
                }
                if !description.is_empty() {
                    description.push(if fold_desc { ' ' } else { '\n' });
                }
                description.push_str(piece);
                continue;
            }
            in_desc = false;
        }

        let line = raw.trim_end();
        if let Some(value) = yaml_value(line, "name") {
            name = Some(unquote(&value));
        } else if let Some(value) = yaml_value(line, "description") {
            let value = value.trim();
            if is_folded_scalar(value) {
                in_desc = true;
                fold_desc = value.starts_with('>');
                description.clear();
            } else {
                description = unquote(value);
            }
        }
    }

    let folder = fallback.to_string();
    let name = name.filter(|n| is_valid_skill_name(n)).unwrap_or(folder);
    (name, description.trim().to_string())
}

fn yaml_value(line: &str, key: &str) -> Option<String> {
    let line = line.trim_start();
    let prefix = format!("{key}:");
    line.strip_prefix(&prefix)
        .map(|rest| rest.trim().to_string())
}

fn is_folded_scalar(value: &str) -> bool {
    value.starts_with('>') || value.starts_with('|')
}

fn is_yaml_indent(line: &str) -> bool {
    line.starts_with(' ') || line.starts_with('\t')
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

pub fn is_valid_skill_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut prev_dash = true;
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            prev_dash = false;
            continue;
        }
        if ch == '-' && i > 0 && !prev_dash {
            prev_dash = true;
            continue;
        }
        return false;
    }
    !prev_dash
}

pub fn slug_name(raw: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 64 {
        out.truncate(64);
        while out.ends_with('-') {
            out.pop();
        }
    }
    out
}

/// Creates a starter SKILL.md. Existing skills are never overwritten.
pub fn create_blank(cwd: &str, raw: &str, personal: bool) -> Result<PathBuf, String> {
    let name = slug_name(raw);
    if !is_valid_skill_name(&name) {
        return Err("Use a lowercase name with letters, numbers, and hyphens.".into());
    }
    let root = if personal || cwd.is_empty() || cwd == "~" {
        home().ok_or("Home directory not found")?
    } else {
        expand_home(cwd)
    };
    let folder = root.join(".agents/skills").join(&name);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = folder.join("SKILL.md");
    let title = name
        .split('-')
        .map(|s| {
            let mut chars = s.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ");
    let body = format!("---\nname: {name}\ndescription: {title}. Use when the user asks to {}.\n---\n\n# {title}\n\n## Instructions\n\n",name.replace('-'," "));
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("Could not create skill: {e}"))?;
    file.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn starter_skills_validate_and_never_replace_existing_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = super::create_blank(dir.path().to_str().unwrap(), "My Skill", false).unwrap();
        assert!(path.ends_with(".agents/skills/my-skill/SKILL.md"));
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(before.contains("description: My Skill. Use when the user asks to my skill."));
        assert!(super::create_blank(dir.path().to_str().unwrap(), "my-skill", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert!(super::create_blank(dir.path().to_str().unwrap(), "!!!", false).is_err());
    }

    use super::*;

    fn tmp(label: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("monocode-skills-{label}-"))
            .tempdir()
            .unwrap()
    }

    fn write_skill(root: impl AsRef<Path>, folder: &str, body: &str) {
        let dir = root.as_ref().join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), body).unwrap();
    }

    fn write_plugin_setting(root: &Path, file: &str, plugin_id: &str, enabled: bool) {
        let dir = root.join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        let settings = serde_json::json!({
            "enabledPlugins": { plugin_id: enabled }
        });
        std::fs::write(dir.join(file), serde_json::to_vec(&settings).unwrap()).unwrap();
    }

    #[test]
    fn parse_frontmatter_reads_name_and_folded_description() {
        let (name, desc) = parse_frontmatter(
            "---\nname: review-pr\ndescription: >\n  Review pull requests.\n  Use when asked to review.\n---\n\n# hi\n",
            "fallback",
        );
        assert_eq!(name, "review-pr");
        assert_eq!(desc, "Review pull requests. Use when asked to review.");
    }

    #[test]
    fn the_front_matter_ends_at_a_marker_line_and_a_cut_file_keeps_what_it_has() {
        let (yaml, body) = split_frontmatter("\u{feff}---\r\nname: a\r\n...\r\n# Body").unwrap();
        assert_eq!((yaml, body), ("name: a", Some("# Body")));
        let (yaml, body) = split_frontmatter("---\nname: a\ndescription: cut").unwrap();
        assert_eq!((yaml, body), ("name: a\ndescription: cut", None));
        assert!(split_frontmatter("# no yaml\n---\nx\n---\n").is_none());
        let (name, _) = parse_frontmatter("---\nname: cut-off\ndescription: >\n  Long", "f");
        assert_eq!(name, "cut-off");
    }

    #[test]
    fn parse_frontmatter_falls_back_to_folder_name() {
        let (name, desc) = parse_frontmatter("# no yaml\n", "create-skill");
        assert_eq!(name, "create-skill");
        assert_eq!(desc, "");
    }

    #[test]
    fn utf8_prefix_drops_only_a_cut_character() {
        // 2-byte, 3-byte and 4-byte characters, with each possible cut.
        for text in ["abж", "ab€", "ab😀"] {
            let bytes = text.as_bytes();
            let last = text.chars().last().unwrap().len_utf8();
            for removed in 1..last {
                let cut = bytes[..bytes.len() - removed].to_vec();
                assert_eq!(utf8_prefix(cut).as_deref(), Some("ab"));
            }
            assert_eq!(utf8_prefix(bytes.to_vec()).as_deref(), Some(text));
        }
        assert_eq!(utf8_prefix(vec![b'a', 0xff, b'b']), None);
    }

    #[test]
    fn lists_large_skill_when_prefix_cuts_a_character() {
        let project = tmp("proj");
        let home = tmp("home");
        let mut body = String::from("---\nname: big-cyrillic\ndescription: Big skill\n---\n");
        // Put the first byte of a 2-byte character at the last byte of the prefix.
        while body.len() < MAX_FRONTMATTER_BYTES - 1 {
            body.push('x');
        }
        body.push_str(&"ж".repeat(1_000));
        write_skill(home.path().join(".agents/skills"), "big-cyrillic", &body);

        let skills = list_skills_from(project.path(), Some(home.path()), None, None);
        let skill = skills.iter().find(|s| s.name == "big-cyrillic").unwrap();
        assert_eq!(skill.description, "Big skill");
    }

    #[test]
    fn agents_skills_win_over_provider_dirs() {
        let project = tmp("proj");
        let home = tmp("home");
        write_skill(
            project.path().join(".agents/skills"),
            "ship",
            "---\nname: ship\ndescription: MonoCode ship\n---\n",
        );
        write_skill(
            project.path().join(".claude/skills"),
            "ship",
            "---\nname: ship\ndescription: Claude ship\n---\n",
        );
        write_skill(
            home.path().join(".agents/skills"),
            "greet",
            "---\nname: greet\ndescription: Hello\n---\n",
        );
        write_skill(
            project.path().join(".cursor/skills"),
            "cursor-only",
            "---\nname: cursor-only\ndescription: Cursor native\n---\n",
        );

        let skills = list_skills_from(project.path(), Some(home.path()), None, None);
        let ship = skills.iter().find(|s| s.name == "ship").unwrap();
        assert_eq!(ship.description, "MonoCode ship");
        assert_eq!(ship.source, "agents");
        assert_eq!(ship.scope, "project");

        let greet = skills.iter().find(|s| s.name == "greet").unwrap();
        assert_eq!(greet.scope, "user");
        assert_eq!(greet.source, "agents");

        let native = skills.iter().find(|s| s.name == "cursor-only").unwrap();
        assert_eq!(native.source, "cursor");
        assert_eq!(native.scope, "project");
    }

    #[test]
    fn lists_large_catalogs_from_every_root() {
        let project = tmp("proj");
        let home = tmp("home");
        for index in 0..1_400 {
            let name = format!("shared-{index:04}");
            write_skill(
                home.path().join(".agents/skills"),
                &name,
                &format!("---\nname: {name}\ndescription: Shared skill {index}\n---\n"),
            );
        }
        write_skill(
            home.path().join(".codex/skills"),
            "codex-only",
            "---\nname: codex-only\ndescription: Codex native\n---\n",
        );

        let skills = list_skills_from(project.path(), Some(home.path()), None, None);
        assert_eq!(skills.len(), 1_401);
        assert!(skills.iter().any(|s| s.name == "shared-1399"));
        let codex = skills.iter().find(|s| s.name == "codex-only").unwrap();
        assert_eq!(codex.source, "codex");
    }

    #[test]
    fn each_provider_contributes_its_project_and_user_skills_under_its_own_source() {
        for (source, project_root, user_root) in [
            ("pi", Some(".pi/skills"), ".pi/agent/skills"),
            ("fx", Some(".fx/skills"), ".fx/skills"),
            ("grok", Some(".grok/skills"), ".grok/skills"),
            ("hermes", Some(".hermes/skills"), ".hermes/skills"),
            ("devin", Some(".devin/skills"), ".config/devin/skills"),
            ("antigravity", None, ".gemini/antigravity/skills"),
        ] {
            let project = tmp("proj-provider");
            let home = tmp("home-provider");
            let skill = |name: &str| format!("---\nname: {name}\ndescription: {source}\n---\n");
            if let Some(root) = project_root {
                write_skill(
                    project.path().join(root),
                    "from-project",
                    &skill("from-project"),
                );
            }
            write_skill(
                home.path().join(user_root),
                "from-user",
                &skill("from-user"),
            );

            let skills = list_skills_from(project.path(), Some(home.path()), None, None);
            let found = |name: &str| skills.iter().find(|s| s.name == name);
            let user = found("from-user").unwrap_or_else(|| panic!("{source} user skill"));
            assert_eq!(
                (user.source.as_str(), user.scope.as_str()),
                (source, "user")
            );
            match project_root {
                Some(_) => {
                    let project = found("from-project").unwrap();
                    assert_eq!(
                        (project.source.as_str(), project.scope.as_str()),
                        (source, "project")
                    );
                }
                None => assert!(found("from-project").is_none()),
            }
        }
    }

    #[test]
    fn antigravity_skills_do_not_shadow_existing_providers() {
        let project = tmp("proj-agy-shadow");
        let home = tmp("home-agy-shadow");
        for (root, desc) in [
            (home.path().join(".omp/agent/skills"), "OMP agent skill"),
            (
                home.path().join(".gemini/antigravity/skills"),
                "Antigravity user skill",
            ),
        ] {
            write_skill(
                &root,
                "shared-name",
                &format!("---\nname: shared-name\ndescription: {desc}\n---\n"),
            );
        }
        let skills = list_skills_from(project.path(), Some(home.path()), None, None);
        let skill = skills.iter().find(|s| s.name == "shared-name").unwrap();
        assert_eq!(skill.description, "OMP agent skill");
        assert_eq!(skill.source, "omp");
    }

    #[test]
    fn discovers_installed_claude_plugin_skills() {
        let project = tmp("proj-claude-plugin");
        let home = tmp("home-claude-plugin");
        let plugin = home
            .path()
            .join(".claude/plugins/cache/community/workflow-kit/1.2.3");
        write_skill(
            plugin.join("skills"),
            "quick-plan",
            "---\nname: quick-plan\ndescription: Plan from plugin\n---\n",
        );
        write_skill(
            home.path().join(".claude/skills"),
            "quick-plan",
            "---\nname: quick-plan\ndescription: Personal plan\n---\n",
        );
        std::fs::create_dir_all(home.path().join(".claude/plugins")).unwrap();
        std::fs::write(
            home.path().join(".claude/plugins/installed_plugins.json"),
            r#"{"version":2,"plugins":{"workflow-kit@community":[{"scope":"user","installPath":"~/.claude/plugins/cache/community/workflow-kit/1.2.3","version":"1.2.3"}]}}"#,
        )
        .unwrap();

        let skills = list_skills_with(project.path(), Some(home.path()), None, None, None);
        let skill = skills
            .iter()
            .find(|skill| skill.name == "workflow-kit:quick-plan")
            .unwrap();
        assert_eq!(skill.description, "Plan from plugin");
        assert_eq!(skill.source, "claude");
        assert_eq!(skill.scope, "user");
        assert_eq!(skill.origin, Some("plugin"));
        assert!(skill
            .path
            .ends_with("workflow-kit/1.2.3/skills/quick-plan/SKILL.md"));
        let personal = skills
            .iter()
            .find(|skill| skill.name == "quick-plan")
            .unwrap();
        assert_eq!(personal.origin, None);
    }

    #[test]
    fn claude_project_plugins_only_apply_to_their_project() {
        let project = tmp("proj-claude-scoped");
        let other = tmp("other-claude-scoped");
        let home = tmp("home-claude-scoped");
        let plugin = home
            .path()
            .join(".claude/plugins/cache/community/workflow-kit/2.0.0");
        write_skill(
            plugin.join("skills"),
            "feature-delivery",
            "---\nname: feature-delivery\ndescription: Deliver feature\n---\n",
        );
        std::fs::create_dir_all(home.path().join(".claude/plugins")).unwrap();
        let registry = serde_json::json!({
            "version": 2,
            "plugins": {
                "workflow-kit@community": [{
                    "scope": "project",
                    "projectPath": project.path().to_string_lossy(),
                    "installPath": plugin.to_string_lossy(),
                    "version": "2.0.0"
                }]
            }
        });
        std::fs::write(
            home.path().join(".claude/plugins/installed_plugins.json"),
            serde_json::to_vec(&registry).unwrap(),
        )
        .unwrap();

        let nested = project.path().join("src");
        std::fs::create_dir_all(&nested).unwrap();
        let matching = list_skills_with(&nested, Some(home.path()), None, None, None);
        let skill = matching
            .iter()
            .find(|skill| skill.name == "workflow-kit:feature-delivery")
            .unwrap();
        assert_eq!(skill.scope, "project");

        let unrelated = list_skills_with(other.path(), Some(home.path()), None, None, None);
        assert!(!unrelated
            .iter()
            .any(|skill| skill.name == "workflow-kit:feature-delivery"));
    }

    #[test]
    fn disabled_claude_plugin_skills_are_hidden() {
        let project = tmp("proj-claude-disabled");
        let home = tmp("home-claude-disabled");
        let plugin = home
            .path()
            .join(".claude/plugins/cache/community/workflow-kit/1.2.3");
        write_skill(
            plugin.join("skills"),
            "quick-plan",
            "---\nname: quick-plan\ndescription: Plan from plugin\n---\n",
        );
        std::fs::create_dir_all(home.path().join(".claude/plugins")).unwrap();
        std::fs::write(
            home.path().join(".claude/plugins/installed_plugins.json"),
            r#"{"version":2,"plugins":{"workflow-kit@community":[{"scope":"user","installPath":"~/.claude/plugins/cache/community/workflow-kit/1.2.3","version":"1.2.3"}]}}"#,
        )
        .unwrap();
        write_plugin_setting(
            home.path(),
            "settings.json",
            "workflow-kit@community",
            false,
        );

        let skills = list_skills_with(project.path(), Some(home.path()), None, None, None);
        assert!(!skills
            .iter()
            .any(|skill| skill.name == "workflow-kit:quick-plan"));
    }

    #[test]
    fn claude_plugin_enablement_uses_local_project_user_precedence() {
        let project = tmp("proj-claude-precedence");
        let nested = project.path().join("src");
        let home = tmp("home-claude-precedence");
        std::fs::create_dir_all(&nested).unwrap();
        write_plugin_setting(
            home.path(),
            "settings.json",
            "workflow-kit@community",
            false,
        );
        write_plugin_setting(
            project.path(),
            "settings.json",
            "workflow-kit@community",
            true,
        );
        assert!(claude_plugin_enabled(
            home.path(),
            &nested,
            None,
            "workflow-kit@community"
        ));
        write_plugin_setting(
            project.path(),
            "settings.local.json",
            "workflow-kit@community",
            false,
        );
        assert!(!claude_plugin_enabled(
            home.path(),
            &nested,
            None,
            "workflow-kit@community"
        ));
    }

    #[test]
    fn a_managed_policy_decides_whether_an_installed_plugin_contributes_skills() {
        let project = tmp("proj-claude-managed");
        let home = tmp("home-claude-managed");
        let policy = tmp("managed-policy");
        write_skill(
            home.path()
                .join(".claude/plugins/cache/community/workflow-kit/1.2.3/skills"),
            "quick-plan",
            "---\nname: quick-plan\ndescription: Plan from plugin\n---\n",
        );
        std::fs::write(
            home.path().join(".claude/plugins/installed_plugins.json"),
            r#"{"version":2,"plugins":{"workflow-kit@community":[{"scope":"user","installPath":"~/.claude/plugins/cache/community/workflow-kit/1.2.3"}]}}"#,
        )
        .unwrap();
        write_plugin_setting(home.path(), "settings.json", "workflow-kit@community", true);
        let listed = |managed: Option<&Path>| {
            list_skills_with(project.path(), Some(home.path()), None, None, managed)
                .iter()
                .any(|skill| skill.name == "workflow-kit:quick-plan")
        };
        assert!(listed(None));
        std::fs::write(
            policy.path().join("managed-settings.json"),
            r#"{"enabledPlugins":{"workflow-kit@community":false}}"#,
        )
        .unwrap();
        assert!(!listed(Some(policy.path())));
        assert!(listed(None));
    }

    #[test]
    fn managed_plugin_settings_apply_dropins_in_order() {
        let root = tmp("managed-settings");
        let plugin_id = "workflow-kit@community";
        let base = serde_json::json!({ "enabledPlugins": { plugin_id: true } });
        std::fs::write(
            root.path().join("managed-settings.json"),
            serde_json::to_vec(&base).unwrap(),
        )
        .unwrap();
        let dropins = root.path().join("managed-settings.d");
        std::fs::create_dir_all(&dropins).unwrap();
        let earlier = serde_json::json!({ "enabledPlugins": { plugin_id: true } });
        let later = serde_json::json!({ "enabledPlugins": { plugin_id: false } });
        std::fs::write(
            dropins.join("10-enable.json"),
            serde_json::to_vec(&earlier).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dropins.join("20-disable.json"),
            serde_json::to_vec(&later).unwrap(),
        )
        .unwrap();

        assert_eq!(
            managed_plugin_setting_from_root(root.path(), plugin_id),
            Some(false)
        );
    }

    #[test]
    fn path_is_within_fails_closed_when_either_path_is_missing() {
        let root = tmp("path-root");
        let nested = root.path().join("src");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(path_is_within(&nested, root.path()));
        assert!(!path_is_within(&root.path().join("missing"), root.path()));
        assert!(!path_is_within(&nested, &root.path().join("missing")));
    }

    #[test]
    fn ignores_unregistered_claude_plugin_cache_versions() {
        let project = tmp("proj-claude-stale");
        let home = tmp("home-claude-stale");
        let stale = home
            .path()
            .join(".claude/plugins/cache/community/workflow-kit/0.9.0");
        write_skill(
            stale.join("skills"),
            "stale-skill",
            "---\nname: stale-skill\ndescription: Old cached skill\n---\n",
        );
        std::fs::create_dir_all(home.path().join(".claude/plugins")).unwrap();
        std::fs::write(
            home.path().join(".claude/plugins/installed_plugins.json"),
            r#"{"version":2,"plugins":{}}"#,
        )
        .unwrap();

        let skills = list_skills_with(project.path(), Some(home.path()), None, None, None);
        assert!(!skills.iter().any(|skill| skill.name == "stale-skill"));
    }

    #[test]
    fn codex_home_skills_are_scanned_once_and_rank_last() {
        let project = tmp("proj-codex-home");
        let home = tmp("home-codex-home");
        write_skill(
            home.path().join(".codex/skills"),
            "lint",
            "---\nname: lint\ndescription: Codex lint\n---\n",
        );
        write_skill(
            home.path().join(".codex/skills/.system"),
            "setup",
            "---\nname: setup\ndescription: Codex setup\n---\n",
        );
        write_skill(
            home.path().join(".claude/skills"),
            "setup",
            "---\nname: setup\ndescription: Claude setup\n---\n",
        );
        let codex_root = home.path().join(".codex/skills");
        SCANNED.with(|scanned| scanned.borrow_mut().clear());
        let skills = list_skills_from(
            project.path(),
            Some(home.path()),
            Some(&home.path().join(".codex")),
            None,
        );
        let scans = SCANNED.with(|scanned| {
            scanned
                .borrow()
                .iter()
                .filter(|root| **root == codex_root)
                .count()
        });
        assert_eq!(scans, 1);
        let find = |name: &str| skills.iter().find(|s| s.name == name).unwrap();
        assert_eq!(find("lint").source, "codex");
        assert_eq!(find("setup").description, "Claude setup");
        let moved = tmp("codex-home-moved");
        write_skill(
            moved.path().join("skills/.system"),
            "bootstrap",
            "---\nname: bootstrap\ndescription: Moved\n---\n",
        );
        let skills = list_skills_from(project.path(), Some(home.path()), Some(moved.path()), None);
        assert!(skills.iter().any(|s| s.name == "bootstrap"));
    }

    #[test]
    fn skips_dirs_without_skill_md() {
        let project = tmp("empty");
        std::fs::create_dir_all(project.path().join(".agents/skills/nope")).unwrap();
        let skills = list_skills_from(project.path(), None, None, None);
        assert!(skills.is_empty());
    }
    #[test]
    fn disabled_project_skill_falls_back_to_same_name_personal_skill() {
        let project = tmp("proj-fallback");
        let home = tmp("home-fallback");
        write_skill(
            project.path().join(".agents/skills"),
            "review",
            "---\nname: review\ndescription: Project review\n---\n",
        );
        write_skill(
            home.path().join(".agents/skills"),
            "review",
            "---\nname: review\ndescription: Personal review\n---\n",
        );

        let project_skill_path =
            crate::util::paths::path_to_js(&project.path().join(".agents/skills/review/SKILL.md"));
        let personal_skill_path =
            crate::util::paths::path_to_js(&home.path().join(".agents/skills/review/SKILL.md"));

        // 1. When neither is disabled, project skill wins.
        let enabled_skills = list_skills_from(project.path(), Some(home.path()), None, None);
        let review = enabled_skills.iter().find(|s| s.name == "review").unwrap();
        assert_eq!(review.description, "Project review");
        assert_eq!(review.path, project_skill_path);
        assert_eq!(review.scope, "project");

        // 2. When only project skill is disabled, personal skill is active fallback.
        let fallback_skills = list_skills_from(
            project.path(),
            Some(home.path()),
            None,
            Some(std::slice::from_ref(&project_skill_path)),
        );
        let review = fallback_skills.iter().find(|s| s.name == "review").unwrap();
        assert_eq!(review.description, "Personal review");
        assert_eq!(review.path, personal_skill_path);
        assert_eq!(review.scope, "user");

        // 3. When project skill is re-enabled, project skill wins again.
        let restored_skills = list_skills_from(project.path(), Some(home.path()), None, Some(&[]));
        let review = restored_skills.iter().find(|s| s.name == "review").unwrap();
        assert_eq!(review.description, "Project review");
        assert_eq!(review.path, project_skill_path);

        // 4. When both are disabled, skill is omitted from catalog.
        let none_skills = list_skills_from(
            project.path(),
            Some(home.path()),
            None,
            Some(&[project_skill_path.clone(), personal_skill_path.clone()]),
        );
        assert!(none_skills.iter().all(|s| s.name != "review"));

        // 5. When lower-priority personal skill is disabled, project winner is unaffected.
        let winner_skills = list_skills_from(
            project.path(),
            Some(home.path()),
            None,
            Some(std::slice::from_ref(&personal_skill_path)),
        );
        let review = winner_skills.iter().find(|s| s.name == "review").unwrap();
        assert_eq!(review.description, "Project review");
        assert_eq!(review.path, project_skill_path);
    }

    #[cfg(windows)]
    #[test]
    fn disabled_skill_matching_handles_windows_separators_and_case() {
        let project = tmp("proj-sep");
        let home = tmp("home-sep");
        write_skill(
            project.path().join(".agents/skills"),
            "fmt",
            "---\nname: fmt\ndescription: Project fmt\n---\n",
        );
        write_skill(
            home.path().join(".agents/skills"),
            "fmt",
            "---\nname: fmt\ndescription: Personal fmt\n---\n",
        );

        // Windows: verify both backslash separator handling and case-insensitivity
        let raw_project_path = project
            .path()
            .join(".agents/skills/fmt/SKILL.md")
            .to_string_lossy()
            .replace('/', "\\")
            .to_uppercase();
        let skills = list_skills_from(
            project.path(),
            Some(home.path()),
            None,
            Some(&[raw_project_path]),
        );
        let fmt = skills.iter().find(|s| s.name == "fmt").unwrap();
        assert_eq!(fmt.description, "Personal fmt");
        assert_eq!(fmt.scope, "user");
    }

    #[cfg(unix)]
    #[test]
    fn disabled_skill_matching_preserves_distinct_unix_paths_with_backslashes() {
        let project = tmp("proj-unix-bs");
        let skill_with_bs_dir = project.path().join(".agents/skills/a\\b");
        write_skill(
            skill_with_bs_dir.parent().unwrap(),
            "a\\b",
            "---\nname: slash-skill\ndescription: Slash skill\n---\n",
        );
        let nested_file = project.path().join(".agents/skills/a/b/SKILL.md");
        std::fs::create_dir_all(nested_file.parent().unwrap()).unwrap();
        std::fs::write(
            &nested_file,
            "---\nname: nested-skill\ndescription: Nested\n---\n",
        )
        .unwrap();

        assert!(skill_with_bs_dir.join("SKILL.md").exists());
        assert!(nested_file.exists());

        let nested_path = crate::util::paths::path_to_js(&nested_file);
        let skills = list_skills_from(project.path(), None, None, Some(&[nested_path]));
        let slash_skill = skills.iter().find(|s| s.name == "slash-skill");
        assert!(
            slash_skill.is_some(),
            "distinct backslash path on Unix must not be disabled by colliding slash path"
        );
    }

    #[test]
    fn discovers_claude_account_synced_skills() {
        let project = tmp("proj-claude-synced");
        let home = tmp("home-claude-synced");
        let synced = home.path().join(".claude/skills/synced");
        write_skill(
            synced.join("org-1_user-1"),
            "pdf",
            "---\nname: pdf\ndescription: Work with PDFs\n---\n",
        );
        write_skill(
            synced.join("org-2_user-2"),
            "other-account",
            "---\nname: other-account\ndescription: Stale account\n---\n",
        );
        std::fs::write(
            home.path().join(".claude.json"),
            r#"{"oauthAccount":{"organizationUuid":"org-1","accountUuid":"user-1"}}"#,
        )
        .unwrap();

        let skills = list_skills_with(project.path(), Some(home.path()), None, None, None);
        let skill = skills
            .iter()
            .find(|skill| skill.name == "anthropic-skills:pdf")
            .unwrap();
        assert_eq!(skill.description, "Work with PDFs");
        assert_eq!(skill.source, "claude");
        assert_eq!(skill.scope, "user");
        assert_eq!(skill.origin, Some("synced"));
        assert!(!skills
            .iter()
            .any(|skill| skill.name.ends_with("other-account")));
        assert!(!skills.iter().any(|skill| skill.name == "pdf"));
    }

    fn write_synced_plugin(home: &Path, account: &str, folder: &str, manifest: &str) {
        let plugin = home
            .join(".claude/plugins/synced")
            .join(account)
            .join(folder);
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::write(plugin.join(".claude-plugin/plugin.json"), manifest).unwrap();
        write_skill(
            plugin.join("skills"),
            "open-pr",
            "---\nname: open-pr\ndescription: Open a PR\n---\n",
        );
    }

    #[test]
    fn discovers_claude_account_synced_plugin_skills() {
        let project = tmp("proj-claude-synced-plugin");
        let home = tmp("home-claude-synced-plugin");
        std::fs::write(
            home.path().join(".claude.json"),
            r#"{"oauthAccount":{"organizationUuid":"org-1","accountUuid":"user-1"}}"#,
        )
        .unwrap();
        write_synced_plugin(home.path(), "org-1_user-1", "eng", r#"{"name":"eng"}"#);
        write_synced_plugin(
            home.path(),
            "org-1_user-1",
            "opt-in",
            r#"{"name":"opt-in","defaultEnabled":false}"#,
        );
        write_synced_plugin(home.path(), "org-1_user-1", "muted", r#"{"name":"muted"}"#);
        write_synced_plugin(home.path(), "org-2_user-2", "stale", r#"{"name":"stale"}"#);
        write_plugin_setting(home.path(), "settings.json", "muted@synced", false);

        let skills = list_skills_with(project.path(), Some(home.path()), None, None, None);
        let skill = skills
            .iter()
            .find(|skill| skill.name == "eng:open-pr")
            .unwrap();
        assert_eq!(skill.description, "Open a PR");
        assert_eq!(skill.source, "claude");
        assert_eq!(skill.scope, "user");
        assert_eq!(skill.origin, Some("plugin"));
        for hidden in ["opt-in:open-pr", "muted:open-pr", "stale:open-pr"] {
            assert!(!skills.iter().any(|skill| skill.name == hidden), "{hidden}");
        }
    }

    #[test]
    fn installed_plugins_suppress_same_name_synced_plugins() {
        let project = tmp("proj-claude-synced-conflict");
        let home = tmp("home-claude-synced-conflict");
        std::fs::write(
            home.path().join(".claude.json"),
            r#"{"oauthAccount":{"organizationUuid":"org-1","accountUuid":"user-1"}}"#,
        )
        .unwrap();
        write_synced_plugin(home.path(), "org-1_user-1", "eng", r#"{"name":"eng"}"#);
        write_synced_plugin(
            home.path(),
            "org-1_user-1",
            "renamed",
            r#"{"name":"renamed"}"#,
        );
        let cache = home.path().join(".claude/plugins/cache/org");
        write_skill(
            cache.join("eng/1/skills"),
            "plan",
            "---\nname: plan\ndescription: Plan work\n---\n",
        );
        let renamed = cache.join("entry/1");
        std::fs::create_dir_all(renamed.join(".claude-plugin")).unwrap();
        std::fs::write(
            renamed.join(".claude-plugin/plugin.json"),
            r#"{"name":"renamed"}"#,
        )
        .unwrap();
        std::fs::write(
            home.path().join(".claude/plugins/installed_plugins.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 2,
                "plugins": {
                    "eng@org": [{ "scope": "user", "installPath": cache.join("eng/1") }],
                    "entry@org": [{ "scope": "user", "installPath": renamed }],
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let skills = list_skills_with(project.path(), Some(home.path()), None, None, None);
        assert!(skills.iter().any(|skill| skill.name == "eng:plan"));
        assert!(!skills.iter().any(|skill| skill.name == "eng:open-pr"));
        assert!(!skills.iter().any(|skill| skill.name == "renamed:open-pr"));
    }

    #[test]
    fn codex_plugin_skills_parse_validate_deduplicate_and_merge() {
        let response = serde_json::json!({
            "data": [{
                "cwd": "/repo",
                "skills": [
                    null,
                    {},
                    {
                        "name": "ponytail:ponytail-help",
                        "description": "Ponytail help",
                        "path": "/codex/plugins/cache/ponytail/5.2.0/skills/ponytail-help/SKILL.md",
                        "pluginId": "ponytail@ponytail",
                        "scope": "user",
                        "enabled": true
                    },
                    {
                        "name": "ponytail:ponytail-help",
                        "description": "Duplicate ignored",
                        "path": "/codex/plugins/cache/ponytail/5.2.0/skills/dup/SKILL.md",
                        "pluginId": "ponytail@ponytail",
                        "scope": "user",
                        "enabled": true
                    },
                    {
                        "name": "repo-plug:check",
                        "description": "Repo check",
                        "path": "/repo/.codex/plugins/repo-plug/skills/check/SKILL.md",
                        "pluginId": "repo-plug@local",
                        "scope": "repo",
                        "enabled": true
                    },
                    {
                        "name": "disabled-plug:run",
                        "path": "/codex/plugins/disabled/SKILL.md",
                        "pluginId": "disabled@local",
                        "enabled": false
                    },
                    {
                        "name": "standalone:run",
                        "path": "/codex/skills/standalone/SKILL.md",
                        "pluginId": null,
                        "enabled": true
                    },
                    {
                        "name": "../bad:name",
                        "path": "/codex/plugins/bad/SKILL.md",
                        "pluginId": "bad@local",
                        "enabled": true
                    },
                    {
                        "name": "rel-plug:run",
                        "path": "relative/SKILL.md",
                        "pluginId": "rel@local",
                        "enabled": true
                    },
                    {
                        "name": "wrong-file:run",
                        "path": "/codex/plugins/wrong/README.md",
                        "pluginId": "wrong@local",
                        "enabled": true
                    }
                ]
            }]
        });
        let parsed = parse_codex_plugin_skills(&response, Path::new("/repo"));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "ponytail:ponytail-help");
        assert_eq!(parsed[0].scope, "user");
        assert_eq!(parsed[0].source, "codex");
        assert_eq!(parsed[0].origin, Some("plugin"));
        assert_eq!(parsed[1].name, "repo-plug:check");
        assert_eq!(parsed[1].scope, "project");
        assert!(parse_codex_plugin_skills(&response, Path::new("/other")).is_empty());

        // Merging honors disabled paths and keeps existing filesystem skills on name collision.
        let mut merged = vec![DiscoveredSkill {
            name: "ponytail:ponytail-help".into(),
            description: "Local override".into(),
            path: "/repo/.agents/skills/ponytail/SKILL.md".into(),
            scope: "project".into(),
            source: "agents".into(),
            origin: None,
        }];
        merge_extra_skills(
            &mut merged,
            parsed.clone(),
            Some(&["/repo/.codex/plugins/repo-plug/skills/check/SKILL.md".into()]),
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].description, "Local override");

        merge_extra_skills(&mut merged, parsed, None);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|s| s.name == "repo-plug:check"));
    }
}
