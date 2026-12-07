//! Explicit provider rollback. This never starts a prompt or edits local history.
//! The methods and message shapes are the ones Codex and Pi define for rewinding.
use super::*;

#[derive(Debug)]
pub struct RewindError {
    pub message: String,
    /// A destructive request may have reached the provider without its reply.
    pub provider_may_have_changed: bool,
}
impl From<String> for RewindError {
    fn from(message: String) -> Self {
        Self {
            message,
            provider_may_have_changed: false,
        }
    }
}
impl From<&str> for RewindError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}
impl std::fmt::Display for RewindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for RewindError {}
fn transport_error(message: String, mutating: bool) -> RewindError {
    RewindError {
        message,
        provider_may_have_changed: mutating,
    }
}

pub fn supports_rewind(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Claude | Kind::Codex | Kind::Pi | Kind::Omp | Kind::OpenCode
    )
}

/// Runs on a worker, after the caller has reserved its conversation. Returns the
/// provider binding to persist with the confirmed local truncation. Pi forks to
/// a new session; Codex keeps the current thread; Claude resumes truncated at
/// the turn's boundary (or returns empty string for the first turn to start a
/// fresh conversation). No prompt is sent here.
pub fn rewind_last_turn(
    request: Request,
    before_turn: Option<&str>,
) -> Result<String, RewindError> {
    if !supports_rewind(request.kind) || request.turn.text_only {
        return Err("This provider does not support editing the last turn".into());
    }
    if request.kind == Kind::OpenCode {
        return super::opencode::rewind(&request, before_turn);
    }
    if request.kind == Kind::Claude {
        return rewind_claude(&request, before_turn);
    }
    let session = request
        .provider_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or("The conversation has no saved provider session to rewind")?;
    // Remove the previous warm process before reverting its underlying session.
    // It must not later resume with a pre-revert in-memory context.
    parked::forget(&parked::Binding::request(&request));
    let mut command = launch::command(&request)?;
    if request.kind == Kind::Codex {
        command.arg("app-server");
        codex::use_mono_home(&mut command, &request)?;
    } else {
        pi::configure(&mut command, &request, Operation::Turn);
    }
    let mut wire = parked::Wire::spawn(&mut command, &request)?;
    let mut rpc = Rpc {
        wire: &mut wire,
        serial: 100,
        kind: request.kind,
        deadline: deadlines::rewind_request,
    };
    if request.kind.is_pi() {
        let state = rpc.call("get_state", json!({}))?;
        if pi_binding(&state).as_deref() != Some(session) {
            return Err("Pi resumed a different session; history was preserved".into());
        }
        if state["isStreaming"] == true || state["isCompacting"] == true {
            return Err("Stop the current turn before editing the last message".into());
        }
        let messages = rpc.call("get_fork_messages", json!({}))?;
        let entry = last_fork_entry(&messages)?;
        let fork = rpc.call("fork", json!({"entryId":entry}))?;
        if fork["cancelled"] == true {
            return Err("Edit cancelled".into());
        }
        let state = rpc.call("get_state", json!({}))?;
        return pi_binding(&state).ok_or_else(|| "Pi did not expose the forked session".into());
    }
    rpc.call("initialize", codex::initialize_params())?;
    write_json(&mut rpc.wire.stdin, codex::initialized())?;
    let resumed = rpc.call(
        "thread/resume",
        json!({"threadId":session,"cwd":request.cwd}),
    )?;
    if resumed["thread"]["id"].as_str() != Some(session) {
        return Err("Codex resumed a different thread; history was preserved".into());
    }
    if resumed["thread"]["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|turn| matches!(turn["status"].as_str(), Some("inProgress" | "running")))
    {
        return Err("Stop the current turn before editing the last message".into());
    }
    let before_turn = if let Some(id) = before_turn.filter(|id| !id.trim().is_empty()) {
        id.to_owned()
    } else {
        let page = rpc.call(
            "thread/turns/list",
            json!({"threadId":session,"limit":100,"sortDirection":"desc","itemsView":"summary"}),
        )?;
        page["data"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|turn| {
                turn["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["type"] == "userMessage"))
            })
            .and_then(|turn| turn["id"].as_str())
            .ok_or("Codex did not expose a user turn id to edit")?
            .to_owned()
    };
    rpc.call(
        "thread/revert",
        json!({"threadId":session,"beforeTurnId":before_turn}),
    )?;
    Ok(session.into())
}

fn rewind_claude(request: &Request, before_turn: Option<&str>) -> Result<String, RewindError> {
    let raw = before_turn
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or("Claude Code cannot rewind this message")?;
    let session = request
        .provider_id
        .as_deref()
        .filter(|id| !id.trim().is_empty());
    let boundary = claude::parse_turn_boundary(raw)
        .filter(|_| !session.is_some_and(|id| claude::is_sealed_boundary(id, raw)))
        .ok_or("Claude Code cannot rewind this message")?;
    if !boundary.resume_at.is_empty() && session.is_none() {
        return Err("Claude Code cannot rewind this message".into());
    }
    parked::forget(&parked::Binding::request(request));
    if let Some(session_id) = session {
        claude::forget_session(session_id, &request.settings.account.id, &request.cwd);
    }
    if boundary.resume_at.is_empty() {
        // Nothing comes before the first turn, so its replacement starts over.
        return Ok(String::new());
    }
    let session = session.unwrap();
    let mut command = launch::command(request)?;
    claude::configure(&mut command, request, None, Some(&boundary));
    let mut wire = parked::Wire::spawn(&mut command, request)?;
    write_json(
        &mut wire.stdin,
        json!({"type":"control_request","request_id":"native-init","request":{"subtype":"initialize"}}),
    )
    .map_err(|_| RewindError::from("Claude Code could not rewind this conversation"))?;
    let deadline = Instant::now() + deadlines::rewind_request(Kind::Claude, "initialize");
    loop {
        let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
            return Err("Claude Code could not rewind this conversation".into());
        };
        match wire.rx.recv_timeout(wait) {
            Ok(Ok(line)) => {
                let Ok(value) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                if value["type"] == "control_response" {
                    let request_id = &value["response"]["request_id"];
                    if request_id.is_null() || request_id == "native-init" {
                        if value["response"]["subtype"] == "error" {
                            return Err("Claude Code could not rewind this conversation".into());
                        }
                        break;
                    }
                }
                if value["type"] == "system"
                    && matches!(value["subtype"].as_str(), Some("init" | "initialized"))
                {
                    break;
                }
            }
            Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                // A refused resume makes Claude exit before it answers initialize.
                return Err("Claude Code could not rewind this conversation".into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    claude::record_rewind(request, session, boundary);
    Ok(session.to_owned())
}

fn last_fork_entry(data: &Value) -> Result<String, String> {
    data["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find_map(|item| item["entryId"].as_str().filter(|id| !id.trim().is_empty()))
        .map(str::to_owned)
        .ok_or_else(|| "No user message to edit".into())
}
fn pi_binding(state: &Value) -> Option<String> {
    let id = state["sessionId"]
        .as_str()
        .or_else(|| state["session_id"].as_str())?
        .trim();
    (!id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then(|| id.to_owned())
}
struct Rpc<'a> {
    wire: &'a mut parked::Wire,
    serial: u64,
    kind: Kind,
    deadline: fn(Kind, &str) -> Duration,
}
impl Rpc<'_> {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, RewindError> {
        let mutating = method == "thread/revert";
        let pi = self.kind.is_pi();
        self.serial += 1;
        let id = if pi {
            json!(format!("native-edit-{}", self.serial))
        } else {
            json!(self.serial)
        };
        let message = if pi {
            let mut message = params;
            message["id"] = id.clone();
            message["type"] = method.into();
            message
        } else {
            json!({"id":id,"method":method,"params":params})
        };
        write_json(&mut self.wire.stdin, message)
            .map_err(|error| transport_error(error, mutating))?;
        let deadline = Instant::now() + (self.deadline)(self.kind, method);
        loop {
            let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
                return Err(transport_error(
                    format!("Provider did not confirm {method}; local history was preserved"),
                    mutating,
                ));
            };
            match self.wire.rx.recv_timeout(wait) {
                Ok(Ok(line)) => {
                    let Ok(value) = serde_json::from_slice::<Value>(&line) else {
                        continue;
                    };
                    if !pi && codex::answer_clock(&value, &mut self.wire.stdin)? {
                        continue;
                    }
                    if value["id"] != id {
                        continue;
                    }
                    if let Some(error) = value.get("error").filter(|error| !pi && !error.is_null())
                    {
                        return Err(codex_error(error, "Provider rejected rewind").into());
                    }
                    if pi {
                        if value["type"] != "response" {
                            continue;
                        }
                        if value["success"] != true {
                            return Err(value["error"]
                                .as_str()
                                .unwrap_or("Provider rejected rewind")
                                .into());
                        }
                        return Ok(value["data"].clone());
                    }
                    if let Some(result) = value.get("result") {
                        return Ok(result.clone());
                    }
                }
                Ok(Err(error)) => return Err(transport_error(error, mutating)),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(transport_error(
                        format!(
                            "Provider exited before confirming {method}; local history was preserved"
                        ),
                        mutating,
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lost_destructive_confirmation_requires_recovery_but_explicit_rejection_does_not() {
        assert!(transport_error("Lost reply".into(), true).provider_may_have_changed);
        assert!(!transport_error("Resume failed".into(), false).provider_may_have_changed);
        assert!(!RewindError::from("Provider rejected rewind").provider_may_have_changed);
    }
    #[cfg(unix)]
    #[test]
    fn a_codex_revert_without_a_reply_gives_up_and_may_have_changed_history() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("codex");
        std::fs::write(&binary, "#!/bin/sh\nwhile read line; do :; done\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let request = Request {
            owner: None,
            kind: Kind::Codex,
            binary,
            cwd: dir.path().into(),
            prompt: String::new(),
            provider_id: Some("thread".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        };
        let (done, result) = mpsc::channel();
        thread::spawn(move || {
            let mut wire =
                parked::Wire::spawn(&mut launch::command(&request).unwrap(), &request).unwrap();
            let mut rpc = Rpc {
                wire: &mut wire,
                serial: 0,
                kind: Kind::Codex,
                deadline: |_, _| Duration::from_millis(200),
            };
            let _ = done.send(rpc.call("thread/revert", json!({"threadId":"thread"})));
        });
        let error = result
            .recv_timeout(Duration::from_secs(10))
            .expect("the revert never gave up")
            .unwrap_err();
        assert!(error.provider_may_have_changed);
        assert!(error.message.contains("did not confirm thread/revert"));
    }
    #[cfg(unix)]
    #[test]
    fn a_monos_codex_rewind_starts_in_the_monos_codex_home() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex-monos/default");
        std::fs::create_dir_all(&home).unwrap();
        let seen = dir.path().join("seen");
        let binary = dir.path().join("codex");
        std::fs::write(
            &binary,
            "#!/bin/sh\nprintf '%s' \"$CODEX_HOME\" > \"$SEEN\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut turn = TurnRequest::default();
        turn.environment
            .insert("SEEN".into(), seen.display().to_string());
        turn.mono = Some(crate::agent::MonoContext {
            mono: Default::default(),
            root: dir.path().join("monos"),
            executable: "monocode".into(),
        });
        let request = Request {
            owner: None,
            kind: Kind::Codex,
            binary,
            cwd: dir.path().into(),
            prompt: String::new(),
            provider_id: Some("thread".into()),
            model: None,
            settings: Settings::default(),
            turn,
        };
        assert!(rewind_last_turn(request, None).is_err());
        assert_eq!(
            std::fs::read_to_string(seen).unwrap(),
            home.to_str().unwrap()
        );
    }
    #[test]
    fn pi_fork_uses_the_last_valid_user_entry_and_rejects_missing_entries() {
        assert_eq!(
            last_fork_entry(&json!({"messages":[{"entryId":"first"},{"entryId":"last"},{}]}))
                .unwrap(),
            "last"
        );
        assert!(last_fork_entry(&json!({"messages":[]})).is_err());
        assert!(last_fork_entry(&json!([])).is_err());
    }
    #[test]
    fn pi_binding_never_persists_a_session_file_as_an_id() {
        assert_eq!(
            pi_binding(&json!({"sessionId":"fork-123"})),
            Some("fork-123".into())
        );
        assert_eq!(pi_binding(&json!({"sessionId":"/tmp/session.jsonl"})), None);
        assert_eq!(pi_binding(&json!({"sessionId":" "})), None);
    }

    #[cfg(unix)]
    #[test]
    fn claude_rewind_resumes_truncated_and_persists_boundary_until_replacement_replays() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("claude");
        let log_path = dir.path().join("claude.log");
        let counter_path = dir.path().join("turn.count");
        let script = r#"#!/usr/bin/env python3
import json, os, pathlib, sys
log = pathlib.Path(os.environ["CLAUDE_LOG"])
counter_file = pathlib.Path(os.environ["CLAUDE_COUNTER"])
with log.open("a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\n")
if "--resume" in sys.argv:
    sess = sys.argv[sys.argv.index("--resume") + 1]
else:
    sess = sys.argv[sys.argv.index("--session-id") + 1]
for line in sys.stdin:
    frame = json.loads(line)
    if frame.get("type") == "control_request" and frame.get("request", {}).get("subtype") == "initialize":
        print(json.dumps({"type": "control_response", "response": {"subtype": "success", "request_id": frame["request_id"]}}), flush=True)
    elif frame.get("type") == "user":
        n = int(counter_file.read_text()) + 1 if counter_file.exists() else 1
        counter_file.write_text(str(n))
        print(json.dumps({"type": "user", "isReplay": True, "uuid": f"p{n}", "session_id": sess, "parent_tool_use_id": None, "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}}), flush=True)
        print(json.dumps({"type": "assistant", "uuid": f"a{n}", "session_id": sess, "message": {"content": [{"type": "text", "text": f"reply {n}"}]}}), flush=True)
        print(json.dumps({"type": "result", "subtype": "success", "num_turns": 1, "session_id": sess, "result": f"reply {n}"}), flush=True)
"#;
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let make_request = |provider_id: Option<String>, model: Option<&str>| {
            let mut turn = TurnRequest::default();
            turn.environment
                .insert("CLAUDE_LOG".into(), log_path.display().to_string());
            turn.environment
                .insert("CLAUDE_COUNTER".into(), counter_path.display().to_string());
            Request {
                owner: None,
                kind: Kind::Claude,
                binary: binary.clone(),
                cwd: dir.path().into(),
                prompt: "do it".into(),
                provider_id,
                model: model.map(str::to_owned),
                settings: Settings::default(),
                turn,
            }
        };

        // Turn 1 -> boundary "_p1"
        let mut session_id = None;
        let mut turn_ids = Vec::new();
        run(
            make_request(None, Some("claude-sonnet-4-6")),
            Arc::new(AtomicBool::new(false)),
            |events| {
                for event in events {
                    match event {
                        Event::SessionId(id) => session_id = Some(id),
                        Event::TurnId(id) => turn_ids.push(id),
                        _ => {}
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        let session_id = session_id.expect("session id");
        assert_eq!(turn_ids, vec!["_p1"]);

        // Turn 2 -> boundary "a1_p2"
        run(
            make_request(Some(session_id.clone()), Some("claude-sonnet-4-6")),
            Arc::new(AtomicBool::new(false)),
            |events| {
                for event in events {
                    if let Event::TurnId(id) = event {
                        turn_ids.push(id);
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(turn_ids, vec!["_p1", "a1_p2"]);

        // Rewind turn 2 -> verifies truncated resume and persists pending rewind.
        let binding = rewind_last_turn(
            make_request(Some(session_id.clone()), Some("claude-sonnet-4-6")),
            Some("a1_p2"),
        )
        .unwrap();
        assert_eq!(binding, session_id);

        // Replacement turn (with model change) still passes --resume-session-at a1 --resume-drops-turn p2.
        run(
            make_request(Some(session_id.clone()), Some("claude-opus-4-6")),
            Arc::new(AtomicBool::new(false)),
            |events| {
                for event in events {
                    if let Event::TurnId(id) = event {
                        turn_ids.push(id);
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(turn_ids.last().map(String::as_str), Some("a1_p3"));

        // Follow-up turn (with another model change to force a fresh spawn even
        // when the warm pool is enabled) no longer passes --resume-session-at.
        run(
            make_request(Some(session_id.clone()), Some("claude-haiku-4-5")),
            Arc::new(AtomicBool::new(false)),
            |events| {
                for event in events {
                    if let Event::TurnId(id) = event {
                        turn_ids.push(id);
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(turn_ids.last().map(String::as_str), Some("a3_p4"));

        let invocations: Vec<Vec<String>> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // Last 3 cold spawns are: rewind verify, replacement turn 3, follow-up turn 4.
        assert!(invocations.len() >= 4, "invocations: {invocations:?}");
        let n = invocations.len();
        for truncated in [&invocations[n - 3], &invocations[n - 2]] {
            assert!(truncated
                .windows(2)
                .any(|w| w == ["--resume-session-at", "a1"]));
            assert!(truncated
                .windows(2)
                .any(|w| w == ["--resume-drops-turn", "p2"]));
        }
        assert!(!invocations[n - 1]
            .iter()
            .any(|arg| arg == "--resume-session-at"));
        forget_session(
            Kind::Claude,
            &session_id,
            &crate::accounts::Profile::default().id,
            dir.path(),
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_rewind_first_message_starts_fresh_and_refused_resume_fails_cleanly() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("claude");
        std::fs::write(&binary, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let request = Request {
            owner: None,
            kind: Kind::Claude,
            binary,
            cwd: dir.path().into(),
            prompt: String::new(),
            provider_id: Some("sess-1".into()),
            model: None,
            settings: Settings::default(),
            turn: TurnRequest::default(),
        };

        // First-turn edit does not spawn and returns empty binding to start fresh.
        assert_eq!(rewind_last_turn(request.clone(), Some("_p1")).unwrap(), "");

        // Refused truncated resume fails cleanly without mutating or leaving a pending rewind.
        let err = rewind_last_turn(request.clone(), Some("a1_p2")).unwrap_err();
        assert!(!err.provider_may_have_changed);
        assert!(err.message.contains("could not rewind this conversation"));
        assert!(claude::pending_rewind(&request).is_none());

        // Missing or non-Claude turn boundary is rejected before spawning.
        assert!(rewind_last_turn(request.clone(), None).is_err());
        assert!(rewind_last_turn(request, Some("turn-1")).is_err());
    }
}
