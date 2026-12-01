//! Some unrelated programs also install `pi`, `omp`, `fx` or `grok`. As in the
//! legacy binary resolver, verify their CLI contract before marking them installed.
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
            // Inspect only one symlink hop, as in the Tauri resolver. Never
            // mistake Grok's unrelated `agent` shim for Cursor.
            return std::fs::read_link(path).ok().is_some_and(|target| {
                target
                    .to_string_lossy()
                    .to_lowercase()
                    .contains("cursor-agent")
            });
        }
    }
    if !matches!(kind, Kind::Pi | Kind::Omp | Kind::Fx | Kind::Grok) {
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
    use crate::util::run::{Keep, Run};
    let text = Run::gui(path)
        .arg("--help")
        .stdout(Keep::Head(64 * 1024))
        .stderr(Keep::Nothing)
        .deadline(Duration::from_secs(3))
        .supervised()
        .run_blocking()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let valid = help_matches(kind, &text.to_lowercase());
    // A probe that said nothing may only have timed out, so it is tried again.
    if valid || !text.trim().is_empty() {
        cache.lock().unwrap().insert(key, (modified, valid));
    }
    valid
}
fn help_matches(kind: Kind, text: &str) -> bool {
    match kind {
        Kind::Pi | Kind::Omp => text.contains("--mode") && text.contains("rpc"),
        Kind::Fx => {
            text.contains("acp") && (text.contains("fx.sh") || text.contains("coding agent"))
        }
        Kind::Grok => text.contains("agent") && (text.contains("x.ai") || text.contains("grok")),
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
}
