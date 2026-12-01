//! File-system change signals for a checkout, so Git status reads
//! again when something on disk changed instead of on a fixed timer.
//!
//! Every relevant event collapses into one pending signal; build output,
//! dependency folders and Git's object store never wake a reader.
use notify::{
    EventKind, RecursiveMode, Watcher,
    event::{CreateKind, ModifyKind},
};
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Folders whose churn never changes what Git status shows.
const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".next",
    ".turbo",
    ".cache",
    "__pycache__",
    ".venv",
    "DerivedData",
];
/// Parts of a Git directory that change without changing status.
const IGNORED_GIT_DIRS: &[&str] = &["objects", "logs", "lfs", "hooks"];

pub(crate) struct Watch {
    _watcher: Arc<Mutex<notify::RecommendedWatcher>>,
}

/// Watches each existing root. The receiver holds at most one pending signal
/// however many files changed. None if the platform watcher can't start, so
/// callers fall back to polling.
///
/// inotify has no recursive watch: its backend adds one watch to every
/// directory below the root, `node_modules` and `target` included, which can
/// use up the user's watch limit. There each directory is watched on its own
/// instead, skipping the ones whose events would be dropped anyway.
pub(crate) fn watch(roots: &[PathBuf]) -> Option<(Watch, async_channel::Receiver<()>)> {
    watch_with(roots, cfg!(target_os = "linux"))
}

fn watch_with(
    roots: &[PathBuf],
    per_directory: bool,
) -> Option<(Watch, async_channel::Receiver<()>)> {
    let (tx, rx) = async_channel::bounded(1);
    let (created_tx, created_rx) = std::sync::mpsc::channel::<PathBuf>();
    let signal = tx.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let relevant = match event {
            Ok(event) => {
                // A directory made here or moved in from elsewhere; inotify's
                // own recursive mode follows both.
                let arrived = matches!(
                    event.kind,
                    EventKind::Create(CreateKind::Folder) | EventKind::Modify(ModifyKind::Name(_))
                );
                if per_directory && arrived {
                    for path in event.paths.iter().filter(|p| relevant(p) && is_real_dir(p)) {
                        let _ = created_tx.send(path.clone());
                    }
                }
                !event.kind.is_access() && event.paths.iter().any(|p| relevant(p))
            }
            // A dropped or overflowed event stream: read again to be safe.
            Err(_) => true,
        };
        if relevant {
            let _ = signal.try_send(());
        }
    })
    .ok()?;
    let mut watching = false;
    for root in roots.iter().filter(|root| root.exists()) {
        if per_directory {
            for directory in watched_dirs(root) {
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
                    for directory in watched_dirs(&created) {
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
    Some((Watch { _watcher: watcher }, rx))
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// `root` and every directory below it that readers care about, without
/// following symlinks.
fn watched_dirs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        if let Ok(entries) = std::fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) && relevant(&path) {
                    pending.push(path);
                }
            }
        }
        found.push(directory);
    }
    found
}

fn relevant(path: &Path) -> bool {
    if path
        .file_name()
        .is_some_and(|name| name == "index.lock" || name == ".DS_Store")
    {
        return false;
    }
    let mut in_git = false;
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let Some(name) = name.to_str() else {
            continue;
        };
        if in_git && IGNORED_GIT_DIRS.contains(&name) {
            return false;
        }
        if IGNORED_DIRS.contains(&name) {
            return false;
        }
        // A main checkout's `.git`, or a common dir such as `repo.git`.
        in_git = name == ".git" || name.ends_with(".git");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{relevant, watch_with, watched_dirs};
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn source_index_and_refs_wake_readers_but_build_output_does_not() {
        assert!(relevant(Path::new("/repo/src/main.rs")));
        assert!(relevant(Path::new("/repo/.git/index")));
        assert!(relevant(Path::new("/repo/.git/HEAD")));
        assert!(relevant(Path::new("/repo/.git/refs/heads/main")));
        assert!(!relevant(Path::new("/repo/.git/objects/ab/cdef")));
        assert!(!relevant(Path::new("/repo/.git/index.lock")));
        assert!(!relevant(Path::new("/repo/target/debug/app")));
        assert!(!relevant(Path::new("/repo/web/node_modules/x/index.js")));
    }

    #[test]
    fn an_edit_signals_once_and_build_output_stays_quiet() {
        use std::time::Duration;
        let root = std::env::temp_dir().join(format!("monocode-fs-watch-{}", std::process::id()));
        std::fs::create_dir_all(root.join("target")).unwrap();
        // Canonical, as FSEvents reports /private/var for /var.
        let root = root.canonicalize().unwrap();
        let (_watch, changes) = super::watch(std::slice::from_ref(&root)).unwrap();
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
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn per_directory_watches_skip_what_would_never_wake_a_reader() {
        let root = std::env::temp_dir().join(format!("monocode-fs-dirs-{}", std::process::id()));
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
        let mut found: Vec<String> = watched_dirs(&root)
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
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn per_directory_mode_signals_edits_and_follows_new_directories() {
        let root = std::env::temp_dir().join(format!("monocode-fs-each-{}", std::process::id()));
        std::fs::create_dir_all(root.join("target")).unwrap();
        let root = root.canonicalize().unwrap();
        let (_watch, changes) = watch_with(std::slice::from_ref(&root), true).unwrap();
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
        std::fs::remove_dir_all(&root).unwrap();
    }
}
