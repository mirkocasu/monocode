//! The mid-turn wire messages each provider accepts.
use super::*;
use crate::follow_up::Message;

static STEER_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(super) fn turn_unavailable(message: &str) -> bool {
    matches!(
        message
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase()
            .as_str(),
        "turn is closing"
            | "turn has ended"
            | "turn is closed"
            | "no active turn"
            | "no active turn to steer"
    )
}

/// How a running turn takes a follow-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SteerWire {
    Codex,
    Claude,
    Pi,
    /// A `session/steer` notification, which has no reply.
    AcpNotify,
    /// A second `session/prompt`, acknowledged when the agent takes it.
    AcpPrompt,
    /// A second `session/prompt` that supersedes the open prompt request
    /// (Antigravity completes the previous prompt id with `end_turn` and
    /// continues the turn under the new request id).
    AcpReplacePrompt,
    /// OpenCode's own turn loop queues follow-ups on its server.
    OpenCode,
}

impl Kind {
    pub(super) fn steer_wire(self) -> Option<SteerWire> {
        match self.wire() {
            Wire::Codex => Some(SteerWire::Codex),
            Wire::Claude => Some(SteerWire::Claude),
            Wire::Pi => Some(SteerWire::Pi),
            Wire::OpenCode => Some(SteerWire::OpenCode),
            Wire::Acp => match self {
                Self::Cursor => Some(SteerWire::AcpNotify),
                Self::Hermes => Some(SteerWire::AcpPrompt),
                Self::Antigravity => Some(SteerWire::AcpReplacePrompt),
                _ => None,
            },
            Wire::None => None,
        }
    }
    pub fn can_steer(self) -> bool {
        self.steer_wire().is_some()
    }
}

impl Protocol {
    pub(super) fn ready(&self) -> bool {
        match self.request.kind.wire() {
            Wire::Codex => self.codex.active_turn.is_some(),
            Wire::Claude | Wire::Pi => self.follow_up_ready,
            Wire::Acp | Wire::OpenCode | Wire::None => self.acp_active_session().is_some(),
        }
    }
    pub(super) fn steer(
        &mut self,
        message: Message,
        stdin: &mut impl Write,
    ) -> Result<Vec<Event>, String> {
        let Some(wire) = (self.request.kind.steer_wire()).filter(|_| self.ready() && !self.done)
        else {
            return Ok(vec![not_ready(message)]);
        };
        let mut request = self.request.clone();
        request.turn.attachments = message.attachments.clone();
        request.prompt = super::commands::prepare_prompt(
            request.kind,
            message.prepared_prompt.as_deref().unwrap_or(&message.text),
            &request.cwd.to_string_lossy(),
            &message.attachments,
            &request.turn.disabled_skill_paths,
        )?;
        // A retained message can be retried after its acknowledgement deadline.
        // Never let a late reply from that attempt acknowledge the retry.
        let id = format!(
            "native-steer-{}-{}",
            message.id,
            STEER_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        match wire {
            SteerWire::Codex => write_json(
                stdin,
                json!({"id":id,"method":"turn/steer","params":{"threadId":self.request.provider_id,"expectedTurnId":self.codex.active_turn,"input":request.codex_input()}}),
            )?,
            SteerWire::Claude => {
                // Claude echoes the frame with this uuid (`isReplay`) when it
                // takes the message, which is when it counts as delivered.
                let uuid = uuid::Uuid::new_v4().to_string();
                write_json(
                    stdin,
                    json!({"type":"user","uuid":uuid,"session_id":"","parent_tool_use_id":null,"message":{"role":"user","content":request.claude_content()?}}),
                )?;
                if self.claude.result_seen {
                    // The earlier query already ended (for example, yielded on
                    // background work); keep the turn open for this new query.
                    self.claude.result_seen = false;
                    // A wake still pending then answers after this query.
                    if self.claude.resume_at.take().is_some() {
                        self.claude.background_notified = true;
                    }
                } else {
                    // The earlier query is still running and may emit its own
                    // `result` before Claude starts answering this follow-up.
                    self.claude.pending_steers += 1;
                }
                self.steering.insert(uuid, (message, Instant::now()));
                let mut events = Vec::new();
                self.sync_yielded(&mut events);
                return Ok(events);
            }
            SteerWire::Pi => {
                let mut command = json!({"id":id,"type":"steer","message":request.prompt.trim()});
                let images = request.pi_images()?;
                if images.as_array().is_some_and(|images| !images.is_empty()) {
                    command["images"] = images;
                }
                // OMP routes slash commands through prompt even in flight.
                // A steer command would deliver the slash text as user prose.
                if request.kind == Kind::Omp && request.prompt.trim_start().starts_with('/') {
                    command["type"] = "prompt".into();
                    command["streamingBehavior"] = "steer".into();
                }
                write_json(stdin, command)?;
            }
            SteerWire::AcpNotify => {
                let params =
                    json!({"sessionId":self.acp_active_session(),"prompt":request.acp_content()?});
                write_json(
                    stdin,
                    json!({"jsonrpc":"2.0","method":"session/steer","params":params}),
                )?;
                return Ok(vec![self.between_answers(Event::FollowUp(message))]);
            }
            SteerWire::AcpPrompt => write_json(
                stdin,
                json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":self.acp_active_session(),"prompt":request.acp_content()?}}),
            )?,
            SteerWire::AcpReplacePrompt => {
                let prompt = request.acp_content()?;
                self.acp_replace_prompt(prompt, stdin)?;
                // A prompt sent while yielded reopens the turn before its text.
                let mut events = Vec::new();
                self.sync_agy_yielded(&mut events);
                events.push(self.between_answers(Event::FollowUp(message)));
                return Ok(events);
            }
            // OpenCode turns run in their own loop, never through a Protocol.
            SteerWire::OpenCode => return Ok(vec![not_ready(message)]),
        }
        self.steering.insert(id, (message, Instant::now()));
        Ok(Vec::new())
    }
    pub(super) fn steer_response(&mut self, value: &Value) -> Option<Vec<Event>> {
        let wire = value["id"].as_str()?;
        let error = value.get("error").filter(|error| !error.is_null());
        let response = if self.request.kind.is_pi() {
            value["type"] == "response"
        } else {
            value.get("result").is_some() || error.is_some()
        };
        if !response {
            return None;
        }
        // A timed-out request can answer later. It must never be interpreted as
        // a fatal error for the unrelated turn still running.
        if wire.starts_with("native-steer-") && !self.steering.contains_key(wire) {
            return Some(Vec::new());
        }
        let (message, _) = self.steering.remove(wire)?;
        if error.is_some() || (self.request.kind.is_pi() && value["success"] != true) {
            let error = value["error"]["message"]
                .as_str()
                .or_else(|| value["error"].as_str())
                .unwrap_or("The provider could not accept this follow-up");
            let id = message.id;
            Some(vec![if turn_unavailable(error) {
                Event::FollowUpRefused {
                    id,
                    error: error.into(),
                }
            } else {
                Event::FollowUpFailed {
                    id,
                    error: error.into(),
                }
            }])
        } else {
            Some(vec![self.between_answers(Event::FollowUp(message))])
        }
    }
    pub(super) fn expire_steering(&mut self) -> Vec<Event> {
        let Some(timeout) = deadlines::steer_acknowledgement(self.request.kind) else {
            return Vec::new();
        };
        let expired: Vec<_> = self
            .steering
            .iter()
            .filter(|(_, (_, at))| at.elapsed() > timeout)
            .map(|(id, _)| id.clone())
            .collect();
        expired
            .into_iter()
            .filter_map(|id| self.steering.remove(&id))
            .map(|(message, _)| Event::FollowUpFailed {
                id: message.id,
                error: "Timed out waiting for the provider to accept this follow-up".into(),
            })
            .collect()
    }
}

fn not_ready(message: Message) -> Event {
    Event::FollowUpRefused {
        id: message.id,
        error: "The provider is not ready for a follow-up.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn protocol(kind: Kind) -> Protocol {
        let mut p = Protocol::new(Request {
            owner: None,
            kind,
            binary: "unused".into(),
            cwd: "/tmp".into(),
            prompt: "hello".into(),
            provider_id: Some("thread".into()),
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        });
        p.codex.active_turn = Some("turn".into());
        p.follow_up_ready = true;
        p
    }
    #[test]
    fn codex_keeps_messages_until_ack_and_rejection_does_not_end_the_turn() {
        let mut p = protocol(Kind::Codex);
        let message = Message {
            id: "one".into(),
            text: "new direction 🙂".into(),
            ..Default::default()
        };
        let mut out = Vec::new();
        assert!(p.steer(message.clone(), &mut out).unwrap().is_empty());
        let wire: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(wire["method"], "turn/steer");
        assert_eq!(wire["params"]["expectedTurnId"], "turn");
        assert_eq!(wire["params"]["input"][0]["text"], message.text);
        let events = p
            .frame(
                json!({"id":wire["id"],"error":{"message":"turn is closing"}}),
                &mut out,
            )
            .unwrap();
        assert!(
            matches!(&events[0], Event::FollowUpRefused { id, error } if id == "one" && error == "turn is closing")
        );
        assert!(!p.done);
        out.clear();
        p.steer(message.clone(), &mut out).unwrap();
        let retry: Value = serde_json::from_slice(&out).unwrap();
        assert_ne!(retry["id"], wire["id"]);
        assert!(p
            .frame(json!({"id":wire["id"],"result":{}}), &mut out)
            .unwrap()
            .is_empty());
        assert_eq!(
            p.frame(json!({"id":retry["id"],"result":{}}), &mut out)
                .unwrap(),
            vec![Event::FollowUp(message)]
        );
    }
    #[test]
    fn invalid_steer_input_preserves_the_provider_error() {
        let mut p = protocol(Kind::Codex);
        let mut out = Vec::new();
        p.steer(
            Message {
                id: "one".into(),
                text: "hello".into(),
                ..Default::default()
            },
            &mut out,
        )
        .unwrap();
        let wire: Value = serde_json::from_slice(&out).unwrap();
        let events = p
            .frame(
                json!({"id":wire["id"], "error":{"message":"Invalid input"}}),
                &mut out,
            )
            .unwrap();
        assert!(
            matches!(&events[..], [Event::FollowUpFailed { id, error }] if id == "one" && error == "Invalid input")
        );
    }
    #[test]
    fn every_kind_that_says_it_steers_takes_a_follow_up_and_no_other_does() {
        for kind in Kind::ALL {
            let mut p = protocol(kind);
            p.acp_prompting("session");
            let mut out = Vec::new();
            let message = Message {
                id: "any".into(),
                text: "follow up".into(),
                ..Default::default()
            };
            let events = p.steer(message, &mut out).unwrap();
            let refused = matches!(events.as_slice(), [Event::FollowUpRefused { .. }]);
            let steers = kind.can_steer() && kind != Kind::OpenCode;
            assert_eq!(refused, !steers, "{kind:?}");
            assert_eq!(out.is_empty(), !steers, "{kind:?}");
        }
    }
    #[test]
    fn antigravity_replaces_active_prompt_id_and_ignores_superseded_end_turn() {
        assert!(Kind::Antigravity.can_steer());
        let mut p = protocol(Kind::Antigravity);
        p.acp_prompting("agy-session");
        // Simulate an active prompt request with id=1.
        let mut out = Vec::new();
        p.acp_replace_prompt(json!([{"type":"text","text":"initial"}]), &mut out)
            .unwrap();
        let initial: Value = serde_json::from_slice(&out).unwrap();
        let initial_id = initial["id"].as_u64().unwrap();
        out.clear();

        let first = Message {
            id: "agy-1".into(),
            text: "continue while task runs".into(),
            ..Default::default()
        };
        let events = p.steer(first.clone(), &mut out).unwrap();
        assert_eq!(events, vec![Event::FollowUp(first)]);
        let wire1: Value = serde_json::from_slice(&out).unwrap();
        let follow1_id = wire1["id"].as_u64().unwrap();
        assert_eq!(follow1_id, initial_id + 1);
        assert_eq!(wire1["method"], "session/prompt");
        assert_eq!(wire1["params"]["sessionId"], "agy-session");
        assert_eq!(
            wire1["params"]["prompt"][0]["text"],
            "continue while task runs"
        );

        // Antigravity immediately resolves the superseded initial prompt id with end_turn;
        // the turn must stay open under follow1_id.
        let superseded = p
            .frame(
                json!({"jsonrpc":"2.0","id":initial_id,"result":{"stopReason":"end_turn"}}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(superseded.is_empty());
        assert!(!p.done);

        // A second follow-up advances again and supersedes follow1_id.
        out.clear();
        let second = Message {
            id: "agy-2".into(),
            text: "another question".into(),
            ..Default::default()
        };
        assert_eq!(
            p.steer(second.clone(), &mut out).unwrap(),
            vec![Event::FollowUp(second)]
        );
        let wire2: Value = serde_json::from_slice(&out).unwrap();
        let follow2_id = wire2["id"].as_u64().unwrap();
        assert_eq!(follow2_id, follow1_id + 1);
        assert!(p
            .frame(
                json!({"jsonrpc":"2.0","id":follow1_id,"result":{"stopReason":"end_turn"}}),
                &mut Vec::new(),
            )
            .unwrap()
            .is_empty());
        assert!(!p.done);

        // A failed write leaves the active prompt id untouched so the open turn can still settle.
        struct BrokenPipe;
        impl Write for BrokenPipe {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(p
            .steer(
                Message {
                    id: "agy-fail".into(),
                    text: "lost".into(),
                    ..Default::default()
                },
                &mut BrokenPipe,
            )
            .is_err());

        // Only the latest active prompt's end_turn finishes the turn.
        let done = p
            .frame(
                json!({"jsonrpc":"2.0","id":follow2_id,"result":{"stopReason":"end_turn"}}),
                &mut Vec::new(),
            )
            .unwrap();
        assert_eq!(done, vec![Event::Done]);
        assert!(p.done);
    }
    /// Capture steer/agy_steer_tool.jsonl: the second prompt sent while a
    /// foreground command runs resolves the first id at once, the command
    /// still completes, and only the last id's `end_turn` closes the turn.
    #[test]
    fn antigravity_steer_during_a_running_command_keeps_the_command_and_the_turn() {
        let mut p = protocol(Kind::Antigravity);
        p.acp_prompting("agy-session");
        let mut out = Vec::new();
        p.acp_replace_prompt(json!([{"type":"text","text":"run A then B"}]), &mut out)
            .unwrap();
        let first = serde_json::from_slice::<Value>(&out).unwrap()["id"]
            .as_u64()
            .unwrap();
        let update = |update: Value| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-session","update":update}});
        let started = p
            .frame(
                update(json!({"sessionUpdate":"tool_call","toolCallId":"c1","name":"run_command","status":"in_progress","kind":"execute","title":"sleep 25; echo A","rawInput":{"CommandLine":"sleep 25; echo A"}})),
                &mut out,
            )
            .unwrap();
        assert!(!started.contains(&Event::Done));
        out.clear();
        let message = Message {
            id: "steer-1".into(),
            text: "Also tell me what 2+2 is.".into(),
            ..Default::default()
        };
        let events = p.steer(message.clone(), &mut out).unwrap();
        assert_eq!(events, vec![Event::FollowUp(message)]);
        let steer: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(steer["id"].as_u64(), Some(first + 1));
        // No cancel is ever written for the running command.
        assert!(!String::from_utf8_lossy(&out).contains("cancel"));
        let superseded = p
            .frame(
                json!({"jsonrpc":"2.0","id":first,"result":{"stopReason":"end_turn"}}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(superseded.is_empty() && !p.done);
        let finished = p
            .frame(
                update(json!({"sessionUpdate":"tool_call_update","toolCallId":"c1","name":"run_command","status":"completed","kind":"execute","title":"sleep 25; echo A","rawOutput":{"output":"Duration: 25s\nA"}})),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(!finished.contains(&Event::Done) && !p.done);
        let answer = p
            .frame(
                update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Both finished: A, B. 2 + 2 = 4."}})),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(answer.contains(&Event::Text("Both finished: A, B. 2 + 2 = 4.".into())));
        let done = p
            .frame(
                json!({"jsonrpc":"2.0","id":first + 1,"result":{"stopReason":"end_turn"}}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(done.contains(&Event::Done));
        assert!(p.done);
    }
    #[test]
    fn a_cursor_steer_that_cannot_be_written_is_reported_and_not_resent_under_another_name() {
        struct FailsOnce {
            failed: bool,
            written: Vec<u8>,
        }
        impl Write for FailsOnce {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if !self.failed {
                    self.failed = true;
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                self.written.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut p = protocol(Kind::Cursor);
        p.acp_prompting("session");
        let mut stdin = FailsOnce {
            failed: false,
            written: Vec::new(),
        };
        let message = Message {
            id: "three".into(),
            text: "follow up".into(),
            ..Default::default()
        };
        assert!(p.steer(message, &mut stdin).is_err());
        assert!(stdin.written.is_empty());
    }
    #[test]
    fn claude_and_pi_use_their_existing_stream_protocols() {
        for kind in [Kind::Claude, Kind::Pi, Kind::Omp] {
            let mut p = protocol(kind);
            let mut out = Vec::new();
            let message = Message {
                id: "two".into(),
                text: "follow up".into(),
                ..Default::default()
            };
            let events = p.steer(message.clone(), &mut out).unwrap();
            let wire: Value = serde_json::from_slice(&out).unwrap();
            if kind == Kind::Claude {
                assert_eq!(wire["type"], "user");
                // Delivered when Claude echoes the uuid it was written with.
                assert!(events.is_empty());
                assert_eq!(
                    delivered(
                        p.frame(
                            claude_echo("follow up", wire["uuid"].as_str().unwrap()),
                            &mut out
                        )
                        .unwrap()
                    ),
                    vec![Event::FollowUp(message)]
                );
            } else {
                assert_eq!(wire["type"], "steer");
                assert!(events.is_empty());
                assert_eq!(
                    p.frame(
                        json!({"type":"response","id":wire["id"],"success":true}),
                        &mut out
                    )
                    .unwrap(),
                    vec![Event::FollowUp(message)]
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn running_process_waits_for_turn_readiness_and_streams_after_steering() {
        run_steer_process(true);
    }

    #[cfg(unix)]
    #[test]
    fn written_steer_without_a_receipt_is_uncertain_at_completion() {
        run_steer_process(false);
    }

    #[cfg(unix)]
    fn run_steer_process(acknowledge: bool) {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("provider");
        if acknowledge {
            std::fs::write(temp.path().join("acknowledge"), "").unwrap();
        }
        std::fs::write(&binary, r##"#!/usr/bin/env python3
import json, sys

def send(value):
    print(json.dumps(value), flush=True)

for line in sys.stdin:
    frame = json.loads(line)
    method = frame.get('method')
    if method == 'initialize':
        send({'id': frame['id'], 'result': {}})
    elif method == 'thread/start':
        send({'id': frame['id'], 'result': {'thread': {'id': 'thread'}}})
    elif method == 'turn/start':
        send({'id': frame['id'], 'result': {'turn': {'id': 'turn'}}})
        send({'method': 'item/agentMessage/delta', 'params': {'itemId': 'before', 'delta': 'Before'}})
    elif method == 'turn/steer':
        from pathlib import Path
        if Path('acknowledge').exists():
            send({'id': frame['id'], 'result': {}})
        send({'method': 'item/agentMessage/delta', 'params': {'itemId': 'after', 'delta': 'After'}})
        send({'method': 'turn/completed', 'params': {'turn': {'status': 'completed'}}})
"##).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (controls, receive) = mpsc::channel();
        let mut delivered = false;
        let mut uncertain = false;
        let mut output = String::new();
        run_with_controls(
            Request {
                owner: None,
                kind: Kind::Codex,
                binary,
                cwd: temp.path().into(),
                prompt: "hello".into(),
                provider_id: None,
                model: None,
                settings: Default::default(),
                turn: Default::default(),
            },
            Arc::new(AtomicBool::new(false)),
            Some(receive),
            |events| {
                for event in events {
                    match event {
                        Event::Ready => controls
                            .send(Control {
                                approval_instance: None,
                                id: "test".into(),
                                decision: Decision::Steer(Message {
                                    id: "test".into(),
                                    text: "new direction".into(),
                                    ..Default::default()
                                }),
                            })
                            .unwrap(),
                        Event::FollowUp(message) => {
                            assert_eq!(message.id, "test");
                            delivered = true;
                        }
                        Event::FollowUpFailed { id, .. } if id == "test" => uncertain = true,
                        Event::Text(text) => {
                            if acknowledge && text == "After" {
                                assert!(
                                    delivered,
                                    "the accepted user message must precede its response"
                                );
                            }
                            output.push_str(&text);
                        }
                        _ => {}
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(delivered, acknowledge);
        assert_eq!(uncertain, !acknowledge);
        assert_eq!(output, "BeforeAfter");
    }

    #[test]
    fn claude_steer_during_streaming_keeps_turn_open_until_steered_result() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        let message = Message {
            id: "steer-1".into(),
            text: "focus on tests".into(),
            ..Default::default()
        };
        let follow = p.steer(message.clone(), &mut out).unwrap();
        assert!(follow.is_empty());
        assert_eq!(p.claude.pending_steers, 1);
        let uuid = serde_json::from_slice::<Value>(&out).unwrap()["uuid"]
            .as_str()
            .unwrap()
            .to_owned();

        // Original query finishes first; turn must stay open for the steered query.
        let first = p
            .frame(
                json!({"type":"result","subtype":"success","num_turns":1,"result":"Initial"}),
                &mut out,
            )
            .unwrap();
        assert!(!first.contains(&Event::Done));
        assert!(!p.done);
        assert!(p.claude.resume_at.is_some());
        // The steer is still unanswered, so the first result is no yield.
        assert!(!first.contains(&Event::Yielded(true)));
        assert!(!p.activities.published_yielded);
        let tick = p.lifecycle_tick(Instant::now(), &mut out).unwrap();
        assert!(!tick.contains(&Event::Yielded(true)));

        // Steered query starts and finishes.
        p.frame(claude_echo(&message.text, &uuid), &mut out)
            .unwrap();
        let reply = p
            .frame(
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"Steered reply"}]}}),
                &mut out,
            )
            .unwrap();
        assert!(reply.contains(&Event::Text("Steered reply".into())));
        assert!(!p.claude.result_seen);
        assert!(p.claude.resume_at.is_none());

        let second = p
            .frame(
                json!({"type":"result","subtype":"success","num_turns":1,"result":"Steered reply"}),
                &mut out,
            )
            .unwrap();
        assert!(second.contains(&Event::Done));
        assert!(p.done);
    }

    fn claude_echo(text: &str, uuid: &str) -> Value {
        json!({"type":"user","message":{"role":"user","content":text},"session_id":"s","parent_tool_use_id":null,"uuid":uuid,"isReplay":true})
    }
    fn delivered(events: Vec<Event>) -> Vec<Event> {
        events
            .into_iter()
            .filter(|event| matches!(event, Event::FollowUp(_)))
            .collect()
    }
    fn claude_steer(p: &mut Protocol, id: &str, text: &str) -> (Message, String) {
        let mut out = Vec::new();
        let message = Message {
            id: id.into(),
            text: text.into(),
            ..Default::default()
        };
        assert!(p
            .steer(message.clone(), &mut out)
            .unwrap()
            .iter()
            .all(|event| !matches!(event, Event::FollowUp(_))));
        let wire: Value = serde_json::from_slice(&out).unwrap();
        (message, wire["uuid"].as_str().unwrap().into())
    }
    fn tool_result() -> Value {
        json!({"type":"user","message":{"role":"user","content":[{"tool_use_id":"t","type":"tool_result","content":"B","is_error":false}]},"parent_tool_use_id":null})
    }
    /// Capture steer/claude_steer_tool.jsonl: the steer sent while the first
    /// Bash ran was echoed right after the last tool result and answered in
    /// the one `result` of the running query; no second query follows. The
    /// message is delivered at the echo, never when it is written.
    #[test]
    fn claude_steer_is_delivered_at_its_echo_and_the_turn_ends_with_the_answer() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.claude.prompt_sent = true;
        // The first prompt's own echo is not a steer.
        assert!(delivered(
            p.frame(claude_echo("run A then B", "u0"), &mut out)
                .unwrap()
        )
        .is_empty());
        let (message, uuid) = claude_steer(&mut p, "steer-1", "Also tell me what 2+2 is.");
        assert_eq!(p.claude.pending_steers, 1);
        p.frame(tool_result(), &mut out).unwrap();
        assert!(p.steering.contains_key(&uuid));
        let echoed = delivered(
            p.frame(claude_echo(&message.text, &uuid), &mut out)
                .unwrap(),
        );
        assert_eq!(echoed, vec![Event::FollowUp(message)]);
        assert!(p.steering.is_empty());
        assert_eq!(p.claude.pending_steers, 0);
        p.frame(
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"A, B and 2 + 2 = 4"}]}}),
            &mut out,
        )
        .unwrap();
        let result = p
            .frame(
                json!({"type":"result","subtype":"success","num_turns":2,"result":"A, B and 2 + 2 = 4"}),
                &mut out,
            )
            .unwrap();
        assert!(result.contains(&Event::Done));
        assert!(p.done);
        assert!(p.claude.resume_at.is_none());
    }
    /// Capture steer/claude_steer_uuid2.jsonl: two steers written during one
    /// tool are echoed in write order, each with its own uuid, then one `result`.
    #[test]
    fn claude_steers_are_delivered_in_order_by_their_own_echoes() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.claude.prompt_sent = true;
        p.frame(claude_echo("run A", "u0"), &mut out).unwrap();
        let (first, first_uuid) = claude_steer(&mut p, "one", "what is 5+5?");
        let (second, second_uuid) = claude_steer(&mut p, "two", "what is 2+2?");
        assert_eq!(p.claude.pending_steers, 2);
        assert_eq!(
            delivered(
                p.frame(claude_echo(&first.text, &first_uuid), &mut out)
                    .unwrap()
            ),
            vec![Event::FollowUp(first)]
        );
        assert!(p.steering.contains_key(&second_uuid));
        assert_eq!(
            delivered(
                p.frame(claude_echo(&second.text, &second_uuid), &mut out)
                    .unwrap()
            ),
            vec![Event::FollowUp(second)]
        );
        assert_eq!(p.claude.pending_steers, 0);
        assert!(p
            .frame(
                json!({"type":"result","subtype":"success","result":"10 and 4"}),
                &mut out
            )
            .unwrap()
            .contains(&Event::Done));
    }
    /// Capture steer/claude_steer_tool_blocked_sleep.jsonl: a steer written
    /// during the final sample is echoed only after the query's `result`
    /// (1.1 s later, after `init`); the turn stays open for that echo, which
    /// delivers it once.
    #[test]
    fn claude_steer_echoed_after_the_result_is_delivered_once_by_the_second_query() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.claude.prompt_sent = true;
        p.frame(claude_echo("run A", "u0"), &mut out).unwrap();
        let (message, uuid) = claude_steer(&mut p, "steer-1", "Also tell me what 2+2 is.");
        let first = p
            .frame(
                json!({"type":"result","subtype":"success","result":"A"}),
                &mut out,
            )
            .unwrap();
        assert!(!first.contains(&Event::Done));
        assert!(p.claude.resume_at.is_some());
        assert!(p.steering.contains_key(&uuid));
        p.frame(
            json!({"type":"system","subtype":"status","status":"requesting"}),
            &mut out,
        )
        .unwrap();
        assert_eq!(
            delivered(
                p.frame(claude_echo(&message.text, &uuid), &mut out)
                    .unwrap()
            ),
            vec![Event::FollowUp(message.clone())]
        );
        assert_eq!(p.claude.pending_steers, 0);
        // The same echo never delivers twice.
        assert!(delivered(
            p.frame(claude_echo(&message.text, &uuid), &mut out)
                .unwrap()
        )
        .is_empty());
        let second = p
            .frame(
                json!({"type":"result","subtype":"success","result":"4"}),
                &mut out,
            )
            .unwrap();
        assert!(second.contains(&Event::Done));
    }
    /// No timer ends a turn whose steer Claude has not echoed: Claude may still
    /// take it, so the turn stays open past the self-wake window, is not
    /// reusable, and only the echo (here without its uuid), the process
    /// exiting or Stop resolves it.
    #[test]
    fn claude_steer_never_echoed_holds_the_turn_open_past_the_wake_window() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.claude.prompt_sent = true;
        p.frame(claude_echo("run A", "u0"), &mut out).unwrap();
        let (message, uuid) = claude_steer(&mut p, "steer-1", "Also tell me what 2+2 is.");
        p.frame(
            json!({"type":"result","subtype":"success","result":"A"}),
            &mut out,
        )
        .unwrap();
        assert!(!p.done && p.claude.resume_at.is_some());
        // Backdate every stored instant: nothing may expire the steer.
        for (_, at) in p.steering.values_mut() {
            *at = Instant::now() - Duration::from_secs(24 * 3600);
        }
        assert!(p.expire_steering().is_empty());
        p.claude.resume_at = Instant::now().checked_sub(Duration::from_millis(1));
        let tick = p.lifecycle_tick(Instant::now(), &mut out).unwrap();
        assert!(!tick.contains(&Event::Done) && !p.done);
        assert!(p.claude_steer_unechoed());
        assert!(p.steering.contains_key(&uuid));
        assert!(!p.activities.published_yielded);
        // An echo that lost its uuid still belongs to the oldest written steer.
        let echoed = delivered(
            p.frame(claude_echo(&message.text, "someone-elses-uuid"), &mut out)
                .unwrap(),
        );
        assert_eq!(echoed, vec![Event::FollowUp(message)]);
        assert!(!p.claude_steer_unechoed());
        let tick = p.lifecycle_tick(Instant::now(), &mut out).unwrap();
        assert!(tick.contains(&Event::Done));
    }
    /// The row's stop button stops that one Claude task and nothing else;
    /// an id Claude never listed writes nothing.
    #[test]
    fn claude_stop_task_stops_only_the_listed_background_task() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.claude.prompt_sent = true;
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"bg","description":"Build","task_type":"local_bash","is_backgrounded":true}),
            &mut out,
        )
        .unwrap();
        let mut written = Vec::new();
        p.stop_background_task("other", &mut written).unwrap();
        assert!(written.is_empty());
        p.stop_background_task("bg", &mut written).unwrap();
        let frame: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(frame["type"], "control_request");
        assert_eq!(frame["request"]["subtype"], "stop_task");
        assert_eq!(frame["request"]["task_id"], "bg");
        assert!(!p.done);
        let mut agy = protocol(Kind::Antigravity);
        let mut none = Vec::new();
        agy.stop_background_task("bg", &mut none).unwrap();
        assert!(none.is_empty());
    }
    /// A steer written while yielded never raised `pending_steers`, yet the
    /// process must not settle or park before its echo.
    #[test]
    fn claude_steer_written_while_yielded_keeps_the_process_unsettled() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.claude.prompt_sent = true;
        p.frame(claude_echo("run A", "u0"), &mut out).unwrap();
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"bg","description":"Build","task_type":"local_bash","is_backgrounded":true}),
            &mut out,
        )
        .unwrap();
        p.frame(json!({"type":"result","result":"Running"}), &mut out)
            .unwrap();
        let (message, uuid) = claude_steer(&mut p, "steer-1", "status?");
        assert_eq!(p.claude.pending_steers, 0);
        assert!(p.claude_steer_unechoed());
        assert_eq!(
            delivered(
                p.frame(claude_echo(&message.text, &uuid), &mut out)
                    .unwrap()
            ),
            vec![Event::FollowUp(message)]
        );
        assert!(!p.claude_steer_unechoed());
    }
    #[test]
    fn claude_steer_while_yielded_on_background_clears_result_seen_and_waits_for_steered_result() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"bg","description":"Build","task_type":"local_bash","is_backgrounded":true}),
            &mut out,
        )
        .unwrap();
        p.frame(
            json!({"type":"result","subtype":"success","num_turns":1,"result":"Running"}),
            &mut out,
        )
        .unwrap();
        assert!(p.claude.result_seen && !p.done);

        // Steer while yielded on background work reopens the turn at once.
        let message = Message {
            id: "steer-bg".into(),
            text: "check status".into(),
            ..Default::default()
        };
        out.clear();
        let events = p.steer(message.clone(), &mut out).unwrap();
        assert_eq!(events, vec![Event::Yielded(false)]);
        let uuid = serde_json::from_slice::<Value>(&out).unwrap()["uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!p.claude.result_seen);
        assert!(p.claude.resume_at.is_none());

        // Background task finishes before Claude answers the steer; lifecycle
        // tick must NOT close the turn prematurely.
        p.frame(
            json!({"type":"system","subtype":"task_updated","task_id":"bg","patch":{"status":"completed"}}),
            &mut out,
        )
        .unwrap();
        let tick = p.lifecycle_tick(Instant::now(), &mut out).unwrap();
        assert!(!tick.contains(&Event::Done));
        assert!(!p.done);

        p.frame(claude_echo(&message.text, &uuid), &mut out)
            .unwrap();
        // The steered query's result leaves the turn open for the wake that
        // the finished task still owes, then the window closes it.
        let result = p
            .frame(
                json!({"type":"result","subtype":"success","num_turns":1,"result":"All green"}),
                &mut out,
            )
            .unwrap();
        assert!(!result.contains(&Event::Done));
        assert!(!p.done);
        p.claude.resume_at = Instant::now().checked_sub(Duration::from_millis(1));
        let tick = p.lifecycle_tick(Instant::now(), &mut out).unwrap();
        assert!(tick.contains(&Event::Done));
        assert!(p.done);
    }

    #[test]
    fn claude_steer_while_a_wake_is_pending_keeps_the_wake_for_after_the_steered_result() {
        let mut p = protocol(Kind::Claude);
        let mut out = Vec::new();
        p.frame(json!({"type":"system","subtype":"task_started","task_id":"bg","description":"Build","task_type":"local_bash","is_backgrounded":true}), &mut out).unwrap();
        p.frame(json!({"type":"result","result":"Running"}), &mut out)
            .unwrap();
        p.frame(json!({"type":"system","subtype":"task_updated","task_id":"bg","patch":{"status":"completed"}}), &mut out).unwrap();
        assert!(p.claude.resume_at.is_some());

        let message = Message {
            id: "steer-wake".into(),
            text: "status?".into(),
            ..Default::default()
        };
        p.steer(message, &mut out).unwrap();
        assert!(p.claude.resume_at.is_none());
        let result = p
            .frame(json!({"type":"result","result":"Done"}), &mut out)
            .unwrap();
        assert!(!result.contains(&Event::Done));
        assert!(p.claude.resume_at.is_some());
    }
}
