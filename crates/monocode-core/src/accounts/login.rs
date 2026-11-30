use super::Profile;
use crate::{
    provider::{self, Kind},
    util::run::{Failure, Keep, Run},
};
use std::{
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

const DETAIL_TAIL: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthAction {
    SignIn,
    SignOut,
}
pub fn arguments(kind: Kind, action: AuthAction) -> Option<&'static [&'static str]> {
    match (kind, action) {
        (Kind::Claude | Kind::Devin, AuthAction::SignIn) => Some(&["auth", "login"]),
        (Kind::Claude | Kind::Devin, AuthAction::SignOut) => Some(&["auth", "logout"]),
        (Kind::Codex | Kind::Cursor, AuthAction::SignIn) => Some(&["login"]),
        (Kind::Codex | Kind::Cursor, AuthAction::SignOut) => Some(&["logout"]),
        (Kind::Grok, AuthAction::SignIn) => Some(&["login", "--oauth"]),
        (Kind::Fx, AuthAction::SignIn) => Some(&["login", "vercel"]),
        _ => None,
    }
}
/// The CLI opens its browser and owns credential writes. Never relay its URLs,
/// OAuth codes or tokens to logs, clipboard, or the native account metadata.
pub fn authenticate(
    kind: Kind,
    profile: &Profile,
    action: AuthAction,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let args = arguments(kind, action)
        .ok_or("This provider does not offer a single browser sign-in flow")?;
    let binary =
        provider::resolve(kind).ok_or_else(|| format!("{} CLI not installed", kind.label()))?;
    let mut run = Run::gui(binary);
    profile.apply(kind, run.command_mut())?;
    if let Some(home) = crate::util::env::home() {
        run = run.current_dir(home);
    }
    let output = run
        .args(args)
        .stdout(Keep::Nothing)
        .stderr(Keep::Tail(DETAIL_TAIL))
        .deadline(Duration::from_secs(if action == AuthAction::SignIn {
            600
        } else {
            30
        }))
        .cancel(Some(&cancel))
        .supervised()
        .run_blocking_tracked(|pid| super::track(pid, kind, profile))
        .map_err(|failure| match failure {
            Failure::Start(e) => format!("Could not start {} sign-in: {e}", kind.label()),
            Failure::Wait(e) => format!("Could not complete sign-in: {e}"),
            Failure::TimedOut => format!("{} sign-in timed out. Please try again.", kind.label()),
            Failure::Cancelled => "Sign-in cancelled".into(),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let message = safe_detail(&String::from_utf8_lossy(&output.stderr));
    Err(if message.is_empty() {
        format!("{} sign-in exited unexpectedly", kind.label())
    } else {
        message
    })
}
fn safe_detail(value: &str) -> String {
    let last = value
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or("");
    let urls = regex::Regex::new(r"(?i)https?://\S+").unwrap();
    urls.replace_all(last, "sign-in link")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_auth_commands_and_error_details_match_the_provider_flow() {
        assert_eq!(
            arguments(Kind::Claude, AuthAction::SignIn),
            Some(["auth", "login"].as_slice())
        );
        assert_eq!(
            arguments(Kind::Codex, AuthAction::SignOut),
            Some(["logout"].as_slice())
        );
        assert_eq!(
            arguments(Kind::Grok, AuthAction::SignIn),
            Some(["login", "--oauth"].as_slice())
        );
        assert!(arguments(Kind::Pi, AuthAction::SignIn).is_none());
        assert_eq!(
            safe_detail("first line\n Complete at https://example.test/?code=private\n"),
            "Complete at sign-in link"
        );
        assert_eq!(safe_detail(&"a".repeat(300)).len(), 240);
    }
}
