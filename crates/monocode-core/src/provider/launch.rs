//! Every provider CLI starts here, for turns, rewinds and OpenCode's helpers
//! and server, so the order these steps need holds for all of them.
use super::*;

/// The provider's command in the conversation's directory: the login PATH and
/// identity, then the session's environment, then the account's, which wins.
/// It runs in its own process group with piped stdio.
pub(super) fn command(request: &Request) -> Result<Command, String> {
    let mut command = Command::new(&request.binary);
    crate::util::env::apply_gui_env(&mut command);
    command.envs(&request.turn.environment);
    request.settings.account.apply_with_resume(
        request.kind,
        &mut command,
        request.provider_id.as_deref(),
    )?;
    command
        .current_dir(working_dir(request))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process::isolate(&mut command);
    Ok(command)
}

/// Antigravity starts in its install directory; ACP hands it the project in
/// `session/new`.
fn working_dir(request: &Request) -> &Path {
    match request.kind {
        Kind::Antigravity => request.binary.parent().unwrap_or(&request.cwd),
        _ => &request.cwd,
    }
}

/// A started provider child, listed under its session and tracked under its
/// account until this drops.
pub(super) struct Spawned {
    pub child: std::process::Child,
    pub registration: process::Registration,
    pub account: crate::accounts::Tracked,
}

pub(super) fn spawn(command: &mut Command, request: &Request) -> Result<Spawned, String> {
    let child = start(command).map_err(|e| {
        format!(
            "Cannot start {} at {}: {e}",
            request.kind.label(),
            request.binary.display()
        )
    })?;
    Ok(Spawned {
        registration: process::register(child.id(), request.owner),
        account: crate::accounts::track(child.id(), request.kind, &request.settings.account),
        child,
    })
}

/// A binary that was just installed or updated can still be open for writing
/// for a moment, which fails the exec with ETXTBSY.
#[cfg(unix)]
fn start(command: &mut Command) -> std::io::Result<std::process::Child> {
    const ATTEMPTS: u32 = 5;
    for attempt in 1..ATTEMPTS {
        match command.spawn() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                thread::sleep(Duration::from_millis(25 * attempt as u64));
            }
            settled => return settled,
        }
    }
    command.spawn()
}

#[cfg(not(unix))]
fn start(command: &mut Command) -> std::io::Result<std::process::Child> {
    command.spawn()
}
