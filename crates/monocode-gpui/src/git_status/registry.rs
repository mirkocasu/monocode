//! What the app last learned about each checkout: its branches and worktrees
//! (what the pickers and the sidebar show) and its changed files, in one
//! place keyed by `path_key`, bounded as one. Background readers use it
//! too, so it is a process-wide table with this module as its only owner.
use monocode_core::{
    files::path_key,
    git::{self, Snapshot, Worktree},
    scm::DiffIndex,
};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

/// Recent checkouts that keep what was last read.
pub(crate) const LIMIT: usize = 24;
/// Changed files kept across all checkouts; the oldest snapshots go first.
const MAX_FILES: usize = 20_000;
/// A branch list read this recently answers the next request too: menus, the
/// sidebar and the status reader all ask when a checkout is selected.
const FRESH: Duration = Duration::from_secs(1);

/// A detached HEAD's short name.
pub(crate) fn short_head(head: &str) -> String {
    head.chars().take(7).collect()
}
/// A worktree's name in the pickers: its branch, else its detached HEAD.
pub(crate) fn worktree_label(tree: &Worktree) -> String {
    tree.branch
        .clone()
        .unwrap_or_else(|| format!("Detached {}", short_head(&tree.head)))
}
/// A linked worktree still on disk, listed apart from the project folder.
pub(crate) fn is_linked(tree: &Worktree) -> bool {
    !tree.main && !tree.missing
}

#[derive(Default)]
struct Entry {
    used: u64,
    generation: u64,
    snapshot: Option<Snapshot>,
    /// When `snapshot` was read from Git, if it was read rather than set.
    read_at: Option<Instant>,
    index: Option<Arc<DiffIndex>>,
}
#[derive(Default)]
struct Memory {
    clock: u64,
    entries: HashMap<String, Entry>,
}
impl Memory {
    fn entry(&mut self, cwd: &str) -> &mut Entry {
        self.clock += 1;
        let used = self.clock;
        let entry = self.entries.entry(path_key(cwd)).or_default();
        entry.used = used;
        entry
    }
    fn snapshot(&mut self, cwd: &str) -> Option<Snapshot> {
        let entry = self.entries.get_mut(&path_key(cwd))?;
        let snapshot = entry.snapshot.clone()?;
        self.clock += 1;
        entry.used = self.clock;
        Some(snapshot)
    }
    fn fresh(&self, cwd: &str) -> Option<Snapshot> {
        let entry = self.entries.get(&path_key(cwd))?;
        entry
            .read_at
            .is_some_and(|at| at.elapsed() < FRESH)
            .then(|| entry.snapshot.clone())
            .flatten()
    }
    fn put_snapshot(&mut self, cwd: &str, state: Snapshot, read: bool) {
        let entry = self.entry(cwd);
        entry.snapshot = Some(state);
        entry.read_at = read.then(Instant::now);
        self.trim();
    }
    fn put_index(&mut self, cwd: &str, index: Arc<DiffIndex>) {
        self.entry(cwd).index = Some(index);
        self.trim();
    }
    fn index(&mut self, cwd: &str) -> Option<Arc<DiffIndex>> {
        self.entries.get(&path_key(cwd))?.index.clone()
    }
    fn generation(&self, cwd: &str) -> u64 {
        self.entries
            .get(&path_key(cwd))
            .map_or(0, |entry| entry.generation)
    }
    fn invalidate(&mut self, cwd: &str) {
        let entry = self.entry(cwd);
        entry.read_at = None;
        entry.generation = entry.generation.wrapping_add(1);
        self.trim();
    }
    fn trim(&mut self) {
        let oldest = |entries: &HashMap<String, Entry>, wanted: fn(&Entry) -> bool| {
            entries
                .iter()
                .filter(|(_, e)| wanted(e))
                .min_by_key(|(_, e)| e.used)
                .map(|(key, _)| key.clone())
        };
        while self.entries.len() > LIMIT {
            let Some(key) = oldest(&self.entries, |_| true) else {
                break;
            };
            self.entries.remove(&key);
        }
        let files = |entries: &HashMap<String, Entry>| -> usize {
            entries
                .values()
                .filter_map(|e| e.index.as_ref())
                .map(|i| i.files.len())
                .sum()
        };
        while files(&self.entries) > MAX_FILES {
            let Some(key) = oldest(&self.entries, |e| e.index.is_some()) else {
                break;
            };
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.index = None;
            }
        }
    }
    fn remember(&mut self, cwd: &str, state: &Snapshot, read: bool) {
        // The sidebar belongs to the project root even when the active chat
        // runs in a linked worktree. Its HEAD must remain the main checkout's.
        if let Some(main) = state.worktrees.iter().find(|tree| tree.main)
            && path_key(&main.path) != path_key(cwd)
        {
            let mut root = state.clone();
            root.current = main.branch.clone().or_else(|| Some(short_head(&main.head)));
            root.detached = main.branch.is_none();
            root.linked = false;
            self.put_snapshot(&main.path, root, false);
        }
        self.put_snapshot(cwd, state.clone(), read);
    }
}
fn memory() -> &'static Mutex<Memory> {
    static MEMORY: OnceLock<Mutex<Memory>> = OnceLock::new();
    MEMORY.get_or_init(Default::default)
}
fn with<T>(f: impl FnOnce(&mut Memory) -> T) -> Option<T> {
    memory().lock().ok().map(|mut memory| f(&mut memory))
}

pub(crate) fn get(cwd: &str) -> Option<Snapshot> {
    with(|memory| memory.snapshot(cwd)).flatten()
}
/// A state that did not come from reading Git, such as a worktree just made.
pub(crate) fn remember(cwd: &str, state: &Snapshot) {
    with(|memory| memory.remember(cwd, state, false));
}
/// The next [`load`] reads Git again: a ref or HEAD moved.
pub(crate) fn invalidate(cwd: &str) {
    with(|memory| memory.invalidate(cwd));
}
/// Reads a checkout's branches and worktrees. Reads of one checkout take
/// turns, and one that follows within a moment of another shares its result,
/// so selecting a project, opening a menu and a focus change cost one read.
pub(crate) fn load(cwd: &Path) -> Result<Snapshot, String> {
    load_with(cwd, git::snapshot)
}
fn load_with(
    cwd: &Path,
    mut read: impl FnMut(&Path) -> Result<Snapshot, String>,
) -> Result<Snapshot, String> {
    let name = cwd.to_string_lossy();
    let gate = gate(&path_key(&name));
    let _turn = gate.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let state = with(|memory| memory.fresh(&name).ok_or_else(|| memory.generation(&name)));
        let generation = match state {
            Some(Ok(state)) => return Ok(state),
            Some(Err(generation)) => Some(generation),
            None => None,
        };
        // Failure leaves the last successful list intact.
        let state = read(cwd)?;
        let invalidated = with(|memory| {
            if generation.is_some_and(|before| memory.generation(&name) != before) {
                true
            } else {
                memory.remember(&name, &state, true);
                false
            }
        })
        .unwrap_or(false);
        if !invalidated {
            return Ok(state);
        }
    }
}
fn gate(key: &str) -> Arc<Mutex<()>> {
    static GATES: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut gates = GATES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if gates.len() > LIMIT * 4 {
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    }
    gates.entry(key.to_owned()).or_default().clone()
}

pub(crate) fn index(cwd: &str) -> Option<Arc<DiffIndex>> {
    with(|memory| memory.index(cwd)).flatten()
}
/// rememberIndex: recent checkouts open on their last snapshot, within
/// [`LIMIT`] checkouts and 20,000 files.
pub(crate) fn remember_index(cwd: &str, index: Arc<DiffIndex>) {
    with(|memory| memory.put_index(cwd, index));
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::git::Worktree;
    use monocode_core::scm::ChangedFile;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn linked_checkout_warms_project_lists_without_replacing_its_branch() {
        let mut memory = Memory::default();
        memory.remember(
            "/repo-feature",
            &Snapshot {
                current: Some("feature".into()),
                linked: true,
                worktrees: vec![
                    Worktree {
                        path: "/repo".into(),
                        branch: Some("main".into()),
                        main: true,
                        ..Default::default()
                    },
                    Worktree {
                        path: "/repo-feature".into(),
                        branch: Some("feature".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            false,
        );
        assert_eq!(
            memory.snapshot("/repo/").unwrap().current.as_deref(),
            Some("main")
        );
        assert!(!memory.snapshot("/repo").unwrap().linked);
        assert_eq!(
            memory.snapshot("/repo-feature").unwrap().current.as_deref(),
            Some("feature")
        );
    }
    #[test]
    fn recent_projects_survive_with_a_bounded_cache() {
        let mut memory = Memory::default();
        for i in 0..LIMIT {
            memory.put_snapshot(&format!("/repo-{i}"), Snapshot::default(), false);
        }
        memory.snapshot("/repo-0").unwrap();
        memory.put_snapshot("/new", Snapshot::default(), false);
        assert_eq!(memory.entries.len(), LIMIT);
        assert!(memory.snapshot("/repo-0").is_some());
        assert!(memory.snapshot("/repo-1").is_none());
    }
    #[test]
    fn a_checkout_keeps_its_branches_and_its_changes_under_one_limit() {
        let index = |files: usize| {
            Arc::new(DiffIndex {
                files: (0..files)
                    .map(|n| ChangedFile {
                        path: format!("/r/{n}"),
                        relative: n.to_string(),
                        status: "modified".into(),
                        additions: 0,
                        deletions: 0,
                        staged: false,
                        unstaged: true,
                    })
                    .collect(),
                ..Default::default()
            })
        };
        let mut memory = Memory::default();
        memory.put_snapshot("/a", Snapshot::default(), false);
        memory.put_index("/a", index(3));
        assert!(memory.snapshot("/a").is_some() && memory.index("/a").is_some());
        // Past the file limit the oldest changed-file lists go, the
        // branches of the same checkout stay.
        memory.put_index("/a/", index(MAX_FILES - 1));
        memory.put_index("/b", index(MAX_FILES - 1));
        assert!(memory.index("/a").is_none());
        assert!(memory.index("/b").is_some());
        assert!(memory.snapshot("/a").is_some());
        for n in 0..=LIMIT {
            memory.put_snapshot(&format!("/c{n}"), Snapshot::default(), false);
        }
        assert_eq!(memory.entries.len(), LIMIT);
    }
    #[test]
    fn selecting_a_project_and_opening_its_menu_read_git_once() {
        let reads = AtomicUsize::new(0);
        let read = |_: &Path| {
            reads.fetch_add(1, Ordering::SeqCst);
            Ok(Snapshot {
                current: Some("main".into()),
                ..Default::default()
            })
        };
        let cwd = Path::new("/registry-test/one-read");
        let first = load_with(cwd, read).unwrap();
        let second = load_with(cwd, read).unwrap();
        assert_eq!(first.current, second.current);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        invalidate("/registry-test/one-read");
        load_with(cwd, read).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2, "a moved ref reads again");
    }
    #[test]
    fn simultaneous_loads_of_one_checkout_take_turns() {
        let reads = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let reads = reads.clone();
                std::thread::spawn(move || {
                    load_with(Path::new("/registry-test/turns"), |_| {
                        reads.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        Ok(Snapshot::default())
                    })
                    .unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn a_failed_read_keeps_the_last_list_and_is_not_shared() {
        let cwd = Path::new("/registry-test/failure");
        remember(
            "/registry-test/failure",
            &Snapshot {
                current: Some("main".into()),
                ..Default::default()
            },
        );
        assert!(load_with(cwd, |_| Err("no git".into())).is_err());
        assert_eq!(
            get("/registry-test/failure").unwrap().current.as_deref(),
            Some("main")
        );
    }
    #[test]
    fn invalidation_during_a_read_discards_the_stale_snapshot() {
        let cwd = Path::new("/registry-test/invalidate-mid-read");
        let reads = AtomicUsize::new(0);
        let state = load_with(cwd, |_| {
            let attempt = reads.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                invalidate("/registry-test/invalidate-mid-read");
                Ok(Snapshot {
                    current: Some("before".into()),
                    ..Default::default()
                })
            } else {
                Ok(Snapshot {
                    current: Some("after".into()),
                    ..Default::default()
                })
            }
        })
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("after"));
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(
            get("/registry-test/invalidate-mid-read")
                .unwrap()
                .current
                .as_deref(),
            Some("after")
        );
    }
}
