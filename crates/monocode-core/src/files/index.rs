//! Bounded, cancellable project listing shared by mentions and Quick Open.
use super::Ignore;
use crate::util::{
    env::{expand_home, home},
    git::{git, Git},
    paths::{join_path, normalize, path_key, path_to_js},
    run::{Keep, Output},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
const MAX_PROJECT_FILES: usize = 20_000;
const MAX_WALK_DIRS: usize = 4_000;
const MAX_CACHED_ROOTS: usize = 24;
const INDEX_TTL: Duration = Duration::from_secs(30);
/// How often a search waiting for another build of its root checks whether it
/// was superseded.
const GATE_CANCEL_POLL: Duration = Duration::from_millis(20);

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFile {
    pub name: String,
    pub path: String,
    pub relative: String,
}

#[derive(Clone, Debug)]
pub struct IndexedFile {
    relative: String,
    relative_lower: String,
    name_start: usize,
    name_lower_start: usize,
}

impl IndexedFile {
    pub fn new(relative: String) -> Self {
        let name_start = relative.rfind('/').map_or(0, |i| i + 1);
        let (relative_lower, name_lower_start) = if relative.is_ascii() {
            (relative.to_ascii_lowercase(), name_start)
        } else {
            let (dir, name) = relative.split_at(name_start);
            let mut lower: String = dir.chars().flat_map(char::to_lowercase).collect();
            let name_lower_start = lower.len();
            lower.extend(name.chars().flat_map(char::to_lowercase));
            (lower, name_lower_start)
        };
        Self {
            relative,
            relative_lower,
            name_start,
            name_lower_start,
        }
    }

    pub fn relative(&self) -> &str {
        &self.relative
    }

    pub fn name(&self) -> &str {
        &self.relative[self.name_start..]
    }

    pub fn relative_lower(&self) -> &str {
        &self.relative_lower
    }

    pub fn name_lower(&self) -> &str {
        &self.relative_lower[self.name_lower_start..]
    }

    pub fn to_project_file(&self, root: &str) -> ProjectFile {
        ProjectFile {
            name: self.name().to_owned(),
            path: join_path(root, &self.relative),
            relative: self.relative.clone(),
        }
    }
}

#[derive(Debug)]
struct MentionIndex {
    short_mentions: HashMap<String, String>,
    known_tokens: HashSet<String>,
}

#[derive(Debug)]
pub struct ProjectIndex {
    root: String,
    files: Vec<IndexedFile>,
    mentions: OnceLock<MentionIndex>,
}

impl ProjectIndex {
    pub fn empty(cwd: &str) -> Self {
        Self::from_indexed(resolved_root_string(cwd), Vec::new())
    }

    pub fn from_project_files(root: &str, files: Vec<ProjectFile>) -> Self {
        let files = files
            .into_iter()
            .map(|f| IndexedFile::new(f.relative))
            .collect();
        Self::from_indexed(resolved_root_string(root), files)
    }

    fn from_indexed(root: String, files: Vec<IndexedFile>) -> Self {
        Self {
            root,
            files,
            mentions: OnceLock::new(),
        }
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn files(&self) -> &[IndexedFile] {
        &self.files
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn full_path(&self, file: &IndexedFile) -> String {
        join_path(&self.root, file.relative())
    }

    pub fn find_by_path(&self, path: &str) -> Option<&IndexedFile> {
        let root = self.root.trim_end_matches('/');
        let rel = if root.is_empty() {
            path
        } else if let Some(rel) = path.strip_prefix(root).and_then(|s| s.strip_prefix('/')) {
            rel
        } else {
            path
        };
        self.files.iter().find(|f| f.relative() == rel)
    }

    fn mention_index(&self) -> &MentionIndex {
        self.mentions.get_or_init(|| {
            let mut counts = HashMap::<&str, usize>::new();
            for file in &self.files {
                *counts.entry(file.name()).or_default() += 1;
            }
            let mut short_mentions = HashMap::new();
            let mut known_tokens = HashSet::with_capacity(self.files.len());
            for file in &self.files {
                let full = crate::composer::mention_text(file.relative());
                if file.name() != file.relative()
                    && counts[file.name()] == 1
                    && !file.name().chars().any(char::is_whitespace)
                {
                    let short = crate::composer::mention_text(file.name());
                    known_tokens.insert(short.clone());
                    short_mentions.insert(short, full.clone());
                }
                known_tokens.insert(full);
            }
            MentionIndex {
                short_mentions,
                known_tokens,
            }
        })
    }

    pub fn short_mentions(&self) -> &HashMap<String, String> {
        &self.mention_index().short_mentions
    }

    pub fn mention_label(&self, file: &IndexedFile) -> String {
        let full = crate::composer::mention_text(file.relative());
        let short = crate::composer::mention_text(file.name());
        if self.short_mentions().get(&short) == Some(&full) {
            short
        } else {
            full
        }
    }

    pub fn has_mention(&self, token: &str) -> bool {
        self.mention_index().known_tokens.contains(token)
    }
}

fn resolved_root_string(cwd: &str) -> String {
    if super::remote::is_remote(Path::new(cwd)) {
        normalize(cwd)
    } else {
        path_to_js(&expand_home(Path::new(cwd)))
    }
}

fn cache_key(cwd: &str) -> String {
    path_key(&resolved_root_string(cwd))
}

#[derive(Default)]
struct CacheEntry {
    used: u64,
    generation: u64,
    index: Option<Arc<ProjectIndex>>,
    loaded_at: Option<Instant>,
}

#[derive(Default)]
struct IndexCache {
    clock: u64,
    entries: HashMap<String, CacheEntry>,
}

impl IndexCache {
    fn entry_mut(&mut self, key: &str) -> &mut CacheEntry {
        self.clock += 1;
        let used = self.clock;
        let entry = self.entries.entry(key.to_owned()).or_default();
        entry.used = used;
        entry
    }

    fn fresh(&mut self, key: &str) -> Option<Arc<ProjectIndex>> {
        let entry = self.entries.get_mut(key)?;
        if entry.loaded_at.is_some_and(|at| at.elapsed() < INDEX_TTL) {
            self.clock += 1;
            entry.used = self.clock;
            entry.index.clone()
        } else {
            entry.index = None;
            None
        }
    }

    fn generation(&self, key: &str) -> u64 {
        self.entries.get(key).map_or(0, |e| e.generation)
    }

    fn put(&mut self, key: &str, index: Arc<ProjectIndex>) {
        let entry = self.entry_mut(key);
        entry.index = Some(index);
        entry.loaded_at = Some(Instant::now());
        self.trim();
    }

    fn invalidate(&mut self, key: &str) {
        let entry = self.entry_mut(key);
        entry.index = None;
        entry.loaded_at = None;
        entry.generation = entry.generation.wrapping_add(1);
        self.trim();
    }

    fn trim(&mut self) {
        while self.entries.len() > MAX_CACHED_ROOTS {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

fn index_cache() -> &'static Mutex<IndexCache> {
    static CACHE: OnceLock<Mutex<IndexCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// One index build per root at a time. Unlike a plain mutex, a waiter can
/// leave as soon as its search is cancelled.
#[derive(Default)]
struct GateState {
    busy: bool,
    #[cfg(test)]
    waiters: usize,
}

#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    freed: Condvar,
}

struct Turn<'a>(&'a Gate);

impl Gate {
    fn enter(&self, cancel: Option<&AtomicBool>) -> Option<Turn<'_>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
                return None;
            }
            if !state.busy {
                state.busy = true;
                return Some(Turn(self));
            }
            #[cfg(test)]
            {
                state.waiters += 1;
            }
            state = match cancel {
                Some(_) => {
                    self.freed
                        .wait_timeout(state, GATE_CANCEL_POLL)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.freed.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
            #[cfg(test)]
            {
                state.waiters -= 1;
            }
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner()).busy = false;
        self.0.freed.notify_all();
    }
}

fn gate(key: &str) -> Arc<Gate> {
    static GATES: OnceLock<Mutex<HashMap<String, Arc<Gate>>>> = OnceLock::new();
    let mut gates = GATES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if gates.len() > MAX_CACHED_ROOTS * 4 {
        gates.retain(|_, g| Arc::strong_count(g) > 1);
    }
    gates.entry(key.to_owned()).or_default().clone()
}

pub fn cached_project_index(cwd: &str) -> Option<Arc<ProjectIndex>> {
    let key = cache_key(cwd);
    index_cache()
        .lock()
        .ok()
        .and_then(|mut cache| cache.fresh(&key))
}

pub fn is_index_current(cwd: &str, index: &Arc<ProjectIndex>) -> bool {
    let key = cache_key(cwd);
    index_cache()
        .lock()
        .ok()
        .and_then(|mut cache| cache.fresh(&key))
        .is_some_and(|cached| Arc::ptr_eq(&cached, index))
}

pub fn invalidate_project_index(cwd: &str) {
    let key = cache_key(cwd);
    if let Ok(mut cache) = index_cache().lock() {
        cache.invalidate(&key);
    }
}

pub fn project_index(cwd: &str, cancel: Option<&AtomicBool>) -> Result<Arc<ProjectIndex>, String> {
    if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Ok(Arc::new(ProjectIndex::empty(cwd)));
    }
    let key = cache_key(cwd);
    if let Some(cached) = index_cache()
        .lock()
        .ok()
        .and_then(|mut cache| cache.fresh(&key))
    {
        return Ok(cached);
    }
    let gate = gate(&key);
    let Some(_turn) = gate.enter(cancel) else {
        return Ok(Arc::new(ProjectIndex::empty(cwd)));
    };
    for attempt in 0..2 {
        if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
            return Ok(Arc::new(ProjectIndex::empty(cwd)));
        }
        let state = index_cache()
            .lock()
            .ok()
            .map(|mut cache| cache.fresh(&key).ok_or_else(|| cache.generation(&key)));
        let generation = match state {
            Some(Ok(cached)) => return Ok(cached),
            Some(Err(gen)) => Some(gen),
            None => None,
        };
        let index = Arc::new(build_project_index(cwd, cancel)?);
        if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
            return Ok(Arc::new(ProjectIndex::empty(cwd)));
        }
        let invalidated = index_cache().lock().ok().is_some_and(|mut cache| {
            if attempt == 0 && generation.is_some_and(|before| cache.generation(&key) != before) {
                true
            } else {
                cache.put(&key, index.clone());
                false
            }
        });
        if !invalidated {
            return Ok(index);
        }
    }
    unreachable!("loop always returns on attempt 1")
}

fn build_project_index(cwd: &str, cancel: Option<&AtomicBool>) -> Result<ProjectIndex, String> {
    if super::remote::is_remote(Path::new(cwd)) {
        let files: Vec<ProjectFile> = super::remote::command(
            super::remote::Command::ListProjectFiles,
            serde_json::json!({"cwd":cwd}),
        )?;
        if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
            return Ok(ProjectIndex::empty(cwd));
        }
        return Ok(ProjectIndex::from_project_files(cwd, files));
    }
    let root = expand_home(Path::new(cwd));
    if !root.is_dir() {
        return Err(format!("{}: Not a directory", root.display()));
    }
    if !is_indexable_root(&root) {
        return Ok(ProjectIndex::empty(cwd));
    }
    if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Ok(ProjectIndex::empty(cwd));
    }
    let relatives = if let Some(files) = git_ls_files_relatives(&root, cancel, MAX_LS_FILES_BYTES) {
        files
    } else if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Ok(ProjectIndex::empty(cwd));
    } else {
        walk_project_relatives(&root, cancel)
    };
    let indexed = relatives.into_iter().map(IndexedFile::new).collect();
    Ok(ProjectIndex::from_indexed(path_to_js(&root), indexed))
}

/// Workspace files for Quick Open. Prefer `git ls-files` (gitignore-aware,
/// index-backed); otherwise a bounded walk that never descends into vendor dirs.
pub fn list_project_files(cwd: &str) -> Result<Vec<ProjectFile>, String> {
    list_project_files_sync_cancellable(cwd, None)
}

/// Same listing, but aborts as soon as `cancel` is set.
///
/// Both halves of the enumeration can outlast a cancelled search on their own,
/// so both take the flag: `git ls-files` and the walk it falls back to. The
/// walk is the one that can run for minutes, but the listing is the one that
/// can hold a hundred megabytes, so neither is left uninterruptible.
pub fn list_project_files_sync_cancellable(
    cwd: &str,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<ProjectFile>, String> {
    if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Ok(Vec::new());
    }
    if super::remote::is_remote(Path::new(cwd)) {
        let files = super::remote::command(
            super::remote::Command::ListProjectFiles,
            serde_json::json!({"cwd":cwd}),
        )?;
        return Ok(
            if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
                Vec::new()
            } else {
                files
            },
        );
    }
    let root = expand_home(Path::new(cwd));
    if !root.is_dir() {
        return Err(format!("{}: Not a directory", root.display()));
    }
    if !is_indexable_root(&root) {
        return Ok(Vec::new());
    }
    if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Ok(Vec::new());
    }
    if let Some(files) = git_ls_files(&root, cancel, MAX_LS_FILES_BYTES) {
        return Ok(files);
    }
    // `git_ls_files` returns `None` for "not a git repo" and for cancel. The
    // first should walk; cancel must not, or a cancelled `ls-files` would
    // start enumerating the tree it just avoided.
    if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Ok(Vec::new());
    }
    Ok(walk_project_files(&root, cancel))
}

const MAX_LS_FILES_BYTES: usize = 8 * 1024 * 1024;

fn git_ls_files_relatives(
    root: &Path,
    cancel: Option<&AtomicBool>,
    max_bytes: usize,
) -> Option<Vec<String>> {
    // Routed through the bounded reader rather than `Command::output()`: this
    // is the path a cancelled search actually takes, because a repository with
    // a git index never reaches the walk. `output()` buffers the whole listing
    // before anything can look at it, so on a large monorepo it held ~100 MB
    // and ran to completion with no way to interrupt it.
    //
    // `-d -t` lists a tracked file deleted from the worktree a second time,
    // tagged R, so it can be left out.
    let output = git_output_capped(
        git(root).args(["ls-files", "-co", "-d", "-t", "--exclude-standard", "-z"]),
        max_bytes,
        cancel,
    )?;
    if !output.truncated && !output.status.success() {
        return None;
    }
    let mut raw = output.stdout;
    if output.truncated {
        // The listing is sorted, so a stopped one is its start: still
        // gitignore-aware, unlike the walk. The cut can land inside a record.
        raw.truncate(raw.iter().rposition(|b| *b == 0).map_or(0, |end| end + 1));
    }
    let records = || {
        raw.split(|b| *b == 0)
            .filter_map(|record| Some((*record.first()?, record.get(2..)?)))
    };
    let deleted: HashSet<&[u8]> = records()
        .filter(|(tag, _)| *tag == b'R')
        .map(|(_, rel)| rel)
        .collect();
    let mut files = Vec::new();
    for (_, rel) in records().filter(|(_, rel)| !deleted.contains(rel)) {
        if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
            return Some(Vec::new());
        }
        if rel.is_empty() {
            continue;
        }
        let relative = path_to_js(Path::new(String::from_utf8_lossy(rel).as_ref()));
        if relative.ends_with('/') || path_has_skipped_dir(&relative) {
            continue;
        }
        let Some(name) = relative.rsplit('/').next().filter(|n| !n.is_empty()) else {
            continue;
        };
        if name == ".DS_Store" {
            continue;
        }
        files.push(relative);
        if files.len() >= MAX_PROJECT_FILES {
            break;
        }
    }
    Some(files)
}

fn relatives_to_project_files(root: &Path, relatives: Vec<String>) -> Vec<ProjectFile> {
    let root_str = path_to_js(root);
    relatives
        .into_iter()
        .map(|relative| IndexedFile::new(relative).to_project_file(&root_str))
        .collect()
}

fn git_ls_files(
    root: &Path,
    cancel: Option<&AtomicBool>,
    max_bytes: usize,
) -> Option<Vec<ProjectFile>> {
    git_ls_files_relatives(root, cancel, max_bytes)
        .map(|relatives| relatives_to_project_files(root, relatives))
}

/// What `git` printed, up to `max_bytes` or 5 seconds (past either it is
/// stopped and the output marked truncated), or `None` when it could not
/// start or was cancelled.
pub(crate) fn git_output_capped<'a>(
    git: Git<'a>,
    max_bytes: usize,
    cancel: Option<&'a AtomicBool>,
) -> Option<Output> {
    git.stdout(Keep::Head(max_bytes))
        .stderr(Keep::Nothing)
        .cancel(cancel)
        .deadline(Duration::from_secs(5))
        .truncate_at_deadline()
        .output()
        .ok()
}

fn walk_project_relatives(root: &Path, cancel: Option<&AtomicBool>) -> Vec<String> {
    let stopped = || cancel.is_some_and(|flag| flag.load(Ordering::Acquire));
    let ignore = Ignore::load(root);
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    let mut visited = 0usize;

    while let Some(dir) = dirs.pop() {
        if stopped() {
            break;
        }
        visited += 1;
        if visited > MAX_WALK_DIRS || files.len() >= MAX_PROJECT_FILES {
            break;
        }
        let Ok(reader) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in reader {
            if stopped() {
                return files;
            }
            let Ok(ent) = ent else { continue };
            let name = ent.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == ".DS_Store" {
                continue;
            }
            let path = ent.path();
            let is_dir = match ent.file_type() {
                Ok(t) if t.is_symlink() => continue,
                Ok(t) => t.is_dir(),
                Err(_) => path.is_dir(),
            };
            if is_dir {
                if skip_walk_dir_name(name) || ignore.matches(name) || is_private_dir(&path) {
                    continue;
                }
                dirs.push(path);
                continue;
            }
            if ignore.matches(name) {
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            files.push(path_to_js(relative));
            if files.len() >= MAX_PROJECT_FILES {
                break;
            }
        }
    }
    files
}

fn walk_project_files(root: &Path, cancel: Option<&AtomicBool>) -> Vec<ProjectFile> {
    relatives_to_project_files(root, walk_project_relatives(root, cancel))
}

/// Build-output and dependency folders skipped by both indexing and the file
/// watcher; the extra folders in `skip_walk_dir_name` are skipped only when
/// building Quick Open's file list, while the watcher leaves them to
/// `.gitignore`.
pub const IGNORED_BUILD_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".next",
    ".nuxt",
    ".output",
    ".cache",
    ".turbo",
    ".parcel-cache",
    ".vercel",
    ".svelte-kit",
    "__pycache__",
    ".venv",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".gradle",
    "Pods",
    "bower_components",
    ".yarn",
    ".pnpm-store",
    "DerivedData",
];

fn skip_walk_dir_name(name: &str) -> bool {
    name == ".git"
        || IGNORED_BUILD_DIRS.contains(&name)
        || matches!(
            name,
            "dist" | "build" | "out" | "coverage" | "venv" | ".idea" | "vendor"
        )
}

fn path_has_skipped_dir(relative: &str) -> bool {
    relative
        .split(std::path::is_separator)
        .any(skip_walk_dir_name)
}

/// Directories the OS guards behind a consent prompt. macOS pops "would like to
/// access data from other apps" the first time a process reads another app's
/// container, and the grant is per-folder — so a walk that brushes past a few of
/// them prompts again on every launch. Nothing in here is a user project, so the
/// indexer treats them as if they did not exist.
fn is_private_dir(path: &Path) -> bool {
    if path.extension().is_some_and(|ext| ext == "app") {
        return true;
    }
    if !cfg!(target_os = "macos") {
        return false;
    }
    let guarded = [
        home().map(|home| home.join("Library")),
        home().map(|home| home.join(".Trash")),
        Some(PathBuf::from("/Library")),
        Some(PathBuf::from("/System")),
    ];
    guarded
        .iter()
        .flatten()
        .any(|guarded| path == guarded.as_path())
}

/// Roots too broad to index. Walking a home or volume root is never useful for
/// Quick Open — it buries project files under tens of thousands of dotfiles and
/// caches — and it is the one thing guaranteed to reach a private dir.
pub(crate) fn is_indexable_root(root: &Path) -> bool {
    if is_private_dir(root) {
        return false;
    }
    if root.parent().is_none() {
        return false;
    }
    let too_broad = [
        home(),
        Some(PathBuf::from("/Users")),
        Some(PathBuf::from("/Applications")),
        Some(PathBuf::from("/Volumes")),
        Some(PathBuf::from("/home")),
    ];
    !too_broad
        .iter()
        .flatten()
        .any(|broad| root == broad.as_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_git(root: &Path) -> Git<'_> {
        git(root).isolated()
    }

    fn init_repo(root: &Path) {
        assert!(test_git(root).args(["init", "-q"]).succeeds());
        assert!(test_git(root)
            .args(["config", "core.excludesFile", ""])
            .succeeds());
    }

    #[test]
    fn indexes_untracked_files_respects_ignores_and_cancels() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        init_repo(root);
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("visible.txt"), "context").unwrap();
        std::fs::write(root.join("ignored.txt"), "ignore").unwrap();
        let files = list_project_files(root.to_str().unwrap()).unwrap();
        assert!(files.iter().any(|file| file.relative == "visible.txt"));
        assert!(!files.iter().any(|file| file.relative == "ignored.txt"));
        let cancel = AtomicBool::new(true);
        assert!(
            list_project_files_sync_cancellable(root.to_str().unwrap(), Some(&cancel))
                .unwrap()
                .is_empty()
        );
    }

    fn relatives(files: &[ProjectFile]) -> Vec<&str> {
        files.iter().map(|file| file.relative.as_str()).collect()
    }

    #[test]
    fn files_deleted_from_the_worktree_are_not_listed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        init_repo(root);
        for name in ["kept.rs", "old.rs"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        assert!(test_git(root).args(["add", "."]).succeeds());
        std::fs::remove_file(root.join("old.rs")).unwrap();
        std::fs::write(root.join("new.rs"), "x").unwrap();
        let mut files = list_project_files(root.to_str().unwrap()).unwrap();
        files.sort_by(|a, b| a.relative.cmp(&b.relative));
        assert_eq!(relatives(&files), ["kept.rs", "new.rs"]);
    }

    #[test]
    fn a_stopped_listing_keeps_its_start_and_every_gitignore() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        init_repo(root);
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/.gitignore"), "secret.txt\n").unwrap();
        std::fs::write(root.join("sub/secret.txt"), "x").unwrap();
        for name in ["a.txt", "b.txt", "z.txt"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        assert!(test_git(root).args(["add", "."]).succeeds());
        let full = git_ls_files(root, None, MAX_LS_FILES_BYTES).unwrap();
        assert_eq!(
            relatives(&full),
            ["a.txt", "b.txt", "sub/.gitignore", "z.txt"]
        );
        let start = git_ls_files(root, None, 20).unwrap();
        assert_eq!(relatives(&start), ["a.txt", "b.txt"]);
        assert!(walk_project_files(root, None)
            .iter()
            .any(|file| file.relative == "sub/secret.txt"));
        std::fs::create_dir(root.join("DerivedData")).unwrap();
        std::fs::write(root.join("DerivedData/out.o"), "x").unwrap();
        assert!(!walk_project_files(root, None)
            .iter()
            .any(|file| file.relative.starts_with("DerivedData/")));
    }

    #[test]
    fn shared_project_index_reuses_arc_precomputes_lowercase_and_refreshes_on_invalidation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        init_repo(root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/Unique.rs"), "fn a() {}").unwrap();
        std::fs::write(root.join("src/mod.rs"), "").unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("lib/mod.rs"), "").unwrap();

        let root_str = root.to_str().unwrap();
        let first = project_index(root_str, None).unwrap();
        let second = project_index(root_str, None).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        drop(second);
        assert!(is_index_current(root_str, &first));
        assert!(cached_project_index(root_str).is_some());

        let unique = first
            .files()
            .iter()
            .find(|f| f.relative() == "src/Unique.rs")
            .unwrap();
        assert_eq!(unique.name(), "Unique.rs");
        assert_eq!(unique.name_lower(), "unique.rs");
        assert_eq!(unique.relative_lower(), "src/unique.rs");
        assert_eq!(first.mention_label(unique), "@Unique.rs");
        assert!(first.has_mention("@Unique.rs"));
        assert!(first.has_mention("@src/Unique.rs"));
        let non_unique = first
            .files()
            .iter()
            .find(|f| f.relative() == "src/mod.rs")
            .unwrap();
        assert_eq!(first.mention_label(non_unique), "@src/mod.rs");

        let unicode = IndexedFile::new("İstanbul/Café.rs".into());
        assert_eq!(unicode.name(), "Café.rs");
        assert_eq!(unicode.name_lower(), "café.rs");
        assert_eq!(unicode.relative_lower(), "i\u{307}stanbul/café.rs");

        std::fs::write(root.join("added.rs"), "").unwrap();
        assert!(Arc::ptr_eq(&first, &project_index(root_str, None).unwrap()));

        invalidate_project_index(root_str);
        assert!(!is_index_current(root_str, &first));
        assert!(cached_project_index(root_str).is_none());
        assert_eq!(
            Arc::strong_count(&first),
            1,
            "the cache must not keep an invalidated index alive"
        );

        let refreshed = project_index(root_str, None).unwrap();
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert!(refreshed.files().iter().any(|f| f.relative() == "added.rs"));
    }

    #[test]
    fn a_cancelled_search_stops_waiting_for_another_build_of_its_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_str().unwrap().to_owned();
        let gate = gate(&cache_key(&root));
        let building = gate.enter(None).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (done, finished) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn({
            let cancel = cancel.clone();
            move || done.send(project_index(&root, Some(&cancel)).unwrap())
        });
        // Wait until the search is actually parked on the gate, past its
        // pre-wait cancel checks.
        while gate.state.lock().unwrap().waiters == 0 {
            std::thread::yield_now();
        }
        cancel.store(true, Ordering::Release);
        let index = finished
            .recv_timeout(Duration::from_secs(10))
            .expect("the cancelled search waits for the build it no longer needs");
        assert!(index.is_empty());
        drop(building);
        waiter.join().unwrap().unwrap();
    }

    #[test]
    fn test_repo_ignores_global_excludes_file() {
        let temp = tempfile::tempdir().unwrap();
        let ignore = temp.path().join("global-ignore");
        let global_config = temp.path().join("global-gitconfig");
        std::fs::write(&ignore, "*.txt\n").unwrap();
        std::fs::write(
            &global_config,
            format!("[core]\n\texcludesFile = {}\n", path_to_js(&ignore)),
        )
        .unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        init_repo(&root);
        std::fs::write(root.join("visible.txt"), "context").unwrap();
        let listed = git(&root)
            .env("GIT_CONFIG_GLOBAL", &global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["ls-files", "-co", "--exclude-standard"])
            .text()
            .unwrap();
        assert!(
            listed.lines().any(|line| line == "visible.txt"),
            "global excludesFile hid test fixture: {listed:?}"
        );
    }
}
