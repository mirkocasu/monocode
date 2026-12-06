//! Each Mono keeps its files in the app's data folder, never in a repo: it
//! works in repos with full file access, so a soul kept there could be
//! rewritten outside the app's controlled CLI or by a pull request.
//!
//! ```text
//! <app data>/monos/
//! ├── index.json            from when each project had its own Mono:
//! │                         folder id → the project keys it answered for
//! └── <mono id>/
//!     ├── SOUL.md           who it is; edited by the user or at their request
//!     ├── MEMORY.md         what it has learned; loads into every turn
//!     ├── habits.json       what it does on its own, on a schedule
//!     ├── heartbeat.json    when it last checked in and what it raised
//!     └── memory/           topic notes read on demand, and archive.md
//! ```
//!
//! A Mono is not tied to a project, so its folder is named by its own id. One
//! that was a project's Mono passes that project along until its old folder
//! has moved under its id.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::util::ids::content_hash;
use serde::{Deserialize, Serialize};

/// Where Monos live under the app data folder.
pub const MONOS_DIR: &str = "monos";
/// Where Monos lived before they had their name; moved on first use.
pub const LEGACY_DIR: &str = "agents";
const INDEX_FILE: &str = "index.json";
const SOUL_FILE: &str = "SOUL.md";
const MEMORY_FILE: &str = "MEMORY.md";
const MEMORY_DIR: &str = "memory";
const HABITS_FILE: &str = "habits.json";
const HEARTBEAT_FILE: &str = "heartbeat.json";
/// Larger than anything that would load: the soul and memory both have far
/// smaller prompt budgets, this only stops a runaway write.
const FILE_MAX: usize = 256 * 1024;

/// Why [`save`] did not write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The file is no longer the version the caller read.
    Conflict,
    Failed(String),
}
impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict => f.write_str("conflict"),
            Self::Failed(error) => f.write_str(error),
        }
    }
}
impl From<SaveError> for String {
    fn from(error: SaveError) -> Self {
        error.to_string()
    }
}
impl From<String> for SaveError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

/// Serializes index updates, so two Monos opening at once cannot both read
/// the old index and drop each other's entry.
static INDEX_LOCK: Mutex<()> = Mutex::new(());

/// All windows share this store. Keep initialization and hash-checked writes
/// serialized so only one caller can save over a version of a file.
static FILES_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Default, Serialize, Deserialize)]
struct AgentIndex {
    #[serde(default)]
    agents: Vec<AgentEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AgentEntry {
    id: String,
    /// Project keys (normalized paths) its project's Mono answered for.
    projects: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentFile {
    /// Absent when the file does not exist yet.
    pub text: Option<String>,
    /// Hash of the text, or of "" for a missing file.
    pub hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentFiles {
    pub id: String,
    pub dir: String,
    /// Absent until [`crate::mono::load_files`] seeds the default soul.
    pub soul: Option<String>,
    pub soul_hash: String,
    pub memory: String,
    pub memory_hash: String,
    pub memory_path: String,
    /// Topic notes under memory/, by name without `.md`; not the archive.
    pub topics: Vec<String>,
}

/// The files the app reads and writes for an agent, relative to its folder:
/// SOUL.md, MEMORY.md, habits.json, heartbeat.json, or one `memory/<name>.md`. Nothing nested, nothing
/// hidden, so a path from the agent's CLI can never leave the folder.
fn resolve_file(dir: &Path, relative: &str) -> Result<PathBuf, String> {
    if [SOUL_FILE, MEMORY_FILE, HABITS_FILE, HEARTBEAT_FILE].contains(&relative) {
        return Ok(dir.join(relative));
    }
    let name = relative
        .strip_prefix("memory/")
        .and_then(|rest| rest.strip_suffix(".md"))
        .ok_or_else(|| format!("Not an agent file: {relative}"))?;
    let valid = !name.is_empty()
        && name.len() <= 80
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_'));
    if !valid {
        return Err(format!("Not an agent file: {relative}"));
    }
    Ok(dir.join(MEMORY_DIR).join(format!("{name}.md")))
}

fn topics(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join(MEMORY_DIR))
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_file())
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let topic = name.strip_suffix(".md")?.to_string();
                    (topic != "archive" && !topic.starts_with('.')).then_some(topic)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Owner-only, since memory can hold personal details.
fn write_private(path: &Path, text: &str) -> Result<(), String> {
    crate::util::fsx::write_private(path, text.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The desktop app's index of Mono folders. One that cannot be read is an
/// error: reading it as empty would start a Mono over in a new folder while
/// its memory sits in the old one.
fn read_index(root: &Path) -> Result<AgentIndex, String> {
    let path = root.join(INDEX_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("Cannot read the Mono index {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AgentIndex::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Resolves `<data_dir>/monos`, renaming a legacy `<data_dir>/agents` root into
/// place first when `monos/` does not exist yet.
pub fn resolve_root(data_dir: &Path) -> Result<PathBuf, String> {
    let root = data_dir.join(MONOS_DIR);
    let _guard = INDEX_LOCK.lock().map_err(|e| e.to_string())?;
    ensure_legacy_root_locked(&root)?;
    Ok(root)
}

fn sibling_agents_root(root: &Path) -> Option<PathBuf> {
    (root.file_name().and_then(|name| name.to_str()) == Some(MONOS_DIR))
        .then(|| root.parent().map(|parent| parent.join(LEGACY_DIR)))
        .flatten()
}

fn has_legacy_root_content(legacy: &Path) -> bool {
    if !legacy.is_dir() {
        return false;
    }
    if legacy.join(INDEX_FILE).is_file() {
        return true;
    }
    std::fs::read_dir(legacy)
        .ok()
        .is_some_and(|mut entries| entries.any(|entry| entry.ok().is_some_and(|e| e.path().is_dir())))
}

/// Moves a sibling `agents/` root to `monos/` before anything creates `monos/`.
fn ensure_legacy_root_locked(root: &Path) -> Result<(), String> {
    if root.exists() {
        return Ok(());
    }
    let Some(legacy) = sibling_agents_root(root) else {
        return Ok(());
    };
    if has_legacy_root_content(&legacy) {
        std::fs::rename(&legacy, root).map_err(|e| format!("{}: {e}", root.display()))?;
    }
    Ok(())
}

/// True when `dir` holds only empty/default files created before adoption ran.
/// Any custom soul, non-empty memory, topic note, habit, or unknown file marks
/// it as containing user content so recovery never overwrites it.
fn is_known_defaults_only(dir: &Path) -> Result<bool, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", entry.path().display()))?;
        if file_type.is_symlink() {
            return Ok(false);
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Ok(false);
        };
        let path = entry.path();
        match name {
            MEMORY_DIR if file_type.is_dir() => {
                let mut inner =
                    std::fs::read_dir(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                if inner.next().is_some() {
                    return Ok(false);
                }
            }
            MEMORY_FILE if file_type.is_file() => {
                let text = read_optional(&path)?.unwrap_or_default();
                if !text.trim().is_empty() {
                    return Ok(false);
                }
            }
            SOUL_FILE if file_type.is_file() => {
                let text = read_optional(&path)?.unwrap_or_default();
                let trimmed = text.trim();
                if !trimmed.is_empty() && trimmed != super::DEFAULT_SOUL.trim() {
                    return Ok(false);
                }
            }
            HABITS_FILE if file_type.is_file() => {
                let text = read_optional(&path)?.unwrap_or_default();
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let parsed = serde_json::from_str::<Vec<serde_json::Value>>(trimmed);
                    if !matches!(parsed, Ok(items) if items.is_empty()) {
                        return Ok(false);
                    }
                }
            }
            HEARTBEAT_FILE if file_type.is_file() => {
                let text = read_optional(&path)?.unwrap_or_default();
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let parsed = serde_json::from_str::<super::heartbeat::State>(trimmed);
                    if !matches!(parsed, Ok(state) if state.recent.is_empty()) {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Moves `legacy` into `dir`, recovering a split destination that only holds
/// known defaults and refusing to overwrite conflicting user content.
fn move_legacy_into(root: &Path, legacy: &Path, dir: &Path) -> Result<(), String> {
    if !legacy.is_dir() || legacy == dir {
        return Ok(());
    }
    if !dir.exists() {
        std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
        return std::fs::rename(legacy, dir).map_err(|e| format!("{}: {e}", dir.display()));
    }
    if !is_known_defaults_only(dir)? {
        return Err(format!(
            "Conflicting Mono folders: both {} and {} contain saved files",
            dir.display(),
            legacy.display()
        ));
    }
    let backup = root.join(format!(
        ".defaults-backup-{}",
        crate::util::ids::new_id()
    ));
    std::fs::rename(dir, &backup).map_err(|e| format!("{}: {e}", dir.display()))?;
    if let Err(error) = std::fs::rename(legacy, dir) {
        let _ = std::fs::rename(&backup, dir);
        return Err(format!("{}: {error}", dir.display()));
    }
    let _ = std::fs::remove_dir_all(&backup);
    Ok(())
}

/// The Mono's folder, created with an empty memory on first use. A Mono that
/// was a project's own takes over that project's folder the first time.
fn agent_dir(root: &Path, mono: &str, legacy_project: Option<&str>) -> Result<PathBuf, String> {
    if !valid_id(mono) {
        return Err("Not a Mono id".into());
    }
    let dir = root.join(mono);
    adopt_legacy_folder(root, &dir, mono, legacy_project)?;
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    std::fs::create_dir_all(dir.join(MEMORY_DIR)).map_err(|e| format!("{}: {e}", dir.display()))?;
    let memory = dir.join(MEMORY_FILE);
    if !memory.exists() {
        write_private(&memory, "")?;
    }
    Ok(dir)
}

/// Moves the folder the project's Mono had to `dir`, once, and drops it from
/// the index so no other Mono can take it too. Also resolves a sibling legacy
/// `agents/` root before creating `monos/`.
fn adopt_legacy_folder(
    root: &Path,
    dir: &Path,
    mono: &str,
    legacy_project: Option<&str>,
) -> Result<(), String> {
    let _guard = INDEX_LOCK.lock().map_err(|e| e.to_string())?;
    ensure_legacy_root_locked(root)?;
    let sibling = sibling_agents_root(root).filter(|path| path.is_dir());
    if let Some(project) = legacy_project.filter(|project| !project.trim().is_empty()) {
        let project_key = crate::util::paths::path_key(project);
        let index_roots = std::iter::once(root)
            .chain(sibling.as_deref())
            .filter(|candidate| candidate.join(INDEX_FILE).is_file());
        for index_root in index_roots {
            let mut index = read_index(index_root)?;
            let Some(position) = index.agents.iter().position(|entry| {
                valid_id(&entry.id)
                    && entry
                        .projects
                        .iter()
                        .any(|key| key == project || crate::util::paths::path_key(key) == project_key)
            }) else {
                continue;
            };
            let legacy = index_root.join(&index.agents[position].id);
            move_legacy_into(root, &legacy, dir)?;
            index.agents.remove(position);
            let text = serde_json::to_string_pretty(&index).map_err(|e| e.to_string())?;
            let path = index_root.join(INDEX_FILE);
            let temp = index_root.join("index.json.tmp");
            std::fs::write(&temp, text).map_err(|e| format!("{}: {e}", temp.display()))?;
            std::fs::rename(&temp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
            return Ok(());
        }
    }
    if let Some(legacy_root) = sibling {
        let legacy = legacy_root.join(mono);
        if legacy.is_dir() {
            move_legacy_into(root, &legacy, dir)?;
        }
    }
    Ok(())
}

pub fn load(root: &Path, mono: &str, legacy_project: Option<&str>) -> Result<AgentFiles, String> {
    let _guard = FILES_LOCK.lock().map_err(|e| e.to_string())?;
    let dir = agent_dir(root, mono, legacy_project)?;
    let soul = read_optional(&dir.join(SOUL_FILE))?;
    let memory_path = dir.join(MEMORY_FILE);
    let memory = read_optional(&memory_path)?.unwrap_or_default();
    Ok(AgentFiles {
        id: mono.to_string(),
        soul_hash: content_hash(soul.as_deref().unwrap_or("")),
        soul,
        memory_hash: content_hash(&memory),
        memory,
        memory_path: memory_path.to_string_lossy().into_owned(),
        topics: topics(&dir),
        dir: dir.to_string_lossy().into_owned(),
    })
}

/// Reads `relative` without creating the Mono folder or default files if they
/// do not exist yet, after resolving any legacy `agents/` adoption first.
pub fn read_existing(
    root: &Path,
    mono: &str,
    legacy_project: Option<&str>,
    relative: &str,
) -> Result<AgentFile, String> {
    if !valid_id(mono) {
        return Err("Not a Mono id".into());
    }
    let _guard = FILES_LOCK.lock().map_err(|e| e.to_string())?;
    let dir = root.join(mono);
    adopt_legacy_folder(root, &dir, mono, legacy_project)?;
    let path = resolve_file(&dir, relative)?;
    let text = if dir.is_dir() {
        read_optional(&path)?
    } else {
        None
    };
    Ok(AgentFile {
        hash: content_hash(text.as_deref().unwrap_or("")),
        text,
    })
}

pub fn read(
    root: &Path,
    mono: &str,
    legacy_project: Option<&str>,
    relative: &str,
) -> Result<AgentFile, String> {
    let _guard = FILES_LOCK.lock().map_err(|e| e.to_string())?;
    let dir = agent_dir(root, mono, legacy_project)?;
    let text = read_optional(&resolve_file(&dir, relative)?)?;
    Ok(AgentFile {
        hash: content_hash(text.as_deref().unwrap_or("")),
        text,
    })
}

/// Saves only over the text the editor opened, so the user never overwrites
/// what the agent wrote while they were typing. No hash means overwrite.
pub fn save(
    root: &Path,
    mono: &str,
    legacy_project: Option<&str>,
    relative: &str,
    text: &str,
    expected_hash: Option<&str>,
) -> Result<String, SaveError> {
    if text.len() > FILE_MAX {
        return Err(format!("{relative} is too large").into());
    }
    let _guard = FILES_LOCK.lock().map_err(|e| e.to_string())?;
    let dir = agent_dir(root, mono, legacy_project)?;
    let path = resolve_file(&dir, relative)?;
    if let Some(expected) = expected_hash {
        let current = read_optional(&path)?.unwrap_or_default();
        if content_hash(&current) != expected {
            return Err(SaveError::Conflict);
        }
    }
    write_private(&path, text)?;
    Ok(content_hash(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn creates_one_folder_per_mono_with_empty_memory() {
        let root = temp_root();
        let first = load(root.path(), "mono-a", None).unwrap();
        let again = load(root.path(), "mono-a", None).unwrap();
        let other = load(root.path(), "mono-b", None).unwrap();
        assert_eq!(first.id, "mono-a");
        assert_eq!(first.dir, again.dir);
        assert_ne!(first.dir, other.dir);
        assert_eq!(first.soul, None);
        assert_eq!(first.memory, "");
        assert!(Path::new(&first.dir).join("memory").is_dir());
        assert!(load(root.path(), "../x", None).is_err());
    }

    #[test]
    fn takes_over_the_folder_its_project_had_once() {
        let root = temp_root();
        let old = root.path().join("old-id");
        std::fs::create_dir_all(old.join("memory")).unwrap();
        std::fs::write(old.join(MEMORY_FILE), "- kept").unwrap();
        std::fs::write(
            root.path().join(INDEX_FILE),
            r#"{"agents":[{"id":"old-id","projects":["/code/app"]}]}"#,
        )
        .unwrap();
        let adopted = load(root.path(), "mono-a", Some("/code/app")).unwrap();
        assert_eq!(adopted.memory, "- kept");
        assert!(!old.exists());
        // Another Mono naming the same project starts fresh.
        let other = load(root.path(), "mono-b", Some("/code/app")).unwrap();
        assert_eq!(other.memory, "");
    }

    #[test]
    fn an_unreadable_index_is_reported_instead_of_starting_over() {
        let root = temp_root();
        std::fs::create_dir_all(root.path().join("old-id")).unwrap();
        std::fs::write(root.path().join(INDEX_FILE), "{not json").unwrap();
        let error = load(root.path(), "mono-a", Some("/code/app")).unwrap_err();
        assert!(error.contains("Mono index"), "{error}");
        assert!(!root.path().join("mono-a").exists());
    }

    #[test]
    fn refuses_to_overwrite_a_changed_file() {
        let root = temp_root();
        let files = load(root.path(), "m", None).unwrap();
        let hash = save(
            root.path(),
            "m",
            None,
            MEMORY_FILE,
            "- a",
            Some(&files.memory_hash),
        )
        .unwrap();
        assert_eq!(
            save(
                root.path(),
                "m",
                None,
                MEMORY_FILE,
                "- b",
                Some(&files.memory_hash)
            ),
            Err(SaveError::Conflict)
        );
        save(root.path(), "m", None, MEMORY_FILE, "- c", Some(&hash)).unwrap();
        save(root.path(), "m", None, SOUL_FILE, "soul", None).unwrap();
        let loaded = load(root.path(), "m", None).unwrap();
        assert_eq!(loaded.memory, "- c");
        assert_eq!(loaded.soul.as_deref(), Some("soul"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_memory_is_private_even_over_a_public_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root();
        let dir = root.path().join("m");
        std::fs::create_dir_all(dir.join(MEMORY_DIR)).unwrap();
        let path = dir.join(MEMORY_FILE);
        std::fs::write(&path, "- a").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        save(root.path(), "m", None, MEMORY_FILE, "- private", None).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "- private");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn concurrent_habit_claims_only_save_over_a_version_once() {
        use std::sync::{Arc, Barrier};

        let root = temp_root();
        let hash = save(root.path(), "m", None, HABITS_FILE, "[]", None).unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let claims: Vec<_> = (0..8)
            .map(|index| {
                let root = root.path().to_path_buf();
                let hash = hash.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let text = format!("[{{\"claimedBy\":{index}}}]");
                    barrier.wait();
                    let result = save(&root, "m", None, HABITS_FILE, &text, Some(&hash));
                    (text, result)
                })
            })
            .collect();
        let results: Vec<_> = claims
            .into_iter()
            .map(|claim| claim.join().unwrap())
            .collect();
        let winners: Vec<_> = results
            .iter()
            .filter(|(_, result)| result.is_ok())
            .collect();
        assert_eq!(winners.len(), 1);
        for (_, result) in results.iter().filter(|(_, result)| result.is_err()) {
            assert_eq!(result.as_ref().unwrap_err(), &SaveError::Conflict);
        }
        let saved = read(root.path(), "m", None, HABITS_FILE).unwrap();
        assert_eq!(saved.text.as_ref(), Some(&winners[0].0));
        assert_eq!(saved.hash, content_hash(&winners[0].0));
    }

    #[test]
    fn reads_and_writes_topics_inside_the_folder_only() {
        let root = temp_root();
        save(
            root.path(),
            "m",
            None,
            "memory/releases.md",
            "# Releases",
            None,
        )
        .unwrap();
        save(root.path(), "m", None, "memory/archive.md", "- old", None).unwrap();
        let loaded = load(root.path(), "m", None).unwrap();
        assert_eq!(loaded.topics, vec!["releases".to_string()]);
        let topic = read(root.path(), "m", None, "memory/releases.md").unwrap();
        assert_eq!(topic.text.as_deref(), Some("# Releases"));
        assert_eq!(
            read(root.path(), "m", None, "memory/none.md").unwrap().text,
            None
        );
        save(root.path(), "m", None, "habits.json", "[]", None).unwrap();
        for path in [
            "../x.md",
            "memory/../SOUL.md",
            "memory/a/b.md",
            "memory/.hidden.md",
            "notes.md",
        ] {
            assert!(
                save(root.path(), "m", None, path, "x", None).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn adopts_legacy_agents_root_and_project_entry_on_first_load() {
        let data = temp_root();
        let agents = data.path().join(LEGACY_DIR);
        let old = agents.join("old-desktop-id");
        std::fs::create_dir_all(old.join(MEMORY_DIR)).unwrap();
        std::fs::write(old.join(MEMORY_FILE), "- desktop fact").unwrap();
        std::fs::write(
            old.join(HABITS_FILE),
            r#"[{"id":"h1","name":"Morning digest","instructions":"Summarize","schedule":{"scheduleKind":"daily","time":"09:00"}}]"#,
        )
        .unwrap();
        std::fs::write(
            agents.join(INDEX_FILE),
            r#"{"agents":[{"id":"old-desktop-id","projects":["/code/app"]}]}"#,
        )
        .unwrap();

        let root = data.path().join(MONOS_DIR);
        let mono = super::super::Mono {
            id: "native-id".into(),
            projects: vec!["/code/app".into()],
            legacy_project: Some("/code/app".into()),
            ..Default::default()
        };
        let loaded = super::super::load_files(&root, &mono).unwrap();
        assert_eq!(loaded.memory, "- desktop fact");
        assert!(root.is_dir(), "agents/ moved to monos/");
        assert!(!agents.exists(), "legacy agents/ root was moved");
        assert!(!root.join("old-desktop-id").exists());
        let habits = super::super::habits::load_for(&root, &mono.id, mono.legacy_project_hint()).unwrap();
        assert_eq!(habits.len(), 1);
        assert_eq!(habits[0].name, "Morning digest");
    }

    #[test]
    fn idle_scan_skips_writes_and_recovers_default_only_split_destination() {
        let data = temp_root();
        let root = data.path().join(MONOS_DIR);
        // Idle read on an unopened Mono creates nothing on disk.
        let empty = super::super::habits::load_for(&root, "fresh-mono", None).unwrap();
        assert!(empty.is_empty());
        assert!(!root.join("fresh-mono").exists());

        // Split state: destination has only known defaults while legacy folder
        // still sits under agents/ with real user memory and habits.
        let agents = data.path().join(LEGACY_DIR);
        let old = agents.join("legacy-1");
        std::fs::create_dir_all(old.join(MEMORY_DIR)).unwrap();
        std::fs::write(old.join(MEMORY_FILE), "- preserved memory").unwrap();
        std::fs::write(
            old.join(HABITS_FILE),
            r#"[{"id":"h1","name":"Legacy habit","instructions":"Check","schedule":{"scheduleKind":"daily","time":"09:00"}}]"#,
        )
        .unwrap();
        std::fs::write(
            agents.join(INDEX_FILE),
            r#"{"agents":[{"id":"legacy-1","projects":["/code/split"]}]}"#,
        )
        .unwrap();

        let dest = root.join("split-mono");
        std::fs::create_dir_all(dest.join(MEMORY_DIR)).unwrap();
        std::fs::write(dest.join(MEMORY_FILE), "").unwrap();
        std::fs::write(dest.join(SOUL_FILE), super::super::DEFAULT_SOUL).unwrap();
        std::fs::write(dest.join(HABITS_FILE), "[]\n").unwrap();

        let recovered = load(&root, "split-mono", Some("/code/split")).unwrap();
        assert_eq!(recovered.memory, "- preserved memory");
        assert!(!old.exists());
        let habits = super::super::habits::load_for(&root, "split-mono", Some("/code/split")).unwrap();
        assert_eq!(habits.len(), 1);
        assert_eq!(habits[0].name, "Legacy habit");
    }

    #[test]
    fn split_destination_with_user_content_reports_conflict_and_keeps_both() {
        let data = temp_root();
        let root = data.path().join(MONOS_DIR);
        let agents = data.path().join(LEGACY_DIR);
        let old = agents.join("legacy-conflict");
        std::fs::create_dir_all(old.join(MEMORY_DIR)).unwrap();
        std::fs::write(old.join(MEMORY_FILE), "- legacy memory").unwrap();
        std::fs::write(
            agents.join(INDEX_FILE),
            r#"{"agents":[{"id":"legacy-conflict","projects":["/code/conflict"]}]}"#,
        )
        .unwrap();

        let dest = root.join("conflict-mono");
        std::fs::create_dir_all(dest.join(MEMORY_DIR)).unwrap();
        std::fs::write(dest.join(MEMORY_FILE), "- newer user memory").unwrap();

        let error = load(&root, "conflict-mono", Some("/code/conflict")).unwrap_err();
        assert!(error.contains("Conflicting Mono folders"), "{error}");
        assert_eq!(
            std::fs::read_to_string(old.join(MEMORY_FILE)).unwrap(),
            "- legacy memory"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join(MEMORY_FILE)).unwrap(),
            "- newer user memory"
        );
    }
}
