//! macOS Keychain storage for Claude Code OAuth credentials.
#![cfg(target_os = "macos")]

use crate::util::run::{Failure, Keep, Run};
use sha2::{Digest, Sha256};
use std::{ffi::OsStr, path::Path, time::Duration};
use unicode_normalization::UnicodeNormalization;

fn service(selector: &OsStr) -> String {
    if selector.is_empty() {
        return "Claude Code-credentials".into();
    }
    // Claude Code hashes the exact, NFC-normalized selector string and uses
    // the first eight lowercase hex characters as its Keychain service suffix.
    let selector: String = selector.to_string_lossy().nfc().collect();
    let digest = format!("{:x}", Sha256::digest(selector.as_bytes()));
    format!("Claude Code-credentials-{}", &digest[..8])
}

/// The raw Keychain secret, or None when there is no item (or it cannot be read).
pub(crate) fn read(config: Option<&Path>) -> Option<String> {
    let service = service(super::claude_credential_selector(config));
    read_with(&service, login_username().as_deref(), read_keychain)
}

fn read_with(
    service: &str,
    account: Option<&str>,
    mut lookup: impl FnMut(&str, Option<&str>) -> Result<Option<String>, ()>,
) -> Option<String> {
    if let Some(account) = account {
        // A legacy or blank entry with the same service can mask the active
        // login item; only fall back to service-only lookup on errSecItemNotFound.
        match lookup(service, Some(account)) {
            Ok(Some(raw)) => return Some(raw),
            Err(()) => return None,
            Ok(None) => {}
        }
    }
    lookup(service, None).ok().flatten()
}

fn read_keychain(service: &str, account: Option<&str>) -> Result<Option<String>, ()> {
    let mut run = Run::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-w"])
        .stdout(Keep::Head(1024 * 1024))
        .stderr(Keep::Nothing)
        .deadline(Duration::from_secs(5))
        .supervised();
    if let Some(account) = account {
        run = run.args(["-a", account]);
    }
    let output = run.run_blocking().map_err(|_| ())?;
    classify_lookup(
        output.status.success(),
        output.status.code(),
        output.truncated,
        &output.stdout,
    )
}

fn classify_lookup(
    success: bool,
    code: Option<i32>,
    truncated: bool,
    stdout: &[u8],
) -> Result<Option<String>, ()> {
    if success && !truncated {
        Ok(Some(String::from_utf8_lossy(stdout).into_owned()))
    } else if code == Some(44) {
        // errSecItemNotFound
        Ok(None)
    } else {
        Err(())
    }
}

fn login_username() -> Option<String> {
    let uid = unsafe { libc::getuid() };
    let mut buf = vec![0u8; 4096];
    let mut pwd = unsafe { std::mem::zeroed::<libc::passwd>() };
    let mut result = std::ptr::null_mut::<libc::passwd>();
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    let user = unsafe {
        std::ffi::CStr::from_ptr(pwd.pw_name)
            .to_string_lossy()
            .into_owned()
    };
    (!user.is_empty()).then_some(user)
}

pub(crate) fn delete(config: &Path) -> Result<(), String> {
    let service = service(super::claude_credential_selector(Some(config)));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_scoped_lookup_wins_without_service_only_fallback() {
        let mut calls = Vec::new();
        let found = read_with(
            "Claude Code-credentials",
            Some("alice"),
            |service, account| {
                calls.push((service.to_owned(), account.map(str::to_owned)));
                Ok(Some("{\"accessToken\":\"ok\"}".into()))
            },
        );
        assert_eq!(found.as_deref(), Some("{\"accessToken\":\"ok\"}"));
        assert_eq!(
            calls,
            vec![("Claude Code-credentials".into(), Some("alice".into()))]
        );
    }

    #[test]
    fn missing_account_item_falls_back_to_service_only_lookup() {
        let mut calls = Vec::new();
        let found = read_with(
            "Claude Code-credentials",
            Some("alice"),
            |service, account| {
                calls.push((service.to_owned(), account.map(str::to_owned)));
                if account.is_some() {
                    Ok(None)
                } else {
                    Ok(Some("{\"accessToken\":\"legacy\"}".into()))
                }
            },
        );
        assert_eq!(found.as_deref(), Some("{\"accessToken\":\"legacy\"}"));
        assert_eq!(
            calls,
            vec![
                ("Claude Code-credentials".into(), Some("alice".into())),
                ("Claude Code-credentials".into(), None),
            ]
        );
    }

    #[test]
    fn keychain_access_error_does_not_fall_back_to_service_only_lookup() {
        let mut calls = Vec::new();
        let found = read_with(
            "Claude Code-credentials",
            Some("alice"),
            |service, account| {
                calls.push((service.to_owned(), account.map(str::to_owned)));
                Err(())
            },
        );
        assert_eq!(found, None);
        assert_eq!(
            calls,
            vec![("Claude Code-credentials".into(), Some("alice".into()))]
        );
    }

    #[test]
    fn classify_lookup_distinguishes_item_not_found_from_errors() {
        assert_eq!(
            classify_lookup(true, Some(0), false, b"secret"),
            Ok(Some("secret".into()))
        );
        assert_eq!(classify_lookup(true, Some(0), true, b"secret"), Err(()));
        assert_eq!(classify_lookup(false, Some(44), false, b""), Ok(None));
        assert_eq!(classify_lookup(false, Some(36), false, b""), Err(()));
        assert_eq!(classify_lookup(false, None, false, b""), Err(()));
    }

    #[test]
    fn login_username_resolves_current_unix_user() {
        assert!(login_username().is_some_and(|user| !user.is_empty()));
    }

    #[test]
    fn default_account_reads_unsuffixed_keychain_service_unlike_explicit_paths() {
        let selector = super::super::claude_credential_selector(None);
        assert_eq!(selector, OsStr::new(""));
        assert_eq!(service(selector), "Claude Code-credentials");
        assert_eq!(
            service(super::super::claude_credential_selector(Some(Path::new(
                "/tmp/profile"
            )))),
            "Claude Code-credentials-902e721c"
        );
        assert_ne!(
            service(selector),
            service(OsStr::new("/Users/someone/.claude"))
        );
    }
}
