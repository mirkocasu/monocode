//! The working-tree and commit reads behind the unified review, and partial
//! staging. Ported from fs.rs `git_file_diff_for`, `git_commit_files_for`,
//! `git_commit_file_diff_for` and `git_stage_contents_for`.
use super::*;
use crate::util::limits::MAX_TEXT_FILE_BYTES;
use crate::util::run::Keep;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io::Read, path::Path};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    pub relative: String,
    pub status: String,
    pub original: String,
    pub current: String,
    pub binary: bool,
    pub too_large: bool,
}

/// Changed files and counts, without the branch and upstream reads.
pub fn diff_files(cwd: &Path) -> Result<DiffIndex, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitDiffFiles,
            json!({"cwd":cwd}),
        );
    }
    Ok(list_changes(&expand_home(cwd)).unwrap_or_default())
}

/// Revalidate the review's file list without computing every file's line
/// counts or querying remotes. Loaded diffs supply their own exact counts.
pub fn review_index(cwd: &Path, previous: Option<&DiffIndex>) -> Result<DiffIndex, String> {
    if remote_workspace::is_remote(cwd) {
        return diff_files(cwd);
    }
    let root = expand_home(cwd);
    let mut index = read_status(&root).ok_or_else(|| "Could not read Git status".to_string())?;
    let previous: HashMap<_, _> = previous
        .into_iter()
        .flat_map(|i| &i.files)
        .map(|f| (f.relative.as_str(), f))
        .collect();
    for file in &mut index.files {
        if let Some(old) = previous.get(file.relative.as_str()) {
            file.additions = old.additions;
            file.deletions = old.deletions;
        }
    }
    index.files.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(DiffIndex {
        head: index.head,
        files: index.files,
        ..Default::default()
    })
}

/// The id of one side of a changed file in the review and in
/// [`file_diff_versions`]'s map: `staged:<relative>` or `unstaged:<relative>`.
pub fn diff_id(staged: bool, relative: &str) -> String {
    format!("{}:{relative}", if staged { "staged" } else { "unstaged" })
}

/// The side and path an id from [`diff_id`] names.
pub fn parse_diff_id(id: &str) -> Option<(bool, &str)> {
    id.strip_prefix("staged:")
        .map(|relative| (true, relative))
        .or_else(|| {
            id.strip_prefix("unstaged:")
                .map(|relative| (false, relative))
        })
}

/// The inputs to one diff, without reading its contents. Index object IDs
/// invalidate only the affected paths; disk metadata also catches edits that
/// leave Git's status and line counts unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiffVersion {
    index: String,
    head: Option<String>,
    disk: Option<DiskVersion>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiskVersion {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

pub fn file_diff_versions(
    cwd: &Path,
    snapshot: &DiffIndex,
) -> Result<HashMap<String, FileDiffVersion>, String> {
    if remote_workspace::is_remote(cwd) {
        // The host exposes no index object IDs. Fingerprint the bounded diff
        // contents so equal line counts cannot hide an external host edit.
        use sha2::{Digest, Sha256};
        let mut versions = HashMap::new();
        for file in &snapshot.files {
            for staged in [true, false] {
                if if staged { !file.staged } else { !file.unstaged } {
                    continue;
                }
                let diff = file_diff(cwd, &file.relative, staged)?;
                let bytes = serde_json::to_vec(&diff).map_err(|error| error.to_string())?;
                versions.insert(
                    diff_id(staged, &file.relative),
                    FileDiffVersion {
                        index: format!("{:x}", Sha256::digest(bytes)),
                        head: snapshot.head.clone(),
                        disk: None,
                    },
                );
            }
        }
        return Ok(versions);
    }
    let root = expand_home(cwd);
    let listing = index_listing(&root, snapshot)?;
    let mut index: HashMap<&str, String> = HashMap::new();
    for record in listing.iter().flat_map(|part| part.split('\0')) {
        if let Some((version, path)) = record.split_once('\t') {
            let entry = index.entry(path).or_default();
            entry.push_str(version);
            entry.push('\n');
        }
    }
    let mut versions = HashMap::new();
    for file in &snapshot.files {
        let indexed = index
            .get(file.relative.as_str())
            .cloned()
            .unwrap_or_default();
        if file.staged {
            versions.insert(
                diff_id(true, &file.relative),
                FileDiffVersion {
                    index: indexed.clone(),
                    head: snapshot.head.clone(),
                    disk: None,
                },
            );
        }
        if file.unstaged {
            let disk = match std::fs::metadata(root.join(&file.relative)) {
                Ok(meta) => Some(DiskVersion {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    created: meta.created().ok(),
                    #[cfg(unix)]
                    identity: {
                        use std::os::unix::fs::MetadataExt;
                        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
                    },
                }),
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => return Err(error.to_string()),
            };
            versions.insert(
                diff_id(false, &file.relative),
                FileDiffVersion {
                    index: indexed,
                    head: None,
                    disk,
                },
            );
        }
    }
    Ok(versions)
}

/// Past this many changed files one listing of the whole index costs less
/// than a pathspec for each.
pub(super) const MAX_LISTED_PATHS: usize = 1000;
const PATHS_PER_LISTING: usize = 200;

/// The index entries of the changed files, as `ls-files --stage -z` prints
/// them: of the whole index only when most of it changed.
pub(super) fn index_listing(root: &Path, snapshot: &DiffIndex) -> Result<Vec<String>, String> {
    let read = |paths: &[&str]| {
        git(root)
            .args(["ls-files", "--stage", "-z", "--"])
            .args(paths)
            .text()
            .ok_or_else(|| "Could not read Git index versions".to_string())
    };
    if snapshot.files.len() > MAX_LISTED_PATHS {
        return Ok(vec![read(&["."])?]);
    }
    let paths: Vec<&str> = snapshot.files.iter().map(|f| f.relative.as_str()).collect();
    paths.chunks(PATHS_PER_LISTING).map(read).collect()
}

/// One file's index or HEAD side against its other side. `staged` compares
/// HEAD with the index; otherwise the index with the working tree.
pub fn file_diff(cwd: &Path, relative: &str, staged: bool) -> Result<FileDiff, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitFileDiff,
            json!({"cwd":cwd,"relative":relative,"staged":staged}),
        );
    }
    let root = expand_home(cwd);
    let relative = resolve_repo_path(&root, relative)?;
    let abs = root.join(&relative);
    if !git_is_work_tree(&root) {
        return Err("Not a git repository".into());
    }
    let prefix = repo_prefix(&root);
    let index_spec = format!(":{prefix}{relative}");
    let (original, current) = if staged {
        let head_spec = format!("HEAD:{prefix}{relative}");
        (git_blob(&root, &head_spec), git_blob(&root, &index_spec))
    } else {
        (git_blob(&root, &index_spec), worktree_side(&abs))
    };
    let status = match (original.exists(), current.exists()) {
        (false, true) if !staged => "untracked",
        (before, after) => change_status(before, after),
    };
    Ok(text_diff(
        path_to_js(&abs),
        relative,
        status,
        original,
        current,
    ))
}

/// The files a commit changed, against its first parent (or nothing).
pub fn commit_files(cwd: &Path, sha: &str) -> Result<Vec<ChangedFile>, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitCommitFiles,
            json!({"cwd":cwd,"sha":sha}),
        );
    }
    let root = expand_home(cwd);
    if !git_is_work_tree(&root) {
        return Err("Not a git repository".into());
    }
    let sha = peel_commit(&root, sha)?;
    let text = git(&root)
        .args([
            "diff-tree",
            "-z",
            "--no-commit-id",
            "-r",
            "--root",
            "--no-renames",
            "--relative",
            "--raw",
            "--numstat",
            &sha,
        ])
        .text()
        .unwrap_or_default();
    let mut out: Vec<ChangedFile> = parse_tree_changes(&text)
        .into_iter()
        .map(|change| {
            let relative = path_to_js(Path::new(&change.path));
            ChangedFile {
                path: path_to_js(&root.join(&relative)),
                relative,
                status: change.status.into(),
                additions: change.additions.unwrap_or(0),
                deletions: change.deletions.unwrap_or(0),
                staged: false,
                unstaged: false,
            }
        })
        .collect();
    out.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(out)
}

/// One file in a commit against its first parent.
pub fn commit_file_diff(cwd: &Path, sha: &str, relative: &str) -> Result<FileDiff, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitCommitFileDiff,
            json!({"cwd":cwd,"sha":sha,"relative":relative}),
        );
    }
    let root = expand_home(cwd);
    let relative = resolve_repo_path(&root, relative)?;
    if !git_is_work_tree(&root) {
        return Err("Not a git repository".into());
    }
    let sha = peel_commit(&root, sha)?;
    let prefix = repo_prefix(&root);
    let parent = git(&root)
        .args(["rev-parse", "--verify", &format!("{sha}^")])
        .value();
    let original = parent.map_or(Side::Missing, |parent| {
        git_blob(&root, &format!("{parent}:{prefix}{relative}"))
    });
    let current = git_blob(&root, &format!("{sha}:{prefix}{relative}"));
    let status = change_status(original.exists(), current.exists());
    Ok(text_diff(
        path_to_js(&root.join(&relative)),
        relative,
        status,
        original,
        current,
    ))
}

/// Writes `contents` as the file's index entry, keeping its mode: stages a
/// single hunk without touching the working tree.
pub fn stage_contents(cwd: &Path, relative: &str, contents: &[u8]) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        let contents = std::str::from_utf8(contents).map_err(|_| "File is not valid UTF-8.")?;
        return remote_workspace::command(
            remote_workspace::Command::GitStageContents,
            json!({"cwd":cwd,"relative":relative,"contents":contents}),
        );
    }
    let root = expand_home(cwd);
    let relative = resolve_repo_path(&root, relative)?;
    if contents.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err("File too large".into());
    }
    let hash = hash_object(&root, &relative, contents)?;
    let mode = index_mode(&root, &relative).unwrap_or_else(|| "100644".into());
    run(git(&root).args([
        "update-index",
        "--add",
        "--cacheinfo",
        &mode,
        &hash,
        &relative,
    ]))
}

/// One side of a file diff, read no further than the diff can show.
enum Side {
    Missing,
    Bytes(Vec<u8>),
    /// Past `MAX_TEXT_FILE_BYTES`; only its start was read.
    TooLarge {
        binary: bool,
    },
}
impl Side {
    fn exists(&self) -> bool {
        !matches!(self, Self::Missing)
    }
    fn binary(&self) -> bool {
        match self {
            Self::Missing => false,
            Self::Bytes(bytes) => bytes.contains(&0),
            Self::TooLarge { binary } => *binary,
        }
    }
    fn text(self) -> String {
        match self {
            Self::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Self::Missing | Self::TooLarge { .. } => String::new(),
        }
    }
}

/// The working-tree side. A symlink is its target path, as the index
/// stores it, never the contents it points at.
fn worktree_side(abs: &Path) -> Side {
    let Ok(meta) = abs.symlink_metadata() else {
        return Side::Missing;
    };
    if meta.is_symlink() {
        return std::fs::read_link(abs).map_or(Side::Missing, |target| {
            Side::Bytes(link_target_bytes(&target))
        });
    }
    if !meta.is_file() {
        return Side::Missing;
    }
    if meta.len() > MAX_TEXT_FILE_BYTES {
        // git's own test: a NUL among the first 8000 bytes.
        let mut start = Vec::new();
        let binary = std::fs::File::open(abs)
            .and_then(|file| file.take(8000).read_to_end(&mut start))
            .is_ok_and(|_| start.contains(&0));
        counted(start.len());
        return Side::TooLarge { binary };
    }
    let bytes = std::fs::read(abs).unwrap_or_default();
    counted(bytes.len());
    Side::Bytes(bytes)
}

#[cfg(test)]
thread_local! {
    static READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn counted(_bytes: usize) {
    #[cfg(test)]
    READ.with(|read| read.set(read.get() + _bytes));
}

/// Bytes this thread's diffs have read from files and blobs.
#[cfg(test)]
pub(super) fn read() -> usize {
    READ.with(std::cell::Cell::get)
}

#[cfg(unix)]
fn link_target_bytes(target: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    target.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn link_target_bytes(target: &Path) -> Vec<u8> {
    path_to_js(target).into_bytes()
}

fn text_diff(
    path: String,
    relative: String,
    status: &str,
    original: Side,
    current: Side,
) -> FileDiff {
    let binary = original.binary() || current.binary();
    let too_large =
        matches!(original, Side::TooLarge { .. }) || matches!(current, Side::TooLarge { .. });
    let (original, current) = if binary || too_large {
        (String::new(), String::new())
    } else {
        (original.text(), current.text())
    };
    FileDiff {
        path,
        relative,
        status: status.into(),
        original,
        current,
        binary,
        too_large,
    }
}
fn git_blob(root: &Path, spec: &str) -> Side {
    let output = git(root)
        .args(["cat-file", "-p", spec])
        .stdout(Keep::Head(MAX_TEXT_FILE_BYTES as usize))
        .stderr(Keep::Nothing)
        .output();
    if let Ok(output) = &output {
        counted(output.stdout.len());
    }
    match output {
        Ok(output) if output.truncated => Side::TooLarge {
            binary: output.stdout.contains(&0),
        },
        Ok(output) if output.status.success() => Side::Bytes(output.stdout),
        _ => Side::Missing,
    }
}
fn peel_commit(root: &Path, spec: &str) -> Result<String, String> {
    let spec = spec.trim();
    if spec.len() < 4 || spec.len() > 40 || !spec.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid commit".into());
    }
    git(root)
        .args(["rev-parse", "--verify", &format!("{spec}^{{commit}}")])
        .value()
        .ok_or_else(|| "Unknown commit".into())
}
fn index_mode(root: &Path, relative: &str) -> Option<String> {
    let out = git(root)
        .args(["ls-files", "--stage", "--", relative])
        .text()?;
    let mode = out.lines().next()?.split_whitespace().next()?;
    (mode.len() == 6 && mode.bytes().all(|b| b.is_ascii_digit())).then(|| mode.to_string())
}
fn hash_object(root: &Path, relative: &str, contents: &[u8]) -> Result<String, String> {
    let output = git(root)
        .args(["hash-object", "-w", "--path", relative, "--stdin"])
        .input(contents)
        .checked()?;
    let hash = String::from_utf8_lossy(&output).trim().to_string();
    if hash.len() != 40 && hash.len() != 64 {
        return Err("git hash-object returned an invalid hash".into());
    }
    Ok(hash)
}
