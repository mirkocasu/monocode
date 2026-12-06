//! The working-tree and commit reads behind the unified review, and partial
//! staging.
use super::*;
use crate::util::limits::MAX_TEXT_FILE_BYTES;
use crate::util::run::Keep;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, io::Read, path::Path, sync::Arc};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    pub relative: String,
    pub status: String,
    /// Shared with the review's diff lines, which are ranges of it.
    pub original: Arc<str>,
    pub current: Arc<str>,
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
    Ok(list_changes(&expand_home(cwd))?.unwrap_or_default())
}

/// Revalidate the review's file list without computing every file's line
/// counts or querying remotes. Loaded diffs supply their own exact counts.
pub fn review_index(cwd: &Path, previous: Option<&DiffIndex>) -> Result<DiffIndex, String> {
    if remote_workspace::is_remote(cwd) {
        return diff_files(cwd);
    }
    let root = expand_home(cwd);
    let mut index = read_status(&root)?.ok_or_else(|| "Could not read Git status".to_string())?;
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
        return remote_versions(cwd, snapshot, remote_workspace::run_remote_command);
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

/// The most sides one fingerprint request names; the host refuses more
/// (MAX_FINGERPRINTS in host/workspace-commands.ts).
const FINGERPRINTS_PER_CALL: usize = 500;

/// The host exposes no index object IDs. It fingerprints each side's bounded
/// diff contents instead, so equal line counts cannot hide an external host
/// edit. A host that predates the batched request is asked once per side.
fn remote_versions(
    cwd: &Path,
    snapshot: &DiffIndex,
    run: impl Fn(remote_workspace::Command, Value) -> Result<Value, String>,
) -> Result<HashMap<String, FileDiffVersion>, String> {
    let sides: Vec<(bool, &str)> = snapshot
        .files
        .iter()
        .flat_map(|file| {
            [(true, file.staged), (false, file.unstaged)]
                .into_iter()
                .filter(|(_, changed)| *changed)
                .map(|(staged, _)| (staged, file.relative.as_str()))
        })
        .collect();
    let mut fingerprints = Vec::with_capacity(sides.len());
    for chunk in sides.chunks(FINGERPRINTS_PER_CALL) {
        let files: Vec<Value> = chunk
            .iter()
            .map(|(staged, relative)| json!({"relative":relative,"staged":staged}))
            .collect();
        match run(
            remote_workspace::Command::GitDiffFingerprints,
            json!({"cwd":cwd,"files":files}),
        ) {
            Ok(reply) => {
                let reply: Vec<String> = serde_json::from_value(reply)
                    .map_err(|error| format!("Invalid remote workspace response: {error}"))?;
                if reply.len() != chunk.len() {
                    return Err("Invalid remote workspace response".into());
                }
                fingerprints.extend(reply);
            }
            Err(error) if remote_workspace::host_outdated(&error) => {
                fingerprints = sides
                    .iter()
                    .map(|&(staged, relative)| side_fingerprint(cwd, relative, staged, &run))
                    .collect::<Result<_, _>>()?;
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(sides
        .into_iter()
        .zip(fingerprints)
        .map(|((staged, relative), index)| {
            (
                diff_id(staged, relative),
                FileDiffVersion {
                    index,
                    head: snapshot.head.clone(),
                    disk: None,
                },
            )
        })
        .collect())
}

fn side_fingerprint(
    cwd: &Path,
    relative: &str,
    staged: bool,
    run: &impl Fn(remote_workspace::Command, Value) -> Result<Value, String>,
) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let diff = run(
        remote_workspace::Command::GitFileDiff,
        json!({"cwd":cwd,"relative":relative,"staged":staged}),
    )?;
    let diff: FileDiff = serde_json::from_value(diff)
        .map_err(|error| format!("Invalid remote workspace response: {error}"))?;
    let bytes = serde_json::to_vec(&diff).map_err(|error| error.to_string())?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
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
    fn text(self) -> Arc<str> {
        match self {
            Self::Bytes(bytes) => String::from_utf8_lossy(&bytes).as_ref().into(),
            Self::Missing | Self::TooLarge { .. } => Arc::default(),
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
        (Arc::default(), Arc::default())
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

#[cfg(test)]
mod remote_tests {
    use super::*;
    use std::cell::RefCell;

    fn changed(relative: &str, staged: bool, unstaged: bool) -> ChangedFile {
        ChangedFile {
            path: format!("remote://linux/code/{relative}"),
            relative: relative.into(),
            status: "modified".into(),
            additions: 1,
            deletions: 0,
            staged,
            unstaged,
        }
    }

    fn snapshot() -> DiffIndex {
        DiffIndex {
            head: Some("abc".into()),
            files: vec![
                changed("a.txt", true, true),
                changed("b.txt", false, true),
                changed("c.txt", true, false),
            ],
            ..Default::default()
        }
    }

    /// Runs commands against a fake host that answers with `host` and
    /// records each request it gets.
    fn versions_from(
        snapshot: &DiffIndex,
        host: impl Fn(&Value) -> Result<Value, String>,
    ) -> (Result<HashMap<String, FileDiffVersion>, String>, Vec<Value>) {
        let requests = RefCell::new(Vec::new());
        let versions = remote_versions(
            Path::new("remote://linux/code"),
            snapshot,
            |command, args| {
                remote_workspace::run_with(command, args, |environment, params| {
                    assert_eq!(environment, "linux");
                    requests.borrow_mut().push(params.clone());
                    host(&params)
                })
            },
        );
        (versions, requests.into_inner())
    }

    #[test]
    fn a_settle_fingerprints_every_changed_side_in_one_host_request() {
        let (versions, requests) = versions_from(&snapshot(), |_| {
            Ok(json!(["a-staged", "a-unstaged", "b-unstaged", "c-staged"]))
        });
        assert_eq!(
            requests,
            vec![
                json!({"command":"git_diff_fingerprints","args":{"cwd":"/code","files":[
                    {"relative":"a.txt","staged":true},
                    {"relative":"a.txt","staged":false},
                    {"relative":"b.txt","staged":false},
                    {"relative":"c.txt","staged":true},
                ]}})
            ]
        );
        let versions = versions.unwrap();
        assert_eq!(versions.len(), 4);
        for (id, fingerprint) in [
            ("staged:a.txt", "a-staged"),
            ("unstaged:a.txt", "a-unstaged"),
            ("unstaged:b.txt", "b-unstaged"),
            ("staged:c.txt", "c-staged"),
        ] {
            assert_eq!(
                versions[id],
                FileDiffVersion {
                    index: fingerprint.into(),
                    head: Some("abc".into()),
                    disk: None,
                },
                "{id}"
            );
        }
    }

    #[test]
    fn a_clean_checkout_asks_the_host_nothing() {
        let (versions, requests) =
            versions_from(&DiffIndex::default(), |_| panic!("no request expected"));
        assert!(versions.unwrap().is_empty());
        assert!(requests.is_empty());
    }

    #[test]
    fn an_older_host_is_asked_for_each_side_and_keeps_the_old_fingerprints() {
        let diff = |relative: &str, staged: bool| {
            json!({"path":relative,"relative":relative,"status":"modified",
                "original":"old\n","current":if staged { "staged\n" } else { "edited\n" },
                "binary":false,"tooLarge":false})
        };
        let (versions, requests) = versions_from(&snapshot(), |params| {
            match params["command"].as_str().unwrap() {
                "git_diff_fingerprints" => {
                    Err("Host rejected request: Unsupported workspace command".into())
                }
                "git_file_diff" => {
                    let args = &params["args"];
                    Ok(diff(
                        args["relative"].as_str().unwrap(),
                        args["staged"].as_bool().unwrap(),
                    ))
                }
                other => panic!("unexpected {other}"),
            }
        });
        let commands: Vec<_> = requests
            .iter()
            .map(|r| r["command"].as_str().unwrap())
            .collect();
        assert_eq!(
            commands,
            [
                "git_diff_fingerprints",
                "git_file_diff",
                "git_file_diff",
                "git_file_diff",
                "git_file_diff"
            ]
        );
        let versions = versions.unwrap();
        assert_eq!(versions.len(), 4);
        let expected = |relative: &str, staged: bool| {
            use sha2::{Digest, Sha256};
            let qualified = remote_workspace::Command::GitFileDiff.qualify(
                "linux",
                "/code",
                diff(relative, staged),
            );
            let diff: FileDiff = serde_json::from_value(qualified).unwrap();
            format!("{:x}", Sha256::digest(serde_json::to_vec(&diff).unwrap()))
        };
        assert_eq!(versions["staged:a.txt"].index, expected("a.txt", true));
        assert_eq!(versions["unstaged:a.txt"].index, expected("a.txt", false));
        assert_ne!(
            versions["staged:a.txt"].index,
            versions["unstaged:a.txt"].index
        );
        assert_eq!(versions["staged:c.txt"].head.as_deref(), Some("abc"));
    }

    #[test]
    fn other_host_failures_do_not_fall_back_to_one_request_per_side() {
        let (versions, requests) = versions_from(&snapshot(), |_| Err("Host disconnected".into()));
        assert_eq!(versions.unwrap_err(), "Host disconnected");
        assert_eq!(requests.len(), 1);
        let (versions, _) = versions_from(&snapshot(), |_| Ok(json!(["only-one"])));
        assert!(versions.is_err(), "a reply must name every side");
    }
}
