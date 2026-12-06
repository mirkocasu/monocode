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

/// Resolves an absolute path component-by-component, following symlinks for
/// every existing prefix and rejecting dangling symlinks or `..` above `/`.
fn resolve_real_path(path: &Path) -> Option<PathBuf> {
    let expanded = expand_home(path);
    if !expanded.is_absolute() {
        return None;
    }
    if let Ok(canon) = std::fs::canonicalize(&expanded) {
        return Some(canon);
    }
    let mut current = PathBuf::new();
    for component in expanded.components() {
        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !current.pop() {
                    return None;
                }
            }
            Component::Normal(part) => {
                current.push(part);
                if current.symlink_metadata().is_ok() {
                    match std::fs::canonicalize(&current) {
                        Ok(canon) => current = canon,
                        Err(_) => return None,
                    }
                }
            }
        }
    }
    Some(current)
}

/// Returns the most specific root from `roots` containing `path` after
/// normalizing `..` and following symlinks, or `None` if `path` is outside
/// every allowed root (including symlink escapes and prefix collisions like
/// `/project-a-secret` vs `/project-a`).
pub fn path_within_roots(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let target = resolve_real_path(path)?;
    roots
        .iter()
        .filter_map(|root| {
            let real_root = resolve_real_path(root)?;
            target
                .starts_with(&real_root)
                .then(|| (real_root.components().count(), root.clone()))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, root)| root)
}

/// Strips `#L...` and trailing `:line[:col]` suffixes from a file reference.
fn strip_reference_location(reference: &str) -> &str {
    let mut path = reference
        .split_once("#L")
        .map_or(reference, |(head, _)| head);
    for _ in 0..2 {
        if let Some((head, tail)) = path.rsplit_once(':') {
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                path = head;
            }
        }
    }
    path
}

fn is_explicit_root_reference(reference: &str) -> bool {
    let trimmed = reference.trim();
    if trimmed.starts_with(['/', '\\', '~']) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("file:") || lower.starts_with("remote:") {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

fn is_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\'))
        || path.starts_with("\\\\")
        || path.starts_with("//")
}

/// Resolves a relative file reference (such as a bare filename `` `NOTES.md` ``
/// or `notes/NOTES.md:12`) to the unique absolute file in `touched` whose path
/// ends with those whole path segments. Returns `None` for absolute/explicit
/// references, remote `cwd`s, `..` traversals, or when zero or multiple
/// distinct touched files match.
pub fn resolve_touched_file(
    reference: &str,
    cwd: Option<&Path>,
    touched: &[PathBuf],
) -> Option<PathBuf> {
    let trimmed = reference.trim();
    if trimmed.is_empty()
        || touched.is_empty()
        || is_explicit_root_reference(trimmed)
        || cwd.is_some_and(super::remote::is_remote)
    {
        return None;
    }
    let raw_path = strip_reference_location(trimmed).replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for segment in raw_path.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return None,
            name => parts.push(name),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let tail = format!("/{}", parts.join("/"));
    let tail_lower = tail.to_ascii_lowercase();
    let mut matched: Option<PathBuf> = None;
    let mut matched_key: Option<String> = None;
    for candidate in touched {
        let raw = candidate.to_string_lossy();
        let slash = raw.replace('\\', "/");
        let is_match = if is_windows_path(&raw) {
            slash.to_ascii_lowercase().ends_with(&tail_lower)
        } else {
            slash.ends_with(&tail)
        };
        if !is_match {
            continue;
        }
        let key = if is_windows_path(&raw) {
            slash.to_ascii_lowercase()
        } else {
            slash
        };
        match &matched_key {
            None => {
                matched = Some(candidate.clone());
                matched_key = Some(key);
            }
            Some(prev) if prev == &key => {}
            Some(_) => return None,
        }
    }
    matched
}

/// Bounded version of [`locate_link`] that never climbs above, indexes outside,
/// or returns a file outside `allowed_roots` (including via symlinks).
/// Blocking; call it off the UI thread.
pub fn locate_link_within(
    path: &Path,
    bases: &[PathBuf],
    hints: &[PathBuf],
    allowed_roots: &[PathBuf],
) -> Option<PathBuf> {
    if allowed_roots.is_empty() {
        return None;
    }
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    let allowed_bases: Vec<PathBuf> = bases
        .iter()
        .filter(|base| path_within_roots(base, allowed_roots).is_some())
        .cloned()
        .collect();
    let tails = tails(path, &allowed_bases);
    if tails.is_empty() {
        return None;
    }
    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    for mentioned in hints
        .iter()
        .chain(allowed_bases.iter())
        .filter(|p| path_within_roots(p, allowed_roots).is_some())
    {
        for folder in mentioned.ancestors() {
            if folder.parent().is_none()
                || folders.len() >= MAX_FOLDERS
                || path_within_roots(folder, allowed_roots).is_none()
            {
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
            .find(|candidate| {
                candidate != path
                    && candidate.is_file()
                    && path_within_roots(candidate, allowed_roots).is_some()
            })
        {
            return Some(found);
        }
    }
    let mut projects: Vec<&Path> = Vec::new();
    for folder in folders.iter().copied() {
        if projects.len() >= MAX_PROJECTS {
            break;
        }
        if folder.join(".git").exists() && !projects.iter().any(|p| folder.starts_with(p)) {
            projects.push(folder);
        }
    }
    for base in &allowed_bases {
        if projects.len() >= MAX_PROJECTS {
            break;
        }
        if !projects.iter().any(|p| base.starts_with(p)) {
            projects.push(base);
        }
    }
    let files: Vec<PathBuf> = projects
        .iter()
        .filter_map(|project| list_project_files(&project.to_string_lossy()).ok())
        .flatten()
        .map(|file| PathBuf::from(file.path))
        .filter(|file| path_within_roots(file, allowed_roots).is_some())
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
    let mut sibling_folders = Vec::new();
    let mut seen = HashSet::new();
    for file in &files {
        for folder in file.ancestors().skip(1) {
            if !projects.iter().any(|project| folder.starts_with(project))
                || path_within_roots(folder, allowed_roots).is_none()
                || !seen.insert(folder)
            {
                break;
            }
            sibling_folders.push(folder);
        }
    }
    tails.iter().find_map(|tail| {
        sibling_folders
            .iter()
            .map(|folder| folder.join(tail))
            .filter(|candidate| {
                candidate != path
                    && candidate.is_file()
                    && path_within_roots(candidate, allowed_roots).is_some()
            })
            .max_by_key(|candidate| modified(candidate))
    })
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

    #[test]
    fn path_within_roots_blocks_traversal_prefix_collisions_and_symlink_escapes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project_a = root.join("project-a");
        let project_a_secret = root.join("project-a-secret");
        let project_b = root.join("project-b");
        fs::create_dir_all(project_a.join("src")).unwrap();
        fs::create_dir_all(&project_a_secret).unwrap();
        fs::create_dir_all(&project_b).unwrap();
        fs::write(project_a.join("src/lib.rs"), "").unwrap();
        fs::write(project_a_secret.join("leak.rs"), "").unwrap();
        fs::write(project_b.join("secret.rs"), "").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                project_b.join("secret.rs"),
                project_a.join("escape_file.rs"),
            )
            .unwrap();
            std::os::unix::fs::symlink(&project_b, project_a.join("escape_dir")).unwrap();
            std::os::unix::fs::symlink(
                project_b.join("nonexistent.rs"),
                project_a.join("broken_escape.rs"),
            )
            .unwrap();
        }
        let roots = [project_a.clone()];
        assert_eq!(
            path_within_roots(&project_a.join("src/lib.rs"), &roots),
            Some(project_a.clone())
        );
        assert_eq!(
            path_within_roots(&project_a.join("new/future.rs"), &roots),
            Some(project_a.clone())
        );
        assert_eq!(
            path_within_roots(&project_a.join("../project-b/secret.rs"), &roots),
            None,
            "dotdot traversal outside allowed root must be rejected"
        );
        assert_eq!(
            path_within_roots(&project_a_secret.join("leak.rs"), &roots),
            None,
            "sibling prefix collision must be rejected"
        );
        assert_eq!(
            path_within_roots(&project_b.join("secret.rs"), &roots),
            None
        );
        #[cfg(unix)]
        {
            assert_eq!(
                path_within_roots(&project_a.join("escape_file.rs"), &roots),
                None,
                "symlink pointing outside allowed root must be rejected"
            );
            assert_eq!(
                path_within_roots(&project_a.join("escape_dir/secret.rs"), &roots),
                None,
                "directory symlink escape must be rejected"
            );
            assert_eq!(
                path_within_roots(&project_a.join("broken_escape.rs"), &roots),
                None,
                "dangling symlink must be rejected"
            );
        }
    }

    #[test]
    fn resolve_touched_file_matches_unique_relative_segments_only() {
        let notes = PathBuf::from("/Users/me/agents/sales/notes/NOTES.md");
        let other_notes = PathBuf::from("/Users/me/agents/marketing/notes/NOTES.md");
        let repo_file = PathBuf::from("/repo/a.ts");
        let cwd = Some(Path::new("/Users/me"));

        assert_eq!(
            resolve_touched_file("NOTES.md", cwd, std::slice::from_ref(&notes)),
            Some(notes.clone())
        );
        assert_eq!(
            resolve_touched_file("./NOTES.md:12", cwd, &[repo_file.clone(), notes.clone()]),
            Some(notes.clone())
        );
        assert_eq!(
            resolve_touched_file("notes/NOTES.md#L10", cwd, std::slice::from_ref(&notes)),
            Some(notes.clone())
        );
        // Duplicate entries for the same file still resolve uniquely.
        assert_eq!(
            resolve_touched_file("NOTES.md", cwd, &[notes.clone(), notes.clone()]),
            Some(notes.clone())
        );
        // Ambiguous across two distinct touched files -> None.
        assert_eq!(
            resolve_touched_file("NOTES.md", cwd, &[notes.clone(), other_notes]),
            None
        );
        // Partial segment suffix must not match.
        assert_eq!(
            resolve_touched_file("OTES.md", cwd, std::slice::from_ref(&notes)),
            None
        );
        assert_eq!(
            resolve_touched_file("sales/NOTES.md", cwd, std::slice::from_ref(&notes)),
            None
        );
        // Explicit roots, traversal, and remote cwds are untouched.
        assert_eq!(
            resolve_touched_file("/Users/me/NOTES.md", cwd, std::slice::from_ref(&notes)),
            None
        );
        assert_eq!(
            resolve_touched_file("~/NOTES.md", cwd, std::slice::from_ref(&notes)),
            None
        );
        assert_eq!(
            resolve_touched_file(
                "file:///Users/me/NOTES.md",
                cwd,
                std::slice::from_ref(&notes)
            ),
            None
        );
        assert_eq!(
            resolve_touched_file("../NOTES.md", cwd, std::slice::from_ref(&notes)),
            None
        );
        assert_eq!(
            resolve_touched_file("NOTES.md", Some(Path::new("remote://box/home/g")), &[notes]),
            None
        );
        // Windows paths compare ASCII case-insensitively.
        let win = PathBuf::from("C:/Users/me/agents/sales/notes/NOTES.md");
        assert_eq!(
            resolve_touched_file(
                "notes.md",
                Some(Path::new("C:/Users/me")),
                std::slice::from_ref(&win)
            ),
            Some(win)
        );
    }

    #[test]
    fn locate_link_within_never_escapes_allowed_roots_into_home_or_sibling_projects() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        let project_a = root.join("project-a");
        let project_b = root.join("project-b");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(project_a.join("src")).unwrap();
        fs::create_dir_all(&project_b).unwrap();
        fs::write(home.join("home_secret.txt"), "").unwrap();
        fs::write(project_a.join("src/allowed.rs"), "").unwrap();
        fs::write(project_b.join("forbidden.rs"), "").unwrap();

        let allowed = [project_a.clone()];
        let bases = [home.clone(), project_a.clone(), project_b.clone()];
        let hints = [
            home.join("home_secret.txt"),
            project_b.join("forbidden.rs"),
            project_a.join("src/allowed.rs"),
        ];

        assert_eq!(
            locate_link_within(Path::new("allowed.rs"), &bases, &hints, &allowed),
            Some(project_a.join("src/allowed.rs"))
        );
        assert_eq!(
            locate_link_within(Path::new("home_secret.txt"), &bases, &hints, &allowed),
            None,
            "must never search or return files from $HOME"
        );
        assert_eq!(
            locate_link_within(Path::new("forbidden.rs"), &bases, &hints, &allowed),
            None,
            "must never search or return files from an unassigned project"
        );
        assert_eq!(
            locate_link_within(
                Path::new("../project-b/forbidden.rs"),
                &bases,
                &hints,
                &allowed
            ),
            None
        );
    }
}
