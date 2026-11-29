//! Where a file link most likely points when it doesn't exist as written.
//!
//! Agents cite files relative to whatever folder they are working in: one they
//! `cd`'d into, a crate inside the repository, or by file name alone. Resolved
//! against the session's folder, such a link names nothing. These helpers find
//! the file the agent meant from the folders the session has mentioned.
use super::index::list_project_files;
use crate::util::env::expand_home;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// Folders tried directly, counting every mentioned path's parents.
const MAX_FOLDERS: usize = 512;
/// Projects listed when no mentioned folder holds the file.
const MAX_PROJECTS: usize = 4;
/// Trailing parts of a link tried, from the whole link down to its file name.
const MAX_TAILS: usize = 8;

/// Absolute paths mentioned in `text`, in order: `/a/b` and `~/a/b` as command
/// arguments, quoted values or link targets, without any `:line:column`.
pub fn mentioned_paths(text: &str) -> Vec<PathBuf> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let rooted = bytes[at] == b'/' || (bytes[at] == b'~' && bytes.get(at + 1) == Some(&b'/'));
        if !rooted || (at > 0 && !opens_path(bytes[at - 1])) {
            at += 1;
            continue;
        }
        let end = (at..bytes.len())
            .find(|&i| closes_path(bytes[i]))
            .unwrap_or(bytes.len());
        // Both ends are ASCII, so they are character boundaries.
        let mut token = text[at..end].trim_end_matches(['.', ',', ':', ';']);
        while let Some((path, number)) = token.rsplit_once(':') {
            if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                break;
            }
            token = path;
        }
        let path = expand_home(Path::new(token));
        let named = path
            .components()
            .filter(|part| matches!(part, Component::Normal(_)))
            .count();
        if path.is_absolute() && named >= 2 {
            found.push(path);
        }
        at = end.max(at + 1);
    }
    found
}

fn opens_path(byte: u8) -> bool {
    byte.is_ascii_whitespace() || b"\"'`([<{=,".contains(&byte)
}

fn closes_path(byte: u8) -> bool {
    byte.is_ascii_whitespace() || b"\"'`()[]<>{},;|&\\*$?".contains(&byte)
}

/// The file `path` most likely means when it doesn't exist as written.
///
/// `bases` are the folders the link was resolved against, `hints` absolute
/// paths the session mentioned, newest first. The longest trailing part of
/// the link that names a file wins: first in the mentioned folders and their
/// parents, nearest first, then anywhere in the projects around them, where
/// the most recently changed match wins, ignored files beside listed ones
/// included. Blocking; call it off the UI thread.
pub fn locate_link(path: &Path, bases: &[PathBuf], hints: &[PathBuf]) -> Option<PathBuf> {
    let tails = tails(path, bases);
    if tails.is_empty() {
        return None;
    }
    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    for mentioned in hints.iter().chain(bases) {
        for folder in mentioned.ancestors() {
            // The filesystem root is never where an agent works.
            if folder.parent().is_none() || folders.len() >= MAX_FOLDERS {
                break;
            }
            if seen.insert(folder) {
                folders.push(folder);
            }
        }
    }
    for tail in &tails {
        if let Some(found) = folders
            .iter()
            .map(|folder| folder.join(tail))
            .find(|candidate| candidate != path && candidate.is_file())
        {
            return Some(found);
        }
    }
    let mut projects: Vec<&Path> = Vec::new();
    for folder in folders.iter().copied() {
        if projects.len() >= MAX_PROJECTS {
            break;
        }
        // Skip folders inside a project already listed.
        if folder.join(".git").exists() && !projects.iter().any(|p| folder.starts_with(p)) {
            projects.push(folder);
        }
    }
    for base in bases {
        if !projects.iter().any(|p| base.starts_with(p)) {
            projects.push(base);
        }
    }
    let files: Vec<PathBuf> = projects
        .iter()
        .filter_map(|project| list_project_files(&project.to_string_lossy()).ok())
        .flatten()
        .map(|file| PathBuf::from(file.path))
        .collect();
    let listed = tails.iter().find_map(|tail| {
        files
            .iter()
            .filter(|file| file.as_path() != path && file.ends_with(tail))
            .max_by_key(|file| modified(file))
            .cloned()
    });
    if listed.is_some() {
        return listed;
    }
    // Build outputs, such as a compiled PDF, are usually ignored by git but
    // sit beside the sources that are listed.
    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    for file in &files {
        for folder in file.ancestors().skip(1) {
            if !projects.iter().any(|project| folder.starts_with(project)) || !seen.insert(folder) {
                break;
            }
            folders.push(folder);
        }
    }
    tails.iter().find_map(|tail| {
        folders
            .iter()
            .map(|folder| folder.join(tail))
            .filter(|candidate| candidate != path && candidate.is_file())
            .max_by_key(|candidate| modified(candidate))
    })
}

/// The link's path below the most specific base, then each shorter ending,
/// down to the file name.
fn tails(path: &Path, bases: &[PathBuf]) -> Vec<PathBuf> {
    let relative = bases
        .iter()
        .filter_map(|base| path.strip_prefix(base).ok())
        .min_by_key(|rest| rest.components().count())
        .unwrap_or(path);
    let parts: Vec<OsString> = relative
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_owned()),
            _ => None,
        })
        .collect();
    let first = parts.len().saturating_sub(MAX_TAILS);
    (first..parts.len())
        .map(|skip| parts[skip..].iter().collect())
        .collect()
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn mentioned_paths_come_from_commands_values_and_links() {
        let text = r#"cd /work/app && sed -n 1,80p src/main.rs; {"file_path":"/work/app/src/lib.rs:12:3"} see [x](/work/docs/a.md). ~/notes/todo.md a / b // c s/x/y/ https://host/a/b /tmp"#;
        let home = expand_home(Path::new("~/notes/todo.md"));
        assert_eq!(
            mentioned_paths(text),
            vec![
                PathBuf::from("/work/app"),
                PathBuf::from("/work/app/src/lib.rs"),
                PathBuf::from("/work/docs/a.md"),
                home,
            ]
        );
    }

    #[test]
    fn a_link_from_another_folder_finds_its_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let source = repo.join("crates/app/src");
        fs::create_dir_all(source.join("editor")).unwrap();
        fs::write(source.join("editor/pdf.rs"), "").unwrap();
        fs::write(source.join("shell.rs"), "").unwrap();
        fs::write(repo.join("README.md"), "").unwrap();
        let session = root.join("home");
        fs::create_dir_all(&session).unwrap();
        let bases = [session.clone()];
        let hints = [source.join("editor/pdf.rs")];
        let find = |link: &str| locate_link(&session.join(link), &bases, &hints);

        // Relative to the repository, to the crate, and by name alone.
        assert_eq!(
            find("crates/app/src/shell.rs"),
            Some(source.join("shell.rs"))
        );
        assert_eq!(
            find("src/editor/pdf.rs"),
            Some(source.join("editor/pdf.rs"))
        );
        assert_eq!(find("shell.rs"), Some(source.join("shell.rs")));
        assert_eq!(find("README.md"), Some(repo.join("README.md")));
        // A wrong leading folder still finds the rest of the path.
        assert_eq!(
            find("app/crates/app/src/shell.rs"),
            Some(source.join("shell.rs"))
        );
        assert_eq!(find("missing.rs"), None);
        // A link outside every base keeps its ending.
        assert_eq!(
            locate_link(&root.join("gone/src/shell.rs"), &bases, &hints),
            Some(source.join("shell.rs"))
        );
    }

    #[test]
    fn a_file_no_folder_mentions_is_found_in_the_project() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("docs/papers/report")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("docs/papers/report/main.tex"), "").unwrap();
        fs::write(repo.join("docs/papers/report/main.pdf"), "").unwrap();
        fs::write(repo.join(".gitignore"), "*.pdf\n").unwrap();
        fs::write(repo.join("src/lib.rs"), "").unwrap();
        let session = root.join("elsewhere");
        fs::create_dir_all(&session).unwrap();
        let bases = [session.clone()];
        let hints = [repo.join("src/lib.rs")];
        assert_eq!(
            locate_link(&session.join("report/main.tex"), &bases, &hints),
            Some(repo.join("docs/papers/report/main.tex"))
        );
        // An ignored build output, found beside its listed source.
        assert_eq!(
            locate_link(&session.join("main.pdf"), &bases, &hints),
            Some(repo.join("docs/papers/report/main.pdf"))
        );
        assert_eq!(
            locate_link(&session.join("other.pdf"), &bases, &hints),
            None
        );
    }
}
