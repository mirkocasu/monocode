//! Launch-only harness update detection. All I/O runs on a worker; installation
//! occurs only when the user chooses Update. Nothing is persisted.
use crate::{
    catalog, cli,
    provider::{self, Kind, UpdateFeed},
};
use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering as AtomicOrdering},
    time::Duration,
};

const ANTIGRAVITY_MANIFEST_BASE: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

static CLAIMED: AtomicBool = AtomicBool::new(false);
pub fn claim_launch_check() -> bool {
    !CLAIMED.swap(true, AtomicOrdering::SeqCst)
}
#[derive(Clone, Debug)]
pub struct Update {
    pub harness: Kind,
    pub installed: String,
    pub latest: String,
}
fn feed(kind: Kind) -> Option<UpdateFeed> {
    kind.facts().update_feed
}
fn antigravity_platform() -> Option<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return Some("darwin_arm64");
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return Some("darwin_amd64");
    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "musl"))]
    return Some("linux_amd64_musl");
    #[cfg(all(target_os = "linux", target_arch = "x86_64", not(target_env = "musl")))]
    return Some("linux_amd64");
    #[cfg(all(target_os = "linux", target_arch = "aarch64", target_env = "musl"))]
    return Some("linux_arm64_musl");
    #[cfg(all(target_os = "linux", target_arch = "aarch64", not(target_env = "musl")))]
    return Some("linux_arm64");
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    return Some("windows_amd64");
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    return Some("windows_arm64");
    #[allow(unreachable_code)]
    None
}
fn feed_url(feed: UpdateFeed) -> Option<String> {
    match feed {
        UpdateFeed::Npm(package) => Some(format!("https://registry.npmjs.org/{package}/latest")),
        UpdateFeed::AntigravityManifest => antigravity_platform()
            .map(|platform| format!("{ANTIGRAVITY_MANIFEST_BASE}/{platform}.json")),
    }
}
fn resolve_updater_binary(kind: Kind) -> Option<PathBuf> {
    if kind == Kind::Antigravity {
        return provider::resolve_agy_binary();
    }
    provider::resolve(kind)
}
pub fn parse_version(text: &str) -> Option<String> {
    regex::Regex::new(r"\d+\.\d+\.\d+")
        .ok()?
        .find(text)
        .map(|m| m.as_str().to_owned())
}
fn parse_feed_version(text: &str) -> Result<String, String> {
    let body: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    parse_version(body["version"].as_str().unwrap_or(""))
        .ok_or("Update feed returned no version".into())
}
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let parts = |s: &str| {
        s.split('.')
            .map(|n| n.parse::<u64>().unwrap_or(0))
            .take(3)
            .collect::<Vec<_>>()
    };
    parts(a).cmp(&parts(b))
}
fn cwd() -> PathBuf {
    crate::util::env::home().unwrap_or_else(|| PathBuf::from("/"))
}
fn installed_at(path: &Path) -> Result<String, String> {
    let output =
        cli::output_blocking(path, &["--version".into()], &cwd(), Duration::from_secs(10))?;
    parse_version(&output).ok_or("CLI returned no version".into())
}
fn installed(kind: Kind) -> Result<String, String> {
    let path = resolve_updater_binary(kind).ok_or("CLI could not be resolved")?;
    installed_at(&path)
}
pub fn latest_version(kind: Kind) -> Result<String, String> {
    let feed = feed(kind).ok_or("No update feed for harness")?;
    let url = feed_url(feed).ok_or("No update feed for this platform")?;
    let text = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build()
        .get(&url)
        .set("User-Agent", "MonoCode")
        .set("Accept", "application/json")
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())?;
    parse_feed_version(&text)
}
/// Hidden and unresolved providers are excluded; failures are deliberately silent.
pub fn find_updates(hidden: &[String]) -> Vec<Update> {
    std::thread::scope(|scope| {
        let jobs = Kind::ALL
            .into_iter()
            .filter(|k| feed(*k).is_some() && !hidden.iter().any(|id| id == k.id()))
            .map(|harness| {
                scope.spawn(move || {
                    let installed = installed(harness).ok()?;
                    let latest = latest_version(harness).ok()?;
                    (compare_versions(&latest, &installed).is_gt()).then_some(Update {
                        harness,
                        installed,
                        latest,
                    })
                })
            })
            .collect::<Vec<_>>();
        jobs.into_iter()
            .filter_map(|job| job.join().ok().flatten())
            .collect()
    })
}
fn run_updater_binary(path: &Path, args: &[&str], update: &Update) -> Result<String, String> {
    cli::output_blocking(
        path,
        &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        &cwd(),
        Duration::from_secs(300),
    )
    .map_err(|error| {
        error
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("Update failed")
            .to_owned()
    })?;
    let version = installed_at(path).unwrap_or_else(|_| update.installed.clone());
    if compare_versions(&version, &update.latest).is_lt() {
        return Err(format!("Still on {version} after updating."));
    }
    Ok(version)
}
/// Use exactly the resolved CLI's own updater, then verify its actual version
/// and refresh models before reporting success (exit status alone is insufficient).
pub fn run_update(update: &Update) -> Result<String, String> {
    let args = update
        .harness
        .facts()
        .update_args
        .ok_or("No updater for harness")?;
    let path = resolve_updater_binary(update.harness).ok_or("CLI could not be resolved")?;
    let version = run_updater_binary(&path, args, update)?;
    catalog::invalidate_all(update.harness);
    // Claude reloads its catalog lazily for the account in use. Probing the
    // default account here would start a cold CLI on an account that may not
    // be in use, and that start may refresh (and rotate) its OAuth token.
    if update.harness != Kind::Claude {
        catalog::models_for_blocking(update.harness, &Default::default())?;
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_has_manifest_feed_and_update_command() {
        assert_eq!(
            feed(Kind::Antigravity),
            Some(UpdateFeed::AntigravityManifest)
        );
        assert_eq!(Kind::Antigravity.facts().update_args, Some(&["update"][..]));
        if let Some(platform) = antigravity_platform() {
            assert_eq!(
                feed_url(UpdateFeed::AntigravityManifest).as_deref(),
                Some(format!("{ANTIGRAVITY_MANIFEST_BASE}/{platform}.json").as_str())
            );
        }
    }

    #[test]
    fn parses_version_from_antigravity_manifest_json() {
        let json = r#"{
            "version": "1.5.25",
            "url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.25/cli_mac_arm64.tar.gz",
            "sha512": "deadbeef"
        }"#;
        assert_eq!(parse_feed_version(json).unwrap(), "1.5.25");
        assert!(parse_feed_version(r#"{"url":"x"}"#).is_err());
    }

    #[test]
    fn resolves_agy_for_direct_binary_wrapper_and_standalone_cases() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("agy_acp_server.par");
        assert_eq!(provider::resolve_agy_from(&missing, &[]), None);

        // Standalone server without an `agy` CLI must not run `agy_acp_server.par update`.
        let wrapper = dir.path().join("agy_acp_server.par");
        std::fs::write(&wrapper, "#!/bin/sh\n").unwrap();
        assert_eq!(provider::resolve_agy_from(&wrapper, &[]), None);

        // Sibling `agy` next to the wrapper is preferred.
        let agy = dir.path().join(provider::AGY_BINARY);
        std::fs::write(&agy, "#!/bin/sh\n").unwrap();
        assert_eq!(provider::resolve_agy_from(&wrapper, &[]), Some(agy.clone()));

        // Direct `agy` binary resolves to itself.
        assert_eq!(provider::resolve_agy_from(&agy, &[]), Some(agy));
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_updater_runs_update_and_verifies_bumped_version() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("version.txt");
        std::fs::write(&state, "1.5.24\n").unwrap();
        let agy = dir.path().join("agy");
        std::fs::write(
            &agy,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then cat \"{}\"; exit 0; fi\nif [ \"$1\" = \"update\" ]; then printf '1.5.25\\n' > \"{}\"; exit 0; fi\nexit 2\n",
                state.display(),
                state.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o700)).unwrap();

        let update = Update {
            harness: Kind::Antigravity,
            installed: "1.5.24".into(),
            latest: "1.5.25".into(),
        };
        let args = Kind::Antigravity.facts().update_args.unwrap();
        assert_eq!(run_updater_binary(&agy, args, &update).unwrap(), "1.5.25");
    }
}
