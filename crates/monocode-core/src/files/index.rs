//! Bounded, cancellable project listing shared by mentions and Quick Open.
//! Ported from the retired Tauri filesystem service.
use super::Ignore;
use crate::util::{
    env::{expand_home, home},
    git::{git, Git},
    paths::path_to_js,
    run::{Keep, Output},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
const MAX_PROJECT_FILES: usize = 20_000;
const MAX_WALK_DIRS: usize = 4_000;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFile {
    pub name: String,
    pub path: String,
    pub relative: String,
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

fn git_ls_files(
    root: &Path,
    cancel: Option<&AtomicBool>,
    max_bytes: usize,
) -> Option<Vec<ProjectFile>> {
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
        let path = root.join(&relative);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == ".DS_Store" {
            continue;
        }
        files.push(ProjectFile {
            name: name.to_string(),
            path: path_to_js(&path),
            relative,
        });
        if files.len() >= MAX_PROJECT_FILES {
            break;
        }
    }
    Some(files)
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

fn walk_project_files(root: &Path, cancel: Option<&AtomicBool>) -> Vec<ProjectFile> {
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
            let relative = path_to_js(relative);
            files.push(ProjectFile {
                name: name.to_string(),
                path: path_to_js(&path),
                relative,
            });
            if files.len() >= MAX_PROJECT_FILES {
                break;
            }
        }
    }
    files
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
    #[test]
    fn indexes_untracked_files_respects_ignores_and_cancels() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(git(root).args(["init", "-q"]).succeeds());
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
        assert!(git(root).args(["init", "-q"]).succeeds());
        for name in ["kept.rs", "old.rs"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        assert!(git(root).args(["add", "."]).succeeds());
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
        assert!(git(root).args(["init", "-q"]).succeeds());
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/.gitignore"), "secret.txt\n").unwrap();
        std::fs::write(root.join("sub/secret.txt"), "x").unwrap();
        for name in ["a.txt", "b.txt", "z.txt"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        assert!(git(root).args(["add", "."]).succeeds());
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
}
