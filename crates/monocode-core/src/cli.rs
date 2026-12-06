//! Bounded CLI invocations for Settings management.
use crate::provider::Kind;
use crate::util::run::{Failure, Keep, Run};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{OnceLock, RwLock},
    time::Duration,
};

const OUTPUT_TAIL: usize = 64 * 1024;
fn paths() -> &'static RwLock<HashMap<String, String>> {
    static PATHS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    PATHS.get_or_init(Default::default)
}
/// Replaces the CLI path overrides. The app calls it once at startup: Settings
/// tells the user a changed path applies after a restart.
pub fn configure(overrides: &HashMap<String, String>) {
    *paths().write().unwrap() = overrides.clone();
}
pub fn configured(kind: Kind) -> Option<PathBuf> {
    paths()
        .read()
        .unwrap()
        .get(kind.id())
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
}
pub fn output_blocking(
    binary: &Path,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
) -> Result<String, String> {
    output_blocking_with(binary, args, cwd, timeout, |_| Ok(()))
}
/// [`output_blocking`] with `configure` applied to the command first, such as
/// the environment of the account it runs as.
pub fn output_blocking_with(
    binary: &Path,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
    configure: impl FnOnce(&mut std::process::Command) -> Result<(), String>,
) -> Result<String, String> {
    output_streams_blocking_with(binary, args, cwd, timeout, configure).map(|(out, _)| out)
}

/// Like [`output_blocking_with`], returning both stdout and stderr on success
/// so callers can inspect warnings or package-manager handoffs written to
/// either stream.
pub(crate) fn output_streams_blocking_with(
    binary: &Path,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
    configure: impl FnOnce(&mut std::process::Command) -> Result<(), String>,
) -> Result<(String, String), String> {
    let mut run = Run::gui(binary).args(args).current_dir(cwd);
    configure(run.command_mut())?;
    let output = run
        .stdout(Keep::Tail(OUTPUT_TAIL))
        .stderr(Keep::Tail(OUTPUT_TAIL))
        .deadline(timeout)
        .supervised()
        .run_blocking()
        .map_err(|failure| match failure {
            Failure::TimedOut => "CLI command timed out".to_owned(),
            failure => failure.to_string(),
        })?;
    let out = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.success() {
        Ok((out, err))
    } else {
        Err(format!("{err} {out}").trim().to_owned())
    }
}
#[derive(Clone, Debug)]
pub struct Inspection {
    pub path: PathBuf,
    pub version: String,
}
pub fn inspect_blocking(kind: Kind, path: Option<&str>) -> Result<Inspection, String> {
    let path = match path.filter(|s| !s.trim().is_empty()) {
        Some(p) => {
            let p = PathBuf::from(p);
            if !p.is_absolute() {
                return Err("Enter an absolute path to the CLI executable.".into());
            }
            p
        }
        None => crate::provider::resolve_auto(kind).ok_or("CLI could not be resolved")?,
    };
    if !path.is_file() {
        return Err("CLI executable does not exist.".into());
    }
    let cwd = crate::util::env::home().unwrap_or_else(|| PathBuf::from("/"));
    let version = output_blocking(&path, &["--version".into()], &cwd, Duration::from_secs(10))?;
    if kind == Kind::Codex
        && !regex::Regex::new(r"^codex-cli\s+\d+\.\d+\.\d+")
            .unwrap()
            .is_match(&version)
    {
        return Err("Codex CLI returned an invalid version.".into());
    }
    if kind == Kind::OpenCode {
        let v = regex::Regex::new(r"(?:^|\s)v?(\d+)\.(\d+)\.(\d+)").unwrap();
        let c = v
            .captures(&version)
            .ok_or("OpenCode CLI returned an invalid version.")?;
        let major = c[1].parse::<u32>().unwrap_or(0);
        let minor = c[2].parse::<u32>().unwrap_or(0);
        let patch = c[3].parse::<u32>().unwrap_or(0);
        if (major, minor, patch) < (1, 14, 19) {
            return Err(format!(
                "OpenCode v{major}.{minor}.{patch} is too old. Upgrade to v1.14.19 or newer."
            ));
        }
    }
    Ok(Inspection { path, version })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn validates_executable_and_provider_version_before_saving() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("CLI with spaces");
        std::fs::write(&path, "#!/bin/sh\nprintf 'codex-cli 1.2.3\\n'\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            inspect_blocking(Kind::Codex, path.to_str())
                .unwrap()
                .version,
            "codex-cli 1.2.3"
        );
        assert!(inspect_blocking(Kind::Codex, Some("relative/path"))
            .unwrap_err()
            .contains("absolute"));
        std::fs::write(&path, "#!/bin/sh\nprintf '1.10.3\\n'\n").unwrap();
        assert!(inspect_blocking(Kind::OpenCode, path.to_str())
            .unwrap_err()
            .contains("1.14.19"));
        assert!(inspect_blocking(Kind::Codex, path.to_str())
            .unwrap_err()
            .contains("invalid version"));
    }
}

#[cfg(test)]
mod configure_tests {
    use super::*;

    #[test]
    fn configure_replaces_the_overrides_every_time() {
        let with = |path: &str| HashMap::from([(Kind::Fx.id().to_owned(), path.to_owned())]);
        configure(&with("/opt/fx-one"));
        assert_eq!(configured(Kind::Fx), Some(PathBuf::from("/opt/fx-one")));
        configure(&with("/opt/fx-two"));
        assert_eq!(configured(Kind::Fx), Some(PathBuf::from("/opt/fx-two")));
        configure(&HashMap::new());
        assert_eq!(configured(Kind::Fx), None);
    }
}
