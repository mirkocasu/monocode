//! Some unrelated programs also install `pi`, `omp`, `fx` or `grok`: verify
//! their CLI contract before marking them installed.
use super::*;
use std::sync::OnceLock;
/// What `--help` said about a binary, until the binary changes.
type IdentityCache = HashMap<(Kind, PathBuf), (Option<std::time::SystemTime>, bool)>;
pub(super) fn matches(kind: Kind, path: &Path) -> bool {
    if kind == Kind::Cursor {
        if path.components().any(|p| p.as_os_str() == ".grok") {
            return false;
        }
        if path.file_stem().is_some_and(|name| name == "agent") {
            // Inspect only one symlink hop. Never mistake Grok's unrelated
            // `agent` shim for Cursor.
            return std::fs::read_link(path).ok().is_some_and(|target| {
                target
                    .to_string_lossy()
                    .to_lowercase()
                    .contains("cursor-agent")
            });
        }
    }
    if kind == Kind::Antigravity && !antigravity::is_cli(path) {
        // Standalone `.par` / `.exe` servers predate the unified CLI.
        return true;
    }
    if !matches!(
        kind,
        Kind::Pi | Kind::Omp | Kind::Fx | Kind::Grok | Kind::Antigravity
    ) {
        return true;
    }
    static CACHE: OnceLock<Mutex<IdentityCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let key = (kind, path.to_path_buf());
    let modified = path.metadata().ok().and_then(|m| m.modified().ok());
    if let Some(&(at, valid)) = cache.lock().unwrap().get(&key) {
        if at == modified {
            return valid;
        }
    }
    if static_matches(kind, path) {
        cache.lock().unwrap().insert(key, (modified, true));
        return true;
    }
    use crate::util::run::{Keep, Run};
    let text = Run::gui(path)
        .arg("--help")
        .stdout(Keep::Head(64 * 1024))
        .stderr(Keep::Head(64 * 1024))
        .deadline(Duration::from_secs(8))
        .supervised()
        .run_blocking()
        .map(|output| {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.is_empty() {
                text.push('\n');
                text.push_str(&stderr);
            }
            text
        })
        .unwrap_or_default();
    let valid = help_matches(kind, &text.to_lowercase());
    // A probe that said nothing may only have timed out, so it is tried again.
    if valid || !text.trim().is_empty() {
        cache.lock().unwrap().insert(key, (modified, valid));
    }
    valid
}
/// Identify npm-installed Pi / omp binaries from their enclosing `package.json`
/// or static script markers without spawning `--help`, which can time out under
/// disk/CPU load on macOS.
fn static_matches(kind: Kind, path: &Path) -> bool {
    let packages: &[&str] = match kind {
        Kind::Pi => &[
            "@earendil-works/pi-coding-agent",
            "@mariozechner/pi-coding-agent",
        ],
        Kind::Omp => &["@oh-my-pi/pi-coding-agent", "@oh-my-pi/cli"],
        _ => return false,
    };
    if let Ok(file) = std::fs::File::open(path) {
        let mut head = Vec::new();
        if file.take(64 * 1024).read_to_end(&mut head).is_ok() {
            let text = String::from_utf8_lossy(&head).to_lowercase();
            if packages.iter().any(|pkg| text.contains(pkg)) {
                return true;
            }
        }
    }
    let Ok(real) = std::fs::canonicalize(path) else {
        return false;
    };
    let mut dir = real.parent();
    for _ in 0..6 {
        let Some(current) = dir else {
            break;
        };
        let manifest = current.join("package.json");
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            if let Ok(pkg) = serde_json::from_str::<Value>(&text) {
                if pkg["name"]
                    .as_str()
                    .is_some_and(|name| packages.iter().any(|pkg| name.eq_ignore_ascii_case(pkg)))
                {
                    return true;
                }
                return false;
            }
        }
        dir = current.parent();
    }
    false
}
fn help_matches(kind: Kind, text: &str) -> bool {
    match kind {
        Kind::Pi | Kind::Omp => text.contains("--mode") && text.contains("rpc"),
        Kind::Fx => {
            text.contains("acp") && (text.contains("fx.sh") || text.contains("coding agent"))
        }
        Kind::Grok => text.contains("agent") && (text.contains("x.ai") || text.contains("grok")),
        Kind::Antigravity => {
            text.contains("usage of agy")
                && text.contains("--prompt-interactive")
                && text.contains("--print")
        }
        _ => true,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn an_unrelated_binary_is_asked_for_its_help_once() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("fx");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\necho probed >> {}/probes\necho 'fx: command-line json processing tool'\n",
                dir.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        for _ in 0..3 {
            assert!(!matches(Kind::Fx, &binary));
        }
        let probes = std::fs::read_to_string(dir.path().join("probes")).unwrap();
        assert_eq!(probes.lines().count(), 1);
    }
    #[test]
    fn rejects_unrelated_binaries_with_the_same_name() {
        assert!(!help_matches(
            Kind::Fx,
            "fx: command-line json processing tool"
        ));
        assert!(help_matches(
            Kind::Fx,
            "fx: coding agent. acp stdio. https://fx.sh"
        ));
        assert!(!help_matches(
            Kind::Pi,
            "pi: print digits of pi --precision"
        ));
        assert!(help_matches(Kind::Pi, "pi --mode rpc"));
        assert!(help_matches(Kind::Grok, "grok build: x.ai agent stdio"));
    }
    #[cfg(unix)]
    #[test]
    fn pi_and_omp_npm_symlinks_verify_from_package_json_without_spawning_help() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        for (kind, pkg_name, bin_name) in [
            (Kind::Pi, "@earendil-works/pi-coding-agent", "pi"),
            (Kind::Omp, "@oh-my-pi/pi-coding-agent", "omp"),
        ] {
            let pkg_root = dir.path().join(bin_name).join("pkg");
            let bin_dir = pkg_root.join("dist/bin");
            std::fs::create_dir_all(&bin_dir).unwrap();
            std::fs::write(
                pkg_root.join("package.json"),
                format!(r#"{{"name":"{pkg_name}"}}"#),
            )
            .unwrap();
            let entry = bin_dir.join("cli.js");
            let marker = dir.path().join(format!("{bin_name}.spawned"));
            std::fs::write(
                &entry,
                format!("#!/bin/sh\necho spawned > {}\nexit 1\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o700)).unwrap();
            let link = dir.path().join(format!("link-{bin_name}"));
            symlink(&entry, &link).unwrap();
            assert!(matches(kind, &link));
            assert!(
                !marker.exists(),
                "static package.json verification must not spawn --help"
            );
        }
    }
    #[test]
    fn antigravity_identity_requires_the_agy_cli_contract() {
        assert!(help_matches(
            Kind::Antigravity,
            "usage of agy:\n  --print\n  --prompt-interactive\n  -p"
        ));
        assert!(!help_matches(
            Kind::Antigravity,
            "usage: agy [options]\n  --output FILE"
        ));
        assert!(antigravity::is_cli(Path::new("/home/user/.local/bin/agy")));
        assert!(!antigravity::is_cli(Path::new(
            "/home/user/.local/share/agy-acp/agy_acp_server.par"
        )));
    }
    #[cfg(unix)]
    #[test]
    fn antigravity_probe_reads_help_from_stderr() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agy");
        std::fs::write(
            &path,
            "#!/bin/sh\necho 'Usage of agy:' >&2\necho '  --print' >&2\necho '  --prompt-interactive' >&2\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches(Kind::Antigravity, &path));
    }
}
