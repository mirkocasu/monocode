//! Everything a desktop may ask a host to do. `Command` is the `workspace.run`
//! table: each row gives a command's wire name and how its reply names paths,
//! and the allowlist and the reply rewriting are both read from it. Host
//! methods outside `workspace.run` are listed in `method_supported`.
use crate::util::paths::remote_path;
use serde_json::Value;

/// How a host reply names paths, which decides how they become `remote://`
/// paths again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    /// Nothing in the reply is a path.
    Plain,
    /// The reply is one absolute host path.
    Path,
    /// A list of entries whose `path` is an absolute host path.
    AbsoluteEntries,
    /// `matches`, a list of entries whose `path` is an absolute host path.
    AbsoluteMatches,
    /// `files`, a list of entries whose `path` is relative to the request's `cwd`.
    RelativeFiles,
    /// The reply is one entry whose `path` is relative to the request's `cwd`.
    RelativeEntry,
    /// A list of entries whose `path` is relative to the request's `cwd`.
    RelativeEntries,
}

macro_rules! commands {
    ($($variant:ident => $name:literal, $reply:ident;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Command { $($variant),* }

        impl Command {
            pub const ALL: &'static [Command] = &[$(Command::$variant),*];

            pub fn name(self) -> &'static str {
                match self { $(Command::$variant => $name),* }
            }

            pub(crate) fn reply(self) -> Reply {
                match self { $(Command::$variant => Reply::$reply),* }
            }
        }
    };
}

commands! {
    ListDir => "list_dir", AbsoluteEntries;
    ListProjectFiles => "list_project_files", AbsoluteEntries;
    ReadBinaryFile => "read_binary_file", Plain;
    WriteTextFile => "write_text_file", Plain;
    StatFiles => "stat_files", AbsoluteEntries;
    CreatePath => "create_path", Path;
    RenamePath => "rename_path", Path;
    DeletePath => "delete_path", Plain;
    CopyPath => "copy_path", Path;
    MovePath => "move_path", Path;
    GitDiffIndex => "git_diff_index", RelativeFiles;
    GitDiffFiles => "git_diff_files", RelativeFiles;
    GitDiffStats => "git_diff_stats", Plain;
    GitFileDiff => "git_file_diff", RelativeEntry;
    GitDiffFingerprints => "git_diff_fingerprints", Plain;
    GitStageContents => "git_stage_contents", Plain;
    GitStageFile => "git_stage_file", Plain;
    GitUnstageFile => "git_unstage_file", Plain;
    GitDiscardFile => "git_discard_file", Plain;
    GitDiscardAll => "git_discard_all", Plain;
    GitStageAll => "git_stage_all", Plain;
    GitUnstageAll => "git_unstage_all", Plain;
    GitCommit => "git_commit", Plain;
    GitHeadMessage => "git_head_message", Plain;
    GitPush => "git_push", Plain;
    GitPull => "git_pull", Plain;
    GitSync => "git_sync", Plain;
    GitPrStatus => "git_pr_status", Plain;
    GitPrCreate => "git_pr_create", Plain;
    GitHistory => "git_history", Plain;
    GitCommitFiles => "git_commit_files", RelativeEntries;
    GitCommitFileDiff => "git_commit_file_diff", RelativeEntry;
    GitStagedContext => "git_staged_context", Plain;
    GitRangeContext => "git_range_context", Plain;
    SearchProject => "search_project", AbsoluteMatches;
}

impl Command {
    /// The command a host was asked for by name, if the desktop may ask for it.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.name() == name)
    }

    /// Whether the command only reads, so sending it twice does no harm.
    pub(crate) fn only_reads(self) -> bool {
        match self {
            Command::ListDir
            | Command::ListProjectFiles
            | Command::ReadBinaryFile
            | Command::StatFiles
            | Command::GitDiffIndex
            | Command::GitDiffFiles
            | Command::GitDiffStats
            | Command::GitFileDiff
            | Command::GitDiffFingerprints
            | Command::GitHeadMessage
            | Command::GitPrStatus
            | Command::GitHistory
            | Command::GitCommitFiles
            | Command::GitCommitFileDiff
            | Command::GitStagedContext
            | Command::GitRangeContext
            | Command::SearchProject => true,
            Command::WriteTextFile
            | Command::CreatePath
            | Command::RenamePath
            | Command::DeletePath
            | Command::CopyPath
            | Command::MovePath
            | Command::GitStageContents
            | Command::GitStageFile
            | Command::GitUnstageFile
            | Command::GitDiscardFile
            | Command::GitDiscardAll
            | Command::GitStageAll
            | Command::GitUnstageAll
            | Command::GitCommit
            | Command::GitPush
            | Command::GitPull
            | Command::GitSync
            | Command::GitPrCreate => false,
        }
    }

    /// `result` as the host sent it, with its paths made `remote://` paths of
    /// `environment`. `cwd` is the host path the request ran in.
    pub(crate) fn qualify(self, environment: &str, cwd: &str, mut result: Value) -> Value {
        let absolute = |path: &mut Value| {
            if let Some(host) = path.as_str() {
                *path = Value::String(remote_path(environment, host));
            }
        };
        let root = cwd.trim_end_matches(['/', '\\']);
        let relative = |entry: &mut Value| {
            if let Some(path) = entry.get_mut("path") {
                if let Some(relative) = path.as_str() {
                    *path = Value::String(remote_path(environment, &format!("{root}/{relative}")));
                }
            }
        };
        let each = |list: Option<&mut Value>, f: &dyn Fn(&mut Value)| {
            if let Some(entries) = list.and_then(Value::as_array_mut) {
                entries.iter_mut().for_each(f);
            }
        };
        let path_of = |entry: &mut Value| {
            if let Some(path) = entry.get_mut("path") {
                absolute(path);
            }
        };
        match self.reply() {
            Reply::Plain => {}
            Reply::Path => absolute(&mut result),
            Reply::AbsoluteEntries => each(Some(&mut result), &path_of),
            Reply::AbsoluteMatches => each(result.get_mut("matches"), &path_of),
            Reply::RelativeFiles => each(result.get_mut("files"), &relative),
            Reply::RelativeEntry => relative(&mut result),
            Reply::RelativeEntries => each(Some(&mut result), &relative),
        }
        result
    }
}

/// The host methods the desktop may call outside `workspace.run`.
pub(super) fn method_supported(method: &str) -> bool {
    matches!(
        method,
        "environment.describe"
            | "projects.list"
            | "projects.browse"
            | "projects.open"
            | "models.list"
            | "sessions.list"
            | "sessions.update"
            | "sessions.delete"
            | "sessions.sync"
            | "sessions.syncChunk"
            | "commands.dispatch"
            | "attachments.upload"
            | "attachments.read"
            | "devices.revokeSelf"
            | "git.branches"
            | "git.switch"
            | "git.createBranch"
            | "git.worktrees"
            | "git.worktreeCreate"
            | "workspace.run"
    )
}

/// Whether a request only reads, so one whose connection closed before any
/// reply may be sent again.
pub(super) fn only_reads(method: &str, params: &Value) -> bool {
    match method {
        "workspace.run" => params["command"]
            .as_str()
            .and_then(Command::from_name)
            .is_some_and(Command::only_reads),
        method => matches!(
            method,
            "environment.describe"
                | "projects.list"
                | "projects.browse"
                | "models.list"
                | "sessions.list"
                | "sessions.sync"
                | "sessions.syncChunk"
                | "attachments.read"
                | "git.branches"
                | "git.worktrees"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::paths::parse_remote_path;
    use serde_json::json;

    #[test]
    fn the_allowlist_is_the_table() {
        for command in Command::ALL {
            assert_eq!(Command::from_name(command.name()), Some(*command));
        }
        let mut names: Vec<_> = Command::ALL.iter().map(|c| c.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Command::ALL.len(), "wire names are unique");
        // The desktop host accepts these, but no caller sends them.
        for name in [
            "read_text_file",
            "git_locate_files",
            "git_worktrees",
            "git_stash",
            "terminal_spawn",
        ] {
            assert_eq!(Command::from_name(name), None, "{name}");
        }
    }

    #[test]
    fn replies_come_back_as_the_remote_paths_they_were_asked_with() {
        let host_root = "/home/code";
        let sample = |reply: Reply| match reply {
            Reply::Plain => (json!({"text":"x"}), None),
            Reply::Path => (
                json!("/home/code/new.txt"),
                Some(json!("/home/code/new.txt")),
            ),
            Reply::AbsoluteEntries => (
                json!([{"path":"/home/code/a.txt"}]),
                Some(json!("/home/code/a.txt")),
            ),
            Reply::AbsoluteMatches => (
                json!({"matches":[{"path":"/home/code/a.txt"}]}),
                Some(json!("/home/code/a.txt")),
            ),
            Reply::RelativeFiles => (
                json!({"files":[{"path":"src/a.txt"}]}),
                Some(json!("/home/code/src/a.txt")),
            ),
            Reply::RelativeEntry => (
                json!({"path":"src/a.txt"}),
                Some(json!("/home/code/src/a.txt")),
            ),
            Reply::RelativeEntries => (
                json!([{"path":"src/a.txt"}]),
                Some(json!("/home/code/src/a.txt")),
            ),
        };
        for command in Command::ALL {
            let (reply, host_path) = sample(command.reply());
            let result = command.qualify("env", host_root, reply.clone());
            let Some(host_path) = host_path else {
                assert_eq!(result, reply, "{}", command.name());
                continue;
            };
            let found = [
                result.pointer("/matches/0/path"),
                result.pointer("/files/0/path"),
                result.pointer("/0/path"),
                result.get("path"),
                Some(&result),
            ]
            .into_iter()
            .flatten()
            .find_map(Value::as_str)
            .and_then(parse_remote_path)
            .unwrap_or_else(|| panic!("{} left a host path in its reply", command.name()));
            assert_eq!(found.environment_id, "env");
            assert_eq!(Some(json!(found.host_path)), Some(host_path));
        }
    }

    #[test]
    fn relative_paths_join_the_request_directory_without_doubling_its_slash() {
        let result = Command::GitDiffIndex.qualify(
            "linux",
            "/code/",
            json!({"files":[{"path":"a.txt","relative":"a.txt"}]}),
        );
        assert_eq!(result["files"][0]["path"], "remote://linux/code/a.txt");
        assert_eq!(result["files"][0]["relative"], "a.txt");
    }

    #[test]
    fn dead_tauri_methods_are_refused() {
        for method in ["workspace.run", "git.worktrees", "projects.list"] {
            assert!(method_supported(method), "{method}");
        }
        for method in [
            "git.diff",
            "git.index",
            "git.fileDiff",
            "git.action",
            "files.read",
            "files.list",
            "files.index",
            "files.search",
            "files.searchContent",
            "files.create",
            "files.write",
        ] {
            assert!(!method_supported(method), "{method}");
        }
    }
}
