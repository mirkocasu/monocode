//! The GitHub CLI as every feature runs it: the login terminal's PATH and
//! identity, no prompts or pager, its own process group, and a deadline, so a
//! stalled request or a keychain prompt fails instead of holding a worker
//! (and the Inbox or a Mono's habits behind it) forever.
//!
//! Each run blocks until gh exits: call it from a worker.
use super::run::{Failure, Keep, Output, Run};
use std::{ffi::OsStr, path::Path, time::Duration};

pub const MISSING: &str = "GitHub CLI (`gh`) is not installed.";
const DEADLINE: Duration = Duration::from_secs(60);

pub struct Gh {
    run: Run<'static>,
    args: Vec<String>,
}

/// gh with `root` as its working folder, or `MISSING`.
pub fn gh(root: &Path) -> Result<Gh, String> {
    let program = super::env::resolve_gui_binary("gh").ok_or(MISSING)?;
    Ok(at(&program, root))
}

fn at(program: &Path, root: &Path) -> Gh {
    Gh {
        run: Run::gui(program)
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .deadline(DEADLINE)
            .supervised(),
        args: Vec::new(),
    }
}

impl Gh {
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.args.push(arg.as_ref().to_string_lossy().into_owned());
            self.run = self.run.arg(arg);
        }
        self
    }

    /// Trimmed stdout of a successful run, or what gh said went wrong.
    pub fn run(self) -> Result<String, String> {
        Ok(self.run_capped(usize::MAX)?.unwrap_or_default())
    }

    /// `run`, reading at most `max` bytes: `None` when gh had more to say,
    /// which stops it instead of buffering the rest.
    pub fn run_capped(self, max: usize) -> Result<Option<String>, String> {
        let command = format!("gh {} failed", self.args.join(" "));
        let run = if max == usize::MAX {
            self.run
        } else {
            self.run.stdout(Keep::Head(max))
        };
        let output: Output = run.run_blocking().map_err(|failure| match failure {
            Failure::Start(error) if error.kind() == std::io::ErrorKind::NotFound => {
                MISSING.to_owned()
            }
            Failure::TimedOut => format!(
                "GitHub CLI did not answer within {} seconds.",
                DEADLINE.as_secs()
            ),
            failure => failure.to_string(),
        })?;
        if output.truncated {
            return Ok(None);
        }
        if !output.status.success() {
            let complaint = output.complaint();
            return Err(if complaint.is_empty() {
                command
            } else {
                complaint
            });
        }
        Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    fn fake_gh(dir: &Path, script: &str) -> std::path::PathBuf {
        let path = dir.join("gh");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_hung_gh_fails_at_its_deadline_instead_of_blocking_its_caller() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_gh(dir.path(), "sleep 30");
        let mut gh = at(&program, dir.path()).args(["auth", "status"]);
        gh.run = gh.run.deadline(Duration::from_millis(200));
        let started = Instant::now();
        let error = gh.run().unwrap_err();
        assert!(error.contains("did not answer"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_long_answer_is_cut_off_at_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_gh(dir.path(), "head -c 3000000 /dev/zero | tr '\\0' x");
        assert_eq!(
            at(&program, dir.path())
                .args(["pr", "diff"])
                .run_capped(1000)
                .unwrap(),
            None
        );
        let program = fake_gh(dir.path(), "printf ' small \\n'");
        assert_eq!(
            at(&program, dir.path())
                .run_capped(1000)
                .unwrap()
                .as_deref(),
            Some("small")
        );
    }

    #[test]
    fn failures_carry_what_gh_said() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_gh(dir.path(), "echo 'HTTP 404' >&2; exit 1");
        assert_eq!(at(&program, dir.path()).run().unwrap_err(), "HTTP 404");
        let program = fake_gh(dir.path(), "exit 2");
        assert_eq!(
            at(&program, dir.path())
                .args(["api", "x"])
                .run()
                .unwrap_err(),
            "gh api x failed"
        );
    }
}
