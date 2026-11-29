//! Explorer helpers for the folders a create or move touches.
use super::name::path_segments;
use crate::util::paths::{join_path, parent_path};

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
