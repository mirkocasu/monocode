//! The user's environment as a terminal sees it: the home folder, the XDG
//! config folder and the PATH for child processes. A Finder-launched app
//! inherits launchd's bare environment, so these fill in what a login shell has.
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
#[cfg(not(windows))]
use std::{process::Stdio, sync::mpsc};

#[cfg(not(windows))]
const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);
const LOGIN_SHELL_RETRY: Duration = Duration::from_secs(30);

static LOGIN_SHELL: Mutex<LoginShell> = Mutex::new(LoginShell::new());

/// The home folder: the platform's variable first, empty values skipped, then
/// the Windows drive pair, then the passwd entry.
pub fn home() -> Option<PathBuf> {
    home_from(
        |key| std::env::var_os(key),
        || passwd_identity().map(|id| id.home),
    )
}

fn home_from(
    var: impl Fn(&str) -> Option<OsString>,
    passwd: impl FnOnce() -> Option<String>,
) -> Option<PathBuf> {
    #[cfg(windows)]
    let keys = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let keys = ["HOME", "USERPROFILE"];
    let set = |key: &str| var(key).filter(|value| !value.is_empty());
    if let Some(home) = keys.into_iter().find_map(set) {
        return Some(home.into());
    }
    match (set("HOMEDRIVE"), set("HOMEPATH")) {
        (Some(mut drive), Some(path)) => {
            drive.push(path);
            Some(drive.into())
        }
        _ => passwd().map(PathBuf::from),
    }
}

/// `~` and `~/rest` (also `~\rest` on Windows) under the home folder; any
/// other path, or any path when there is no home folder, is unchanged.
pub fn expand_home(path: impl AsRef<Path>) -> PathBuf {
    expand_home_with(path.as_ref(), home)
}

fn expand_home_with(path: &Path, home: impl FnOnce() -> Option<PathBuf>) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if text == "~" {
        return home().unwrap_or_else(|| path.to_path_buf());
    }
    let rest = text.strip_prefix("~/").or_else(|| {
        if cfg!(windows) {
            text.strip_prefix("~\\")
        } else {
            None
        }
    });
    if let Some(rest) = rest {
        if let Some(home) = home() {
            return home.join(rest);
        }
    }
    path.to_path_buf()
}

/// `$XDG_CONFIG_HOME`, else `~/.config`: where XDG tools such as OpenCode read
/// their user config, on every platform.
pub fn xdg_config_home() -> Option<PathBuf> {
    xdg_config_home_from(std::env::var_os("XDG_CONFIG_HOME"), home)
}

fn xdg_config_home_from(
    xdg: Option<OsString>,
    home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    xdg.filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| home().map(|home| home.join(".config")))
}

struct PasswdIdentity {
    home: String,
    user: String,
    shell: String,
}

fn passwd_identity() -> Option<PasswdIdentity> {
    #[cfg(unix)]
    {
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
        unsafe {
            let user = std::ffi::CStr::from_ptr(pwd.pw_name)
                .to_string_lossy()
                .into_owned();
            let home = std::ffi::CStr::from_ptr(pwd.pw_dir)
                .to_string_lossy()
                .into_owned();
            let shell = std::ffi::CStr::from_ptr(pwd.pw_shell)
                .to_string_lossy()
                .into_owned();
            if user.is_empty() || home.is_empty() {
                return None;
            }
            Some(PasswdIdentity { home, user, shell })
        }
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Resolve `name` the way a terminal would, then fall back to common install
/// dirs.
pub fn resolve_gui_binary(name: &str) -> Option<PathBuf> {
    which_in_path(&gui_search_path(), name)
}

/// The PATH a login terminal would have, for the processes the app starts.
pub fn gui_search_path() -> String {
    let login = LOGIN_SHELL
        .lock()
        .ok()
        .and_then(|mut shell| shell.path(Instant::now(), load_login_shell_path));
    gui_search_path_from(login, home(), std::env::var("PATH").ok())
}

/// `gui_search_path` without ever starting the login shell: its PATH is used
/// only when something already read it.
pub fn cached_gui_search_path() -> String {
    // `try_lock`, not `lock`: a first read holds the lock while the shell runs.
    let login = LOGIN_SHELL
        .try_lock()
        .ok()
        .and_then(|shell| shell.path.clone());
    gui_search_path_from(login, home(), std::env::var("PATH").ok())
}

fn gui_search_path_from(
    login_path: Option<String>,
    home: Option<PathBuf>,
    existing: Option<String>,
) -> String {
    let mut parts: Vec<PathBuf> = Vec::new();
    // Login-shell PATH first, inherited PATH next, fixed dirs last.
    if let Some(path) = login_path {
        parts.extend(std::env::split_paths(&path));
    }
    if let Some(existing) = existing {
        parts.extend(std::env::split_paths(&existing));
    }
    if let Some(home) = home {
        for dir in [
            ".local/bin",
            ".cargo/bin",
            ".claude/local",
            ".local/share/claude",
            ".opencode/bin",
            ".grok/bin",
            ".npm-global/bin",
            ".bun/bin",
            "AppData/Roaming/npm",
            "AppData/Local/Yarn/bin",
            "scoop/shims",
        ] {
            parts.push(home.join(dir));
        }
    }
    for dir in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/snap/bin",
    ] {
        parts.push(dir.into());
    }
    #[cfg(windows)]
    {
        parts.push(r"C:\Program Files\Git\cmd".into());
        parts.push(r"C:\Program Files\nodejs".into());
    }
    std::env::join_paths(parts)
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Login-shell PATH, HOME/USER/SHELL from passwd, and a UTF-8 locale.
pub fn apply_gui_env(cmd: &mut Command) {
    cmd.env("PATH", gui_search_path());
    if let Some(id) = passwd_identity() {
        if std::env::var_os("HOME").is_none() {
            cmd.env("HOME", &id.home);
        }
        if std::env::var_os("USER").is_none() {
            cmd.env("USER", &id.user);
            cmd.env("LOGNAME", &id.user);
        }
        if std::env::var_os("SHELL").is_none() && !id.shell.is_empty() {
            cmd.env("SHELL", &id.shell);
        }
    } else if let Some(home) = home() {
        cmd.env("HOME", &home);
        if std::env::var_os("USERPROFILE").is_none() {
            cmd.env("USERPROFILE", &home);
        }
        if std::env::var_os("USER").is_none() {
            if let Ok(username) = std::env::var("USERNAME") {
                cmd.env("USER", username);
            }
        }
    }
    if std::env::var_os("LANG").is_none() && std::env::var_os("LC_ALL").is_none() {
        cmd.env("LANG", "en_US.UTF-8");
    }
}

fn which_in_path(path: &str, name: &str) -> Option<PathBuf> {
    std::env::split_paths(std::ffi::OsStr::new(path)).find_map(|dir| {
        if dir.as_os_str().is_empty() {
            return None;
        }
        existing_binary(dir.join(name))
    })
}

fn existing_binary(path: PathBuf) -> Option<PathBuf> {
    #[cfg(windows)]
    if path.extension().is_none() {
        for ext in ["exe", "cmd", "bat", "com"] {
            let candidate = path.with_extension(ext);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    is_executable_file(&path).then_some(path)
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ["exe", "cmd", "bat", "com"]
                        .iter()
                        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
                })
    }
}

/// The login shell's PATH, read once it works. A failed or empty read is
/// retried after a pause that doubles with each failure.
struct LoginShell {
    path: Option<String>,
    failures: u32,
    retry_at: Option<Instant>,
}

impl LoginShell {
    const fn new() -> Self {
        Self {
            path: None,
            failures: 0,
            retry_at: None,
        }
    }

    fn path(
        &mut self,
        now: Instant,
        load: impl FnOnce() -> Result<String, String>,
    ) -> Option<String> {
        if self.path.is_some() {
            return self.path.clone();
        }
        if self.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        match load() {
            Ok(path) => {
                self.path = Some(path);
                self.path.clone()
            }
            Err(error) => {
                let pause = LOGIN_SHELL_RETRY * 2u32.pow(self.failures.min(5));
                self.failures += 1;
                self.retry_at = Some(now + pause);
                eprintln!(
                    "login shell PATH unavailable ({error}); retrying in {} s",
                    pause.as_secs()
                );
                None
            }
        }
    }
}

fn load_login_shell_path() -> Result<String, String> {
    #[cfg(windows)]
    {
        std::env::var("PATH")
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "PATH is empty".to_string())
    }
    #[cfg(not(windows))]
    load_unix_login_shell_path()
}

/// `-lic`, not `-lc`: zsh reads `.zshrc` only for interactive shells, and
/// version managers initialize from there.
#[cfg(not(windows))]
fn load_unix_login_shell_path() -> Result<String, String> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "/bin/zsh".into()
        } else {
            "/bin/bash".into()
        }
    });
    let mut cmd = Command::new(&shell);
    cmd.args(["-lic", "printenv"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::process::isolate(&mut cmd);
    let child = cmd
        .spawn()
        .map_err(|error| format!("{shell} did not start: {error}"))?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let output = match rx.recv_timeout(LOGIN_SHELL_TIMEOUT) {
        Ok(Ok(output)) => output,
        result => {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            return Err(match result {
                Ok(Err(error)) => format!("{shell} failed: {error}"),
                _ => format!(
                    "{shell} took longer than {} s",
                    LOGIN_SHELL_TIMEOUT.as_secs()
                ),
            });
        }
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("PATH="))
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{shell} printed no PATH"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), OsString::from(value)))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn gui_search_path_puts_login_path_ahead_of_fallbacks() {
        let path = gui_search_path_from(
            Some("/login/bin".into()),
            Some("/home/me".into()),
            Some("/inherited/bin".into()),
        );
        let parts: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(parts[0], PathBuf::from("/login/bin"));
        assert_eq!(parts[1], PathBuf::from("/inherited/bin"));
        assert!(parts.contains(&PathBuf::from("/home/me/.local/bin")));
        assert!(parts.contains(&PathBuf::from("/opt/homebrew/bin")));
    }

    #[test]
    fn an_empty_home_variable_falls_back_instead_of_naming_the_current_folder() {
        let fallback = if cfg!(windows) { "HOME" } else { "USERPROFILE" };
        let primary = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        assert_eq!(
            home_from(vars(&[(primary, ""), (fallback, "/users/me")]), || None),
            Some(PathBuf::from("/users/me"))
        );
        assert_eq!(
            home_from(vars(&[(primary, "")]), || Some("/passwd/me".into())),
            Some(PathBuf::from("/passwd/me"))
        );
        assert_eq!(
            home_from(vars(&[("HOMEDRIVE", "C:"), ("HOMEPATH", "\\me")]), || None),
            Some(PathBuf::from("C:\\me"))
        );
    }

    #[test]
    fn expands_home_and_keeps_other_paths() {
        let home = || Some(PathBuf::from("/home/me"));
        assert_eq!(
            expand_home_with(Path::new("~"), home),
            PathBuf::from("/home/me")
        );
        assert_eq!(
            expand_home_with(Path::new("~/code"), home),
            PathBuf::from("/home/me/code")
        );
        assert_eq!(
            expand_home_with(Path::new("/srv/~/x"), home),
            PathBuf::from("/srv/~/x")
        );
        assert_eq!(
            expand_home_with(Path::new("~/code"), || None),
            PathBuf::from("~/code")
        );
    }

    #[cfg(windows)]
    #[test]
    fn expands_windows_home_separator() {
        assert_eq!(
            expand_home_with(Path::new(r"~\code"), || Some(PathBuf::from(r"C:\me"))),
            PathBuf::from(r"C:\me\code")
        );
    }

    #[cfg(unix)]
    #[test]
    fn keeps_unix_backslash_filenames_literal() {
        assert_eq!(
            expand_home_with(Path::new(r"~\literal"), || Some("/home/me".into())),
            PathBuf::from(r"~\literal")
        );
    }

    #[test]
    fn xdg_config_home_wins_over_the_dot_config_folder() {
        let home = || Some(PathBuf::from("/home/me"));
        assert_eq!(
            xdg_config_home_from(Some("/cfg".into()), home),
            Some(PathBuf::from("/cfg"))
        );
        assert_eq!(
            xdg_config_home_from(Some("".into()), home),
            Some(PathBuf::from("/home/me/.config"))
        );
        assert_eq!(
            xdg_config_home_from(None, home),
            Some(PathBuf::from("/home/me/.config"))
        );
    }

    #[test]
    fn a_failed_login_shell_read_is_retried_later_and_a_good_one_is_kept() {
        let mut shell = LoginShell::new();
        let start = Instant::now();
        let mut loads = 0;
        let mut fail = || {
            loads += 1;
            Err::<String, _>("timed out".to_string())
        };
        assert_eq!(shell.path(start, &mut fail), None);
        assert_eq!(shell.path(start + Duration::from_secs(1), &mut fail), None);
        assert_eq!(loads, 1, "a failure pauses retries");

        let later = start + LOGIN_SHELL_RETRY;
        assert_eq!(
            shell.path(later, || Ok("/login/bin".to_string())),
            Some("/login/bin".to_string())
        );
        assert_eq!(
            shell.path(later, || panic!("a good PATH is never read again")),
            Some("/login/bin".to_string())
        );
    }

    #[test]
    fn repeated_login_shell_failures_wait_longer_each_time() {
        let mut shell = LoginShell::new();
        let start = Instant::now();
        let fail = || Err::<String, _>("no PATH".to_string());
        shell.path(start, fail);
        let second = start + LOGIN_SHELL_RETRY;
        shell.path(second, fail);
        let mut loaded = false;
        shell.path(second + LOGIN_SHELL_RETRY, || {
            loaded = true;
            Ok(String::new())
        });
        assert!(!loaded, "the second pause is longer than the first");
        assert_eq!(
            shell.path(second + LOGIN_SHELL_RETRY * 2, || Ok("/bin".to_string())),
            Some("/bin".to_string())
        );
    }
}
