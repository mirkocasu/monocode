//! File-system change signals for a checkout, so Git status reads
//! again when something on disk changed instead of on a fixed timer.
//!
//! Every relevant event collapses into one pending signal that remembers
//! what kind of thing changed; build output, dependency folders, anything
//! the checkout's `.gitignore` names and Git's object store never wake a
//! reader. Paths are judged relative to the watched root, so a checkout that
//! itself lives under a folder named `target` is watched like any other.
use monocode_core::files::IGNORED_BUILD_DIRS;
use notify::{
    EventKind, RecursiveMode, Watcher,
    event::{CreateKind, ModifyKind},
};
use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

/// Parts of a Git directory that change without changing status.
const IGNORED_GIT_DIRS: &[&str] = &["objects", "logs", "lfs", "hooks"];

/// What the events since the last [`Watch::take`] touched.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Touched {
    /// Files or folders appeared, vanished or moved, or an ignore file
    /// changed: directory listings are stale.
    pub entries: bool,
    /// A file's contents or metadata changed.
    pub content: bool,
    /// Git's index changed: staging, or a commit.
    pub index: bool,
    /// HEAD, a branch, a tag or another ref moved.
    pub refs: bool,
}
impl Touched {
    pub(crate) fn any(self) -> bool {
        self.entries || self.content || self.index || self.refs
    }
    pub(crate) fn merge(&mut self, other: Touched) {
        self.entries |= other.entries;
        self.content |= other.content;
        self.index |= other.index;
        self.refs |= other.refs;
    }
    pub(crate) const EVERYTHING: Touched = Touched {
        entries: true,
        content: true,
        index: true,
        refs: true,
    };
}

pub(crate) struct Watch {
    _watcher: Arc<Mutex<notify::RecommendedWatcher>>,
    touched: Arc<Mutex<Touched>>,
}
impl Watch {
    /// Everything touched since the last call.
    pub(crate) fn take(&self) -> Touched {
        std::mem::take(&mut *self.touched.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Which paths wake a reader. Built from the watched root, so only the
/// components below it count.
struct Filter {
    roots: Vec<PathBuf>,
    git_dirs: Vec<PathBuf>,
    ignored: RwLock<Ignored>,
}
/// Directory names ignored by the shared build-folder list or `.gitignore`.
/// Only plain names and `/name` anchors count: anything negated or holding
/// tracked files stays watched.
struct Ignored {
    anywhere: HashSet<String>,
    top: HashSet<String>,
}
impl Default for Ignored {
    fn default() -> Self {
        Self {
            anywhere: IGNORED_BUILD_DIRS
                .iter()
                .map(|&name| name.to_owned())
                .collect(),
            top: HashSet::new(),
        }
    }
}
impl Ignored {
    fn parse(text: &str) -> Self {
        let mut found = Self::default();
        let mut negated = HashSet::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('!') {
                negated.insert(name.trim_matches('/').to_owned());
                continue;
            }
            let line = line.strip_prefix("**/").unwrap_or(line);
            let (anchored, name) = match line.strip_prefix('/') {
                Some(name) => (true, name),
                None => (false, line),
            };
            let name = name.trim_end_matches('/');
            if name.is_empty() || name.contains(['/', '*', '?', '[', '\\']) {
                continue;
            }
            if anchored {
                found.top.insert(name.to_owned());
            } else {
                found.anywhere.insert(name.to_owned());
            }
        }
        for name in &negated {
            found.anywhere.remove(name);
            found.top.remove(name);
        }
        found
    }
    fn is_empty(&self) -> bool {
        self.anywhere.is_empty() && self.top.is_empty()
    }
    /// Git reports edits to a tracked file whatever ignores it, so a name
    /// that covers one stays watched. `tracked` is `ls-files -z` output.
    fn keep_tracked(&mut self, tracked: &str) {
        for path in tracked.split('\0').filter(|path| !path.is_empty()) {
            for (depth, part) in path.split('/').enumerate() {
                self.anywhere.remove(part);
                if depth == 0 {
                    self.top.remove(part);
                }
            }
        }
    }
    fn names(&self, name: &str, top: bool) -> bool {
        self.anywhere.contains(name) || (top && self.top.contains(name))
    }
}

impl Filter {
    fn new(root: &Path, git_dirs: &[PathBuf]) -> Self {
        // FSEvents reports the canonical spelling of a path that crosses a
        // symlink.
        let both = |path: &Path| {
            let mut spellings = vec![path.to_path_buf()];
            if let Ok(real) = path.canonicalize()
                && real != path
            {
                spellings.push(real);
            }
            spellings
        };
        let filter = Self {
            roots: both(root),
            git_dirs: git_dirs.iter().flat_map(|dir| both(dir)).collect(),
            ignored: RwLock::new(Ignored::default()),
        };
        filter.reload_ignored();
        filter
    }
    fn is_root_gitignore(&self, path: &Path) -> bool {
        self.roots
            .iter()
            .any(|root| path == root.join(".gitignore"))
    }
    fn reload_ignored(&self) {
        let mut ignored = self
            .roots
            .iter()
            .find_map(|root| std::fs::read_to_string(root.join(".gitignore")).ok())
            .map(|text| Ignored::parse(&text))
            .unwrap_or_default();
        if !ignored.is_empty()
            && let Some(root) = self.roots.iter().find(|root| root.exists())
        {
            let tracked = monocode_core::util::git::git(root)
                .args(["ls-files", "-c", "-i", "--exclude-standard", "-z"])
                .text()
                .unwrap_or_default();
            ignored.keep_tracked(&tracked);
            let build_globs: Vec<String> = IGNORED_BUILD_DIRS
                .iter()
                .filter(|&&name| ignored.anywhere.contains(name))
                .map(|name| format!(":(glob)**/{name}/**"))
                .collect();
            if !build_globs.is_empty() {
                let tracked = monocode_core::util::git::git(root)
                    .default_pathspecs()
                    .args(["ls-files", "-c", "-z", "--"])
                    .args(&build_globs)
                    .text()
                    .unwrap_or_default();
                ignored.keep_tracked(&tracked);
            }
        }
        *self.ignored.write().unwrap_or_else(|e| e.into_inner()) = ignored;
    }
    /// What an event at `path` touched, or `None` when no reader cares.
    fn classify(&self, path: &Path, kind: &EventKind) -> Option<Touched> {
        let name = path.file_name();
        if name.is_some_and(|name| name == "index.lock" || name == ".DS_Store") {
            return None;
        }
        let names = |path: &Path| -> Vec<String> {
            path.components()
                .filter_map(|c| match c {
                    Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect()
        };
        if let Some(inside) = self
            .git_dirs
            .iter()
            .find_map(|dir| path.strip_prefix(dir).ok())
        {
            return git_touch(&names(inside));
        }
        let Some(inside) = self
            .roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
        else {
            // Not under anything watched, such as a path reported through a
            // spelling that was not predicted: let a reader decide.
            return Some(Touched {
                content: true,
                ..Default::default()
            });
        };
        let parts = names(inside);
        if let Some(at) = parts.iter().position(|part| part == ".git") {
            return git_touch(&parts[at + 1..]);
        }
        let ignored = self.ignored.read().unwrap_or_else(|e| e.into_inner());
        if parts
            .iter()
            .enumerate()
            .any(|(depth, part)| ignored.names(part, depth == 0))
        {
            return None;
        }
        let listing = parts.last().is_some_and(|name| name == ".gitignore")
            || !matches!(
                kind,
                EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_))
            );
        Some(Touched {
            entries: listing,
            content: !listing,
            ..Default::default()
        })
    }
    fn watches_directory(&self, path: &Path) -> bool {
        self.classify(path, &EventKind::Create(CreateKind::Folder))
            .is_some()
    }
}
/// A change inside a Git directory, named from the directory's top.
fn git_touch(parts: &[String]) -> Option<Touched> {
    match parts.first().map(String::as_str) {
        Some(first) if IGNORED_GIT_DIRS.contains(&first) => None,
        Some("index") => Some(Touched {
            index: true,
            ..Default::default()
        }),
        _ => Some(Touched {
            refs: true,
            ..Default::default()
        }),
    }
}

/// Watches the checkout and the Git directories that live outside it. The
/// receiver holds at most one pending signal however many files changed;
/// [`Watch::take`] says what they were. None if the platform watcher can't
/// start, so callers fall back to polling.
///
/// inotify has no recursive watch: its backend adds one watch to every
/// directory below the root, `node_modules` and `target` included, which can
/// use up the user's watch limit. There each directory is watched on its own
/// instead, skipping the ones whose events would be dropped anyway.
pub(crate) fn watch(
    root: &Path,
    git_dirs: &[PathBuf],
) -> Option<(Watch, async_channel::Receiver<()>)> {
    watch_with(root, git_dirs, cfg!(target_os = "linux"))
}

/// Whether [`watch`] would find anything to watch, without starting it.
pub(crate) fn watchable(root: &Path, git_dirs: &[PathBuf]) -> bool {
    watched_roots(root, git_dirs).next().is_some()
}

fn watched_roots<'a>(root: &'a Path, git_dirs: &'a [PathBuf]) -> impl Iterator<Item = &'a Path> {
    std::iter::once(root)
        .chain(git_dirs.iter().map(PathBuf::as_path))
        .filter(|root| root.exists())
}

fn watch_with(
    root: &Path,
    git_dirs: &[PathBuf],
    per_directory: bool,
) -> Option<(Watch, async_channel::Receiver<()>)> {
    let (tx, rx) = async_channel::bounded(1);
    let (created_tx, created_rx) = std::sync::mpsc::channel::<PathBuf>();
    let signal = tx.clone();
    let filter = Arc::new(Filter::new(root, git_dirs));
    let touched = Arc::new(Mutex::new(Touched::default()));
    let mut watcher = {
        let (filter, touched) = (filter.clone(), touched.clone());
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let seen = match event {
                Ok(event) => {
                    if event.kind.is_access() {
                        return;
                    }
                    // A directory made here or moved in from elsewhere;
                    // inotify's own recursive mode follows both.
                    let arrived = matches!(
                        event.kind,
                        EventKind::Create(CreateKind::Folder)
                            | EventKind::Modify(ModifyKind::Name(_))
                    );
                    if per_directory && arrived {
                        for path in event
                            .paths
                            .iter()
                            .filter(|p| filter.watches_directory(p) && is_real_dir(p))
                        {
                            let _ = created_tx.send(path.clone());
                        }
                    }
                    let mut seen = Touched::default();
                    for path in &event.paths {
                        if filter.is_root_gitignore(path) {
                            filter.reload_ignored();
                        }
                        if let Some(touch) = filter.classify(path, &event.kind) {
                            seen.merge(touch);
                        }
                    }
                    seen
                }
                // A dropped or overflowed event stream: read again to be safe.
                Err(_) => Touched::EVERYTHING,
            };
            if seen.any() {
                touched
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .merge(seen);
                let _ = signal.try_send(());
            }
        })
        .ok()?
    };
    let mut watching = false;
    for root in watched_roots(root, git_dirs) {
        if per_directory {
            for directory in watched_dirs(root, &filter) {
                watching |= watcher
                    .watch(&directory, RecursiveMode::NonRecursive)
                    .is_ok();
            }
        } else {
            watching |= watcher.watch(root, RecursiveMode::Recursive).is_ok();
        }
    }
    if !watching {
        return None;
    }
    let watcher = Arc::new(Mutex::new(watcher));
    if per_directory {
        // The backend's own thread delivers events and must not be asked to
        // add a watch from inside its callback, so a thread of ours does.
        let watcher = Arc::downgrade(&watcher);
        let spawned = std::thread::Builder::new()
            .name("fs-watch-directories".into())
            .spawn(move || {
                for created in created_rx {
                    let Some(watcher) = watcher.upgrade() else {
                        break;
                    };
                    let mut watcher = watcher.lock().unwrap_or_else(|e| e.into_inner());
                    let mut added = false;
                    for directory in watched_dirs(&created, &filter) {
                        added |= watcher
                            .watch(&directory, RecursiveMode::NonRecursive)
                            .is_ok();
                    }
                    // Files may have landed before the watch did.
                    if added {
                        let _ = tx.try_send(());
                    }
                }
            });
        if spawned.is_err() {
            return None;
        }
    }
    Some((
        Watch {
            _watcher: watcher,
            touched,
        },
        rx,
    ))
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// `root` and every directory below it that readers care about, without
/// following symlinks.
fn watched_dirs(root: &Path, filter: &Filter) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        if let Ok(entries) = std::fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && filter.watches_directory(&path)
                {
                    pending.push(path);
                }
            }
        }
        found.push(directory);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::{Filter, Touched, watch, watch_with, watched_dirs};
    use notify::{
        EventKind,
        event::{CreateKind, DataChange, ModifyKind},
    };
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    fn edit() -> EventKind {
        EventKind::Modify(ModifyKind::Data(DataChange::Content))
    }
    fn created() -> EventKind {
        EventKind::Create(CreateKind::File)
    }
    fn touch(filter: &Filter, path: &str, kind: EventKind) -> Option<Touched> {
        filter.classify(Path::new(path), &kind)
    }

    #[test]
    fn source_index_and_refs_wake_readers_but_build_output_does_not() {
        let filter = Filter::new(Path::new("/repo"), &[]);
        assert!(touch(&filter, "/repo/src/main.rs", edit()).is_some());
        assert!(touch(&filter, "/repo/.git/index", edit()).is_some());
        assert!(touch(&filter, "/repo/.git/HEAD", edit()).is_some());
        assert!(touch(&filter, "/repo/.git/refs/heads/main", edit()).is_some());
        assert!(touch(&filter, "/repo/.git/objects/ab/cdef", edit()).is_none());
        assert!(touch(&filter, "/repo/.git/index.lock", edit()).is_none());
        assert!(touch(&filter, "/repo/target/debug/app", edit()).is_none());
        assert!(touch(&filter, "/repo/web/node_modules/x/index.js", edit()).is_none());
    }

    #[test]
    fn a_checkout_under_a_folder_named_like_build_output_is_still_watched() {
        for root in [
            "/work/target/app",
            "/home/me/.cache/app",
            "/work/node_modules/app",
            "/work/app.git",
            "/work/DerivedData/app",
        ] {
            let filter = Filter::new(Path::new(root), &[]);
            let file = format!("{root}/src/main.rs");
            assert!(
                touch(&filter, &file, edit()).is_some(),
                "{root} must wake readers"
            );
            let index = format!("{root}/.git/index");
            assert_eq!(
                touch(&filter, &index, edit()),
                Some(Touched {
                    index: true,
                    ..Default::default()
                })
            );
            let ignored = format!("{root}/target/debug/app");
            assert!(touch(&filter, &ignored, edit()).is_none());
            let objects = format!("{root}/.git/objects/ab/cdef");
            assert!(touch(&filter, &objects, edit()).is_none());
        }
    }

    #[test]
    fn a_git_directory_outside_the_checkout_reports_refs_and_index() {
        let filter = Filter::new(
            Path::new("/work/feature"),
            &[PathBuf::from("/repo/.git/worktrees/feature")],
        );
        let refs = touch(&filter, "/repo/.git/worktrees/feature/HEAD", edit()).unwrap();
        assert!(refs.refs && !refs.index);
        let index = touch(&filter, "/repo/.git/worktrees/feature/index", edit()).unwrap();
        assert!(index.index && !index.refs);
        assert!(touch(&filter, "/repo/.git/worktrees/feature/logs/HEAD", edit()).is_none());
    }

    #[test]
    fn events_say_what_kind_of_change_they_were() {
        let filter = Filter::new(Path::new("/repo"), &[]);
        let content = touch(&filter, "/repo/a.rs", edit()).unwrap();
        assert!(content.content && !content.entries);
        let listing = touch(&filter, "/repo/b.rs", created()).unwrap();
        assert!(listing.entries && !listing.content);
        let ignore_file = touch(&filter, "/repo/.gitignore", edit()).unwrap();
        assert!(ignore_file.entries, "an ignore file changes what lists");
        let refs = touch(&filter, "/repo/.git/refs/heads/x", edit()).unwrap();
        assert!(refs.refs && !refs.content);
    }

    #[test]
    fn the_checkouts_gitignore_decides_what_stays_quiet() {
        let dir = std::env::temp_dir().join(format!("monocode-fs-ignore-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".gitignore"),
            "# build\ndist/\n/out\n*.log\nkeep/deep\n!vendor\nvendor\n",
        )
        .unwrap();
        let root = dir.to_string_lossy().into_owned();
        let filter = Filter::new(&dir, &[]);
        assert!(touch(&filter, &format!("{root}/dist/app.js"), edit()).is_none());
        assert!(touch(&filter, &format!("{root}/web/dist/app.js"), edit()).is_none());
        assert!(touch(&filter, &format!("{root}/out/app"), edit()).is_none());
        assert!(
            touch(&filter, &format!("{root}/web/out/app"), edit()).is_some(),
            "an anchored name matches only at the top"
        );
        assert!(
            touch(&filter, &format!("{root}/vendor/x.rs"), edit()).is_some(),
            "a negated name stays watched"
        );
        assert!(touch(&filter, &format!("{root}/src/lib.rs"), edit()).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_ignored_folder_holding_a_tracked_file_stays_watched() {
        let dir = std::env::temp_dir().join(format!("monocode-fs-tracked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".idea")).unwrap();
        std::fs::create_dir_all(dir.join("out")).unwrap();
        std::fs::write(dir.join(".gitignore"), ".idea\n/out\n").unwrap();
        std::fs::write(dir.join(".idea/shared.xml"), "<x/>").unwrap();
        std::fs::write(dir.join("out/app"), "build").unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "-f", ".gitignore", ".idea/shared.xml"]);
        let root = dir.to_string_lossy().into_owned();
        let filter = Filter::new(&dir, &[]);
        assert!(
            touch(&filter, &format!("{root}/.idea/shared.xml"), edit()).is_some(),
            "Git lists edits to a tracked file in an ignored folder"
        );
        assert!(touch(&filter, &format!("{root}/out/app"), edit()).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn shared_build_folders_stay_quiet_unless_tracked_or_negated() {
        let dir = std::env::temp_dir().join(format!("monocode-fs-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::create_dir_all(dir.join(".svelte-kit")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::write(dir.join(".gitignore"), "!DerivedData\n").unwrap();
        std::fs::write(dir.join("target/kept.txt"), "tracked\n").unwrap();
        std::fs::write(dir.join("node_modules/pkg/.gitignore"), "*\n").unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "-f", ".gitignore", "target/kept.txt"]);
        let root = dir.to_string_lossy().into_owned();
        let filter = Filter::new(&dir, &[]);
        assert!(
            touch(&filter, &format!("{root}/.svelte-kit/out.js"), edit()).is_none(),
            "shared build folders from core stay ignored without a .gitignore entry"
        );
        assert!(
            touch(&filter, &format!("{root}/DerivedData/Build/app"), edit()).is_some(),
            "a negated build folder name in .gitignore stays watched"
        );
        assert!(
            touch(&filter, &format!("{root}/target/kept.txt"), edit()).is_some(),
            "a tracked file inside a shared build folder stays watched"
        );
        assert!(!filter.is_root_gitignore(&dir.join("node_modules/pkg/.gitignore")));
        assert!(filter.is_root_gitignore(&dir.join(".gitignore")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Removes its folder when the test ends, also when an assertion fails.
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_edit_signals_once_and_build_output_stays_quiet() {
        let root = std::env::temp_dir().join(format!("monocode-fs-watch-{}", std::process::id()));
        let _cleanup = Cleanup(root.clone());
        std::fs::create_dir_all(root.join("target")).unwrap();
        // Canonical, as FSEvents reports /private/var for /var.
        let root = root.canonicalize().unwrap();
        let (_watch, changes) = watch(&root, &[]).unwrap();
        // FSEvents starts delivering shortly after the stream opens.
        std::thread::sleep(Duration::from_millis(300));
        while changes.try_recv().is_ok() {}

        std::fs::write(root.join("target/out.o"), "build").unwrap();
        std::thread::sleep(Duration::from_millis(800));
        assert!(
            changes.try_recv().is_err(),
            "build output must not wake readers"
        );

        for n in 0..5 {
            std::fs::write(root.join("main.rs"), format!("fn main() {{ {n} }}")).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while changes.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            changes.len(),
            1,
            "a burst of edits leaves one pending signal"
        );
        assert!(_watch.take().any());
        assert!(!_watch.take().any(), "taking clears what was touched");
    }

    #[test]
    fn a_project_under_a_target_folder_is_watched() {
        let base = std::env::temp_dir().join(format!("monocode-fs-under-{}", std::process::id()));
        let _cleanup = Cleanup(base.clone());
        let root = base.join("target/app");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let (watch, changes) = watch(&root, &[]).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        while changes.try_recv().is_ok() {}

        std::fs::write(root.join("main.rs"), "fn main() {}").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while changes.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!changes.is_empty(), "an edit under target/ must signal");
        assert!(watch.take().any());
    }

    #[test]
    fn per_directory_watches_skip_what_would_never_wake_a_reader() {
        let root = std::env::temp_dir().join(format!("monocode-fs-dirs-{}", std::process::id()));
        let _cleanup = Cleanup(root.clone());
        for dir in [
            "src/deep/er",
            "node_modules/pkg/lib",
            "web/node_modules/x",
            "target/debug",
            ".git/refs/heads",
            ".git/objects/ab",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let root = root.canonicalize().unwrap();
        let filter = Filter::new(&root, &[]);
        let mut found: Vec<String> = watched_dirs(&root, &filter)
            .iter()
            .map(|dir| {
                dir.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                "",
                ".git",
                ".git/refs",
                ".git/refs/heads",
                "src",
                "src/deep",
                "src/deep/er",
                "web"
            ]
        );
    }

    #[test]
    fn per_directory_mode_signals_edits_and_follows_new_directories() {
        let root = std::env::temp_dir().join(format!("monocode-fs-each-{}", std::process::id()));
        let _cleanup = Cleanup(root.clone());
        std::fs::create_dir_all(root.join("target")).unwrap();
        let root = root.canonicalize().unwrap();
        let (_watch, changes) = watch_with(&root, &[], true).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        while changes.try_recv().is_ok() {}

        std::fs::write(root.join("target/out.o"), "build").unwrap();
        std::thread::sleep(Duration::from_millis(800));
        assert!(changes.try_recv().is_err(), "ignored folders stay quiet");

        let wait = |changes: &async_channel::Receiver<()>| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while changes.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let seen = changes.try_recv().is_ok();
            while changes.try_recv().is_ok() {}
            seen
        };
        std::fs::write(root.join("main.rs"), "fn main() {}").unwrap();
        assert!(wait(&changes), "an edit signals");

        std::fs::create_dir(root.join("later")).unwrap();
        assert!(wait(&changes), "a new directory signals");
        std::thread::sleep(Duration::from_millis(500));
        while changes.try_recv().is_ok() {}
        std::fs::write(root.join("later/new.rs"), "fn f() {}").unwrap();
        assert!(wait(&changes), "a file in the new directory signals");

        let outside = root.with_extension("outside");
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::rename(&outside, root.join("moved")).unwrap();
        assert!(wait(&changes), "a directory moved in signals");
        std::thread::sleep(Duration::from_millis(500));
        while changes.try_recv().is_ok() {}
        std::fs::write(root.join("moved/sub/new.rs"), "fn g() {}").unwrap();
        assert!(wait(&changes), "a file in a directory moved in signals");
    }
}
