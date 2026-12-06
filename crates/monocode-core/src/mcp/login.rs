//! Interactive PTY-backed MCP OAuth sign-in (`claude mcp login`, etc.).
//!
//! Provider CLIs such as Claude Code check `isatty(stdin)` before starting an
//! MCP OAuth flow and refuse to run with `"stdin isn't a terminal"` when
//! launched with null/piped stdio. Running the command inside a PTY lets the
//! browser flow succeed natively while capturing any printed `https://`
//! authorization URL and accepting a pasted redirect URL/code back into stdin.

use super::{Accounts, Provider};
use crate::util::env::expand_home;
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

#[cfg(unix)]
use std::{
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    thread,
    time::Instant,
};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(180);
const OUTPUT_LINE_CAP: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginEvent {
    /// An `https://` authorization URL printed by the provider CLI.
    AuthUrl(String),
    /// A sanitized non-URL progress or prompt line from the CLI.
    Status(String),
    /// The sign-in process finished.
    Completed(Result<(), String>),
}

/// Handle to an in-flight interactive MCP sign-in process.
pub struct LoginSession {
    events: async_channel::Receiver<LoginEvent>,
    input: Option<mpsc::Sender<String>>,
    cancel: Arc<AtomicBool>,
    #[cfg(unix)]
    pid: Option<u32>,
}

impl LoginSession {
    pub fn events(&self) -> async_channel::Receiver<LoginEvent> {
        self.events.clone()
    }

    /// Write a pasted redirect URL or authorization code to the PTY stdin.
    /// Non-blocking: sends to the dedicated writer thread.
    pub fn send_input(&self, text: &str) -> Result<(), String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Paste the redirect URL or code before submitting.".into());
        }
        let sender = self
            .input
            .as_ref()
            .ok_or("Interactive input is unavailable for this sign-in session.")?;
        sender
            .send(trimmed.to_owned())
            .map_err(|_| "The sign-in process is no longer accepting input.".into())
    }

    /// Cancel the running sign-in and terminate its process group.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGTERM);
            }
        }
    }
}

impl Drop for LoginSession {
    fn drop(&mut self) {
        self.cancel();
        self.input.take();
    }
}

/// Start an interactive MCP sign-in session for `name` on `provider`.
pub fn start_login(
    cwd: &str,
    accounts: &Accounts,
    provider: Provider,
    name: &str,
) -> Result<LoginSession, String> {
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err("Invalid MCP server name".into());
    }
    let kind = provider.cli().ok_or("Unsupported MCP provider")?;
    let binary =
        crate::provider::resolve(kind).ok_or_else(|| format!("{provider} CLI not installed"))?;
    let action = match provider {
        Provider::OpenCode => "auth",
        _ => "login",
    };
    let args = vec!["mcp".into(), action.into(), name.into()];
    start_login_command(
        &binary,
        &args,
        &expand_home(cwd),
        accounts,
        provider,
        name,
        LOGIN_TIMEOUT,
    )
}

/// Blocking MCP sign-in helper used by non-interactive callers.
pub fn login_blocking(
    cwd: &str,
    accounts: &Accounts,
    provider: Provider,
    name: &str,
) -> Result<(), String> {
    let session = start_login(cwd, accounts, provider, name)?;
    let events = session.events();
    while let Ok(event) = events.recv_blocking() {
        if let LoginEvent::Completed(result) = event {
            return result;
        }
    }
    Err(format!(
        "{} MCP sign-in for \"{name}\" exited unexpectedly",
        provider.label()
    ))
}

#[cfg(unix)]
fn start_login_command(
    binary: &Path,
    args: &[String],
    cwd: &Path,
    accounts: &Accounts,
    provider: Provider,
    name: &str,
    timeout: Duration,
) -> Result<LoginSession, String> {
    let kind = provider.cli().ok_or("Unsupported MCP provider")?;
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    // Wide PTY prevents CLIs from soft-wrapping long OAuth URLs across lines.
    let mut winsize = libc::winsize {
        ws_row: 40,
        ws_col: 1024,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe {
        libc::openpty(
            &mut master_raw,
            &mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut winsize,
        )
    } != 0
    {
        return Err(format!(
            "Could not open terminal for MCP sign-in: {}",
            std::io::Error::last_os_error()
        ));
    }
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    unsafe {
        libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    let mut command = Command::new(binary);
    crate::util::env::apply_gui_env(&mut command);
    accounts.apply(kind, &mut command)?;
    command
        .args(args)
        .current_dir(cwd)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let child_slave = slave.as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            #[allow(clippy::unnecessary_cast)]
            let _ = libc::ioctl(child_slave, libc::TIOCSCTTY as libc::c_ulong, 0);
            if libc::dup2(child_slave, libc::STDIN_FILENO) == -1
                || libc::dup2(child_slave, libc::STDOUT_FILENO) == -1
                || libc::dup2(child_slave, libc::STDERR_FILENO) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            if child_slave > libc::STDERR_FILENO {
                libc::close(child_slave);
            }
            Ok(())
        });
    }

    let mut child = command
        .spawn()
        .map_err(|e| format!("Could not start {} MCP sign-in: {e}", provider.label()))?;
    // Close the slave side in the parent immediately so EOF/EIO arrives as soon
    // as the child exits.
    drop(slave);

    let pid = child.id();
    let registration = crate::process::register(pid, None);
    let tracked = accounts
        .profile(kind)
        .map(|profile| crate::accounts::track(pid, kind, profile));

    let master_read: std::fs::File = master.into();
    let mut master_write = master_read
        .try_clone()
        .map_err(|e| format!("Could not duplicate PTY handle: {e}"))?;

    let (event_tx, event_rx) = async_channel::unbounded();
    let (input_tx, input_rx) = mpsc::channel::<String>();
    let cancel = Arc::new(AtomicBool::new(false));

    let _ = thread::Builder::new()
        .name("mcp-login-writer".into())
        .spawn(move || {
            while let Ok(line) = input_rx.recv() {
                let trimmed = line.trim_matches(['\r', '\n']);
                // `\r` works in both canonical (ICRNL) and raw TTY input modes.
                let payload = format!("{trimmed}\r");
                if master_write.write_all(payload.as_bytes()).is_err()
                    || master_write.flush().is_err()
                {
                    break;
                }
            }
        });

    let (lines_tx, lines_rx) = mpsc::channel::<Vec<String>>();
    let reader_events = event_tx.clone();
    let _ = thread::Builder::new()
        .name("mcp-login-reader".into())
        .spawn(move || {
            let lines = read_pty_stream(master_read, &reader_events);
            let _ = lines_tx.send(lines);
        });

    let monitor_cancel = cancel.clone();
    let server_name = name.to_owned();
    let _ = thread::Builder::new()
        .name("mcp-login-monitor".into())
        .spawn(move || {
            let _registration = registration;
            let _tracked = tracked;
            let deadline = Instant::now() + timeout;
            let outcome = loop {
                if monitor_cancel.load(Ordering::Acquire) {
                    terminate_group(&mut child);
                    break Err("MCP sign-in cancelled.".into());
                }
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            terminate_group(&mut child);
                            break Err(format!(
                                "{} MCP sign-in timed out. Please try again.",
                                provider.label()
                            ));
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => break Err(format!("Could not wait for MCP sign-in: {e}")),
                }
            };
            // Let the reader thread drain trailing output before completing.
            let lines = lines_rx
                .recv_timeout(Duration::from_millis(300))
                .unwrap_or_default();
            let final_result = match outcome {
                Ok(status) if status.success() => Ok(()),
                Ok(_) => Err(format_login_error(&lines, provider, &server_name)),
                Err(message) => Err(message),
            };
            let _ = event_tx.send_blocking(LoginEvent::Completed(final_result));
        });

    Ok(LoginSession {
        events: event_rx,
        input: Some(input_tx),
        cancel,
        pid: Some(pid),
    })
}

#[cfg(unix)]
fn terminate_group(child: &mut std::process::Child) {
    let pid = child.id() as i32;
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.wait();
}

#[cfg(unix)]
fn read_pty_stream(
    mut master: std::fs::File,
    events: &async_channel::Sender<LoginEvent>,
) -> Vec<String> {
    let mut chunk = [0u8; 4096];
    let mut raw_buf = String::new();
    let mut lines = Vec::new();
    let mut last_url: Option<String> = None;
    let mut last_status: Option<String> = None;
    loop {
        match master.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw_buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if raw_buf.len() > 64 * 1024 {
                    let keep_from = raw_buf.len() - 32 * 1024;
                    let boundary = raw_buf.ceil_char_boundary(keep_from);
                    raw_buf.drain(..boundary);
                }
                if let Some(url) = extract_auth_url(&raw_buf) {
                    if last_url.as_deref() != Some(url.as_str()) {
                        last_url = Some(url.clone());
                        let _ = events.send_blocking(LoginEvent::AuthUrl(url));
                    }
                }
                // Flush complete lines as they arrive.
                while let Some(pos) = raw_buf.find(['\n', '\r']) {
                    let line = raw_buf[..pos].to_owned();
                    let next = if raw_buf[pos..].starts_with("\r\n") {
                        pos + 2
                    } else {
                        pos + 1
                    };
                    raw_buf.drain(..next);
                    record_line(&line, &mut lines, &mut last_url, &mut last_status, events);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // macOS returns EIO once all slave fds close.
            Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
            Err(_) => break,
        }
    }
    if !raw_buf.trim().is_empty() {
        record_line(
            &raw_buf,
            &mut lines,
            &mut last_url,
            &mut last_status,
            events,
        );
    }
    lines
}

#[cfg(unix)]
fn record_line(
    raw: &str,
    lines: &mut Vec<String>,
    last_url: &mut Option<String>,
    last_status: &mut Option<String>,
    events: &async_channel::Sender<LoginEvent>,
) {
    if let Some(url) = extract_auth_url(raw) {
        if last_url.as_deref() != Some(url.as_str()) {
            *last_url = Some(url.clone());
            let _ = events.send_blocking(LoginEvent::AuthUrl(url));
        }
    }
    let clean = strip_ansi(raw).trim().to_owned();
    if clean.is_empty() {
        return;
    }
    if lines.len() >= OUTPUT_LINE_CAP {
        lines.remove(0);
    }
    lines.push(clean.clone());
    let sanitized = redact_urls(&clean);
    if !sanitized.is_empty() && last_status.as_deref() != Some(sanitized.as_str()) {
        *last_status = Some(sanitized.clone());
        let _ = events.send_blocking(LoginEvent::Status(sanitized));
    }
}

#[cfg(not(unix))]
fn start_login_command(
    binary: &Path,
    args: &[String],
    cwd: &Path,
    accounts: &Accounts,
    provider: Provider,
    name: &str,
    timeout: Duration,
) -> Result<LoginSession, String> {
    let kind = provider.cli().ok_or("Unsupported MCP provider")?;
    let (event_tx, event_rx) = async_channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    let binary = binary.to_path_buf();
    let args = args.to_vec();
    let cwd = cwd.to_path_buf();
    let accounts = accounts.clone();
    let name = name.to_owned();
    std::thread::spawn(move || {
        let mut run = crate::util::run::Run::gui(&binary)
            .args(&args)
            .current_dir(&cwd);
        if let Err(e) = accounts.apply(kind, run.command_mut()) {
            let _ = event_tx.send_blocking(LoginEvent::Completed(Err(e)));
            return;
        }
        let result = run
            .stdout(crate::util::run::Keep::Tail(64 * 1024))
            .stderr(crate::util::run::Keep::Tail(64 * 1024))
            .deadline(timeout)
            .cancel(Some(&cancel_bg))
            .supervised()
            .run_blocking();
        match result {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                if let Some(url) = extract_auth_url(&stdout).or_else(|| extract_auth_url(&stderr)) {
                    let _ = event_tx.send_blocking(LoginEvent::AuthUrl(url));
                }
                if output.status.success() {
                    let _ = event_tx.send_blocking(LoginEvent::Completed(Ok(())));
                } else {
                    let lines: Vec<String> = stderr
                        .lines()
                        .chain(stdout.lines())
                        .map(|line| strip_ansi(line).trim().to_owned())
                        .filter(|line| !line.is_empty())
                        .collect();
                    let _ = event_tx.send_blocking(LoginEvent::Completed(Err(format_login_error(
                        &lines, provider, &name,
                    ))));
                }
            }
            Err(crate::util::run::Failure::TimedOut) => {
                let _ = event_tx.send_blocking(LoginEvent::Completed(Err(format!(
                    "{} MCP sign-in timed out. Please try again.",
                    provider.label()
                ))));
            }
            Err(crate::util::run::Failure::Cancelled) => {
                let _ = event_tx
                    .send_blocking(LoginEvent::Completed(Err("MCP sign-in cancelled.".into())));
            }
            Err(failure) => {
                let _ = event_tx.send_blocking(LoginEvent::Completed(Err(failure.to_string())));
            }
        }
    });
    Ok(LoginSession {
        events: event_rx,
        input: None,
        cancel,
    })
}

/// Remove ANSI CSI, OSC, and simple ESC sequences from terminal output.
pub(crate) fn strip_ansi(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ params intermediate final (0x40..=0x7e)
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC: ESC ] ... (BEL or ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    // Two-byte ESC sequence.
                    i += 1;
                }
            }
            continue;
        }
        if let Some(ch) = raw[i..].chars().next() {
            if !ch.is_control() || matches!(ch, '\n' | '\t') {
                out.push(ch);
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Extract an `https://` OAuth authorization URL from PTY output, checking both
/// OSC-8 hyperlinks and visible ANSI-stripped text.
pub(crate) fn extract_auth_url(raw: &str) -> Option<String> {
    let mut candidates = Vec::new();
    // 1. OSC-8 hyperlink URIs: ESC ] 8 ; params ; uri (BEL | ESC \)
    let mut rest = raw;
    while let Some(idx) = rest.find("\x1b]8;") {
        let after = &rest[idx + 4..];
        if let Some(semi) = after.find(';') {
            let uri_part = &after[semi + 1..];
            let end = uri_part
                .find('\x07')
                .into_iter()
                .chain(uri_part.find("\x1b\\"))
                .min();
            if let Some(end) = end {
                if let Some(cleaned) = clean_https_url(&uri_part[..end]) {
                    candidates.push(cleaned);
                }
                rest = &uri_part[end..];
                continue;
            }
        }
        break;
    }
    // 2. Visible text after stripping ANSI escapes.
    let visible = strip_ansi(raw);
    for token in visible.split_whitespace() {
        if let Some(pos) = token.find("https://") {
            if let Some(cleaned) = clean_https_url(&token[pos..]) {
                candidates.push(cleaned);
            }
        }
    }
    // Never treat a loopback callback/redirect URL (which may be echoed back
    // when pasted by the user and carry an OAuth `code=`) as an authorization
    // URL to open.
    candidates.into_iter().find(|url| !is_loopback_url(url))
}

fn clean_https_url(candidate: &str) -> Option<String> {
    let trimmed = candidate
        .trim()
        .trim_end_matches(['.', ',', ';', ':', ')', ']', '>', '"', '\'']);
    if !trimmed.starts_with("https://") || trimmed.chars().any(char::is_control) {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    (parsed.scheme() == "https" && parsed.host_str().is_some()).then(|| trimmed.to_owned())
}

/// Safe UI preview for an `https://` authorization URL: host + path without
/// query parameters or fragments.
pub fn preview_auth_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    let path = parsed.path().trim_end_matches('/');
    if path.is_empty() {
        Some(host.to_owned())
    } else {
        Some(format!("{host}{path}"))
    }
}

fn is_loopback_url(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .is_some_and(|host| matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1"))
}

fn redact_urls(line: &str) -> String {
    static URLS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)https?://\S+").unwrap());
    URLS.replace_all(line, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Produce a clean error message from PTY output without mixing in benign
/// startup chatter like `"Starting authentication for ..."`.
pub(crate) fn format_login_error(lines: &[String], provider: Provider, name: &str) -> String {
    let filtered: Vec<String> = lines
        .iter()
        .map(|line| redact_urls(line))
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            !line.is_empty()
                && !lower.starts_with("starting authentication")
                && !lower.starts_with("opening browser")
        })
        .collect();
    if filtered.is_empty() {
        return format!("{} MCP sign-in for \"{name}\" failed.", provider.label());
    }
    let joined = filtered
        .iter()
        .rev()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" ");
    joined.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_csi_and_osc_sequences() {
        let raw =
            "\x1b[32mStarting\x1b[0m \x1b]8;;https://auth.example.test/go\x07link\x1b]8;;\x07 done";
        assert_eq!(strip_ansi(raw), "Starting link done");
    }

    #[test]
    fn extract_auth_url_finds_https_and_prefers_remote_over_localhost() {
        let output = "\x1b[36mCallback:\x1b[0m https://localhost:9999/cb\r\nOpen: \x1b[4mhttps://auth.atlassian.com/authorize?client_id=abc&state=123\x1b[0m.\r\n";
        assert_eq!(
            extract_auth_url(output).as_deref(),
            Some("https://auth.atlassian.com/authorize?client_id=abc&state=123")
        );

        let osc8 = "Click \x1b]8;;https://mcp.example.test/oauth/start?x=1\x07here\x1b]8;;\x07";
        assert_eq!(
            extract_auth_url(osc8).as_deref(),
            Some("https://mcp.example.test/oauth/start?x=1")
        );

        // Loopback callback/redirect URLs are never treated as auth URLs.
        assert_eq!(
            extract_auth_url("https://localhost:53123/callback?code=fixture-code"),
            None
        );
    }

    #[test]
    fn format_login_error_drops_starting_chatter_and_keeps_real_failure() {
        let lines = vec![
            "Starting authentication for \"atlassian\"...".to_owned(),
            "Couldn't complete authentication for \"atlassian\": OAuth token exchange rejected."
                .to_owned(),
        ];
        let message = format_login_error(&lines, Provider::Claude, "atlassian");
        assert!(!message.contains("Starting authentication"), "{message}");
        assert!(
            message.contains("OAuth token exchange rejected"),
            "{message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pty_login_provides_real_tty_streams_auth_url_and_accepts_pasted_redirect() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("fake-claude");
        std::fs::write(
            &binary,
            r#"#!/usr/bin/env python3
import os, sys
if not os.isatty(0):
    sys.stderr.write("stdin isn't a terminal, so authentication can't be completed here.\n")
    sys.exit(1)
print("Starting authentication for \"atlassian\"...", flush=True)
print("\x1b[36mhttps://auth.atlassian.com/authorize?state=fixture-state\x1b[0m", flush=True)
print("Paste the redirect URL:", flush=True)
line = sys.stdin.readline().strip()
if line == "https://localhost:53123/callback?code=fixture-code":
    print("Authentication succeeded.", flush=True)
    sys.exit(0)
print(f"Unexpected redirect: {line}", flush=True)
sys.exit(1)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let session = start_login_command(
            &binary,
            &["mcp".into(), "login".into(), "atlassian".into()],
            dir.path(),
            &Accounts::default(),
            Provider::Claude,
            "atlassian",
            Duration::from_secs(15),
        )
        .unwrap();
        let events = session.events();
        let mut saw_urls = Vec::new();
        let mut completed = None;
        while let Ok(event) = events.recv_blocking() {
            match event {
                LoginEvent::AuthUrl(url) => {
                    saw_urls.push(url);
                    session
                        .send_input("https://localhost:53123/callback?code=fixture-code")
                        .unwrap();
                }
                LoginEvent::Status(_) => {}
                LoginEvent::Completed(result) => {
                    completed = Some(result);
                    break;
                }
            }
        }
        assert_eq!(
            saw_urls,
            vec!["https://auth.atlassian.com/authorize?state=fixture-state"]
        );
        assert_eq!(completed, Some(Ok(())));
    }

    #[cfg(unix)]
    #[test]
    fn pty_login_cancel_terminates_waiting_process_cleanly() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("slow-claude");
        std::fs::write(
            &binary,
            "#!/usr/bin/env python3\nimport time\nprint('Waiting...', flush=True)\ntime.sleep(30)\n",
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let session = start_login_command(
            &binary,
            &["mcp".into(), "login".into(), "atlassian".into()],
            dir.path(),
            &Accounts::default(),
            Provider::Claude,
            "atlassian",
            Duration::from_secs(30),
        )
        .unwrap();
        let events = session.events();
        let started = Instant::now();
        session.cancel();
        let mut outcome = None;
        while let Ok(event) = events.recv_blocking() {
            if let LoginEvent::Completed(result) = event {
                outcome = Some(result);
                break;
            }
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(outcome, Some(Err(msg)) if msg.contains("cancelled")));
    }
}
