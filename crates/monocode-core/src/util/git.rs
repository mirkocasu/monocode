//! git as every feature runs it: the app's search PATH, because any git can
//! start a filter or hook (git-lfs, husky) that a Finder launch's bare PATH
//! lacks; no prompts, pager or optional locks; pathspecs taken literally, so
//! a file named `app/[id]/page.tsx` or `:notes` names only itself; and none of
//! an inherited `GIT_DIR` and friends, which would point every command at
//! another repository.
//!
//! Each run blocks until git exits: call it from a worker. Output is returned
//! byte for byte, so paths in it keep their spaces.
use super::run::{Failure, Keep, Output, Run};
use std::{ffi::OsStr, path::Path, sync::atomic::AtomicBool, time::Duration};

pub struct Git<'a> {
    run: Run<'a>,
    args: Vec<String>,
}

/// git with `root` as its working folder.
pub fn git<'a>(root: &Path) -> Git<'a> {
    let mut run = Run::new("git")
        .env("PATH", super::env::cached_gui_search_path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["--no-pager", "-C"])
        .arg(root);
    for inherited in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        run = run.env_remove(inherited);
    }
    Git {
        run,
        args: Vec::new(),
    }
}

impl<'a> Git<'a> {
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_string_lossy().into_owned());
        self.run = self.run.arg(arg);
        self
    }

    pub fn args<I, S>(self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        args.into_iter().fold(self, Self::arg)
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.run = self.run.env(key, value);
        self
    }

    /// The login shell's PATH, which can wait for that shell once: signers,
    /// hooks and credential helpers that commit, push, pull, fetch and clone
    /// start may be installed only there.
    pub fn login_path(self) -> Self {
        self.env("PATH", super::env::gui_search_path())
    }

    /// Pathspecs as git reads them by default, globs and magic such as
    /// `:(exclude)` included: for patterns a person typed, and for commands
    /// that start hooks, which inherit the setting and may rely on globs.
    pub fn default_pathspecs(mut self) -> Self {
        self.run = self.run.env_remove("GIT_LITERAL_PATHSPECS");
        self
    }

    /// Messages in English whatever the user's locale, for callers that read
    /// them.
    pub fn c_locale(self) -> Self {
        self.env("LC_ALL", "C")
    }

    /// Ignore the user's global and system Git config, for tests.
    #[cfg(test)]
    pub(crate) fn isolated(self) -> Self {
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        self.env("GIT_CONFIG_GLOBAL", null)
            .env("GIT_CONFIG_NOSYSTEM", "1")
    }

    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.run = self.run.input(bytes);
        self
    }

    pub fn deadline(mut self, after: Duration) -> Self {
        self.run = self.run.deadline(after);
        self
    }

    pub fn cancel(mut self, cancel: Option<&'a AtomicBool>) -> Self {
        self.run = self.run.cancel(cancel);
        self
    }

    pub fn truncate_at_deadline(mut self) -> Self {
        self.run = self.run.truncate_at_deadline();
        self
    }

    pub fn stdout(mut self, keep: Keep) -> Self {
        self.run = self.run.stdout(keep);
        self
    }

    pub fn stderr(mut self, keep: Keep) -> Self {
        self.run = self.run.stderr(keep);
        self
    }

    pub fn output(self) -> Result<Output, Failure> {
        self.run.run_blocking()
    }

    /// Stdout of a run that exited 0.
    pub fn read(self) -> Option<Vec<u8>> {
        self.output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| output.stdout)
    }

    pub fn text(self) -> Option<String> {
        self.read()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// One value, such as a ref, a name or a hash: stdout trimmed, `None`
    /// when it is empty or git failed.
    pub fn value(self) -> Option<String> {
        self.text()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }

    /// Exited 0: for questions git answers with its exit code.
    pub fn succeeds(self) -> bool {
        self.read().is_some()
    }

    /// Stdout of a run that exited 0, or what git said went wrong.
    pub fn checked(self) -> Result<Vec<u8>, String> {
        let command = format!("git {} failed", self.args.join(" "));
        let output = self.output().map_err(|failure| match failure {
            Failure::Start(error) => format!("Could not run Git: {error}"),
            failure => format!("{command}: {failure}"),
        })?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        let complaint = output.complaint();
        Err(if complaint.is_empty() {
            command
        } else {
            complaint
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn test_git(dir: &Path) -> Git<'_> {
        git(dir).isolated()
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        test_git(dir.path()).args(["init", "-q"]).checked().unwrap();
        dir
    }

    #[test]
    fn pathspecs_name_only_the_file_unless_globs_are_asked_for() {
        let dir = repo();
        for name in ["a[1].rs", "a1.rs", ":notes"] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        let listed = |git: Git| {
            let text = git
                .args(["ls-files", "-o", "-z", "--", "a[1].rs", ":notes"])
                .text()
                .unwrap();
            let mut names: Vec<String> = text
                .split('\0')
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect();
            names.sort();
            names
        };
        assert_eq!(listed(test_git(dir.path())), [":notes", "a[1].rs"]);
        assert!(listed(test_git(dir.path()).default_pathspecs()).contains(&"a1.rs".to_owned()));
    }

    #[test]
    fn checked_reports_what_git_said_and_value_trims_one_line() {
        let dir = repo();
        let error = test_git(dir.path())
            .args(["rev-parse", "--verify", "missing"])
            .checked()
            .unwrap_err();
        assert!(
            error.contains("missing") || error.contains("Needed"),
            "{error}"
        );
        assert_eq!(
            test_git(dir.path())
                .args(["rev-parse", "--is-inside-work-tree"])
                .value(),
            Some("true".into())
        );
        assert!(!test_git(dir.path())
            .args(["show-ref", "--verify", "--quiet", "refs/heads/none"])
            .succeeds());
    }

    #[test]
    fn test_git_isolates_global_and_system_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = test_git(dir.path());
        let envs: std::collections::HashMap<_, _> = command
            .run
            .command_mut()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .collect();
        assert_eq!(
            envs.get("GIT_CONFIG_GLOBAL").map(String::as_str),
            Some("/dev/null")
        );
        assert_eq!(
            envs.get("GIT_CONFIG_NOSYSTEM").map(String::as_str),
            Some("1")
        );

        let global_config = dir.path().join("global-gitconfig");
        std::fs::write(&global_config, "[user]\n\tname = Poisoned\n").unwrap();
        assert_eq!(
            git(dir.path())
                .env("GIT_CONFIG_GLOBAL", &global_config)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["config", "user.name"])
                .value()
                .as_deref(),
            Some("Poisoned")
        );
        assert_eq!(
            git(dir.path())
                .env("GIT_CONFIG_GLOBAL", &global_config)
                .isolated()
                .args(["config", "user.name"])
                .value(),
            None
        );
    }

    #[test]
    fn git_runs_through_full_path_wrapper_for_posix_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = git(dir.path())
            .args(["--version"])
            .run
            .into_prepared_command();
        let program = Path::new(cmd.get_program());
        assert!(
            program.is_absolute(),
            "bare git with overridden PATH forces fork(): {program:?}"
        );
        assert!(program.ends_with("nice"), "{program:?}");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter()
                .any(|a| Path::new(a).is_absolute() && Path::new(a).ends_with("git")),
            "expected resolved absolute git binary in args: {args:?}"
        );
    }
}
