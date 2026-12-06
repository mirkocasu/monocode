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

fn missing_working_dir(request: &Request, dir: &Path) -> String {
    if request.settings.worktree_cwd.is_some() {
        format!(
            "Worktree directory is missing ({}). Select a branch or worktree to continue.",
            dir.display()
        )
    } else {
        format!("Working directory is missing ({}).", dir.display())
    }
}

pub(super) fn spawn(command: &mut Command, request: &Request) -> Result<Spawned, String> {
    let dir = working_dir(request);
    if !dir.is_dir() {
        return Err(missing_working_dir(request, dir));
    }
    let child = start(command).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound && !dir.is_dir() {
            missing_working_dir(request, dir)
        } else {
            format!(
                "Cannot start {} at {}: {e}",
                request.kind.label(),
                request.binary.display()
            )
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_worktree_reports_directory_instead_of_binary_enoent() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("deleted-worktree");
        let request = Request {
            owner: None,
            kind: Kind::Claude,
            binary: PathBuf::from("/usr/bin/true"),
            cwd: missing.clone(),
            prompt: "hi".into(),
            provider_id: None,
            model: None,
            settings: Settings {
                worktree_cwd: Some(missing.to_string_lossy().into_owned()),
                ..Default::default()
            },
            turn: TurnRequest::default(),
        };
        let mut cmd = command(&request).unwrap();
        let err = spawn(&mut cmd, &request)
            .err()
            .expect("missing worktree must fail");
        assert!(
            err.contains("Worktree directory is missing"),
            "unexpected error: {err}"
        );
        assert!(
            !err.contains("Cannot start"),
            "missing worktree must not blame the provider binary: {err}"
        );
    }
}
