//! The user's environment as a terminal sees it: the home folder, the XDG
//! config folder and the PATH for child processes. A Finder-launched app
//! inherits launchd's bare environment, so these fill in what a login shell has.
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
#[cfg(not(windows))]
use std::{process::Stdio, sync::mpsc};

#[cfg(not(windows))]
const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);
const LOGIN_SHELL_RETRY: Duration = Duration::from_secs(30);
#[cfg(any(not(windows), test))]
const ENV_ZERO_MARKER: &str = "__MONOCODE_ENV_0__";
#[cfg(any(not(windows), test))]
const ENV_LINE_MARKER: &str = "__MONOCODE_ENV_LINES__";

static LOGIN_SHELL: Mutex<LoginShell> = Mutex::new(LoginShell::new());
static LOGIN_SHELL_READY: Condvar = Condvar::new();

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
    let login_path = login_shell_env().and_then(|mut env| env.remove("PATH"));
    gui_search_path_from(login_path, home(), std::env::var("PATH").ok())
}

/// The next lookup reads the login shell again. A version manager that put a
/// versioned directory on PATH has a new one after an upgrade.
pub(crate) fn forget_login_shell_env() {
    if let Ok(mut shell) = LOGIN_SHELL.lock() {
        shell.forget();
    }
}

/// The first read waits for the login shell without holding `LOGIN_SHELL`
/// across the subprocess. A retry after a failure runs on its own thread:
/// some callers are on the UI thread, and a shell that timed out once is
/// likely to time out again.
fn login_shell_env() -> Option<HashMap<String, String>> {
    let action = {
        let mut shell = LOGIN_SHELL.lock().ok()?;
        match shell.next(Instant::now()) {
            Read::Known(env) => return env,
            Read::Wait => {
                while shell.loading {
                    shell = LOGIN_SHELL_READY.wait(shell).ok()?;
                }
                return shell.env.clone();
            }
            action => action,
        }
    };
    match action {
        Read::Now => {
            let result = load_login_shell_env();
            let env = if let Ok(mut shell) = LOGIN_SHELL.lock() {
                shell.finish(Instant::now(), result)
            } else {
                None
            };
            LOGIN_SHELL_READY.notify_all();
            env
        }
        Read::Background => {
            let retry = std::thread::Builder::new()
                .name("login-shell-env".into())
                .spawn(|| finish_login_shell_read(load_login_shell_env()));
            if let Err(error) = retry {
                finish_login_shell_read(Err(format!("no thread to read it: {error}")));
            }
            None
        }
        Read::Known(_) | Read::Wait => unreachable!(),
    }
}

fn finish_login_shell_read(result: Result<HashMap<String, String>, String>) {
    if let Ok(mut shell) = LOGIN_SHELL.lock() {
        shell.finish(Instant::now(), result);
    }
    LOGIN_SHELL_READY.notify_all();
}

/// `gui_search_path` without ever starting the login shell: its PATH is used
/// only when something already read it.
pub fn cached_gui_search_path() -> String {
    let login = LOGIN_SHELL
        .try_lock()
        .ok()
        .and_then(|shell| shell.env.as_ref().and_then(|env| env.get("PATH")).cloned());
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

/// Login-shell environment (PATH plus AWS/Bedrock/cloud/proxy and other user
/// exports missing from Finder/Dock/desktop launches), HOME/USER/SHELL from
/// passwd, and a UTF-8 locale.
pub fn apply_gui_env(cmd: &mut Command) {
    let login_env = login_shell_env();
    let login_path = login_env
        .as_ref()
        .and_then(|env| env.get("PATH"))
        .cloned();
    if let Some(env) = &login_env {
        apply_login_shell_vars(cmd, env, |key| std::env::var_os(key).is_some());
    }
    let has = |key: &str| {
        std::env::var_os(key).is_some()
            || login_env
                .as_ref()
                .is_some_and(|env| !should_skip_login_env_var(key) && env.contains_key(key))
    };
    cmd.env(
        "PATH",
        gui_search_path_from(login_path, home(), std::env::var("PATH").ok()),
    );
    if let Some(id) = passwd_identity() {
        if !has("HOME") {
            cmd.env("HOME", &id.home);
        }
        if !has("USER") {
            cmd.env("USER", &id.user);
            cmd.env("LOGNAME", &id.user);
        }
        if !has("SHELL") && !id.shell.is_empty() {
            cmd.env("SHELL", &id.shell);
        }
    } else if let Some(home) = home() {
        if !has("HOME") {
            cmd.env("HOME", &home);
        }
        if !has("USERPROFILE") {
            cmd.env("USERPROFILE", &home);
        }
        if !has("USER") {
            if let Ok(username) = std::env::var("USERNAME") {
                cmd.env("USER", username);
            }
        }
    }
    if !has("LANG") && !has("LC_ALL") {
        cmd.env("LANG", "en_US.UTF-8");
    }
}

fn should_skip_login_env_var(key: &str) -> bool {
    matches!(
        key,
        "PATH"
            | "PWD"
            | "OLDPWD"
            | "SHLVL"
            | "_"
            | "LINES"
            | "COLUMNS"
            | "TERM"
            | "TERM_PROGRAM"
            | "TERM_PROGRAM_VERSION"
            | "TERM_SESSION_ID"
            | "ITERM_SESSION_ID"
            | "ITERM_PROFILE"
            | "TMPDIR"
            | "SECURITYSESSIONID"
            | "Apple_PubSub_Socket_Render"
            | "MONOCODE_HARNESS_PARENT"
            | "GIT_DIR"
            | "GIT_WORK_TREE"
            | "GIT_COMMON_DIR"
            | "GIT_INDEX_FILE"
            | "GIT_LITERAL_PATHSPECS"
            | "GIT_TERMINAL_PROMPT"
            | "GIT_OPTIONAL_LOCKS"
            | "PS1"
            | "PS2"
            | "RPS1"
            | "PROMPT"
            | "ZSH_EXECUTION_STRING"
            | "BASH_EXECUTION_STRING"
            | "HISTFILE"
            | "HISTSIZE"
    )
}

fn apply_login_shell_vars(
    cmd: &mut Command,
    login_env: &HashMap<String, String>,
    inherited_has: impl Fn(&str) -> bool,
) {
    for (key, value) in login_env {
        if !should_skip_login_env_var(key) && !inherited_has(key) {
            cmd.env(key, value);
        }
    }
}

pub(crate) fn which_in_path(path: &str, name: &str) -> Option<PathBuf> {
    std::env::split_paths(std::ffi::OsStr::new(path)).find_map(|dir| {
        if dir.as_os_str().is_empty() {
            return None;
        }
        existing_binary(dir.join(name))
    })
}

#[cfg(target_os = "macos")]
pub(crate) const TASKPOLICY: &str = "/usr/sbin/taskpolicy";

/// Resolves a bare program against the command's `PATH` and wraps it in `nice`
/// (plus `taskpolicy -d throttle` on macOS) so Rust std uses `posix_spawn`
/// instead of falling back to `fork()` because of a bare program name with a
/// custom `PATH` or a `pre_exec` scheduling hook.
#[cfg(unix)]
pub(crate) fn wrap_background_command(command: Command) -> Command {
    use std::ffi::OsStr;

    let program = command.get_program().to_os_string();
    let mut path_override: Option<Option<OsString>> = None;
    for (key, value) in command.get_envs() {
        if key == OsStr::new("PATH") {
            path_override = Some(value.map(OsStr::to_os_string));
        }
    }
    let effective_path = match path_override {
        Some(Some(path)) => path.to_string_lossy().into_owned(),
        Some(None) => String::new(),
        None => std::env::var("PATH").unwrap_or_default(),
    };

    let program_path = Path::new(&program);
    let resolved = if program_path.is_absolute() {
        is_executable_file(program_path).then(|| program_path.to_path_buf())
    } else if program.to_string_lossy().contains('/') {
        let candidate = match command.get_current_dir() {
            Some(dir) => dir.join(program_path),
            None => program_path.to_path_buf(),
        };
        is_executable_file(&candidate).then(|| program_path.to_path_buf())
    } else {
        program
            .to_str()
            .and_then(|name| which_in_path(&effective_path, name))
    };

    let Some(resolved) = resolved else {
        return command;
    };

    let nice = which_in_path(&effective_path, "nice")
        .or_else(|| which_in_path(&cached_gui_search_path(), "nice"));
    let mut wrapped = match nice {
        Some(nice) => {
            let mut cmd = Command::new(nice);
            cmd.args(["-n", "10"]);
            #[cfg(target_os = "macos")]
            if Path::new(TASKPOLICY).is_file() {
                cmd.args([TASKPOLICY, "-d", "throttle"]);
            }
            cmd.arg(&resolved);
            cmd
        }
        None => Command::new(&resolved),
    };
    wrapped.args(command.get_args());
    if let Some(dir) = command.get_current_dir() {
        wrapped.current_dir(dir);
    }
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => {
                wrapped.env(key, value);
            }
            None => {
                wrapped.env_remove(key);
            }
        }
    }
    wrapped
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

/// The login shell's environment, read once it works. A failed or empty read is
/// retried after a pause that doubles with each failure.
struct LoginShell {
    env: Option<HashMap<String, String>>,
    failures: u32,
    retry_at: Option<Instant>,
    loading: bool,
}

#[derive(Debug, PartialEq)]
enum Read {
    /// The environment, or `None` while a retry waits or runs.
    Known(Option<HashMap<String, String>>),
    /// Nothing has read the shell yet: read it and wait for it.
    Now,
    /// Another thread is already running the initial read: wait for it.
    Wait,
    /// A retry is due: read it without making the caller wait.
    Background,
}

impl LoginShell {
    const fn new() -> Self {
        Self {
            env: None,
            failures: 0,
            retry_at: None,
            loading: false,
        }
    }

    fn next(&mut self, now: Instant) -> Read {
        if self.env.is_some() {
            return Read::Known(self.env.clone());
        }
        if self.loading {
            return if self.failures == 0 {
                Read::Wait
            } else {
                Read::Known(None)
            };
        }
        if self.failures == 0 {
            self.loading = true;
            return Read::Now;
        }
        if self.retry_at.is_some_and(|at| now < at) {
            return Read::Known(None);
        }
        self.loading = true;
        Read::Background
    }

    fn finish(
        &mut self,
        now: Instant,
        result: Result<HashMap<String, String>, String>,
    ) -> Option<HashMap<String, String>> {
        self.loading = false;
        match result {
            Ok(env) => {
                self.env = Some(env);
                self.env.clone()
            }
            Err(error) => {
                let pause = LOGIN_SHELL_RETRY * 2u32.pow(self.failures.min(5));
                self.failures += 1;
                self.retry_at = Some(now + pause);
                eprintln!(
                    "login shell environment unavailable ({error}); retrying in {} s",
                    pause.as_secs()
                );
                None
            }
        }
    }

    fn forget(&mut self) {
        self.env = None;
        self.failures = 0;
        self.retry_at = None;
    }
}

fn load_login_shell_env() -> Result<HashMap<String, String>, String> {
    #[cfg(windows)]
    {
        let env: HashMap<String, String> = std::env::vars().collect();
        if env.get("PATH").is_some_and(|value| !value.is_empty()) {
            Ok(env)
        } else {
            Err("PATH is empty".to_string())
        }
    }
    #[cfg(not(windows))]
    load_unix_login_shell_env()
}

/// `-lic`, not `-lc`: zsh reads `.zshrc` only for interactive shells, and
/// version managers and cloud/SDK profiles initialize from there.
#[cfg(not(windows))]
fn load_unix_login_shell_env() -> Result<HashMap<String, String>, String> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "/bin/zsh".into()
        } else {
            "/bin/bash".into()
        }
    });
    let probe = format!(
        "printf '{ENV_ZERO_MARKER}\\0'; env -0 2>/dev/null || {{ printf '{ENV_LINE_MARKER}\\n'; printenv; }}"
    );
    let mut cmd = Command::new(&shell);
    cmd.args(["-lic", &probe])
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
    parse_login_shell_env(&output.stdout).ok_or_else(|| format!("{shell} printed no PATH"))
}

#[cfg(any(not(windows), test))]
fn is_valid_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphabetic() || first == b'_' => {}
        _ => return false,
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(any(not(windows), test))]
fn parse_login_shell_env(raw: &[u8]) -> Option<HashMap<String, String>> {
    let mut env = HashMap::new();
    let zero_marker = format!("{ENV_ZERO_MARKER}\0");
    let line_marker = format!("{ENV_LINE_MARKER}\n");
    if let Some(pos) = raw
        .windows(zero_marker.len())
        .position(|window| window == zero_marker.as_bytes())
    {
        let payload = &raw[pos + zero_marker.len()..];
        if let Some(lines) = payload.strip_prefix(line_marker.as_bytes()) {
            parse_env_lines(&String::from_utf8_lossy(lines), &mut env);
        } else {
            for entry in payload.split(|&byte| byte == 0) {
                let text = String::from_utf8_lossy(entry);
                if let Some((key, value)) = text.split_once('=') {
                    if is_valid_env_key(key) {
                        env.insert(key.to_owned(), value.to_owned());
                    }
                }
            }
        }
    } else {
        parse_env_lines(&String::from_utf8_lossy(raw), &mut env);
    }
    env.get("PATH")
        .is_some_and(|value| !value.is_empty())
        .then_some(env)
}

#[cfg(any(not(windows), test))]
fn parse_env_lines(text: &str, env: &mut HashMap<String, String>) {
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some((key, value)) = line.split_once('=') {
            if is_valid_env_key(key) {
                env.insert(key.to_owned(), value.to_owned());
            }
        }
    }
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

    fn env_with_path(path: &str) -> HashMap<String, String> {
        HashMap::from([("PATH".to_string(), path.to_string())])
    }

    #[test]
    fn a_failed_login_shell_read_is_retried_later_and_a_good_one_is_kept() {
        let mut shell = LoginShell::new();
        let start = Instant::now();
        assert_eq!(shell.next(start), Read::Now);
        assert_eq!(shell.next(start), Read::Wait);
        assert_eq!(shell.finish(start, Err("timed out".into())), None);
        assert_eq!(
            shell.next(start + Duration::from_secs(1)),
            Read::Known(None),
            "a failure pauses retries"
        );

        let later = start + LOGIN_SHELL_RETRY;
        assert_eq!(shell.next(later), Read::Background);
        assert_eq!(
            shell.finish(later, Ok(env_with_path("/login/bin"))),
            Some(env_with_path("/login/bin"))
        );
        assert_eq!(
            shell.next(later + LOGIN_SHELL_RETRY * 64),
            Read::Known(Some(env_with_path("/login/bin"))),
            "a good environment is never read again"
        );
        shell.forget();
        assert_eq!(
            shell.next(later + LOGIN_SHELL_RETRY * 64),
            Read::Now,
            "forgetting the cache forces the next read to reload"
        );
    }

    #[test]
    fn a_retry_never_makes_callers_wait_and_runs_once_at_a_time() {
        let mut shell = LoginShell::new();
        let start = Instant::now();
        shell.next(start);
        shell.finish(start, Err("timed out".into()));
        let due = start + LOGIN_SHELL_RETRY;
        assert_eq!(shell.next(due), Read::Background);
        assert_eq!(shell.next(due), Read::Known(None));
        assert_eq!(shell.next(due + LOGIN_SHELL_RETRY * 64), Read::Known(None));
    }

    #[test]
    fn repeated_login_shell_failures_wait_longer_each_time() {
        let mut shell = LoginShell::new();
        let start = Instant::now();
        shell.next(start);
        shell.finish(start, Err("no PATH".into()));
        let second = start + LOGIN_SHELL_RETRY;
        assert_eq!(shell.next(second), Read::Background);
        shell.finish(second, Err("no PATH".into()));
        assert_eq!(
            shell.next(second + LOGIN_SHELL_RETRY),
            Read::Known(None),
            "the second pause is longer than the first"
        );
        assert_eq!(shell.next(second + LOGIN_SHELL_RETRY * 2), Read::Background);
    }

    #[test]
    fn parses_nul_delimited_login_shell_env_ignoring_startup_noise() {
        let raw = format!(
            "Welcome to zsh!\nNOISE=bad\n{ENV_ZERO_MARKER}\0PATH=/opt/homebrew/bin:/usr/bin\0AWS_REGION=eu-west-1\0AWS_PROFILE=bedrock\0MULTILINE=line1\nline2\0BASH_FUNC_foo%%=() {{ echo hi; }}\0"
        );
        let env = parse_login_shell_env(raw.as_bytes()).unwrap();
        assert_eq!(
            env.get("PATH").map(String::as_str),
            Some("/opt/homebrew/bin:/usr/bin")
        );
        assert_eq!(env.get("AWS_REGION").map(String::as_str), Some("eu-west-1"));
        assert_eq!(env.get("AWS_PROFILE").map(String::as_str), Some("bedrock"));
        assert_eq!(
            env.get("MULTILINE").map(String::as_str),
            Some("line1\nline2")
        );
        assert!(!env.contains_key("NOISE"));
        assert!(!env.contains_key("BASH_FUNC_foo%%"));
    }

    #[test]
    fn parses_line_delimited_fallback_when_env_zero_is_unavailable() {
        let raw = format!(
            "banner\n{ENV_ZERO_MARKER}\0{ENV_LINE_MARKER}\nPATH=/usr/local/bin\nAWS_DEFAULT_REGION=us-east-1\nCLAUDE_CODE_USE_BEDROCK=1\n"
        );
        let env = parse_login_shell_env(raw.as_bytes()).unwrap();
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/local/bin"));
        assert_eq!(
            env.get("AWS_DEFAULT_REGION").map(String::as_str),
            Some("us-east-1")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_USE_BEDROCK").map(String::as_str),
            Some("1")
        );
        assert_eq!(parse_login_shell_env(b"AWS_REGION=us-east-1\n"), None);
    }

    #[test]
    fn login_shell_vars_populate_missing_cloud_vars_without_clobbering_inherited_or_ephemeral() {
        let login_env = HashMap::from([
            ("PATH".into(), "/login/bin".into()),
            ("AWS_REGION".into(), "eu-central-1".into()),
            ("AWS_PROFILE".into(), "work".into()),
            ("CLAUDE_CODE_USE_BEDROCK".into(), "1".into()),
            ("PWD".into(), "/wrong".into()),
            ("SHLVL".into(), "2".into()),
            ("MONOCODE_HARNESS_PARENT".into(), "99999".into()),
        ]);
        let mut cmd = Command::new("true");
        apply_login_shell_vars(&mut cmd, &login_env, |key| key == "AWS_PROFILE");
        let applied: HashMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            applied.get("AWS_REGION"),
            Some(&Some("eu-central-1".to_string()))
        );
        assert_eq!(
            applied.get("CLAUDE_CODE_USE_BEDROCK"),
            Some(&Some("1".to_string()))
        );
        assert!(
            !applied.contains_key("AWS_PROFILE"),
            "inherited process env must win over login shell"
        );
        assert!(!applied.contains_key("PATH"));
        assert!(!applied.contains_key("PWD"));
        assert!(!applied.contains_key("SHLVL"));
        assert!(!applied.contains_key("MONOCODE_HARNESS_PARENT"));
    }

    #[cfg(unix)]
    #[test]
    fn wrap_background_command_uses_full_paths_and_nice_wrapper() {
        use std::ffi::OsStr;
        let path = cached_gui_search_path();
        let git = which_in_path(&path, "git").expect("git on PATH");
        let mut raw = Command::new("git");
        raw.env("PATH", &path).args(["--version"]);
        let wrapped = wrap_background_command(raw);
        let program = Path::new(wrapped.get_program());
        assert!(program.is_absolute(), "{program:?}");
        assert!(program.ends_with("nice"), "{program:?}");
        let args: Vec<&OsStr> = wrapped.get_args().collect();
        #[cfg(target_os = "macos")]
        assert_eq!(
            args,
            ["-n", "10", TASKPOLICY, "-d", "throttle"]
                .map(OsStr::new)
                .into_iter()
                .chain([git.as_os_str(), OsStr::new("--version")])
                .collect::<Vec<_>>()
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            args,
            [
                OsStr::new("-n"),
                OsStr::new("10"),
                git.as_os_str(),
                OsStr::new("--version")
            ]
        );

        let missing = Command::new("monocode-definitely-missing-binary-1030");
        assert_eq!(
            wrap_background_command(missing).get_program(),
            "monocode-definitely-missing-binary-1030"
        );
    }
}
