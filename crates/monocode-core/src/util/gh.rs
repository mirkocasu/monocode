//! The GitHub CLI as every feature runs it: the login terminal's PATH and
//! identity, no prompts or pager, its own process group, and a deadline, so a
//! stalled request or a keychain prompt fails instead of holding a worker
//! (and the Inbox or a Mono's habits behind it) forever.
//!
//! Each run blocks until gh exits: call it from a worker.
use super::run::{Failure, Keep, Output, Run};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const MISSING: &str = "GitHub CLI (`gh`) is not installed.";
const DEADLINE: Duration = Duration::from_secs(60);

struct GitHubRateLimitBackoff {
    until: SystemTime,
    error: String,
}

// Shared across the whole process (Inbox, PR status, Checks) so hitting the
// GraphQL quota pauses every caller until GitHub's reset window arrives.
static GITHUB_RATE_LIMIT_BACKOFF: Mutex<Option<GitHubRateLimitBackoff>> = Mutex::new(None);

pub struct Gh {
    program: PathBuf,
    root: PathBuf,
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
        program: program.to_path_buf(),
        root: root.to_path_buf(),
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
        // Keep `gh auth status` outside GraphQL backoff so a rate-limit pause
        // never makes Inbox treat GitHub as signed out.
        if self.args.first().map(String::as_str) == Some("auth") {
            return self.run_raw(max);
        }
        let program = self.program.clone();
        let root = self.root.clone();
        let mut main = Some(self);
        gh_with_backoff(
            &GITHUB_RATE_LIMIT_BACKOFF,
            move || main.take().unwrap().run_raw(max),
            move || {
                at(&program, &root)
                    .args([
                        "api",
                        "graphql",
                        "-f",
                        "query=query { rateLimit { remaining resetAt } }",
                    ])
                    .run_raw(usize::MAX)
                    .map(|output| output.unwrap_or_default())
            },
        )
    }

    fn run_raw(self, max: usize) -> Result<Option<String>, String> {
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

fn github_rate_limit_error(
    backoff: &mut Option<GitHubRateLimitBackoff>,
    now: SystemTime,
) -> Option<String> {
    if let Some(active) = backoff.as_ref().filter(|active| now < active.until) {
        return Some(active.error.clone());
    }
    *backoff = None;
    None
}

fn gh_with_backoff<T>(
    backoff: &Mutex<Option<GitHubRateLimitBackoff>>,
    run: impl FnOnce() -> Result<T, String>,
    probe_rate_limit: impl FnOnce() -> Result<String, String>,
) -> Result<T, String> {
    if let Ok(mut slot) = backoff.lock() {
        if let Some(error) = github_rate_limit_error(&mut slot, SystemTime::now()) {
            return Err(error);
        }
    }
    let result = run();
    let Err(error) = &result else {
        return result;
    };
    let message = error.to_lowercase();
    let primary = message.contains("api rate limit") && message.contains("exceeded");
    let secondary = message.contains("secondary rate limit") || message.contains("abuse detection");
    if !primary && !secondary {
        return result;
    }
    // Stop other requests immediately and resolve the reset once. If GitHub
    // cannot return it, retry after a minute rather than hammering the API.
    if let Ok(mut slot) = backoff.lock() {
        if github_rate_limit_error(&mut slot, SystemTime::now()).is_some() {
            return result;
        }
        *slot = Some(GitHubRateLimitBackoff {
            until: SystemTime::now() + Duration::from_secs(60),
            error: error.clone(),
        });
    } else {
        return result;
    }
    if primary && message.contains("graphql") {
        // The REST /rate_limit endpoint can disagree with the live GraphQL
        // quota. Query the same resource that reported the exhausted budget.
        let reset = probe_rate_limit().and_then(|json| parse_github_rate_limit_backoff(&json));
        if let Ok(until) = reset {
            if let Ok(mut slot) = backoff.lock() {
                *slot = until
                    .filter(|until| *until > SystemTime::now())
                    .map(|until| GitHubRateLimitBackoff {
                        until,
                        error: error.clone(),
                    });
            }
        }
    }
    result
}

fn parse_github_rate_limit_backoff(json: &str) -> Result<Option<SystemTime>, String> {
    let response: serde_json::Value =
        serde_json::from_str(json).map_err(|error| error.to_string())?;
    let rate = &response["data"]["rateLimit"];
    let remaining = rate["remaining"]
        .as_u64()
        .ok_or("GitHub did not return its remaining quota")?;
    if remaining > 0 {
        return Ok(None);
    }
    let reset = rate["resetAt"]
        .as_str()
        .ok_or("GitHub did not return its rate-limit reset")?;
    let reset = chrono::DateTime::parse_from_rfc3339(reset)
        .map_err(|error| error.to_string())?
        .timestamp();
    let seconds = u64::try_from(reset).map_err(|error| error.to_string())?;
    UNIX_EPOCH
        .checked_add(Duration::from_secs(seconds.saturating_add(1)))
        .map(Some)
        .ok_or_else(|| "Invalid GitHub rate-limit reset".into())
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

    #[test]
    fn github_rate_limit_blocks_other_commands_until_reset() {
        let backoff = Mutex::new(None);
        let error = "GraphQL: API rate limit already exceeded for user ID 1.";
        let calls = std::cell::Cell::new(0);
        let result = gh_with_backoff(
            &backoff,
            || {
                calls.set(calls.get() + 1);
                Err::<String, String>(error.into())
            },
            || {
                calls.set(calls.get() + 1);
                Ok(
                    r#"{"data":{"rateLimit":{"remaining":0,"resetAt":"2099-01-01T00:00:00Z"}}}"#
                        .into(),
                )
            },
        );
        assert_eq!(result.unwrap_err(), error);
        assert_eq!(calls.get(), 2);
        assert_eq!(
            gh_with_backoff(
                &backoff,
                || -> Result<String, String> {
                    panic!("No command may reach GitHub before the reset")
                },
                || panic!("No probe while backed off"),
            )
            .unwrap_err(),
            error
        );
        backoff.lock().unwrap().as_mut().unwrap().until =
            SystemTime::now() - Duration::from_secs(1);
        assert_eq!(
            gh_with_backoff(
                &backoff,
                || Ok("fresh".to_string()),
                || panic!("No probe on success"),
            )
            .unwrap(),
            "fresh"
        );
        assert!(backoff.lock().unwrap().is_none());
    }

    #[test]
    fn github_rate_limit_probe_failure_still_pauses_requests() {
        let backoff = Mutex::new(None);
        let calls = std::cell::Cell::new(0);
        assert!(gh_with_backoff(
            &backoff,
            || {
                calls.set(calls.get() + 1);
                Err::<String, String>("GraphQL: API rate limit already exceeded".into())
            },
            || {
                calls.set(calls.get() + 1);
                Err("offline".into())
            },
        )
        .is_err());
        assert_eq!(calls.get(), 2);
        assert!(gh_with_backoff(
            &backoff,
            || -> Result<String, String> {
                panic!("A failed reset lookup must not cause a request storm")
            },
            || panic!("No probe while backed off"),
        )
        .is_err());
    }

    #[test]
    fn github_secondary_rate_limit_pauses_without_a_quota_probe() {
        let backoff = Mutex::new(None);
        let mut calls = 0;
        assert!(gh_with_backoff(
            &backoff,
            || {
                calls += 1;
                Err::<String, String>("You have exceeded a secondary rate limit".into())
            },
            || panic!("Secondary limits must not probe GraphQL"),
        )
        .is_err());
        assert_eq!(calls, 1);
        assert!(backoff.lock().unwrap().is_some());
    }

    #[test]
    fn github_network_errors_do_not_pause_other_commands() {
        let backoff = Mutex::new(None);
        assert!(gh_with_backoff(
            &backoff,
            || Err::<String, String>("error connecting to api.github.com".into()),
            || panic!("Network errors must not probe GraphQL"),
        )
        .is_err());
        assert!(backoff.lock().unwrap().is_none());
        assert!(gh_with_backoff(
            &backoff,
            || Ok("fresh".to_string()),
            || panic!("No probe on success"),
        )
        .is_ok());
    }

    #[test]
    fn github_rate_limit_reset_parser_requires_valid_quota_data() {
        let reset = parse_github_rate_limit_backoff(
            r#"{"data":{"rateLimit":{"remaining":0,"resetAt":"2026-10-06T13:48:40Z"}}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(reset, UNIX_EPOCH + Duration::from_secs(1791294521));
        assert!(
            parse_github_rate_limit_backoff(r#"{"data":{"rateLimit":{"remaining":10}}}"#)
                .unwrap()
                .is_none()
        );
        assert!(parse_github_rate_limit_backoff(r#"{"errors":[{"message":"offline"}]}"#).is_err());
        assert!(parse_github_rate_limit_backoff(
            r#"{"data":{"rateLimit":{"remaining":0,"resetAt":"invalid"}}}"#
        )
        .is_err());
    }
}
