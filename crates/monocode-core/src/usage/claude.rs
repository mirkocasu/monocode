use super::{parse_claude, FetchError, Snapshot};
use serde_json::Value;
use std::{io::Read, path::PathBuf, time::Duration};

/// Anthropic's subscription usage endpoint for an OAuth sign-in, which Pi's
/// Claude sign-ins use too.
pub(super) const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub(super) const USAGE_BETA: &str = "oauth-2025-04-20";

pub(super) fn fetch_for(profile: &crate::accounts::Profile) -> Result<Snapshot, FetchError> {
    let config = profile
        .directory(crate::provider::Kind::Claude)
        .map_err(FetchError::failed)?
        .or_else(config_dir);
    let credentials = credentials(config).ok_or_else(|| {
        FetchError::unavailable("Sign in with claude auth login, then refresh usage.")
    })?;
    let oauth = credentials.get("claudeAiOauth").unwrap_or(&credentials);
    let token = oauth["accessToken"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| FetchError::unavailable("Claude is not signed in."))?;
    let expiry = oauth["expiresAt"]
        .as_i64()
        .or_else(|| oauth["expiresAt"].as_str()?.parse::<i64>().ok());
    // The CLI owns its rotating refresh token. Never refresh or write it here.
    let expired = || expired_error(oauth);
    if expiry.is_some_and(|at| at <= crate::time::now_ms() as i64) {
        return Err(expired());
    }
    let response = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build()
        .get(USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", USAGE_BETA)
        .set("User-Agent", "claude-code/2.1.0")
        .call()
        .map_err(|error| match error {
            ureq::Error::Status(401, _) => expired(),
            ureq::Error::Status(403, _) => {
                FetchError::unavailable("Claude usage is unavailable for this account.")
            }
            ureq::Error::Status(status, _) => {
                FetchError::failed(format!("Claude usage request failed ({status})."))
            }
            _ => FetchError::failed("Could not reach Claude usage. Try refreshing again."),
        })?;
    let mut body = String::new();
    response
        .into_reader()
        .take(1024 * 1024)
        .read_to_string(&mut body)
        .map_err(|_| FetchError::failed("Could not read Claude usage response."))?;
    let value = serde_json::from_str(&body)
        .map_err(|_| FetchError::failed("Claude usage response was not JSON."))?;
    parse_claude(&value)
}

/// The access token lasts about 8 hours. While a refresh token is present the
/// CLI renews it on its next run, so that is not a sign-out: a failed (not
/// unavailable) result keeps the last usage and hides the sign-in panel.
fn expired_error(oauth: &Value) -> FetchError {
    if oauth["refreshToken"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        FetchError::failed("Claude usage updates after your next Claude message.")
    } else {
        FetchError::unavailable("Claude sign-in expired. Run claude auth login, then refresh.")
    }
}

fn config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}
fn credentials(config: Option<PathBuf>) -> Option<Value> {
    // On macOS the CLI keeps its login in Keychain only. An item that is there
    // but blank (the CLI clears it when a refresh fails) means signed out; an
    // old .credentials.json must not stand in for it, or the footer would
    // promise a renewal with a long-dead refresh token and hide Sign in.
    #[cfg(target_os = "macos")]
    {
        if let Some(raw) = keychain(config.as_deref()) {
            return credential_blob(&raw);
        }
    }
    let dir = config.or_else(|| crate::util::env::home().map(|home| home.join(".claude")))?;
    let raw = std::fs::read_to_string(dir.join(".credentials.json")).ok()?;
    credential_blob(&raw)
}
fn credential_blob(raw: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(raw.trim()).ok()?;
    value.get("claudeAiOauth").unwrap_or(&value)["accessToken"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    Some(value)
}

#[cfg(target_os = "macos")]
pub(crate) fn delete_keychain(config: &std::path::Path) -> Result<(), String> {
    use crate::util::run::{Failure, Keep, Run};
    let service = keychain_service(Some(config));
    let output = Run::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", &service])
        .stdout(Keep::Nothing)
        .stderr(Keep::Nothing)
        .deadline(Duration::from_secs(5))
        .supervised()
        .run_blocking()
        .map_err(|failure| match failure {
            Failure::TimedOut => "Removing Claude credentials timed out".to_owned(),
            failure => failure.to_string(),
        })?;
    // 44: there is no such item.
    if output.status.success() || output.status.code() == Some(44) {
        Ok(())
    } else {
        Err("Could not remove the account's Claude Keychain credentials".into())
    }
}

#[cfg(target_os = "macos")]
fn keychain_service(config: Option<&std::path::Path>) -> String {
    use sha2::{Digest, Sha256};
    use unicode_normalization::UnicodeNormalization;
    config
        .map(|dir| {
            let selector: String = dir.to_string_lossy().nfc().collect();
            let digest = format!("{:x}", Sha256::digest(selector.as_bytes()));
            format!("Claude Code-credentials-{}", &digest[..8])
        })
        .unwrap_or_else(|| "Claude Code-credentials".into())
}

#[cfg(target_os = "macos")]
/// The raw Keychain secret, or None when there is no item (or it cannot be read).
fn keychain(config: Option<&std::path::Path>) -> Option<String> {
    use crate::util::run::{Keep, Run};
    let service = keychain_service(config);
    let output = Run::new("/usr/bin/security")
        .args(["find-generic-password", "-s", &service, "-w"])
        .stdout(Keep::Head(1024 * 1024))
        .stderr(Keep::Nothing)
        .deadline(Duration::from_secs(5))
        .supervised()
        .run_blocking()
        .ok()?;
    (output.status.success() && !output.truncated)
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_expired_access_token_with_a_refresh_token_is_not_a_sign_out() {
        let renewable = serde_json::json!({"accessToken":"a","refreshToken":"r","expiresAt":1});
        assert!(!expired_error(&renewable).unavailable);
        // Claude Code blanks both tokens when a refresh fails.
        let wiped = serde_json::json!({"accessToken":"","refreshToken":"","expiresAt":0});
        assert!(expired_error(&wiped).unavailable);
        assert!(expired_error(&serde_json::json!({"accessToken":"a"})).unavailable);
    }
    #[test]
    fn accepts_nested_and_legacy_credentials_without_logging_secrets() {
        assert!(
            credential_blob(r#"{"claudeAiOauth":{"accessToken":"test","expiresAt":123}}"#)
                .is_some()
        );
        assert!(credential_blob(r#"{"accessToken":"test"}"#).is_some());
        assert!(credential_blob(r#"{"accessToken":" "}"#).is_none());
        assert!(credential_blob("invalid").is_none());
    }
}
