//! Working-copy operations used by the native composer. Git protects dirty files;
//! these operations never force a checkout, stash, or discard changes.
pub mod naming;
mod remote;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

const METADATA_DEADLINE: Duration = Duration::from_secs(5);
const QUERY_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Deserialize)]
pub struct Branch {
    pub name: String,
    pub remote: Option<String>,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    pub path: String,
    pub branch: Option<String>,
    pub head: String,
    #[serde(alias = "isMain")]
    pub main: bool,
    pub missing: bool,
    #[serde(default)]
    pub locked: bool,
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub current: Option<String>,
    pub detached: bool,
    pub linked: bool,
    pub branches: Vec<Branch>,
    pub worktrees: Vec<Worktree>,
}
/// Pathspecs keep git's default reading: `switch` and `worktree add` start
/// checkout hooks, which inherit it. Callers that pass paths say
/// `--literal-pathspecs`.
pub(crate) fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    refuse_remote(cwd)?;
    let out = crate::util::git::git(cwd)
        .default_pathspecs()
        .args(args)
        .checked()?;
    String::from_utf8(out).map_err(|e| e.to_string())
}

fn git_read(cwd: &Path, args: &[&str], deadline: Duration) -> Result<String, String> {
    refuse_remote(cwd)?;
    let out = crate::util::git::git(cwd)
        .default_pathspecs()
        .args(args)
        .deadline(deadline)
        .checked()?;
    String::from_utf8(out).map_err(|e| e.to_string())
}
/// What a status query answers for a working copy on another machine, where
/// it cannot run: not "clean", which is a finding about a checkout it never saw.
pub const UNSUPPORTED: &str = "This isn’t available for projects on another machine yet.";
fn refuse_remote(cwd: &Path) -> Result<(), String> {
    if crate::files::remote::is_remote(cwd) {
        return Err(UNSUPPORTED.into());
    }
    Ok(())
}
/// A checkout found from the folders above a path, without running git.
pub struct Checkout {
    pub root: PathBuf,
    /// Where HEAD lives: `.git`, or a linked worktree's own folder in the
    /// shared one.
    pub git_dir: PathBuf,
}

impl Checkout {
    /// The checkout holding `path`. A linked worktree's `.git` is a file
    /// naming its Git directory.
    pub fn find(path: &Path) -> Option<Self> {
        let (root, marker) = path
            .ancestors()
            .map(|dir| (dir, dir.join(".git")))
            .find(|(_, marker)| marker.exists())?;
        let git_dir = if marker.is_file() {
            let text = std::fs::read_to_string(&marker).ok()?;
            root.join(text.strip_prefix("gitdir:")?.trim())
        } else {
            marker
        };
        Some(Self {
            root: root.to_owned(),
            git_dir,
        })
    }

    /// The branch HEAD names, or a detached HEAD's short hash.
    pub fn branch(&self) -> Option<String> {
        let head = std::fs::read_to_string(self.git_dir.join("HEAD")).ok()?;
        let head = head.trim();
        Some(match head.strip_prefix("ref: ") {
            Some(reference) => reference
                .strip_prefix("refs/heads/")
                .unwrap_or(reference)
                .to_owned(),
            None => head.chars().take(7).collect(),
        })
    }

    /// The main checkout: for a linked worktree, the folder holding the
    /// shared `.git`.
    pub fn main_root(&self) -> PathBuf {
        std::fs::read_to_string(self.git_dir.join("commondir"))
            .ok()
            .and_then(|common| self.git_dir.join(common.trim()).canonicalize().ok())
            .filter(|common| common.file_name().is_some_and(|name| name == ".git"))
            .and_then(|common| common.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| self.root.clone())
    }
}
/// Where a session's own paths stand against `HEAD`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionChanges {
    /// Some of the changes are in the index.
    pub staged: bool,
    /// Some of the changes, or untracked files, are only in the working tree.
    pub unstaged: bool,
}
impl SessionChanges {
    pub fn uncommitted(self) -> bool {
        self.staged || self.unstaged
    }
}
/// Whether any of `paths` has uncommitted changes, staged or not. Paths
/// outside the checkout count as clean. Never takes Git's index lock.
/// A working copy on another machine answers `UNSUPPORTED` rather than clean.
pub fn uncommitted(cwd: &Path, paths: &[String]) -> Result<bool, String> {
    Ok(session_changes(cwd, paths)?.uncommitted())
}
/// Which of `paths`' uncommitted changes are staged, as `uncommitted` reads them.
pub fn session_changes(cwd: &Path, paths: &[String]) -> Result<SessionChanges, String> {
    refuse_remote(cwd)?;
    let mut changes = SessionChanges::default();
    if paths.is_empty() {
        return Ok(changes);
    }
    let Ok(root) = git_read(cwd, &["rev-parse", "--show-toplevel"], METADATA_DEADLINE) else {
        return Ok(changes);
    };
    let root = Path::new(root.trim());
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    let inside: Vec<String> = paths
        .iter()
        .filter(|path| !path.is_empty())
        .map(|path| crate::files::resolve_path(Path::new(path), cwd))
        // Resolve directory aliases even for deleted files, without following
        // a final symlink that Git tracks as a file in its own right.
        .map(|path| {
            path.parent()
                .and_then(|parent| std::fs::canonicalize(parent).ok())
                .zip(path.file_name())
                .map_or_else(|| path.clone(), |(parent, name)| parent.join(name))
        })
        .filter(|path| path.starts_with(&root) && path != &root)
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    if inside.is_empty() {
        return Ok(changes);
    }
    let mut args = vec![
        "--literal-pathspecs",
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
        "--no-renames",
        "--",
    ];
    args.extend(inside.iter().map(String::as_str));
    let Ok(out) = git_read(&root, &args, QUERY_DEADLINE) else {
        return Ok(changes);
    };
    for entry in crate::scm::parse_status(&out).1 {
        changes.staged |= entry.staged;
        changes.unstaged |= entry.unstaged;
    }
    Ok(changes)
}
/// `commit` is on the current branch but on no remote-tracking branch yet.
pub fn unpushed(cwd: &Path, commit: &str) -> Result<bool, String> {
    refuse_remote(cwd)?;
    if commit.is_empty() || commit.starts_with('-') {
        return Ok(false);
    }
    let on_branch = git_read(cwd, &["symbolic-ref", "-q", "HEAD"], METADATA_DEADLINE).is_ok()
        && git_read(
            cwd,
            &["merge-base", "--is-ancestor", commit, "HEAD"],
            METADATA_DEADLINE,
        )
        .is_ok();
    Ok(on_branch && crate::scm::pushed(cwd, commit) == Some(false))
}
/// One file of a commit, as `git show --numstat` counts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFile {
    pub path: String,
    /// `None` for binary files.
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
}
/// The files `commit` changed against its first parent.
pub fn commit_files(cwd: &Path, commit: &str) -> Result<Vec<CommitFile>, String> {
    if commit.is_empty() || commit.starts_with('-') {
        return Err("Not a commit".into());
    }
    let out = git_read(
        cwd,
        &[
            "show",
            "-z",
            "--no-renames",
            "--raw",
            "--numstat",
            "--format=",
            commit,
            "--",
        ],
        QUERY_DEADLINE,
    )?;
    Ok(crate::scm::parse_tree_changes(&out)
        .into_iter()
        .map(|change| CommitFile {
            path: change.path,
            additions: change.additions.and_then(|n| u64::try_from(n).ok()),
            deletions: change.deletions.and_then(|n| u64::try_from(n).ok()),
        })
        .collect())
}
pub fn snapshot(cwd: &Path) -> Result<Snapshot, String> {
    if crate::files::remote::is_remote(cwd) {
        return remote::snapshot(cwd);
    }
    // A linked worktree keeps its own Git directory inside the shared one.
    let dirs = git_read(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ],
        METADATA_DEADLINE,
    )?;
    let mut dirs = dirs.lines().skip(1);
    let linked = dirs.next() != dirs.next();
    let current = git_read(cwd, &["symbolic-ref", "--short", "HEAD"], METADATA_DEADLINE)
        .ok()
        .map(|s| s.trim().to_owned());
    let detached = current.is_none();
    let current = current.or_else(|| {
        git_read(cwd, &["rev-parse", "--short", "HEAD"], METADATA_DEADLINE)
            .ok()
            .map(|s| s.trim().to_owned())
    });
    let trees = worktrees(cwd)?;
    let branches = git_read(
        cwd,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)",
            "refs/heads/",
            "refs/remotes/",
        ],
        QUERY_DEADLINE,
    )?
    .lines()
    .filter_map(|line| {
        if let Some(name) = line.strip_prefix("refs/heads/") {
            Some(Branch {
                name: name.into(),
                remote: None,
            })
        } else {
            let (remote, name) = line.strip_prefix("refs/remotes/")?.split_once('/')?;
            (name != "HEAD").then(|| Branch {
                name: name.into(),
                remote: Some(remote.into()),
            })
        }
    })
    .collect();
    Ok(Snapshot {
        current,
        detached,
        linked,
        branches,
        worktrees: trees,
    })
}

/// Listing working copies does not require reading every local/remote branch.
pub fn worktrees(cwd: &Path) -> Result<Vec<Worktree>, String> {
    if crate::files::remote::is_remote(cwd) {
        return remote::worktrees(cwd);
    }
    let mut trees = Vec::new();
    let mut tree = Worktree::default();
    for field in git_read(
        cwd,
        &["worktree", "list", "--porcelain", "-z"],
        QUERY_DEADLINE,
    )?
    .split('\0')
    {
        if field.is_empty() {
            if !tree.path.is_empty() {
                tree.main = trees.is_empty();
                tree.missing = !Path::new(&tree.path).is_dir();
                trees.push(std::mem::take(&mut tree));
            }
        } else if let Some(path) = field.strip_prefix("worktree ") {
            tree.path = path.into();
        } else if let Some(branch) = field.strip_prefix("branch refs/heads/") {
            tree.branch = Some(branch.into());
        } else if let Some(head) = field.strip_prefix("HEAD ") {
            tree.head = head.into();
        } else if field == "locked" || field.starts_with("locked ") {
            tree.locked = true;
        }
    }
    Ok(trees)
}
/// Where new worktrees of the main working copy `main` go: a sibling folder.
pub fn worktrees_root(main: &Path) -> PathBuf {
    main.with_file_name(format!(
        "{}-worktrees",
        main.file_name().unwrap_or_default().to_string_lossy()
    ))
}
fn valid_branch(cwd: &Path, name: &str) -> Result<(), String> {
    if name.is_empty() || name.starts_with(['-', '@']) {
        return Err("Enter a valid branch name".into());
    }
    git_read(
        cwd,
        &["check-ref-format", "--branch", name],
        METADATA_DEADLINE,
    )
    .map(|_| ())
}
pub fn checkout(cwd: &Path, branch: &Branch) -> Result<(), String> {
    if crate::files::remote::is_remote(cwd) {
        return remote::checkout(cwd, branch);
    }
    valid_branch(cwd, &branch.name)?;
    if let Some(remote) = &branch.remote {
        let reference = format!("{remote}/{}", branch.name);
        git(
            cwd,
            &["switch", "--track", "-c", &branch.name, "--", &reference],
        )?;
    } else {
        git(cwd, &["switch", "--", &branch.name])?;
    }
    Ok(())
}
pub fn create_branch(cwd: &Path, name: &str) -> Result<(), String> {
    if crate::files::remote::is_remote(cwd) {
        return remote::create_branch(cwd, name);
    }
    valid_branch(cwd, name)?;
    git(cwd, &["switch", "-c", name])?;
    Ok(())
}
pub fn create_worktree(cwd: &Path, base: &str, session: i64) -> Result<PathBuf, String> {
    if crate::files::remote::is_remote(cwd) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        return remote::create_worktree(
            cwd,
            &format!("mc/native-{session}-{stamp}"),
            Some(base),
            false,
        )
        .map(|tree| PathBuf::from(tree.path));
    }
    let trees = worktrees(cwd)?;
    let main = trees.first().ok_or("No working copies found")?;
    let main = Path::new(&main.path);
    let parent = worktrees_root(main);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let name = format!("mc/native-{session}-{stamp}");
    let path = parent.join(name.replace('/', "-"));
    let commit = git(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
    )?;
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    git(
        cwd,
        &[
            "worktree",
            "add",
            "--no-track",
            "-b",
            &name,
            "--",
            &path.to_string_lossy(),
            commit.trim(),
        ],
    )?;
    Ok(path)
}

/// A copy on `branch` beside the main project's other worktrees: a new
/// branch from `base` (the checkout's HEAD when None), or the existing one.
/// Existing files and branches are never replaced.
pub fn create_project_worktree(
    cwd: &Path,
    branch: &str,
    base: Option<&str>,
    existing: bool,
) -> Result<Worktree, String> {
    if crate::files::remote::is_remote(cwd) {
        return remote::create_worktree(cwd, branch.trim(), base, existing);
    }
    let branch = branch.trim();
    valid_branch(cwd, branch)?;
    let trees = worktrees(cwd)?;
    if trees
        .iter()
        .any(|tree| tree.branch.as_deref() == Some(branch))
    {
        return Err("This branch already has a working copy. Select it from the picker.".into());
    }
    let main = Path::new(&trees.first().ok_or("No working copies found")?.path);
    let parent = worktrees_root(main);
    let slug: String = branch
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let path = parent.join(slug);
    if path.exists() {
        return Err(format!(
            "{} already exists. Choose another branch name.",
            path.display()
        ));
    }
    let reference = if existing {
        format!("refs/heads/{branch}")
    } else {
        base.unwrap_or("HEAD").into()
    };
    let commit = git(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    if existing {
        git(
            cwd,
            &["worktree", "add", "--", &path.to_string_lossy(), branch],
        )?;
    } else {
        git(
            cwd,
            &[
                "worktree",
                "add",
                "--no-track",
                "-b",
                branch,
                "--",
                &path.to_string_lossy(),
                commit.trim(),
            ],
        )?;
    }
    worktrees(cwd)?
        .into_iter()
        .find(|tree| Path::new(&tree.path) == path)
        .ok_or_else(|| {
            "Worktree created, but could not be found. Refresh the working copies.".into()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
        let out = crate::util::git::git(cwd)
            .isolated()
            .default_pathspecs()
            .args(args)
            .checked()?;
        String::from_utf8(out).map_err(|e| e.to_string())
    }

    fn init_repo(cwd: &Path, branch: Option<&str>) {
        match branch {
            Some(branch) => git(cwd, &["init", "-b", branch]).unwrap(),
            None => git(cwd, &["init"]).unwrap(),
        };
        git(cwd, &["config", "core.excludesFile", ""]).unwrap();
        git(
            cwd,
            &[
                "config",
                "core.hooksPath",
                cwd.join(".git/hooks").to_str().unwrap(),
            ],
        )
        .unwrap();
    }

    #[test]
    fn uncommitted_only_checks_the_sessions_paths_staged_or_unstaged() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        init_repo(&cwd, None);
        git(&cwd, &["config", "core.autocrlf", "false"]).unwrap();
        git(&cwd, &["config", "user.name", "Native test"]).unwrap();
        git(&cwd, &["config", "user.email", "native@example.invalid"]).unwrap();
        for name in ["a[1].rs", "a1.rs"] {
            std::fs::write(cwd.join(name), "base\n").unwrap();
        }
        assert!(
            uncommitted(&cwd, &["a[1].rs".into()]).unwrap(),
            "unborn repository"
        );
        git(&cwd, &["add", "."]).unwrap();
        git(
            &cwd,
            &["-c", "commit.gpgsign=false", "commit", "-m", "Base"],
        )
        .unwrap();
        let own = vec![cwd.join("a[1].rs").to_string_lossy().into_owned()];
        let outside = temp
            .path()
            .join("outside.rs")
            .to_string_lossy()
            .into_owned();
        std::fs::write(&outside, "outside\n").unwrap();
        std::fs::write(cwd.join("a1.rs"), "another session\n").unwrap();
        assert!(!uncommitted(&cwd, &[]).unwrap());
        assert!(
            !uncommitted(&cwd, &own).unwrap(),
            "pathspec metacharacters are literal"
        );
        assert!(!uncommitted(&cwd, std::slice::from_ref(&outside)).unwrap());

        std::fs::write(cwd.join("a[1].rs"), "this session\n").unwrap();
        assert!(uncommitted(&cwd, &own).unwrap());
        assert!(uncommitted(&cwd, &["./a[1].rs".into()]).unwrap());
        assert!(uncommitted(&cwd, &[outside, own[0].clone()]).unwrap());
        let nested = cwd.join("nested");
        std::fs::create_dir(&nested).unwrap();
        assert!(uncommitted(&nested, &["../a[1].rs".into()]).unwrap());
        assert!(uncommitted(&nested, &own).unwrap());

        git(&cwd, &["--literal-pathspecs", "add", "--", "a[1].rs"]).unwrap();
        assert!(
            uncommitted(&cwd, &own).unwrap(),
            "Stage is still uncommitted"
        );
        git(
            &cwd,
            &["-c", "commit.gpgsign=false", "commit", "-m", "Own edits"],
        )
        .unwrap();
        assert!(
            !uncommitted(&cwd, &own).unwrap(),
            "other dirty files do not count"
        );

        std::fs::remove_file(cwd.join("a[1].rs")).unwrap();
        assert!(
            uncommitted(&cwd, &own).unwrap(),
            "deleted paths still count"
        );
        std::fs::write(cwd.join("a[1].rs"), "this session\n").unwrap();
        assert!(
            !uncommitted(&cwd, &own).unwrap(),
            "Undo clears the pill's condition"
        );
        std::fs::write(cwd.join("new file.rs"), "new\n").unwrap();
        assert!(uncommitted(&cwd, &["new file.rs".into()]).unwrap());
        git(&cwd, &["mv", "--", "a[1].rs", "renamed.rs"]).unwrap();
        assert!(
            uncommitted(&cwd, &own).unwrap(),
            "renamed source paths still count"
        );
        assert!(uncommitted(&cwd, &["renamed.rs".into()]).unwrap());
        assert!(!uncommitted(temp.path(), &own).unwrap(), "not a repository");
    }

    #[test]
    fn status_queries_on_a_remote_working_copy_are_unsupported_not_clean() {
        let remote = Path::new("remote://env/home/code");
        let paths = ["a.rs".to_owned()];
        assert_eq!(session_changes(remote, &paths).unwrap_err(), UNSUPPORTED);
        assert_eq!(session_changes(remote, &[]).unwrap_err(), UNSUPPORTED);
        assert_eq!(uncommitted(remote, &paths).unwrap_err(), UNSUPPORTED);
        assert_eq!(unpushed(remote, "abc123").unwrap_err(), UNSUPPORTED);
        assert_eq!(unpushed(remote, "").unwrap_err(), UNSUPPORTED);
        assert_eq!(commit_files(remote, "abc123").unwrap_err(), UNSUPPORTED);
    }

    #[test]
    fn session_changes_split_staged_from_unstaged_and_track_pushes() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        init_repo(&cwd, Some("main"));
        git(&cwd, &["config", "core.autocrlf", "false"]).unwrap();
        git(&cwd, &["config", "user.name", "Native test"]).unwrap();
        git(&cwd, &["config", "user.email", "native@example.invalid"]).unwrap();
        git(&cwd, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(cwd.join("a.rs"), "base\n").unwrap();
        git(&cwd, &["add", "."]).unwrap();
        git(&cwd, &["commit", "-m", "Base"]).unwrap();
        let own = vec!["a.rs".to_owned(), "new.rs".to_owned()];
        assert_eq!(
            session_changes(&cwd, &own).unwrap(),
            SessionChanges::default()
        );

        std::fs::write(cwd.join("a.rs"), "edited\n").unwrap();
        std::fs::write(cwd.join("new.rs"), "new\n").unwrap();
        let changes = session_changes(&cwd, &own).unwrap();
        assert!(!changes.staged && changes.unstaged);
        git(&cwd, &["add", "a.rs"]).unwrap();
        let changes = session_changes(&cwd, &own).unwrap();
        assert!(changes.staged && changes.unstaged, "new.rs is untracked");
        git(&cwd, &["add", "new.rs"]).unwrap();
        let changes = session_changes(&cwd, &own).unwrap();
        assert!(changes.staged && !changes.unstaged, "everything is staged");

        git(&cwd, &["commit", "-m", "Own edits"]).unwrap();
        let head = git(&cwd, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        let files = commit_files(&cwd, &head).unwrap();
        assert_eq!(
            files,
            [
                CommitFile {
                    path: "a.rs".into(),
                    additions: Some(1),
                    deletions: Some(1),
                },
                CommitFile {
                    path: "new.rs".into(),
                    additions: Some(1),
                    deletions: Some(0),
                },
            ]
        );
        assert!(unpushed(&cwd, &head).unwrap(), "no remote has it yet");
        let remote = temp.path().join("remote.git");
        git(temp.path(), &["init", "--bare", remote.to_str().unwrap()]).unwrap();
        git(&cwd, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        git(&cwd, &["push", "-u", "origin", "main"]).unwrap();
        assert!(!unpushed(&cwd, &head).unwrap(), "pushed");
        assert!(!unpushed(&cwd, "--all").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn checkout_hooks_find_tools_on_the_app_search_path() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        init_repo(&cwd, Some("main"));
        git(&cwd, &["config", "user.name", "Native test"]).unwrap();
        git(&cwd, &["config", "user.email", "native@example.invalid"]).unwrap();
        git(&cwd, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(cwd.join("file"), "base\n").unwrap();
        git(&cwd, &["add", "file"]).unwrap();
        git(&cwd, &["commit", "-m", "Base"]).unwrap();
        let hooks = temp.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        git(&cwd, &["config", "core.hooksPath", hooks.to_str().unwrap()]).unwrap();
        let seen = temp.path().join("hook-path");
        let hook = hooks.join("post-checkout");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\nprintf '%s' \"$PATH\" > '{}'\n", seen.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        create_branch(&cwd, "feature").unwrap();
        let seen = std::fs::read_to_string(&seen).unwrap();
        let seen: Vec<PathBuf> = std::env::split_paths(&seen).collect();
        // Never on a Mac's own PATH: only the app's search path adds it.
        let added = crate::util::env::home()
            .unwrap()
            .join("AppData/Roaming/npm");
        for dir in [added, "/opt/homebrew/bin".into(), "/usr/local/bin".into()] {
            assert!(seen.contains(&dir), "{dir:?} missing from {seen:?}");
        }
    }

    #[test]
    fn checkouts_are_found_with_their_branch_and_main_folder() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let nested = repo.join("src/deep");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        let found = Checkout::find(&nested).unwrap();
        assert_eq!(found.root, repo);
        assert_eq!(found.branch().as_deref(), Some("feature/x"));
        assert_eq!(found.main_root(), repo);

        let linked = temp.path().join("linked");
        let meta = repo.join(".git/worktrees/linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(
            linked.join(".git"),
            "gitdir: ../repo/.git/worktrees/linked\n",
        )
        .unwrap();
        std::fs::write(meta.join("HEAD"), "0123456789abcdef\n").unwrap();
        std::fs::write(meta.join("commondir"), "../..\n").unwrap();
        let found = Checkout::find(&linked).unwrap();
        assert_eq!(found.branch().as_deref(), Some("0123456"));
        assert_eq!(
            found.main_root(),
            std::fs::canonicalize(&repo).unwrap(),
            "a linked worktree belongs to the main checkout"
        );
        std::fs::write(meta.join("HEAD"), "ref: refs/remotes/origin/main\n").unwrap();
        assert_eq!(found.branch().as_deref(), Some("refs/remotes/origin/main"));
        assert!(Checkout::find(&temp.path().join("elsewhere")).is_none());
    }

    #[test]
    fn sidebar_named_copies_preserve_dirty_files_and_refuse_collisions() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        init_repo(&cwd, Some("main"));
        git(&cwd, &["config", "core.autocrlf", "false"]).unwrap();
        std::fs::write(cwd.join("file"), "committed\n").unwrap();
        git(&cwd, &["add", "file"]).unwrap();
        git(
            &cwd,
            &[
                "-c",
                "user.name=Native test",
                "-c",
                "user.email=native@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "Initial",
            ],
        )
        .unwrap();
        std::fs::write(cwd.join("file"), "unsaved checkout changes\n").unwrap();
        let spawned = crate::util::run::spawned();
        let tree = create_project_worktree(&cwd, "feature/sidebar", None, false).unwrap();
        // Branch check, worktree list, base commit, add, worktree list: no
        // branch listing.
        assert_eq!(crate::util::run::spawned() - spawned, 5);
        assert_eq!(tree.branch.as_deref(), Some("feature/sidebar"));
        assert_eq!(
            Path::new(&tree.path).file_name().unwrap(),
            "feature-sidebar"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("file")).unwrap(),
            "unsaved checkout changes\n"
        );
        assert_eq!(
            std::fs::read_to_string(Path::new(&tree.path).join("file")).unwrap(),
            "committed\n"
        );
        assert!(
            create_project_worktree(&cwd, "feature/sidebar", None, false)
                .unwrap_err()
                .contains("already has a working copy")
        );
        assert!(create_project_worktree(&cwd, "-invalid", None, false).is_err());
        let collision = temp.path().join("project-worktrees/collision");
        std::fs::create_dir(&collision).unwrap();
        std::fs::write(collision.join("keep"), "keep").unwrap();
        assert!(create_project_worktree(&cwd, "collision", None, false)
            .unwrap_err()
            .contains("already exists"));
        assert_eq!(
            std::fs::read_to_string(collision.join("keep")).unwrap(),
            "keep"
        );
    }
    #[test]
    fn working_copy_operations_preserve_dirty_files_and_track_remotes() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        init_repo(&cwd, Some("main"));
        git(&cwd, &["config", "core.autocrlf", "false"]).unwrap();
        git(&cwd, &["config", "user.name", "Native review"]).unwrap();
        git(&cwd, &["config", "user.email", "native@example.invalid"]).unwrap();
        std::fs::write(cwd.join("file"), "main\n").unwrap();
        git(&cwd, &["add", "file"]).unwrap();
        git(
            &cwd,
            &["-c", "commit.gpgsign=false", "commit", "-m", "Initial"],
        )
        .unwrap();
        create_branch(&cwd, "feature").unwrap();
        std::fs::write(cwd.join("file"), "feature\n").unwrap();
        git(&cwd, &["add", "file"]).unwrap();
        git(
            &cwd,
            &["-c", "commit.gpgsign=false", "commit", "-m", "Feature"],
        )
        .unwrap();
        checkout(
            &cwd,
            &Branch {
                name: "main".into(),
                remote: None,
            },
        )
        .unwrap();
        std::fs::write(cwd.join("file"), "my unsaved work\n").unwrap();
        assert!(checkout(
            &cwd,
            &Branch {
                name: "feature".into(),
                remote: None
            }
        )
        .is_err());
        assert_eq!(
            std::fs::read_to_string(cwd.join("file")).unwrap(),
            "my unsaved work\n"
        );
        assert_eq!(snapshot(&cwd).unwrap().current.as_deref(), Some("main"));
        let tree = create_worktree(&cwd, "feature", 7).unwrap();
        let state = snapshot(&tree).unwrap();
        assert!(state.linked);
        assert!(!snapshot(&cwd).unwrap().linked);
        assert_eq!(state.worktrees.len(), 2);
        assert_eq!(
            std::fs::read_to_string(tree.join("file")).unwrap(),
            "feature\n"
        );
        git(&cwd, &["remote", "add", "origin", "/unused"]).unwrap();
        git(
            &cwd,
            &["update-ref", "refs/remotes/origin/remote-feature", "HEAD"],
        )
        .unwrap();
        checkout(
            &cwd,
            &Branch {
                name: "remote-feature".into(),
                remote: Some("origin".into()),
            },
        )
        .unwrap();
        assert_eq!(
            snapshot(&cwd).unwrap().current.as_deref(),
            Some("remote-feature")
        );
        assert_eq!(
            git(&cwd, &["rev-parse", "--abbrev-ref", "@{upstream}"])
                .unwrap()
                .trim(),
            "origin/remote-feature"
        );
        assert!(create_branch(&cwd, "--orphan").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_repo_ignores_global_hooks_and_excludes() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let bad_hooks = temp.path().join("bad-hooks");
        std::fs::create_dir(&bad_hooks).unwrap();
        let marker = temp.path().join("global-hook-ran");
        let hook = bad_hooks.join("post-checkout");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ignore = temp.path().join("global-ignore");
        std::fs::write(&ignore, "*.rs\n").unwrap();
        let global_config = temp.path().join("global-gitconfig");
        std::fs::write(
            &global_config,
            format!(
                "[core]\n\thooksPath = {}\n\texcludesFile = {}\n",
                bad_hooks.display(),
                ignore.display()
            ),
        )
        .unwrap();

        let cwd = temp.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        init_repo(&cwd, Some("main"));
        git(&cwd, &["config", "user.name", "Native test"]).unwrap();
        git(&cwd, &["config", "user.email", "native@example.invalid"]).unwrap();
        git(&cwd, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(cwd.join("a.rs"), "base\n").unwrap();
        git(&cwd, &["add", "a.rs"]).unwrap();
        git(&cwd, &["commit", "-m", "Base"]).unwrap();
        std::fs::write(cwd.join("untracked.rs"), "new\n").unwrap();

        let listed = crate::util::git::git(&cwd)
            .env("GIT_CONFIG_GLOBAL", &global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["ls-files", "-co", "--exclude-standard"])
            .text()
            .unwrap();
        assert!(
            listed.lines().any(|line| line == "untracked.rs"),
            "global excludesFile hid test fixture: {listed:?}"
        );
        crate::util::git::git(&cwd)
            .env("GIT_CONFIG_GLOBAL", &global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .default_pathspecs()
            .args(["switch", "-c", "feature"])
            .checked()
            .unwrap();
        assert!(!marker.exists(), "global post-checkout hook ran");
    }
}
