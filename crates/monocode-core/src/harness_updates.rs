//! Launch-only harness update detection. All I/O runs on a worker; installation
//! occurs only when the user chooses Update. Nothing is persisted.
use crate::util::env::{forget_login_shell_env, resolve_gui_binary};
use crate::{
    catalog, cli,
    provider::{self, Kind, UpdateFeed},
};
use serde_json::Value;
use std::{
    cmp::Ordering,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering as AtomicOrdering},
    time::Duration,
};

const UPDATE_TIMEOUT: Duration = Duration::from_secs(300);
/// Homebrew refreshes its formula index and then downloads the CLI.
const PACKAGE_MANAGER_TIMEOUT: Duration = Duration::from_secs(600);
const MISE_QUERY_TIMEOUT: Duration = Duration::from_secs(15);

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
#[cfg(test)]
fn run_updater_binary(path: &Path, args: &[&str], update: &Update) -> Result<String, String> {
    let owned = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    update_cli(path, &owned, None, None, || {})
        .map_err(|error| last_line(&error).unwrap_or("Update failed").to_owned())?;
    let version = installed_at(path).unwrap_or_else(|_| update.installed.clone());
    if compare_versions(&version, &update.latest).is_lt() {
        return Err(format!("Still on {version} after updating."));
    }
    Ok(version)
}
/// Update the resolved CLI the way it was installed (native self-updater,
/// `mise`, or Homebrew/package-manager handoff), then verify its actual
/// version and refresh models before reporting success (exit status alone is
/// insufficient).
pub fn run_update(update: &Update) -> Result<String, String> {
    let args = update
        .harness
        .facts()
        .update_args
        .ok_or("No updater for harness")?;
    let path = resolve_updater_binary(update.harness).ok_or("CLI could not be resolved")?;
    let owned = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mise = (update.harness != Kind::Antigravity)
        .then(|| resolve_gui_binary("mise"))
        .flatten();
    // Where a custom path came from, in the order `provider::resolve` reads them.
    let override_var = provider::binary_override_var(update.harness);
    let custom_path = if cli::configured(update.harness).is_some() {
        Some("The CLI path".to_owned())
    } else if std::env::var_os(&override_var).is_some_and(|value| !value.is_empty()) {
        Some(override_var)
    } else {
        None
    };
    update_cli(
        &path,
        &owned,
        mise.as_deref(),
        custom_path.as_deref(),
        forget_login_shell_env,
    )
    .map_err(|error| last_line(&error).unwrap_or("Update failed").to_owned())?;
    // Re-resolve after updating so version managers (mise) that moved the
    // version directory on PATH verify the newly installed binary.
    let version = installed(update.harness)
        .or_else(|_| installed_at(&path))
        .unwrap_or_else(|_| update.installed.clone());
    if compare_versions(&version, &update.latest).is_lt() {
        return Err(format!("Still on {version} after updating."));
    }
    catalog::invalidate_all(update.harness);
    // Claude reloads its catalog lazily for the account in use. Probing the
    // default account here would start a cold CLI on an account that may not
    // be in use, and that start may refresh (and rotate) its OAuth token.
    if update.harness != Kind::Claude {
        catalog::models_for_blocking(update.harness, &Default::default())?;
    }
    Ok(version)
}

/// Who installed the resolved CLI, which decides what updates it.
enum Installer {
    /// The CLI's own updater: native installs, and installs whose updater
    /// prints a package-manager handoff (Homebrew) or upgrades itself (npm).
    Cli,
    /// No harness updater moves a mise install. Claude Code only prints
    /// `mise upgrade claude` and exits 0; the others don't know mise.
    Mise { mise: PathBuf, install: MiseInstall },
}

/// The mise tool version that holds a CLI, as `mise ls` reports it.
struct MiseInstall {
    tool: String,
    version: String,
    install_path: PathBuf,
}

fn installer(binary: &Path, mise: Option<&Path>) -> Result<Installer, String> {
    if let Some(mise) = mise {
        if let Some(install) = mise_install(mise, binary)? {
            return Ok(Installer::Mise {
                mise: mise.to_path_buf(),
                install,
            });
        }
    }
    Ok(Installer::Cli)
}

fn update_cli(
    binary: &Path,
    args: &[String],
    mise: Option<&Path>,
    custom_path: Option<&str>,
    mut forget_shell_env: impl FnMut(),
) -> Result<String, String> {
    match installer(binary, mise)? {
        Installer::Cli => {
            let (stdout, stderr) = cli::output_streams_blocking_with(
                binary,
                args,
                &cwd(),
                UPDATE_TIMEOUT,
                |_| Ok(()),
            )?;
            apply_package_manager_handoff(binary, &stdout, &stderr, mise, &mut forget_shell_env)?;
            Ok(stdout)
        }
        Installer::Mise { mise, install } => {
            // A custom path (Settings or the environment) that points into
            // one version's install keeps running that version after an
            // upgrade, and MonoCode can't repoint it. A shim or `latest`
            // path follows upgrades.
            if let Some(source) = custom_path.filter(|_| binary.starts_with(&install.install_path))
            {
                return Err(format!(
                    "{source} is pinned to mise's {} install, so upgrading won't change the CLI MonoCode runs. Run `mise upgrade {}`, then update it, or point it at mise's shim to follow upgrades.",
                    install.version, install.tool
                ));
            }
            let output = cli::output_blocking(
                &mise,
                &["upgrade".into(), "--yes".into(), install.tool],
                &cwd(),
                UPDATE_TIMEOUT,
            )
            .map_err(|error| mise_reason(&error).to_owned())?;
            // A tool locked in mise.lock is on PATH by its version directory,
            // so the cached PATH still names the old install, and so would
            // the version check.
            forget_shell_env();
            Ok(output)
        }
    }
}

/// The mise install that holds `binary`. mise records where each tool
/// version lives, so this works for any harness and any mise backend.
///
/// A shim is always mise's, so a failed lookup is an error rather than a
/// reason to run the CLI's own updater against mise's install. For any other
/// binary, a failed lookup only means MonoCode can't tell, and the CLI's own
/// updater runs.
fn mise_install(mise: &Path, binary: &Path) -> Result<Option<MiseInstall>, String> {
    let Ok(real) = std::fs::canonicalize(binary) else {
        return Ok(None);
    };
    // A shim is a link to mise itself, which picks the install at run time.
    if std::fs::canonicalize(mise).is_ok_and(|mise| mise == real) {
        let name = binary
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let target = run_mise(mise, &["which", &name])?;
        let real =
            std::fs::canonicalize(target.trim()).map_err(|e| format!("mise which {name}: {e}"))?;
        return installed_mise_tool(mise, binary, &real);
    }
    Ok(installed_mise_tool(mise, binary, &real).ok().flatten())
}

fn installed_mise_tool(
    mise: &Path,
    binary: &Path,
    real: &Path,
) -> Result<Option<MiseInstall>, String> {
    let installed = run_mise(mise, &["ls", "--installed", "--json"])?;
    let installed: Value = serde_json::from_str(&installed).map_err(|e| format!("mise ls: {e}"))?;
    let version = cli::output_blocking(binary, &["--version".into()], &cwd(), MISE_QUERY_TIMEOUT)?;
    Ok(mise_tool_for(&installed, real, &version))
}

/// mise runs from the home directory so it reads the same global config as
/// the login shell MonoCode resolved the binary from.
fn run_mise(mise: &Path, args: &[&str]) -> Result<String, String> {
    let owned = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
    cli::output_blocking(mise, &owned, &cwd(), MISE_QUERY_TIMEOUT)
        .map_err(|error| format!("mise {}: {}", args.join(" "), mise_reason(&error)))
}

/// mise ends every error with `Version:` and `Run with --verbose` lines, so
/// the reason is the first `mise ERROR` line, not the last line.
fn mise_reason(error: &str) -> &str {
    error
        .lines()
        .map(str::trim)
        .find(|line| {
            line.starts_with("mise ERROR")
                && !line.starts_with("mise ERROR Version:")
                && !line.starts_with("mise ERROR Run with --verbose")
        })
        .or_else(|| last_line(error))
        .unwrap_or("failed")
}

/// Finds the install in `mise ls --installed --json` (tool name to installed
/// versions, each with an `install_path`) that holds `binary`.
///
/// A runtime's install also holds whatever its package manager added: under
/// a mise Node, `npm i -g @openai/codex` lands in Node's install. That CLI
/// updates itself through npm, and `mise upgrade node` would be wrong. So the
/// install counts only when the CLI reports the version mise installed.
fn mise_tool_for(installed: &Value, binary: &Path, reported_version: &str) -> Option<MiseInstall> {
    installed.as_object()?.iter().find_map(|(tool, versions)| {
        versions.as_array()?.iter().find_map(|install| {
            let install_path = PathBuf::from(install.get("install_path")?.as_str()?);
            let version = install.get("version")?.as_str()?;
            // `binary` is canonical; macOS reaches temp and data dirs
            // through symlinks such as /var -> /private/var.
            let dir = std::fs::canonicalize(&install_path).unwrap_or_else(|_| install_path.clone());
            (binary.starts_with(dir) && reports_version(reported_version, version)).then(|| {
                MiseInstall {
                    tool: tool.clone(),
                    version: version.to_owned(),
                    install_path,
                }
            })
        })
    })
}

/// Whether `--version` output names exactly `version`, as in
/// `2.1.308 (Claude Code)` or `opencode v2.1.4`. A substring match would let
/// mise's `2.1.3` claim a CLI that reports `2.1.30`.
fn reports_version(output: &str, version: &str) -> bool {
    output
        .split_whitespace()
        .any(|word| word.strip_prefix('v').unwrap_or(word) == version)
}

/// What an updater printed after exiting 0. `NotManaged` means it installed
/// the update itself. `Upgrade` is a package-manager command it told the
/// user to run. `Refused` is a command we will not execute.
#[derive(Debug)]
enum PackageManagerHandoff {
    NotManaged,
    Upgrade(PackageManagerCommand),
    Refused(String),
}

#[derive(Debug)]
struct PackageManagerCommand {
    program: String,
    args: Vec<String>,
}

impl PackageManagerCommand {
    fn display(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn apply_package_manager_handoff(
    binary: &Path,
    stdout: &str,
    stderr: &str,
    mise: Option<&Path>,
    forget_shell_env: &mut impl FnMut(),
) -> Result<(), String> {
    let command = match package_manager_handoff(stdout, stderr) {
        PackageManagerHandoff::NotManaged => return Ok(()),
        PackageManagerHandoff::Refused(reason) => return Err(reason),
        PackageManagerHandoff::Upgrade(command) => command,
    };
    let program = resolve_handoff_binary(binary, &command, mise)?;
    let mut args = command.args.clone();
    if command.program == "mise" && args.first().map(String::as_str) == Some("upgrade") {
        args.insert(1, "--yes".into());
    }
    cli::output_streams_blocking_with(&program, &args, &cwd(), PACKAGE_MANAGER_TIMEOUT, |cmd| {
        cmd.env("NONINTERACTIVE", "1");
        Ok(())
    })?;
    if command.program == "mise" {
        forget_shell_env();
    }
    Ok(())
}

/// Resolves the package manager binary for a handoff. For Homebrew, matches the
/// prefix that owns `binary` (e.g. `/opt/homebrew` vs `/usr/local` on Apple
/// Silicon) instead of running a mismatched `brew` from `PATH`.
fn resolve_handoff_binary(
    binary: &Path,
    command: &PackageManagerCommand,
    mise: Option<&Path>,
) -> Result<PathBuf, String> {
    if command.program == "brew" {
        if let Some(prefix) = homebrew_prefix_for(binary) {
            let brew = prefix.join("bin").join("brew");
            if brew.is_file() {
                return Ok(brew);
            }
            return Err(format!(
                "Could not find brew at {}. Run `{}` to finish the update.",
                brew.display(),
                command.display()
            ));
        }
    }
    if command.program == "mise" {
        if let Some(mise) = mise {
            return Ok(mise.to_path_buf());
        }
    }
    resolve_gui_binary(&command.program).ok_or_else(|| {
        format!(
            "Could not find {} on PATH. Run `{}` to finish the update.",
            command.program,
            command.display()
        )
    })
}

/// Derives the Homebrew prefix owning `binary` from its `Caskroom`/`Cellar`
/// path or sibling `bin/brew` executable.
fn homebrew_prefix_for(binary: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(binary).ok();
    for candidate in canonical.as_deref().into_iter().chain([binary]) {
        if let Some(prefix) = prefix_before_cellar_or_caskroom(candidate) {
            return Some(prefix);
        }
    }
    for candidate in [binary].into_iter().chain(canonical.as_deref()) {
        if let Some(bin_dir) = candidate.parent() {
            if bin_dir.file_name().and_then(|n| n.to_str()) == Some("bin") {
                if let Some(prefix) = bin_dir.parent() {
                    if prefix.join("bin").join("brew").is_file() {
                        return Some(prefix.to_path_buf());
                    }
                }
            }
        }
    }
    None
}

fn prefix_before_cellar_or_caskroom(path: &Path) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        if let Component::Normal(name) = component {
            if name == "Caskroom" || name == "Cellar" {
                return (!prefix.as_os_str().is_empty()).then_some(prefix);
            }
        }
        prefix.push(component.as_os_str());
    }
    None
}

/// Claude Code, and the other CLIs that follow it, exit 0 after printing
/// `To update, run:` for a Homebrew, winget, mise, or apk install. The
/// command is allowlisted and run as argv, never through a shell, so a tip
/// such as `brew uninstall && brew install` is not executed.
fn package_manager_handoff(stdout: &str, stderr: &str) -> PackageManagerHandoff {
    let text = strip_ansi(&format!("{stdout}\n{stderr}"));
    let lines: Vec<&str> = text.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let header = line.trim();
        if header != "To update, run:" && header != "To update manually, run:" {
            continue;
        }
        let Some(command_line) = lines[index + 1..]
            .iter()
            .map(|line| line.trim())
            .find(|line| !line.is_empty())
        else {
            return PackageManagerHandoff::Refused(
                "Updater said to run a package-manager command, but did not print one.".to_string(),
            );
        };
        return match parse_package_manager_command(command_line) {
            Some(command) => PackageManagerHandoff::Upgrade(command),
            None => PackageManagerHandoff::Refused(format!(
                "Updater asked for a package-manager command MonoCode will not run: {command_line}"
            )),
        };
    }
    PackageManagerHandoff::NotManaged
}

fn parse_package_manager_command(line: &str) -> Option<PackageManagerCommand> {
    if line.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ';' | '|' | '&' | '`' | '$' | '<' | '>' | '(' | ')' | '{' | '}' | '"' | '\'' | '\\'
            )
    }) {
        return None;
    }
    let tokens: Vec<String> = line.split_whitespace().map(str::to_string).collect();
    let (program, args) = tokens.split_first()?;
    if !allowed_package_manager(program, args) {
        return None;
    }
    Some(PackageManagerCommand {
        program: program.clone(),
        args: args.to_vec(),
    })
}

fn allowed_package_manager(program: &str, args: &[String]) -> bool {
    match program {
        "brew" => match args {
            [action, package] if action == "upgrade" && is_package_token(package) => true,
            [action, flag, package]
                if action == "upgrade" && flag == "--cask" && is_package_token(package) =>
            {
                true
            }
            _ => false,
        },
        "winget" | "mise" | "apk" => {
            args.len() == 2 && args[0] == "upgrade" && is_package_token(&args[1])
        }
        _ => false,
    }
}

fn is_package_token(token: &str) -> bool {
    let mut chars = token.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    (1..=80).contains(&token.len())
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '+' | '.' | '_' | '-'))
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Updaters print their reason last.
fn last_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).rfind(|line| !line.is_empty())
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

    #[test]
    fn finds_the_mise_tool_that_installed_a_cli() {
        let installed = serde_json::json!({
            "aqua:anthropics/claude-code": [{
                "version": "2.1.308",
                "install_path": "/home/me/.local/share/mise/installs/aqua-anthropics-claude-code/2.1.308",
            }],
            "node": [{
                "version": "26.11.1",
                "install_path": "/home/me/.local/share/mise/installs/node/26.11.1",
            }],
        });
        let claude = Path::new(
            "/home/me/.local/share/mise/installs/aqua-anthropics-claude-code/2.1.308/claude",
        );
        let found = mise_tool_for(&installed, claude, "2.1.308 (Claude Code)").unwrap();
        assert_eq!(found.tool, "aqua:anthropics/claude-code");
        assert_eq!(found.version, "2.1.308");

        // `npm i -g @openai/codex` under a mise Node: npm updates it, not mise.
        let codex = Path::new(
            "/home/me/.local/share/mise/installs/node/26.11.1/lib/node_modules/@openai/codex/bin/codex.js",
        );
        assert!(mise_tool_for(&installed, codex, "codex-cli 0.163.0").is_none());

        assert!(
            mise_tool_for(&installed, Path::new("/opt/homebrew/bin/claude"), "2.1.308").is_none()
        );
    }

    #[test]
    fn matches_only_the_complete_reported_version() {
        assert!(reports_version("2.1.308 (Claude Code)", "2.1.308"));
        assert!(reports_version("opencode v2.1.4", "2.1.4"));
        assert!(!reports_version("2.1.30 (Claude Code)", "2.1.3"));
        assert!(!reports_version("codex-cli 0.163.0-alpha", "0.163.0"));
    }

    #[test]
    fn runs_the_homebrew_upgrade_claude_prints_instead_of_installing() {
        let stdout = "Current version: 2.1.284\nChecking for updates to latest version...\n\nClaude is managed by Homebrew.\nUpdate available: 2.1.284 → 2.1.285\n\nTo update, run:\n  brew upgrade claude-code@latest\n";
        match package_manager_handoff(stdout, "") {
            PackageManagerHandoff::Upgrade(command) => {
                assert_eq!(command.display(), "brew upgrade claude-code@latest");
            }
            other => panic!("expected the brew upgrade command, got {other:?}"),
        }
    }

    #[test]
    fn leaves_a_native_update_that_did_not_ask_for_a_package_manager() {
        let stdout = "Successfully updated to version 2.1.285\n";
        assert!(matches!(
            package_manager_handoff(stdout, ""),
            PackageManagerHandoff::NotManaged
        ));
        let up_to_date = "Claude is managed by Homebrew.\nClaude is up to date!\n\nTip: For more frequent updates, use the claude-code@latest cask:\n  brew uninstall --cask claude-code && brew install --cask claude-code@latest\n";
        assert!(matches!(
            package_manager_handoff(up_to_date, ""),
            PackageManagerHandoff::NotManaged
        ));
    }

    #[test]
    fn runs_winget_mise_and_apk_upgrade_commands() {
        for (stdout, expected) in [
            (
                "To update, run:\n  winget upgrade Anthropic.ClaudeCode\n",
                "winget upgrade Anthropic.ClaudeCode",
            ),
            (
                "To update manually, run:\n  mise upgrade claude\n",
                "mise upgrade claude",
            ),
            (
                "To update, run:\n  apk upgrade claude-code\n",
                "apk upgrade claude-code",
            ),
            (
                "To update, run:\n  brew upgrade --cask claude-code\n",
                "brew upgrade --cask claude-code",
            ),
        ] {
            match package_manager_handoff(stdout, "") {
                PackageManagerHandoff::Upgrade(command) => {
                    assert_eq!(command.display(), expected);
                }
                other => panic!("expected {expected}, got {other:?}"),
            }
        }
    }

    #[test]
    fn reads_an_upgrade_command_wrapped_in_ansi_bold() {
        let stdout = "To update, run:\n\u{1b}[1m  brew upgrade claude-code@latest\u{1b}[0m\n";
        match package_manager_handoff(stdout, "") {
            PackageManagerHandoff::Upgrade(command) => {
                assert_eq!(command.program, "brew");
                assert_eq!(
                    command.args,
                    vec!["upgrade".to_string(), "claude-code@latest".to_string()]
                );
            }
            other => panic!("expected the brew upgrade command, got {other:?}"),
        }
    }

    #[test]
    fn refuses_package_manager_commands_that_are_not_a_plain_upgrade() {
        for stdout in [
            "To update, run:\n  brew uninstall --cask claude-code && brew install --cask claude-code@latest\n",
            "To update, run:\n  brew upgrade claude-code; rm -rf /\n",
            "To update, run:\n  brew upgrade ../../evil\n",
            "To update, run:\n  sudo brew upgrade claude-code\n",
            "To update, run:\n  brew upgrade claude-code --force\n",
            "To update, run:\n\n",
        ] {
            assert!(
                matches!(
                    package_manager_handoff(stdout, ""),
                    PackageManagerHandoff::Refused(_)
                ),
                "{stdout}"
            );
        }
    }

    #[cfg(unix)]
    struct MiseFixture {
        root: tempfile::TempDir,
        mise: PathBuf,
        install: PathBuf,
        latest: PathBuf,
        shim: PathBuf,
    }

    #[cfg(unix)]
    impl MiseFixture {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;

            let root = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(root.path()).unwrap();
            let dir = base.join("installs/claude/2.1.308");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::create_dir_all(base.join("shims")).unwrap();
            let base_str = base.to_string_lossy();
            let mise = base.join("mise");
            let install = dir.join("claude");
            let latest = base.join("installs/claude/latest/claude");
            let shim = base.join("shims/claude");
            let script = format!(
                r#"#!/bin/sh
current="$(cd '{base_str}/installs/claude/latest' && pwd -P)/claude"
if [ "$(basename "$0")" = claude ]; then exec "$current" "$@"; fi
case "$1" in
  which) [ -f '{base_str}/which-fails' ] && {{ printf '%s\n' 'mise ERROR claude is not a mise bin. Perhaps you need to install it first.' 'mise ERROR Version: 2026.10.13 macos-arm64 (2026-10-17)' 'mise ERROR Run with --verbose or MISE_VERBOSE=1 for more information' >&2; exit 1; }}
         echo "$current" ;;
  ls) echo '{{"claude":[{{"version":"2.1.308","install_path":"{dir}"}}]}}' ;;
  upgrade) echo "mise $*" >> '{base_str}/log'
           mkdir -p '{base_str}/installs/claude/2.1.310'
           sed 's/2\.1\.308/2.1.310/' '{install}' > '{base_str}/installs/claude/2.1.310/claude'
           chmod +x '{base_str}/installs/claude/2.1.310/claude'
           ln -sfn 2.1.310 '{base_str}/installs/claude/latest' ;;
esac
"#,
                install = install.display(),
                dir = dir.display(),
            );
            std::fs::write(&mise, script).unwrap();
            std::fs::write(
                &install,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '2.1.308 (Claude Code)'; else echo \"claude $*\" >> '{base_str}/log'; fi\n"
                ),
            )
            .unwrap();
            for path in [&mise, &install] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::os::unix::fs::symlink("2.1.308", base.join("installs/claude/latest")).unwrap();
            std::os::unix::fs::symlink(&mise, &shim).unwrap();
            MiseFixture {
                root,
                mise,
                install,
                latest,
                shim,
            }
        }

        fn update(
            &self,
            binary: &Path,
            custom_path: Option<&str>,
            forgot: &std::cell::Cell<bool>,
        ) -> Result<String, String> {
            update_cli(
                binary,
                &["update".to_string()],
                Some(&self.mise),
                custom_path,
                || forgot.set(true),
            )
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.root.path().join("log")).unwrap_or_default()
        }
    }

    #[cfg(unix)]
    fn version_of(binary: &Path) -> String {
        cli::output_blocking(binary, &["--version".into()], &cwd(), MISE_QUERY_TIMEOUT).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn upgrades_a_mise_install_through_mise_and_rereads_path() {
        let paths: [fn(&MiseFixture) -> PathBuf; 2] = [|m| m.install.clone(), |m| m.shim.clone()];
        for binary in paths {
            let mise = MiseFixture::new();
            let binary = binary(&mise);
            let forgot = std::cell::Cell::new(false);
            mise.update(&binary, None, &forgot).unwrap();
            assert!(forgot.get(), "{}", binary.display());
            assert_eq!(mise.log(), "mise upgrade --yes claude\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_custom_cli_path_runs_the_new_version_only_if_it_follows_upgrades() {
        let paths: [fn(&MiseFixture) -> PathBuf; 2] = [|m| m.latest.clone(), |m| m.shim.clone()];
        for binary in paths {
            let mise = MiseFixture::new();
            let binary = binary(&mise);
            let forgot = std::cell::Cell::new(false);
            mise.update(&binary, Some("The CLI path"), &forgot).unwrap();
            assert_eq!(
                version_of(&binary),
                "2.1.310 (Claude Code)",
                "{}",
                binary.display()
            );
        }

        // A path into 2.1.308's own directory would keep running 2.1.308.
        let mise = MiseFixture::new();
        let forgot = std::cell::Cell::new(false);
        let error = mise
            .update(&mise.install, Some("MONOCODE_CLAUDE_BINARY"), &forgot)
            .unwrap_err();
        assert!(
            error.starts_with("MONOCODE_CLAUDE_BINARY is pinned to mise's 2.1.308 install"),
            "{error}"
        );
        assert!(error.contains("`mise upgrade claude`"), "{error}");
        assert_eq!(mise.log(), "");
        assert_eq!(version_of(&mise.install), "2.1.308 (Claude Code)");
    }

    #[cfg(unix)]
    #[test]
    fn runs_the_cli_updater_when_no_package_manager_owns_the_install() {
        let mise = MiseFixture::new();
        let other = mise.root.path().join("claude");
        std::fs::copy(&mise.install, &other).unwrap();
        let forgot = std::cell::Cell::new(false);
        mise.update(&other, None, &forgot).unwrap();
        assert_eq!(mise.log(), "claude update\n");
        assert!(!forgot.get());
    }

    #[cfg(unix)]
    #[test]
    fn reports_a_failed_mise_lookup_for_a_shim() {
        let mise = MiseFixture::new();
        std::fs::write(mise.root.path().join("which-fails"), "").unwrap();
        let forgot = std::cell::Cell::new(false);
        let error = mise.update(&mise.shim, None, &forgot).unwrap_err();
        assert_eq!(
            error,
            "mise which claude: mise ERROR claude is not a mise bin. Perhaps you need to install it first."
        );
        assert_eq!(mise.log(), "");
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_handoff_runs_prefix_matched_brew_and_reads_stderr() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let prefix = base.join("opt/homebrew");
        let cask_dir = prefix.join("Caskroom/claude-code/2.1.284");
        let bin_dir = prefix.join("bin");
        std::fs::create_dir_all(&cask_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();

        let log = base.join("brew.log");
        let version_file = base.join("version.txt");
        std::fs::write(&version_file, "2.1.284 (Claude Code)\n").unwrap();

        let claude_real = cask_dir.join("claude");
        std::fs::write(
            &claude_real,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then cat '{}'; exit 0; fi\nprintf 'To update, run:\\n  brew upgrade claude-code@latest\\n' >&2\nexit 0\n",
                version_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&claude_real, std::fs::Permissions::from_mode(0o755)).unwrap();

        let claude_link = bin_dir.join("claude");
        std::os::unix::fs::symlink(&claude_real, &claude_link).unwrap();

        let brew = bin_dir.join("brew");
        std::fs::write(
            &brew,
            format!(
                "#!/bin/sh\nprintf 'NONINTERACTIVE=%s %s\\n' \"$NONINTERACTIVE\" \"$*\" >> '{}'\nprintf '2.1.285 (Claude Code)\\n' > '{}'\n",
                log.display(),
                version_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&brew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let update = Update {
            harness: Kind::Claude,
            installed: "2.1.284".into(),
            latest: "2.1.285".into(),
        };
        assert_eq!(
            run_updater_binary(&claude_link, &["update"], &update).unwrap(),
            "2.1.285"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "NONINTERACTIVE=1 upgrade claude-code@latest\n"
        );

        // If the matched Homebrew prefix lacks `bin/brew`, refuse rather than
        // falling back to another prefix's brew on PATH.
        std::fs::remove_file(&brew).unwrap();
        let err = run_updater_binary(&claude_link, &["update"], &update).unwrap_err();
        assert!(err.contains(&brew.display().to_string()), "{err}");
    }
}
