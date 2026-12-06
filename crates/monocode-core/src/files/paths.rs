//! Explorer helpers for the folders a create or move touches, and links
//! resolved against a workspace.
use super::name::path_segments;
use crate::util::paths::{join_path, parent_path};
use std::path::{Component, Path, PathBuf};

/// Resolve an editor link against its workspace without touching disk.
pub fn resolve_path(path: &Path, cwd: &Path) -> PathBuf {
    if super::remote::is_remote(path) {
        return path.to_path_buf();
    }
    if super::remote::is_remote(cwd) {
        if let Some(remote) = crate::util::paths::parse_remote_path(&cwd.to_string_lossy()) {
            let path = path.to_string_lossy();
            let host = if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
                path.into_owned()
            } else {
                join_path(&remote.host_path, &path)
            };
            return PathBuf::from(crate::util::paths::remote_path(
                &remote.environment_id,
                &host,
            ));
        }
    }
    let path = crate::util::env::expand_home(path);
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    let mut clean = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            clean.pop();
        } else if component != Component::CurDir {
            clean.push(component);
        }
    }
    clean
}

/// Folder to create into, given the explorer selection. `is_dir_at` reports
/// whether a path is known to be a folder.
pub fn create_parent_of(
    cwd: &str,
    at_path: Option<&str>,
    is_dir_at: impl Fn(&str) -> bool,
) -> String {
    match at_path {
        None => cwd.to_string(),
        Some(selected) if selected == cwd => cwd.to_string(),
        Some(selected) if is_dir_at(selected) => selected.to_string(),
        Some(selected) => parent_path(selected),
    }
}

/// Directories whose children change when creating `name` under `parent`.
pub fn dirs_touched_by_create(parent: &str, name: &str) -> Vec<String> {
    let segments = path_segments(name);
    let mut out = vec![parent.to_string()];
    let mut cur = parent.to_string();
    for segment in segments.iter().take(segments.len().saturating_sub(1)) {
        cur = join_path(&cur, segment);
        out.push(cur.clone());
    }
    out
}

/// Directories whose children change when moving `from` to `to`.
pub fn dirs_touched_by_move(from: &str, to: &str) -> Vec<String> {
    let from_parent = parent_path(from);
    let to_parent = parent_path(to);
    if from_parent == to_parent {
        vec![from_parent]
    } else {
        vec![from_parent, to_parent]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_parent_follows_the_selection() {
        let dirs = |path: &str| path == "/repo/src";
        assert_eq!(create_parent_of("/repo", None, dirs), "/repo");
        assert_eq!(create_parent_of("/repo", Some("/repo"), dirs), "/repo");
        assert_eq!(
            create_parent_of("/repo", Some("/repo/src"), dirs),
            "/repo/src"
        );
        assert_eq!(
            create_parent_of("/repo", Some("/repo/src/a.ts"), dirs),
            "/repo/src"
        );
    }

    #[test]
    fn touched_dirs() {
        assert_eq!(dirs_touched_by_create("/repo", "a.ts"), ["/repo"]);
        assert_eq!(
            dirs_touched_by_create("/repo", "src/lib/a.ts"),
            ["/repo", "/repo/src", "/repo/src/lib"]
        );
        assert_eq!(dirs_touched_by_create("/repo", "src/"), ["/repo"]);
        assert_eq!(dirs_touched_by_move("/r/a/x", "/r/a/y"), ["/r/a"]);
        assert_eq!(dirs_touched_by_move("/r/a/x", "/r/b/x"), ["/r/a", "/r/b"]);
    }
}
