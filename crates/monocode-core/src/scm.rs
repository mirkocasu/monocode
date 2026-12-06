//! Source control for the Changes and History panes. Synchronous: callers run
//! these on a background executor.
mod open_pr;
mod review;
pub(crate) mod text;

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use crate::files::remote as remote_workspace;
use crate::util::env::expand_home;
use crate::util::git::{git, Git};
use crate::util::paths::path_to_js;
use crate::util::run::{Failure, Output};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Read-only single-ref / config queries must release their worker when Git
/// stalls on a folder-access prompt or a slow filesystem.
const METADATA_DEADLINE: Duration = Duration::from_secs(5);
/// Read-only tree/status/diff queries get a wider bound for large repos and
/// LFS filters, but still never hang a worker forever.
const QUERY_DEADLINE: Duration = Duration::from_secs(30);

pub use open_pr::{
    compose_pr_body, open_pull_request, parse_pr_command, pr_command_text, prepare_pull_request,
    OpenedPr, PrCommand, PrDraft, PrPlan, PrRequest, PrTools, SystemPrTools,
};
pub use review::{
    commit_file_diff, commit_files, diff_files, diff_id, file_diff, file_diff_versions,
    parse_diff_id, review_index, stage_contents, FileDiff, FileDiffVersion,
};
pub use text::{commit_message_prompt, parse_commit_message, parse_pr_content, pr_content_prompt};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffStats {
    pub files: i64,
    pub additions: i64,
    pub deletions: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFile {
    pub path: String,
    pub relative: String,
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
    pub staged: bool,
    pub unstaged: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffIndex {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub files: Vec<ChangedFile>,
    pub additions: i64,
    pub deletions: i64,
    pub remote: Option<String>,
    pub upstream: Option<String>,
    pub default_branch: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    pub ahead_of_default: i64,
    pub head_pushed: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRef {
    pub name: String,
    /// `"local"`, `"remote"`, or `"tag"`.
    pub kind: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryCommit {
    pub sha: String,
    pub short_sha: String,
    pub parents: Vec<String>,
    pub author: String,
    pub timestamp: i64,
    pub subject: String,
    pub refs: Vec<HistoryRef>,
    pub head: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct History {
    pub head: Option<String>,
    pub commits: Vec<HistoryCommit>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StagedContext {
    pub branch: Option<String>,
    pub summary: String,
    pub patch: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RangeContext {
    pub base: String,
    pub head: String,
    pub commit_summary: String,
    pub diff_summary: String,
    pub diff_patch: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Pr {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: String,
}

const HISTORY_DEFAULT: u32 = 200;
const HISTORY_MAX: u32 = 500;
const MAX_UNTRACKED_BYTES: u64 = 1024 * 1024;

/// Uncommitted line counts: staged + unstaged vs HEAD, plus untracked
/// (gitignore-aware) files counted as additions.
pub fn diff_stats(cwd: &Path) -> Result<DiffStats, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitDiffStats,
            json!({"cwd":cwd}),
        );
    }
    diff_stats_for(&expand_home(cwd))
}

/// Changed files under `cwd` (paths relative to it), with per-file line counts,
/// status, and branch/upstream synchronization metadata.
pub fn diff_index(cwd: &Path) -> Result<DiffIndex, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitDiffIndex,
            json!({"cwd":cwd}),
        );
    }
    let root = expand_home(cwd);
    let Some(mut index) = list_changes(&root)? else {
        return Ok(DiffIndex::default());
    };
    sync_for(&root).apply(&mut index);
    Ok(index)
}

/// [`diff_index`] for a caller that keeps its last one: the upstream and
/// remote reads run again only when `refs_moved` says HEAD or a ref may have
/// changed, or when HEAD or the branch differ from `previous`. Otherwise
/// they are carried over from `previous`, so a settle after a worktree edit
/// costs what [`diff_files`] does.
pub fn refresh_index(
    cwd: &Path,
    previous: Option<&DiffIndex>,
    refs_moved: bool,
) -> Result<DiffIndex, String> {
    let Some(previous) = previous.filter(|_| !refs_moved) else {
        return diff_index(cwd);
    };
    let mut index = diff_files(cwd)?;
    if (&index.branch, &index.head) != (&previous.branch, &previous.head) {
        if remote_workspace::is_remote(cwd) {
            return diff_index(cwd);
        }
        sync_for(&expand_home(cwd)).apply(&mut index);
    } else {
        Sync::of(previous).apply(&mut index);
    }
    Ok(index)
}

/// Recent commits for the Graph view: HEAD, upstream, and the default branch.
/// Newest first, with parent SHAs for the graph.
pub fn history(cwd: &Path, limit: Option<u32>) -> Result<History, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitHistory,
            json!({"cwd":cwd,"limit":limit}),
        );
    }
    history_for(&expand_home(cwd), limit)
}

/// Stage a changed file or folder (`git add`).
pub fn stage_file(cwd: &Path, relative: &str) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitStageFile,
            json!({"cwd":cwd,"relative":relative}),
        );
    }
    let root = expand_home(cwd);
    let relative = resolve_repo_path(&root, relative)?;
    run(git(&root).args(["add", "--", &relative]))
}

/// Unstage a file or folder (`git restore --staged`).
pub fn unstage_file(cwd: &Path, relative: &str) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitUnstageFile,
            json!({"cwd":cwd,"relative":relative}),
        );
    }
    let root = expand_home(cwd);
    let relative = resolve_repo_path(&root, relative)?;
    run(git(&root).args(["restore", "--staged", "--", &relative]))
}

/// Discard unstaged changes so the file matches the index (or delete if untracked).
pub fn discard_file(cwd: &Path, relative: &str) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitDiscardFile,
            json!({"cwd":cwd,"relative":relative}),
        );
    }
    discard_file_for(&expand_home(cwd), relative)
}

pub fn stage_all(cwd: &Path) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitStageAll,
            json!({"cwd":cwd}),
        );
    }
    run(git(&expand_home(cwd)).args(["add", "-A", "--", "."]))
}

pub fn unstage_all(cwd: &Path) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitUnstageAll,
            json!({"cwd":cwd}),
        );
    }
    run(git(&expand_home(cwd)).args(["restore", "--staged", "--", "."]))
}

/// Discard every unstaged change (restore tracked files; delete untracked).
pub fn discard_all(cwd: &Path) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitDiscardAll,
            json!({"cwd":cwd}),
        );
    }
    let root = expand_home(cwd);
    let Some(status) = read_status(&root)? else {
        return Ok(());
    };
    let mut tracked = Vec::new();
    for file in status.files.into_iter().filter(|file| file.unstaged) {
        if file.status == "untracked" {
            discard_untracked(&root, &resolve_repo_path(&root, &file.relative)?)?;
        } else {
            tracked.extend_from_slice(file.relative.as_bytes());
            tracked.push(0);
        }
    }
    if tracked.is_empty() {
        return Ok(());
    }
    run(git(&root)
        .args([
            "restore",
            "--worktree",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ])
        .input(tracked))
}

/// Create a commit from the current index, or rewrite HEAD with it when `amend` is set.
pub fn commit(cwd: &Path, message: &str, amend: bool) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitCommit,
            json!({"cwd":cwd,"message":message,"amend":amend}),
        );
    }
    let extra: &[&str] = if amend { &["--amend"] } else { &[] };
    commit_args(&expand_home(cwd), message, extra)
}

/// Full message (subject and body) of the commit at HEAD.
pub fn head_message(cwd: &Path) -> Result<String, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitHeadMessage,
            json!({"cwd":cwd}),
        );
    }
    git(&expand_home(cwd))
        .args(["log", "-1", "--pretty=%B"])
        .deadline(QUERY_DEADLINE)
        .value()
        .ok_or_else(|| "No commits yet".to_string())
}

/// Push the current branch to its upstream, or set upstream on first push.
pub fn push(cwd: &Path) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(remote_workspace::Command::GitPush, json!({"cwd":cwd}));
    }
    push_for(&expand_home(cwd))
}

/// Fast-forward the current branch from its upstream.
pub fn pull(cwd: &Path) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(remote_workspace::Command::GitPull, json!({"cwd":cwd}));
    }
    run(with_helpers(&expand_home(cwd)).args(["pull", "--ff-only"]))
}

/// Pull incoming commits, then push local commits.
pub fn sync(cwd: &Path) -> Result<(), String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(remote_workspace::Command::GitSync, json!({"cwd":cwd}));
    }
    let root = expand_home(cwd);
    if git_has_upstream(&root)? {
        run(with_helpers(&root).args(["pull", "--no-edit", "--ff"])).map_err(with_signing_hint)?;
        return run(with_helpers(&root).arg("push"));
    }
    push_for(&root)
}

/// Staged diff (or unstaged vs HEAD if nothing is staged) for commit text generation.
pub fn staged_context(cwd: &Path) -> Result<StagedContext, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitStagedContext,
            json!({"cwd":cwd}),
        );
    }
    let root = expand_home(cwd);
    let root = root.as_path();
    let summary_text = |args: &[&str]| prompt_text(git(root).args(args), text::STAGED_FILES_UNITS);
    let patch_text = |args: &[&str]| prompt_text(git(root).args(args), text::PATCH_UNITS);
    let mut summary = summary_text(&["diff", "--cached", "--stat", "--", "."]).unwrap_or_default();
    let mut patch =
        patch_text(&["diff", "--cached", "--no-ext-diff", "--", "."]).unwrap_or_default();

    if summary.trim().is_empty() && patch.trim().is_empty() {
        summary = summary_text(&["diff", "HEAD", "--stat", "--", "."]).unwrap_or_default();
        patch = patch_text(&["diff", "HEAD", "--no-ext-diff", "--", "."]).unwrap_or_default();
        if let Some(untracked) = summary_text(&["ls-files", "--others", "--exclude-standard"]) {
            let names = untracked.trim();
            if !names.is_empty() {
                if !summary.trim().is_empty() {
                    summary.push('\n');
                }
                summary.push_str("Untracked files:\n");
                summary.push_str(names);
            }
        }
    }

    if summary.trim().is_empty() && patch.trim().is_empty() {
        return Err("No changes to summarize".into());
    }

    Ok(StagedContext {
        branch: git_branch(root),
        summary,
        patch,
    })
}

/// Commits and diff between the default branch and HEAD, for PR text generation.
pub fn range_context(cwd: &Path) -> Result<RangeContext, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitRangeContext,
            json!({"cwd":cwd}),
        );
    }
    let root = expand_home(cwd);
    let root = root.as_path();
    let head = git_branch(root).ok_or_else(|| "Not on a branch".to_string())?;
    let remote = preferred_remote(&git_remote_names(root));
    let default_branch = git_default_branch(root, remote.as_deref())
        .ok_or_else(|| "Could not resolve the default branch".to_string())?;
    let base_ref = match &remote {
        Some(remote)
            if git_ref_exists(root, &format!("refs/remotes/{remote}/{default_branch}")) =>
        {
            format!("{remote}/{default_branch}")
        }
        _ => default_branch.clone(),
    };
    let spec = format!("{base_ref}...HEAD");
    let read = |args: &[&str], units| prompt_text(git(root).args(args), units).unwrap_or_default();
    let commit_summary = read(
        &["log", "--format=%s", &format!("{base_ref}..HEAD")],
        text::RANGE_SECTION_UNITS,
    );
    let diff_summary = read(&["diff", "--stat", &spec], text::RANGE_SECTION_UNITS);
    let diff_patch = read(&["diff", "--no-ext-diff", &spec], text::PATCH_UNITS);
    if commit_summary.trim().is_empty() && diff_patch.trim().is_empty() {
        return Err("No commits to include in a pull request".into());
    }
    Ok(RangeContext {
        base: default_branch,
        head,
        commit_summary,
        diff_summary,
        diff_patch,
    })
}

/// As much of git's output as a prompt section of `units` keeps, and enough
/// past it for the section to show it was cut: a lockfile rewrite or a
/// long branch is not read whole only to be cut.
fn prompt_text(git: Git<'_>, units: usize) -> Option<String> {
    let output = git
        .stdout(crate::util::run::Keep::Head(text::bytes_for_units(units)))
        .output()
        .ok()?;
    (output.truncated || output.status.success())
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Latest pull request for the current branch, if `gh` can see one.
pub fn pr_status(cwd: &Path) -> Result<Option<Pr>, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitPrStatus,
            json!({"cwd":cwd}),
        );
    }
    Ok(pr_status_for(&expand_home(cwd)))
}

/// The working copy's GitHub `owner/name`, via `gh`.
pub fn github_repo(cwd: &Path) -> Result<String, String> {
    if remote_workspace::is_remote(cwd) {
        return Err("GitHub repository lookup is local only".into());
    }
    github_repo_for(&expand_home(cwd))
}

/// An issue or pull request offered by the session link picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubWorkItem {
    pub item: crate::session_groups::WorkItem,
    pub title: String,
    /// "open", "closed", "merged" or "draft".
    pub state: String,
}

/// `repo`'s issues and pull requests for `query`: recently updated open ones
/// when empty, the item with that number for `123` or `#123`, otherwise a
/// GitHub search. A number with no item is an empty list, not an error.
pub fn github_work_items(
    cwd: &Path,
    repo: &str,
    query: &str,
) -> Result<Vec<GithubWorkItem>, String> {
    if remote_workspace::is_remote(cwd) {
        return Err("GitHub lookup is local only".into());
    }
    let root = expand_home(cwd);
    let (owner, name) = split_github_repo(repo)?;
    let query = query.trim();
    let number = query
        .strip_prefix('#')
        .unwrap_or(query)
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0);
    const FIELDS: &str = "fragment P on PullRequest{number title state isDraft updatedAt} \
                          fragment I on Issue{number title state updatedAt}";
    let mut args = vec![
        "api".to_string(),
        "graphql".into(),
        "-f".into(),
        format!("owner={owner}"),
        "-f".into(),
        format!("name={name}"),
    ];
    let graphql = if let Some(number) = number {
        args.extend(["-F".into(), format!("number={number}")]);
        "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){\
         issueOrPullRequest(number:$number){__typename ...P ...I}}}"
    } else if query.is_empty() {
        "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){\
         pullRequests(first:30,states:OPEN,orderBy:{field:UPDATED_AT,direction:DESC}){nodes{__typename ...P}} \
         issues(first:30,states:OPEN,orderBy:{field:UPDATED_AT,direction:DESC}){nodes{__typename ...I}}}}"
    } else {
        args.extend([
            "-f".into(),
            format!("search=repo:{owner}/{name} sort:updated-desc {query}"),
        ]);
        "query($search:String!){search(query:$search,type:ISSUE,first:30){nodes{__typename ...P ...I}}}"
    };
    args.extend(["-f".into(), format!("query={graphql} {FIELDS}")]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let json = match gh_run(&root, &args) {
        Ok(json) => json,
        // GraphQL reports a missing number as an error alongside null data.
        Err(error) if number.is_some() && error.contains("Could not resolve") => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let value: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    Ok(parse_github_work_items(&value, &format!("{owner}/{name}")))
}

fn parse_github_work_items(value: &serde_json::Value, repo: &str) -> Vec<GithubWorkItem> {
    let data = &value["data"];
    let repository = &data["repository"];
    let mut nodes: Vec<&serde_json::Value> = Vec::new();
    for list in [
        &repository["pullRequests"]["nodes"],
        &repository["issues"]["nodes"],
        &data["search"]["nodes"],
    ] {
        nodes.extend(list.as_array().into_iter().flatten());
    }
    if repository["issueOrPullRequest"].is_object() {
        nodes.push(&repository["issueOrPullRequest"]);
    }
    let mut items: Vec<(&str, GithubWorkItem)> = nodes
        .into_iter()
        .filter_map(|node| {
            let kind = match node["__typename"].as_str()? {
                "PullRequest" => "pr",
                "Issue" => "issue",
                _ => return None,
            };
            let number = node["number"].as_u64().filter(|&n| n > 0)?;
            let state = node["state"].as_str().unwrap_or("OPEN").to_lowercase();
            let state = if state == "open" && node["isDraft"].as_bool() == Some(true) {
                "draft".into()
            } else {
                state
            };
            let url = format!(
                "https://github.com/{repo}/{}/{number}",
                if kind == "pr" { "pull" } else { "issues" }
            );
            Some((
                node["updatedAt"].as_str().unwrap_or(""),
                GithubWorkItem {
                    item: crate::session_groups::WorkItem {
                        kind: kind.into(),
                        repo: repo.into(),
                        number,
                        url,
                    },
                    title: node["title"].as_str().unwrap_or("").into(),
                    state,
                },
            ))
        })
        .collect();
    // RFC 3339 timestamps in UTC sort as text.
    items.sort_by(|a, b| b.0.cmp(a.0));
    items.into_iter().map(|(_, item)| item).collect()
}

/// Create a GitHub pull request with `gh` and return its URL.
pub fn pr_create(
    cwd: &Path,
    title: &str,
    body: &str,
    base: &str,
    head: &str,
) -> Result<String, String> {
    if remote_workspace::is_remote(cwd) {
        return remote_workspace::command(
            remote_workspace::Command::GitPrCreate,
            json!({"cwd":cwd,"title":title,"body":body,"base":base,"head":head}),
        );
    }
    let root = expand_home(cwd);
    let title = title.trim();
    if title.is_empty() {
        return Err("Pull request title cannot be empty".into());
    }
    let body_path = crate::util::fsx::private_temp("monocode-pr.md", body.trim().as_bytes())
        .map_err(|e| e.to_string())?;
    let result = gh_run(
        &root,
        &[
            "pr",
            "create",
            "--title",
            title,
            "--body-file",
            &body_path.to_string_lossy(),
            "--base",
            base.trim(),
            "--head",
            head.trim(),
        ],
    );
    drop(body_path);
    result.and_then(|output| pr_url_from_output(&output))
}

/// `gh pr create` prints the new pull request's URL last.
fn pr_url_from_output(output: &str) -> Result<String, String> {
    output
        .lines()
        .rev()
        .find(|line| line.starts_with("http://") || line.starts_with("https://"))
        .map(|line| line.trim().to_string())
        .ok_or_else(|| {
            if output.trim().is_empty() {
                "gh returned no pull request URL".into()
            } else {
                output.to_string()
            }
        })
}

fn diff_stats_for(root: &Path) -> Result<DiffStats, String> {
    if !git_work_tree(root)? {
        return Ok(DiffStats::default());
    }
    let mut files = numstat(root, true)?;
    let bytes = git(root)
        .args(["ls-files", "-o", "--exclude-standard", "-z", "--", "."])
        .deadline(QUERY_DEADLINE)
        .checked()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = LineCounter::new();
    for rel in text.split('\0').filter(|rel| !rel.is_empty()) {
        let counts = files.entry(path_to_js(Path::new(rel))).or_default();
        if counts.additions == 0 {
            counts.additions = lines.count(&root.join(rel));
        }
    }
    Ok(DiffStats {
        files: files.len() as i64,
        additions: files.values().map(|counts| counts.additions).sum(),
        deletions: files.values().map(|counts| counts.deletions).sum(),
    })
}

#[derive(Clone, Copy, Default)]
struct Counts {
    additions: i64,
    deletions: i64,
}

/// The files that changed under `root`, with their line counts, branch and
/// HEAD, but none of the upstream and remote reads; `Ok(None)` outside a
/// repository, `Err` when git itself fails.
fn list_changes(root: &Path) -> Result<Option<DiffIndex>, String> {
    let Some(mut index) = read_status(root)? else {
        return Ok(None);
    };
    let mut counts = numstat(root, index.head.is_some())?;
    let mut lines = LineCounter::new();
    for file in &mut index.files {
        let found = counts.remove(&file.relative).unwrap_or_default();
        file.additions = found.additions;
        file.deletions = found.deletions;
        if file.status == "untracked" && file.additions == 0 {
            file.additions = lines.count(&root.join(&file.relative));
        }
    }
    for (relative, found) in counts {
        let abs = root.join(&relative);
        index.files.push(ChangedFile {
            path: path_to_js(&abs),
            status: if abs.exists() { "modified" } else { "deleted" }.into(),
            relative,
            additions: found.additions,
            deletions: found.deletions,
            staged: false,
            // A tracked change seen in numstat without a status flag still needs
            // a section, or it is counted but never shown.
            unstaged: true,
        });
    }
    index.files.sort_by(|a, b| a.relative.cmp(&b.relative));
    index.additions = index.files.iter().map(|file| file.additions).sum();
    index.deletions = index.files.iter().map(|file| file.deletions).sum();
    Ok(Some(index))
}

/// One `git status`: the changed files under `root`, what each change did and
/// whether it is staged, plus the branch and HEAD; no line counts.
/// Returns `Ok(None)` outside a work tree and `Err` on real Git failures.
fn read_status(root: &Path) -> Result<Option<DiffIndex>, String> {
    let output = git(root)
        .args([
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--no-ahead-behind",
            "--untracked-files=all",
            "--no-renames",
            "--",
            ".",
        ])
        .deadline(QUERY_DEADLINE)
        .output()
        .map_err(|failure| match failure {
            Failure::Start(error) => format!("Could not run Git: {error}"),
            failure => format!("git status failed: {failure}"),
        })?;
    if !output.status.success() {
        if matches!(git_work_tree(root), Ok(false)) {
            return Ok(None);
        }
        let complaint = output.complaint();
        return Err(if complaint.is_empty() {
            "git status failed".to_string()
        } else {
            complaint
        });
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let prefix = repo_prefix(root);
    let (branch, entries) = parse_status(&text);
    let files = entries
        .into_iter()
        .filter_map(|entry| {
            let relative = path_to_js(Path::new(entry.path.strip_prefix(prefix.as_str())?));
            Some(ChangedFile {
                path: path_to_js(&root.join(&relative)),
                relative,
                status: entry.status.into(),
                additions: 0,
                deletions: 0,
                staged: entry.staged,
                // A tracked entry missing both flags still needs a section.
                unstaged: entry.unstaged || !entry.staged,
            })
        })
        .collect();
    let detached = branch.head.is_none() && branch.oid.is_some();
    Ok(Some(DiffIndex {
        branch: branch.head.or_else(|| {
            detached
                .then(|| {
                    git(root)
                        .args(["rev-parse", "--short", "HEAD"])
                        .deadline(METADATA_DEADLINE)
                        .value()
                })
                .flatten()
        }),
        head: branch.oid,
        files,
        ..Default::default()
    }))
}

/// Where `root` sits in its checkout, as status paths begin: empty at the top.
fn repo_prefix(root: &Path) -> String {
    if root.join(".git").exists() {
        return String::new();
    }
    git(root)
        .args(["rev-parse", "--show-prefix"])
        .deadline(METADATA_DEADLINE)
        .text()
        .map(|text| text.strip_suffix('\n').unwrap_or(&text).to_owned())
        .unwrap_or_default()
}

/// A file mode in git's raw formats when the path is absent on that side.
const ABSENT: &str = "000000";

/// What a change did to a path, from whether it existed before and after it:
/// the one reading the Changes pane, the review, commits and checkpoints share.
pub(crate) fn change_status(before: bool, after: bool) -> &'static str {
    match (before, after) {
        (false, true) => "added",
        (true, true) => "modified",
        (_, false) => "deleted",
    }
}

#[derive(Default)]
pub(crate) struct BranchHeader {
    oid: Option<String>,
    head: Option<String>,
}

pub(crate) struct StatusEntry {
    /// From the top of the checkout.
    pub path: String,
    pub status: &'static str,
    pub staged: bool,
    pub unstaged: bool,
}

/// `git status --porcelain=v2 -z --no-renames`, with its `--branch` header
/// when there is one. A path listed twice (its deletion staged, the file back
/// as untracked) is one untracked entry.
pub(crate) fn parse_status(text: &str) -> (BranchHeader, Vec<StatusEntry>) {
    let mut branch = BranchHeader::default();
    let mut entries: Vec<StatusEntry> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for record in text.split('\0') {
        let entry = if let Some(header) = record.strip_prefix("# ") {
            if let Some(oid) = header.strip_prefix("branch.oid ") {
                branch.oid = (oid != "(initial)").then(|| oid.to_owned());
            } else if let Some(head) = header.strip_prefix("branch.head ") {
                branch.head = (head != "(detached)").then(|| head.to_owned());
            }
            continue;
        } else if let Some(path) = record.strip_prefix("? ") {
            StatusEntry {
                path: path.to_owned(),
                status: "untracked",
                staged: false,
                unstaged: true,
            }
        } else if let Some(fields) = record.strip_prefix("1 ") {
            // XY sub mH mI mW hH hI path
            let fields: Vec<&str> = fields.splitn(8, ' ').collect();
            let [xy, _, head, _, tree, _, _, path] = fields[..] else {
                continue;
            };
            StatusEntry {
                path: path.to_owned(),
                status: change_status(head != ABSENT, tree != ABSENT),
                staged: !xy.starts_with('.'),
                unstaged: !xy.ends_with('.'),
            }
        } else if let Some(fields) = record.strip_prefix("u ") {
            // XY sub m1 m2 m3 mW h1 h2 h3 path, where stage 2 is HEAD's side.
            let fields: Vec<&str> = fields.splitn(10, ' ').collect();
            let [_, _, _, ours, _, tree, _, _, _, path] = fields[..] else {
                continue;
            };
            StatusEntry {
                path: path.to_owned(),
                status: change_status(ours != ABSENT, tree != ABSENT),
                staged: true,
                unstaged: true,
            }
        } else {
            continue;
        };
        match seen.get(&entry.path) {
            Some(&ix) => {
                let kept = &mut entries[ix];
                kept.staged |= entry.staged;
                kept.unstaged |= entry.unstaged;
                if entry.status == "untracked" {
                    kept.status = entry.status;
                }
            }
            None => {
                seen.insert(entry.path.clone(), entries.len());
                entries.push(entry);
            }
        }
    }
    (branch, entries)
}

/// One path of `git diff-tree` or `git show` output read with
/// `-z --raw --numstat --no-renames`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TreeChange {
    /// From the top of the checkout.
    pub path: String,
    pub status: &'static str,
    /// `None` for binary files.
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
}

pub(crate) fn parse_tree_changes(text: &str) -> Vec<TreeChange> {
    let mut changes: Vec<TreeChange> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut records = text.split('\0');
    while let Some(record) = records.next() {
        let (path, status, counts) = if let Some(raw) = record.strip_prefix(':') {
            // :old_mode new_mode old_oid new_oid status, then the path.
            let mut modes = raw.split(' ');
            let (Some(before), Some(after)) = (modes.next(), modes.next()) else {
                continue;
            };
            let Some(path) = records.next() else {
                break;
            };
            (
                path,
                Some(change_status(before != ABSENT, after != ABSENT)),
                None,
            )
        } else {
            let mut fields = record.splitn(3, '\t');
            let (Some(added), Some(deleted), Some(path)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            (path, None, Some((added.parse().ok(), deleted.parse().ok())))
        };
        if path.is_empty() {
            continue;
        }
        let ix = *seen.entry(path.to_owned()).or_insert_with(|| {
            changes.push(TreeChange {
                path: path.to_owned(),
                status: "modified",
                additions: None,
                deletions: None,
            });
            changes.len() - 1
        });
        if let Some(status) = status {
            changes[ix].status = status;
        }
        if let Some((additions, deletions)) = counts {
            changes[ix].additions = additions;
            changes[ix].deletions = deletions;
        }
    }
    changes
}

/// Line counts against HEAD (against nothing before the first commit): what
/// staged and unstaged changes add up to. A rename counts as the deletion and
/// the addition the file list shows.
fn numstat(root: &Path, born: bool) -> Result<HashMap<String, Counts>, String> {
    let diff = |extra: &[&str]| -> Result<String, String> {
        let bytes = git(root)
            .args([
                "diff",
                "-z",
                "--relative",
                "--no-ext-diff",
                "--no-renames",
                "--numstat",
            ])
            .args(extra)
            .args(["--", "."])
            .deadline(QUERY_DEADLINE)
            .checked()?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    let mut files = HashMap::new();
    if born {
        match diff(&["HEAD"]) {
            Ok(text) => add_numstat_map(&text, &mut files),
            Err(error) if git_has_head(root) => return Err(error),
            Err(_) => {
                add_numstat_map(&diff(&[])?, &mut files);
                add_numstat_map(&diff(&["--cached"])?, &mut files);
            }
        }
    } else {
        add_numstat_map(&diff(&[])?, &mut files);
        add_numstat_map(&diff(&["--cached"])?, &mut files);
    }
    Ok(files)
}

/// `git diff HEAD` fails before the first commit, and the Changes queries then
/// diff the index and worktree on their own. With a HEAD, a failure is real.
fn git_has_head(root: &Path) -> bool {
    git(root)
        .args(["rev-parse", "--verify", "HEAD"])
        .deadline(METADATA_DEADLINE)
        .succeeds()
}

/// `add <TAB> del <TAB> path <NUL>` records; binary files count nothing.
fn add_numstat_map(text: &str, files: &mut HashMap<String, Counts>) {
    for record in text.split('\0') {
        let mut parts = record.splitn(3, '\t');
        let (Some(add), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let entry = files.entry(path_to_js(Path::new(path))).or_default();
        if add != "-" && del != "-" {
            entry.additions += add.parse::<i64>().unwrap_or(0);
            entry.deletions += del.parse::<i64>().unwrap_or(0);
        }
    }
}

/// Bytes, and files, one listing reads to count untracked files' lines.
const MAX_FRESH_UNTRACKED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FRESH_UNTRACKED_FILES: usize = 2_000;
const MAX_CACHED_LINE_COUNTS: usize = 20_000;

type LineCache = HashMap<PathBuf, (u64, Option<SystemTime>, i64)>;

fn line_cache() -> &'static Mutex<LineCache> {
    static CACHE: OnceLock<Mutex<LineCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Counts untracked files' lines for one listing. A file is read again only
/// when its size or modification time changed, and a listing reads at most
/// `budget` bytes from at most `files` files: the rest count as empty until a
/// later refresh.
struct LineCounter {
    budget: u64,
    files: usize,
}

impl LineCounter {
    fn new() -> Self {
        Self {
            budget: MAX_FRESH_UNTRACKED_BYTES,
            files: MAX_FRESH_UNTRACKED_FILES,
        }
    }

    fn count(&mut self, path: &Path) -> i64 {
        let Ok(meta) = std::fs::metadata(path) else {
            return 0;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_UNTRACKED_BYTES {
            return 0;
        }
        let version = (meta.len(), meta.modified().ok());
        let cache = line_cache();
        let known = cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
            .copied();
        if let Some((len, modified, lines)) = known {
            if (len, modified) == version {
                return lines;
            }
        }
        if meta.len() > self.budget || self.files == 0 {
            return 0;
        }
        self.budget -= meta.len();
        self.files -= 1;
        let lines = std::fs::read(path).map_or(0, |bytes| text_line_count(&bytes));
        let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= MAX_CACHED_LINE_COUNTS {
            cache.clear();
        }
        cache.insert(path.to_owned(), (version.0, version.1, lines));
        lines
    }
}

fn text_line_count(bytes: &[u8]) -> i64 {
    if bytes.contains(&0) {
        return 0;
    }
    let lines = bytes.iter().filter(|byte| **byte == b'\n').count() as i64 + 1;
    if bytes.last() == Some(&b'\n') {
        lines - 1
    } else {
        lines
    }
}

/// Tips for the Graph filter: current HEAD, its upstream, and the repo
/// default branch. Omits `refs/stash` and unmerged local branches.
fn history_tips(root: &Path, remotes: &[String]) -> Vec<String> {
    let mut tips = vec!["HEAD".to_string()];
    if upstream(root).is_some() {
        tips.push("@{upstream}".to_string());
    }
    if let Some(remote) = preferred_remote(remotes) {
        if let Some(branch) = git_default_branch(root, Some(remote.as_str())) {
            let spec = format!("{remote}/{branch}");
            if git_ref_exists(root, &format!("refs/remotes/{spec}")) {
                tips.push(spec);
            }
        }
    }
    tips
}

fn history_for(root: &Path, limit: Option<u32>) -> Result<History, String> {
    if !git_is_work_tree(root) {
        return Ok(History::default());
    }
    let n = limit.unwrap_or(HISTORY_DEFAULT).clamp(1, HISTORY_MAX);
    let count = n.to_string();
    let head = git(root)
        .args(["rev-parse", "HEAD"])
        .deadline(METADATA_DEADLINE)
        .value();
    let remotes = git_remote_names(root);
    let tips = history_tips(root, &remotes);
    let mut args = vec![
        "log".to_string(),
        "--topo-order".to_string(),
        "--decorate=short".to_string(),
        "--max-count".to_string(),
        count,
        "--format=%H%x00%h%x00%P%x00%an%x00%at%x00%D%x00%s%x1e".to_string(),
    ];
    args.extend(tips);
    let Some(text) = git(root).args(&args).deadline(QUERY_DEADLINE).text() else {
        return Ok(History {
            head,
            commits: Vec::new(),
        });
    };
    Ok(History {
        commits: parse_history_log(&text, head.as_deref(), &remotes),
        head,
    })
}

fn parse_history_log(text: &str, head: Option<&str>, remotes: &[String]) -> Vec<HistoryCommit> {
    let mut commits = Vec::new();
    for record in text.split('\u{1e}') {
        let record = record.trim();
        if record.is_empty() {
            continue;
        }
        let mut fields = record.split('\0');
        let Some(sha) = fields.next() else { continue };
        let Some(short_sha) = fields.next() else {
            continue;
        };
        let Some(parents) = fields.next() else {
            continue;
        };
        let Some(author) = fields.next() else {
            continue;
        };
        let Some(timestamp) = fields.next() else {
            continue;
        };
        let Some(decorations) = fields.next() else {
            continue;
        };
        let subject = fields.next().unwrap_or("");
        if sha.is_empty() {
            continue;
        }
        let (is_head, refs) = parse_decorations(decorations, head, sha, remotes);
        commits.push(HistoryCommit {
            sha: sha.to_string(),
            short_sha: if short_sha.is_empty() {
                sha.chars().take(7).collect()
            } else {
                short_sha.to_string()
            },
            parents: parents.split_whitespace().map(str::to_string).collect(),
            author: author.to_string(),
            timestamp: timestamp.parse().unwrap_or(0),
            subject: subject.to_string(),
            refs,
            head: is_head,
        });
    }
    commits
}

fn parse_decorations(
    raw: &str,
    head: Option<&str>,
    sha: &str,
    remotes: &[String],
) -> (bool, Vec<HistoryRef>) {
    let mut is_head = head == Some(sha);
    let mut refs = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(name) = part.strip_prefix("HEAD -> ") {
            is_head = true;
            if !name.is_empty() {
                refs.push(HistoryRef {
                    name: name.to_string(),
                    kind: "local".into(),
                });
            }
        } else if part == "HEAD" {
            is_head = true;
        } else if let Some(tag) = part.strip_prefix("tag: ") {
            if !tag.is_empty() {
                refs.push(HistoryRef {
                    name: tag.to_string(),
                    kind: "tag".into(),
                });
            }
        } else if part.ends_with("/HEAD") {
            continue;
        } else if remotes
            .iter()
            .any(|remote| part == remote || part.starts_with(&format!("{remote}/")))
        {
            refs.push(HistoryRef {
                name: part.to_string(),
                kind: "remote".into(),
            });
        } else {
            refs.push(HistoryRef {
                name: part.to_string(),
                kind: "local".into(),
            });
        }
    }
    (is_head, refs)
}

fn git_remote_names(root: &Path) -> Vec<String> {
    git(root)
        .arg("remote")
        .deadline(METADATA_DEADLINE)
        .text()
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

fn discard_file_for(root: &Path, relative: &str) -> Result<(), String> {
    let relative = resolve_repo_path(root, relative)?;
    if !git(root)
        .args(["ls-files", "--error-unmatch", "--", &relative])
        .deadline(METADATA_DEADLINE)
        .succeeds()
    {
        return discard_untracked(root, &relative);
    }
    run(git(root).args(["restore", "--worktree", "--", &relative]))
}

fn discard_untracked(root: &Path, relative: &str) -> Result<(), String> {
    let abs = root.join(relative);
    if abs.is_file() {
        std::fs::remove_file(&abs).map_err(|e| e.to_string())?;
    } else if abs.exists() {
        run(git(root).args(["clean", "-fd", "--", relative]))?;
    }
    Ok(())
}

fn commit_args(root: &Path, message: &str, extra: &[&str]) -> Result<(), String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("Commit message cannot be empty".into());
    }
    run(with_helpers(root)
        .arg("commit")
        .args(extra)
        .args(["--cleanup=strip", "-m", message]))
    .map_err(with_signing_hint)
}

/// Explain why signing fails here when the same commit works in a terminal.
fn with_signing_hint(error: String) -> String {
    if !error.contains("failed to sign") && !error.contains("ssh-keygen") {
        return error;
    }
    format!(
        "{error}\n\nGit couldn't sign this commit. MonoCode runs git without a terminal, \
         so your signer needs a GUI passphrase prompt (e.g. pinentry-mac) or an unlocked agent."
    )
}

fn push_for(root: &Path) -> Result<(), String> {
    if git_has_upstream(root)? {
        return run(with_helpers(root).arg("push"));
    }
    let remote = preferred_remote(&git_remote_names(root))
        .ok_or_else(|| "No git remote to push to".to_string())?;
    run(with_helpers(root).args(["push", "-u", &remote, "HEAD"]))
}

fn pr_status_for(root: &Path) -> Option<Pr> {
    let branch = git_branch(root)?;
    let repo = github_repo_for(root).ok()?;
    let head = github_pr_head_filter(&repo, &branch)?;
    let json = gh_run(
        root,
        &[
            "pr",
            "list",
            "--head",
            &head,
            "--json",
            "number,title,url,state",
            "--limit",
            "20",
            "--state",
            "all",
        ],
    )
    .ok()?;
    parse_gh_pr_list(&json)
}

fn github_pr_head_filter(repo: &str, branch: &str) -> Option<String> {
    let (owner, _) = split_github_repo(repo).ok()?;
    Some(format!("{owner}:{branch}"))
}

fn github_repo_for(root: &Path) -> Result<String, String> {
    let json = gh_run(root, &["repo", "view", "--json", "nameWithOwner"])?;
    #[derive(Deserialize)]
    struct View {
        #[serde(rename = "nameWithOwner")]
        name_with_owner: String,
    }
    let view: View = serde_json::from_str(&json).map_err(|error| error.to_string())?;
    let slug = view.name_with_owner.trim();
    if slug.is_empty() || !slug.contains('/') {
        return Err("GitHub did not return a repository".into());
    }
    Ok(slug.to_string())
}

pub(crate) fn split_github_repo(slug: &str) -> Result<(String, String), String> {
    let slug = slug.trim();
    let Some((owner, name)) = slug.split_once('/') else {
        return Err("GitHub did not return a repository".into());
    };
    let owner = owner.trim();
    let name = name.trim();
    if owner.is_empty()
        || name.is_empty()
        || name.contains('/')
        || owner.chars().any(char::is_whitespace)
        || name.chars().any(char::is_whitespace)
    {
        return Err("GitHub did not return a repository".into());
    }
    Ok((owner.to_string(), name.to_string()))
}

fn parse_gh_pr_list(json: &str) -> Option<Pr> {
    #[derive(Deserialize)]
    struct Row {
        number: i64,
        title: String,
        url: String,
        state: String,
    }
    let rows: Vec<Row> = serde_json::from_str(json).ok()?;
    let mut best: Option<Pr> = None;
    for row in rows {
        let pr = Pr {
            number: row.number,
            title: row.title,
            url: row.url,
            state: row.state.to_lowercase(),
        };
        if pr.state == "open" {
            return Some(pr);
        }
        if best.is_none() {
            best = Some(pr);
        }
    }
    best
}

fn gh_run(root: &Path, args: &[&str]) -> Result<String, String> {
    let text = gh_exec(root, args)?;
    if text.is_empty() {
        return Err("gh returned no output".into());
    }
    Ok(text)
}

/// `gh`'s trimmed stdout, which may be empty; Err carries its own message.
fn gh_exec(root: &Path, args: &[&str]) -> Result<String, String> {
    crate::util::gh::gh(root)?.args(args).run()
}

/// Git's trimmed stdout, which may be empty; Err is its stderr.
fn git_capture(root: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = if args.first().copied() == Some("push") {
        with_helpers(root)
    } else {
        git(root).deadline(QUERY_DEADLINE)
    };
    cmd = cmd.args(args);
    let stdout = cmd.checked()?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

/// A path the file list showed, checked to stay inside `root`. Taken as is:
/// spaces at either end and ` => ` can be part of a file name.
fn resolve_repo_path(root: &Path, relative: &str) -> Result<String, String> {
    let relative = path_to_js(Path::new(relative));
    if relative.is_empty()
        || relative.starts_with('/')
        || relative
            .split('/')
            .any(|part| part.is_empty() || part == "..")
    {
        return Err("Invalid path".into());
    }
    let abs = root.join(&relative);
    if !abs.starts_with(root) {
        return Err("Invalid path".into());
    }
    Ok(relative)
}

fn run(git: Git<'_>) -> Result<(), String> {
    git.checked().map(drop)
}

/// commit, push and pull start hooks, signers and credential helpers, which
/// may be installed only on the login shell's PATH and read pathspecs their
/// own way.
fn with_helpers(root: &Path) -> Git<'static> {
    git(root).login_path().default_pathspecs()
}

fn git_branch(root: &Path) -> Option<String> {
    git(root)
        .args(["symbolic-ref", "--short", "HEAD"])
        .deadline(METADATA_DEADLINE)
        .value()
        .filter(|branch| branch != "HEAD")
        .or_else(|| {
            git(root)
                .args(["rev-parse", "--short", "HEAD"])
                .deadline(METADATA_DEADLINE)
                .value()
        })
}

fn git_is_work_tree(root: &Path) -> bool {
    git_work_tree(root).unwrap_or(false)
}

/// Distinguishes a directory outside a repository (`Ok(false)`) from a real
/// Git failure such as a timeout or dubious ownership (`Err`).
fn git_work_tree(root: &Path) -> Result<bool, String> {
    let output = git(root)
        .c_locale()
        .args(["rev-parse", "--is-inside-work-tree"])
        .deadline(METADATA_DEADLINE)
        .output()
        .map_err(|failure| match failure {
            Failure::Start(error) => format!("Could not run Git: {error}"),
            failure => format!("git rev-parse failed: {failure}"),
        })?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim() == "true");
    }
    let complaint = output.complaint();
    if complaint
        .to_ascii_lowercase()
        .contains("not a git repository")
    {
        return Ok(false);
    }
    Err(if complaint.is_empty() {
        "git rev-parse failed".to_string()
    } else {
        complaint
    })
}

fn upstream(root: &Path) -> Option<String> {
    git(root)
        .args(["rev-parse", "--abbrev-ref", "@{upstream}"])
        .deadline(METADATA_DEADLINE)
        .value()
}

/// Whether the current branch tracks an upstream. Push and sync choose between
/// a plain push and `push -u` on this answer, so a lookup that timed out or
/// could not run is an error here, never "no upstream": guessing would rewrite
/// the branch's tracking and skip its pull.
fn git_has_upstream(root: &Path) -> Result<bool, String> {
    upstream_from_output(
        git(root)
            .args(["rev-parse", "--abbrev-ref", "@{upstream}"])
            .deadline(METADATA_DEADLINE)
            .output(),
    )
}

fn upstream_from_output(lookup: Result<Output, Failure>) -> Result<bool, String> {
    let output = lookup.map_err(|failure| match failure {
        Failure::Start(error) => format!("Could not run Git: {error}"),
        _ => "Git did not answer in time. Try again.".to_string(),
    })?;
    Ok(output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

#[derive(Default)]
struct Sync {
    remote: Option<String>,
    upstream: Option<String>,
    default_branch: Option<String>,
    ahead: i64,
    behind: i64,
    ahead_of_default: i64,
    head_pushed: bool,
}

impl Sync {
    fn of(index: &DiffIndex) -> Self {
        Self {
            remote: index.remote.clone(),
            upstream: index.upstream.clone(),
            default_branch: index.default_branch.clone(),
            ahead: index.ahead,
            behind: index.behind,
            ahead_of_default: index.ahead_of_default,
            head_pushed: index.head_pushed,
        }
    }
    fn apply(self, index: &mut DiffIndex) {
        index.remote = self.remote;
        index.upstream = self.upstream;
        index.default_branch = self.default_branch;
        index.ahead = self.ahead;
        index.behind = self.behind;
        index.ahead_of_default = self.ahead_of_default;
        index.head_pushed = self.head_pushed;
    }
}

/// Where HEAD stands against its upstream and the remote's default branch.
fn sync_for(root: &Path) -> Sync {
    let remote = preferred_remote(&git_remote_names(root));
    let upstream = upstream(root);
    let default_branch = git_default_branch(root, remote.as_deref());
    let default_ref = match (&remote, &default_branch) {
        (Some(remote), Some(branch)) => Some(format!("{remote}/{branch}")),
        _ => None,
    };
    let (ahead, behind) = if upstream.is_some() {
        git_ahead_behind(root, "@{upstream}")
    } else if let Some(base) = default_ref.as_deref() {
        git_ahead_behind(root, base)
    } else {
        (0, 0)
    };
    let ahead_of_default = match default_ref.as_deref() {
        Some(base) if upstream.is_some() && upstream.as_deref() != Some(base) => {
            git_ahead_behind(root, base).0
        }
        _ => ahead,
    };
    Sync {
        head_pushed: pushed(root, "HEAD").unwrap_or(false),
        remote,
        upstream,
        default_branch,
        ahead,
        behind,
        ahead_of_default,
    }
}

/// `origin` when there is one, else the first remote.
fn preferred_remote(remotes: &[String]) -> Option<String> {
    remotes
        .iter()
        .find(|name| *name == "origin")
        .or_else(|| remotes.first())
        .cloned()
}

fn git_default_branch(root: &Path, remote: Option<&str>) -> Option<String> {
    if let Some(remote) = remote {
        if let Some(head) = git(root)
            .args([
                "symbolic-ref",
                "--short",
                &format!("refs/remotes/{remote}/HEAD"),
            ])
            .deadline(METADATA_DEADLINE)
            .value()
        {
            if let Some((_, name)) = head.split_once('/') {
                return Some(name.to_string());
            }
            return Some(head);
        }
        for name in ["main", "master"] {
            if git_ref_exists(root, &format!("refs/remotes/{remote}/{name}")) {
                return Some(name.to_string());
            }
        }
    }
    for name in ["main", "master"] {
        if git_ref_exists(root, &format!("refs/heads/{name}")) {
            return Some(name.to_string());
        }
    }
    None
}

fn git_ref_exists(root: &Path, spec: &str) -> bool {
    git(root)
        .args(["show-ref", "--verify", "--quiet", spec])
        .deadline(METADATA_DEADLINE)
        .succeeds()
}

fn git_ahead_behind(root: &Path, base: &str) -> (i64, i64) {
    let spec = format!("{base}...HEAD");
    let Some(text) = git(root)
        .args(["rev-list", "--left-right", "--count", &spec])
        .deadline(METADATA_DEADLINE)
        .value()
    else {
        return (0, 0);
    };
    let mut parts = text.split_whitespace();
    let behind = parts
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let ahead = parts
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    (ahead, behind)
}

/// Whether a remote-tracking branch contains `commit`: the one meaning of
/// "pushed" the Changes pane and a session's commit share. `None` when git
/// could not tell.
pub(crate) fn pushed(root: &Path, commit: &str) -> Option<bool> {
    git(root)
        .args([
            "for-each-ref",
            "--count=1",
            &format!("--contains={commit}"),
            "refs/remotes",
        ])
        .deadline(METADATA_DEADLINE)
        .text()
        .map(|text| !text.trim().is_empty())
}

/// The checkout's Git directory and, for a linked worktree, the shared one:
/// where HEAD, the index and refs live, for change watchers.
pub fn git_dirs(root: &Path) -> Vec<PathBuf> {
    let Some(text) = git(root)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ])
        .deadline(METADATA_DEADLINE)
        .text()
    else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = text
        .lines()
        .filter(|line| !line.is_empty())
        .map(Into::into)
        .collect();
    dirs.dedup();
    dirs
}

#[cfg(test)]
mod tests;
