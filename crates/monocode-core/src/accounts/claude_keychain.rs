//! macOS Keychain storage for Claude Code OAuth credentials.
#![cfg(target_os = "macos")]

use crate::util::run::{Failure, Keep, Run};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use unicode_normalization::UnicodeNormalization;

fn service(config: Option<&Path>) -> String {
    config
        .map(|dir| {
            let selector: String = dir.to_string_lossy().nfc().collect();
            let digest = format!("{:x}", Sha256::digest(selector.as_bytes()));
            format!("Claude Code-credentials-{}", &digest[..8])
        })
        .unwrap_or_else(|| "Claude Code-credentials".into())
}

/// The raw Keychain secret, or None when there is no item (or it cannot be read).
pub(crate) fn read(config: Option<&Path>) -> Option<String> {
    let service = service(config);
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

pub(crate) fn delete(config: &Path) -> Result<(), String> {
    let service = service(Some(config));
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
