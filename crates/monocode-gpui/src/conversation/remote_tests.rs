//! UI invariants around the host-owned conversation and the next local draft.
use super::{Conversation, SessionChanged};
use crate::store::{Database, locked};
use gpui::{Entity, TestAppContext, prelude::*};
use monocode_core::agent::Settings;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

fn conversation(cx: &mut TestAppContext) -> Entity<Conversation> {
    let store = monocode_core::store::Store::open(Path::new(":memory:")).unwrap();
    let mut summary = store.create("codex", "/test-project").unwrap();
    summary.cwd = "remote://remote-ui-tests/home/me/project".into();
    cx.update(|cx| {
        cx.new(|cx| {
            let mut view = Conversation::new(summary, Database::new(store), cx);
            view.turn.set_loaded(true);
            view.remote_state.set_online_for_test(true);
            view.remote_state.set_capabilities_for_test(&[
                "sessions.draft",
                "sessions.plan",
                "attachments.upload",
            ]);
            view.composer.input().update(cx, |input, cx| {
                input.set_text("Keep this next message".into(), cx)
            });
            view
        })
    })
}

#[gpui::test]
fn offline_pending_and_busy_guards_preserve_typed_message(cx: &mut TestAppContext) {
    let view = conversation(cx);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            for (loaded, online, pending, busy, expected) in [
                (
                    false,
                    true,
                    false,
                    false,
                    "Wait for this remote conversation",
                ),
                (true, false, false, false, "machine is offline"),
                (true, true, true, false, "command needs confirmation"),
                (true, true, false, true, "remote turn to finish"),
            ] {
                view.turn.set_loaded(loaded);
                view.remote_state.set_online_for_test(online);
                view.remote_state.set_pending_for_test(pending);
                view.turn.set_busy(busy);
                view.send(cx);
                assert!(
                    view.turn.status().contains(expected),
                    "{}",
                    view.turn.status()
                );
                assert_eq!(
                    view.composer.input().read(cx).text(),
                    "Keep this next message"
                );
                assert!(view.follow_ups.is_empty());
                assert!(view.transcript.read(cx).source_rows().is_empty());
            }
            view.turn.set_busy(false);
        })
    });
}

#[gpui::test]
fn remote_capability_and_command_guards_keep_composer_and_attachments(cx: &mut TestAppContext) {
    let view = conversation(cx);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.remote_state.clear_capabilities_for_test();
            view.composer.attachments_mut().paths = vec![PathBuf::from("/home/me/design.png")];
            assert!(view.remote_send_guard(cx));
            assert!(view.turn.status().contains("attachments"));
            assert_eq!(view.composer.attachments().paths.len(), 1);
            view.composer.attachments_mut().paths.clear();
            view.settings.plan = true;
            assert!(view.remote_send_guard(cx));
            assert!(view.turn.status().contains("Plan mode"));
            view.settings.plan = false;
            for command in [
                "/operator delegate this",
                "/orchestrate a task",
                "/add-to-folder name",
            ] {
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(command.into(), cx));
                assert!(view.remote_send_guard(cx));
                assert_eq!(view.composer.input().read(cx).text().as_ref(), command);
            }
        })
    });
}

#[gpui::test]
fn restoring_host_saved_draft_preserves_the_next_typed_message(cx: &mut TestAppContext) {
    let view = conversation(cx);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.install_remote_draft(&json!({"session": {"blocks": [
            {"id": "saved-remote-draft", "role": "user", "draft": true, "text": "Saved on the host"}
        ]}}), cx);
            let draft = view.follow_ups.draft().unwrap();
            assert_eq!(draft.id, "saved-remote-draft");
            assert_eq!(draft.text, "Saved on the host");
            assert_eq!(
                view.composer.input().read(cx).text(),
                "Keep this next message"
            );
            view.install_remote_draft(&json!({"session": {"blocks": []}}), cx);
            assert!(!view.follow_ups.has_draft());
            assert_eq!(
                view.composer.input().read(cx).text(),
                "Keep this next message"
            );
        })
    });
}

#[gpui::test]
fn dropping_remote_conversation_does_not_cancel_its_host_turn(cx: &mut TestAppContext) {
    let view = conversation(cx);
    let cancel = cx.update(|cx| view.read(cx).turn.cancel().clone());
    cx.update(|_| drop(view));
    cx.run_until_parked();
    assert!(!cancel.load(Ordering::Relaxed));

    let local = conversation(cx);
    let local_cancel = cx.update(|cx| {
        local.update(cx, |view, _| {
            view.summary.cwd = "/local/project".into();
            view.turn.cancel().clone()
        })
    });
    cx.update(|_| drop(local));
    cx.run_until_parked();
    assert!(local_cancel.load(Ordering::Relaxed));
}

struct HostFixture {
    client: Arc<monocode_core::remote::Connections>,
    store: Database,
    summary: monocode_core::store::Session,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
    address: std::net::SocketAddr,
    _directory: crate::shell::scratch_dir::ScratchDir,
    /// A running host turn goes idle after this many syncs.
    idle_after: Arc<std::sync::atomic::AtomicUsize>,
    /// From this sync on (0: never) the host reports a title it chose itself.
    rename_at: Arc<std::sync::atomic::AtomicUsize>,
    /// While set, the host refuses every sync.
    refusing: Arc<AtomicBool>,
    snapshot: Arc<Mutex<serde_json::Value>>,
    sync_by_revision: Arc<Mutex<std::collections::HashMap<Option<u64>, serde_json::Value>>>,
}
impl HostFixture {
    fn new(running: bool, saved_draft: bool) -> Self {
        use std::io::{BufRead, Read, Write};
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // The clock ticks in microseconds; hosts made together need distinct identities.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let environment = format!("remote-ui-{}-{nonce}-{serial}", std::process::id());
        let directory = crate::shell::scratch_dir::ScratchDir::new("remote-ui");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        let descriptor = json!({"protocolVersion": 1, "environmentId": environment, "name": "UI test host", "providers": ["codex"], "capabilities": ["sessions.draft", "sessions.plan", "attachments.upload", "sessions.sync"]});
        let snapshot = json!({"projectId": "project", "revision": 1, "status": if running {"running"} else {"idle"}, "runId": if running {json!("host-run")} else {serde_json::Value::Null}, "updatedAt": 42,
            "session": {"id": "host-session", "title": "Conversation on host", "harness": "codex", "model": "codex:gpt-test", "runtimeMode": "supervised", "modelSettings": {}, "blocks": if saved_draft { json!([{ "id": "host-saved-draft", "role": "user", "draft": true, "text": "Saved host draft" }]) } else {json!([])} }
        });
        let initial = snapshot.clone();
        let requests = Arc::new(Mutex::new(vec![]));
        let received = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let idle_after = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let idles = idle_after.clone();
        let rename_at = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let renames = rename_at.clone();
        let refusing = Arc::new(AtomicBool::new(false));
        let refuses = refusing.clone();
        let snapshot_state = Arc::new(Mutex::new(snapshot));
        let server_snapshot = snapshot_state.clone();
        let sync_by_revision = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let server_by_revision = sync_by_revision.clone();
        let server = std::thread::spawn(move || {
            let mut syncs = 0;
            while !done.load(Ordering::Relaxed) {
                let (mut stream, _) = listener.accept().expect("host accept");
                if done.load(Ordering::Relaxed) {
                    break;
                }
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                received.lock().unwrap().push(request.clone());
                let result = match request["method"].as_str().unwrap() {
                    "environment.describe" => descriptor.clone(),
                    "sessions.sync" => {
                        syncs += 1;
                        let asked_revision = request["params"]["revision"].as_u64();
                        if let Some(response) =
                            server_by_revision.lock().unwrap().remove(&asked_revision)
                        {
                            json!({"kind": "snapshot", "value": response})
                        } else {
                            let mut snapshot = server_snapshot.lock().unwrap();
                            let renamed = renames.load(Ordering::Relaxed);
                            if renamed > 0 && syncs >= renamed {
                                snapshot["session"]["title"] = json!("Named by the host");
                            }
                            if running && syncs > idles.load(Ordering::Relaxed) {
                                snapshot["status"] = json!("idle");
                                snapshot["runId"] = serde_json::Value::Null;
                                snapshot["revision"] = json!(2);
                            }
                            json!({"kind": "snapshot", "value": snapshot.clone()})
                        }
                    }
                    "commands.dispatch" => {
                        let command = &request["params"];
                        let mut snapshot = server_snapshot.lock().unwrap();
                        match crate::runtime::remote::fake_host::rejects(command, &snapshot) {
                            Some(error) => json!({"error": error}),
                            None => {
                                // As a host does, a sent message becomes a transcript block.
                                if command["type"] == "send"
                                    && command["draftBlockId"].is_null()
                                    && let Some(blocks) =
                                        snapshot["session"]["blocks"].as_array_mut()
                                {
                                    blocks.push(json!({"id": command["commandId"], "role": "user", "text": command["text"]}));
                                }
                                // A host's snapshot reaches the revision it receipted.
                                snapshot["revision"] = json!(2);
                                json!({"commandId": command["commandId"], "sessionId": "host-session", "revision": 2})
                            }
                        }
                    }
                    _ => json!({}),
                };
                let body =
                    if request["method"] == "sessions.sync" && refuses.load(Ordering::Relaxed) {
                        json!({"error": "The host is busy"})
                    } else if result.get("error").is_some() {
                        result
                    } else {
                        json!({"result": result})
                    }
                    .to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            }
        });
        let client = Arc::new(monocode_core::remote::Connections::new(&directory));
        client.connect(String::new(), url, "a".repeat(43)).unwrap();
        let store = monocode_core::store::Store::open(Path::new(":memory:")).unwrap();
        let project = store
            .remember_remote_project(
                &environment,
                &json!({"id": "project", "cwd": "/home/me/project", "name": "project"}),
            )
            .unwrap();
        let summary = store.register_remote_summary(&project, &initial).unwrap();
        Self {
            client,
            store: Database::new(store),
            summary,
            requests,
            stop,
            server: Some(server),
            address,
            _directory: directory,
            idle_after,
            rename_at,
            refusing,
            snapshot: snapshot_state,
            sync_by_revision,
        }
    }
    fn set_blocks(&self, revision: u64, blocks: serde_json::Value) {
        let mut snapshot = self.snapshot.lock().unwrap();
        snapshot["revision"] = json!(revision);
        snapshot["session"]["blocks"] = blocks;
    }
    fn reply_for_revision(&self, asked: Option<u64>, revision: u64, blocks: serde_json::Value) {
        let mut next = self.snapshot.lock().unwrap().clone();
        next["revision"] = json!(revision);
        next["session"]["blocks"] = blocks;
        self.sync_by_revision.lock().unwrap().insert(asked, next);
    }
    fn conversation(&self, cx: &mut TestAppContext) -> Entity<Conversation> {
        self.conversation_typing(cx, "Keep this next message")
    }
    fn conversation_typing(&self, cx: &mut TestAppContext, typed: &str) -> Entity<Conversation> {
        cx.update(|cx| {
            cx.new(|cx| {
                let mut view = Conversation::new(self.summary.clone(), self.store.clone(), cx);
                view.remote_state.set_client_for_test(self.client.clone());
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(typed.into(), cx));
                view.load_remote(cx);
                view
            })
        })
    }
    fn wait(&self, view: &Entity<Conversation>, cx: &mut TestAppContext, settled: bool) {
        cx.run_until_parked();
        cx.update(|cx| {
            let view = view.read(cx);
            assert!(
                view.turn.loaded()
                    && (!settled
                        || (!view.turn.busy()
                            && !view.remote_state.refreshing()
                            && !view.remote_state.launching())),
                "remote conversation did not settle: {}",
                view.turn.status()
            )
        });
    }
}
impl Drop for HostFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Unblocks the server thread's pending accept.
        let _ = std::net::TcpStream::connect(self.address);
        if let Some(server) = self.server.take() {
            let result = server.join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
}

#[gpui::test]
fn snapshot_load_restores_host_draft_without_replacing_unsent_composer(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, true);
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    cx.update(|cx| {
        let view = view.read(cx);
        assert!(view.remote_state.online());
        assert_eq!(view.summary.title, "Conversation on host");
        assert_eq!(view.follow_ups.draft().unwrap().text, "Saved host draft");
        assert_eq!(
            view.composer.input().read(cx).text(),
            "Keep this next message"
        );
    });
    assert!(
        !host
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "commands.dispatch")
    );
}

/// The GPUI test executor runs the remote observer inline, so the host itself
/// scripts the turn: it renames the conversation on sync 3 and goes idle on 4.
/// The consumer folds what queued up, so the rename and the idle arrive
/// together here; the update-by-update case is covered in `submission_tests`.
#[gpui::test]
fn a_host_title_change_reaches_the_busy_view_without_a_rename_request(cx: &mut TestAppContext) {
    let host = HostFixture::new(true, false);
    host.idle_after.store(3, Ordering::Relaxed);
    host.rename_at.store(3, Ordering::Relaxed);
    let view = host.conversation(cx);
    let seen = Arc::new(Mutex::new(Vec::<(bool, String)>::new()));
    let log = seen.clone();
    let _changes = cx.update(|cx| {
        cx.subscribe(&view, move |view, _: &SessionChanged, cx| {
            let view = view.read(cx);
            log.lock()
                .unwrap()
                .push((view.turn.busy(), view.summary.title.to_string()));
        })
    });
    host.wait(&view, cx, true);
    cx.update(|cx| {
        let view = view.read(cx);
        assert_eq!(view.summary.title, "Named by the host");
        assert_eq!(view.display_title(), "Named by the host");
    });
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter().any(|(_, title)| title == "Named by the host"),
        "chrome must be told the host's title: {seen:?}"
    );
    let requests = host.requests.lock().unwrap();
    assert!(
        !requests.iter().any(|r| matches!(
            r["method"].as_str(),
            Some("sessions.update" | "commands.dispatch")
        )),
        "a title from the host must never be written back: {requests:?}"
    );
    drop(requests);
    assert_eq!(
        host.store
            .lock()
            .unwrap()
            .remote_session(host.summary.id)
            .unwrap()
            .unwrap()
            .summary
            .title,
        "Named by the host"
    );
}

#[gpui::test]
fn a_host_draft_moves_into_an_empty_composer_and_off_the_host(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, true);
    let view = host.conversation_typing(cx, "");
    host.wait(&view, cx, true);
    cx.update(|cx| {
        assert_eq!(
            view.read(cx).composer.input().read(cx).text(),
            "Saved host draft"
        );
    });
    assert!(
        host.requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "commands.dispatch" && r.to_string().contains("removeDraft"))
    );
}

impl HostFixture {
    fn syncs(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "sessions.sync")
            .count()
    }
    /// One beat of the shell's remote clock for this conversation.
    fn poll(&self, view: &Entity<Conversation>, cx: &mut TestAppContext) {
        cx.update(|cx| view.update(cx, |view, cx| view.poll_remote(cx)));
        self.wait(view, cx, true);
    }
}

#[gpui::test]
fn a_poll_of_an_unchanged_host_wakes_nobody(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let redraws = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (counted, drawn) = (changes.clone(), redraws.clone());
    let _subscriptions = cx.update(|cx| {
        (
            cx.subscribe(&view, move |_, _: &SessionChanged, _| {
                counted.fetch_add(1, Ordering::Relaxed);
            }),
            cx.observe(&view, move |_, _| {
                drawn.fetch_add(1, Ordering::Relaxed);
            }),
        )
    });
    let before = host.syncs();
    host.poll(&view, cx);
    assert!(host.syncs() > before, "the host was asked");
    assert_eq!(changes.load(Ordering::Relaxed), 0);
    assert_eq!(redraws.load(Ordering::Relaxed), 0);

    host.rename_at.store(1, Ordering::Relaxed);
    host.poll(&view, cx);
    assert_eq!(changes.load(Ordering::Relaxed), 1);
    cx.update(|cx| assert_eq!(view.read(cx).summary.title, "Named by the host"));
}

#[gpui::test]
fn a_poll_keeps_a_message_the_user_is_reading_and_an_edit_the_host_has_not_echoed(
    cx: &mut TestAppContext,
) {
    let host = HostFixture::new(false, false);
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.turn
                .set_status("Wait for the current turn and queued messages before /visualize.");
            view.summary.pinned = true;
        })
    });
    host.poll(&view, cx);
    cx.update(|cx| {
        let view = view.read(cx);
        assert!(
            view.turn.status().starts_with("Wait for the current turn"),
            "{}",
            view.turn.status()
        );
        assert!(view.summary.pinned, "the host has not echoed the pin yet");
    });
}

#[gpui::test]
fn a_failed_poll_keeps_the_held_session_so_the_next_asks_only_for_changes(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    host.refusing.store(true, Ordering::Relaxed);
    host.poll(&view, cx);
    cx.update(|cx| assert!(!view.read(cx).remote_state.online()));
    host.refusing.store(false, Ordering::Relaxed);
    host.poll(&view, cx);
    let asked = host
        .requests
        .lock()
        .unwrap()
        .iter()
        .rfind(|r| r["method"] == "sessions.sync")
        .map(|r| r["params"]["revision"].clone());
    assert_eq!(asked, Some(json!(1)), "the held revision, not a fresh copy");
    cx.update(|cx| assert!(view.read(cx).remote_state.online()));
}

#[gpui::test]
fn a_poll_clears_only_the_status_the_connection_error_set(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.remote_connection_error("The machine is unreachable", cx)
        })
    });
    cx.update(|cx| assert!(!view.read(cx).remote_state.online()));
    host.poll(&view, cx);
    cx.update(|cx| {
        let view = view.read(cx);
        assert!(view.remote_state.online());
        assert_eq!(view.turn.status(), "Ready");
    });
}

#[gpui::test]
fn opening_running_host_reattaches_without_dispatching_another_turn(cx: &mut TestAppContext) {
    let host = HostFixture::new(true, false);
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    cx.update(|cx| {
        let view = view.read(cx);
        assert!(view.remote_state.online());
        assert_eq!(
            view.composer.input().read(cx).text(),
            "Keep this next message"
        );
        assert_eq!(
            view.remote_state.snapshot_for_test().unwrap()["status"],
            "idle"
        );
        assert!(!view.turn.cancel().load(Ordering::Relaxed));
    });
    let requests = host.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .filter(|r| r["method"] == "sessions.sync")
            .count()
            >= 2
    );
    assert!(!requests.iter().any(|r| r["method"] == "commands.dispatch"));
}

#[gpui::test]
fn explicit_retry_reuses_pending_command_and_preserves_new_composer_and_attachment(
    cx: &mut TestAppContext,
) {
    let host = HostFixture::new(false, false);
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    {
        let store = host.store.lock().unwrap();
        let mut remote = store.remote_session(host.summary.id).unwrap().unwrap();
        remote.outbox.push(json!({"type": "send", "commandId": "original-accepted-command", "sessionId": "host-session", "text": "Earlier message"}));
        store.save_remote_session(&remote).unwrap();
    }
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.remote_state.set_pending_for_test(true);
            view.composer.attachments_mut().paths =
                vec![PathBuf::from("/unsent/new-attachment.png")];
            view.retry_remote(cx);
            assert_eq!(
                view.composer.input().read(cx).text(),
                "Keep this next message"
            );
            assert_eq!(
                view.composer.attachments().paths,
                [PathBuf::from("/unsent/new-attachment.png")]
            );
        })
    });
    host.wait(&view, cx, true);
    let requests = host.requests.lock().unwrap();
    let dispatched: Vec<_> = requests
        .iter()
        .filter(|r| r["method"] == "commands.dispatch")
        .collect();
    assert_eq!(dispatched.len(), 1);
    assert_eq!(
        dispatched[0]["params"]["commandId"],
        "original-accepted-command"
    );
    assert_eq!(dispatched[0]["params"]["text"], "Earlier message");
    assert!(!requests.iter().any(|r| r["method"] == "attachments.upload"));
    drop(requests);
    cx.update(|cx| {
        let view = view.read(cx);
        assert_eq!(
            view.composer.input().read(cx).text(),
            "Keep this next message"
        );
        assert_eq!(view.composer.attachments().paths.len(), 1);
    });
}

#[gpui::test]
fn rejected_message_restore_preserves_new_draft_then_restores_original_text_and_files(
    cx: &mut TestAppContext,
) {
    let view = conversation(cx);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.remote_state.set_rejected_for_test(json!({
            "error": "Host rejected request: permission denied",
            "commands": [
                {"type": "configure", "commandId": "configure-original"},
                {"type": "send", "commandId": "send-original", "text": "Original rejected message"}
            ],
            "uploads": [{"commandId": "send-original", "path": "/original/rejected.png"}]
        }));
            view.composer.attachments_mut().paths = vec![PathBuf::from("/new/unsent.png")];
            view.restore_remote_message(cx);
            assert_eq!(
                view.composer.input().read(cx).text(),
                "Keep this next message"
            );
            assert_eq!(
                view.composer.attachments().paths,
                [PathBuf::from("/new/unsent.png")]
            );
            assert!(view.turn.status().contains("Clear the composer"));

            view.composer
                .input()
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            view.composer.attachments_mut().paths.clear();
            view.restore_remote_message(cx);
            assert_eq!(
                view.composer.input().read(cx).text(),
                "Original rejected message"
            );
            assert_eq!(
                view.composer.attachments().paths,
                [PathBuf::from("/original/rejected.png")]
            );
        })
    });
}

#[gpui::test]
fn ambiguous_legacy_requests_block_send_retry_and_restore_without_consuming_draft(
    cx: &mut TestAppContext,
) {
    let view = conversation(cx);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.remote_state.set_rejected_for_test(json!({
                "legacyRecovery": true,
                "error": "Open the original desktop to recover older pending requests.",
                "commands": [{"type": "send", "text": "Ambiguous original message"}]
            }));
            view.remote_state.set_pending_for_test(true);
            view.send(cx);
            view.retry_remote(cx);
            view.restore_remote_message(cx);
            assert_eq!(
                view.turn.status(),
                "Open the original desktop to recover older pending requests."
            );
            assert_eq!(
                view.composer.input().read(cx).text(),
                "Keep this next message"
            );
            assert!(!view.turn.busy());
            assert!(view.transcript.read(cx).source_rows().is_empty());
        })
    });
}

#[gpui::test]
fn a_bound_remote_conversation_refuses_a_provider_switch_before_it_has_a_provider_id(
    cx: &mut TestAppContext,
) {
    let host = HostFixture::new(false, false);
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    view.update(cx, |view, cx| {
        assert!(view.summary.provider_id.is_none());
        assert!(view.remote_state.bound());
        assert!(!view.apply_model_pick(
            &crate::pickers::ModelPicked(monocode_core::provider::Kind::Claude, None),
            cx
        ));
        assert_eq!(view.summary.provider, "codex");
        assert_eq!(
            view.turn.status(),
            "Start a new remote conversation to change provider"
        );
    });
}

fn transcript_row(role: &str, text: &str) -> monocode_core::transcript::Row {
    monocode_core::transcript::Row {
        role: role.into(),
        text: text.into(),
        first: true,
        sent_at: None,
        action: None,
    }
}

fn message_blocks(pairs: &[(&str, &str)]) -> serde_json::Value {
    json!(
        pairs
            .iter()
            .enumerate()
            .map(|(ix, (role, text))| json!({
                "id": format!("block-{ix}"),
                "role": role,
                "text": text,
            }))
            .collect::<Vec<_>>()
    )
}

#[gpui::test]
fn in_flight_remote_refresh_ignores_concurrent_turn_and_generation_changes(
    cx: &mut TestAppContext,
) {
    let host = HostFixture::new(false, false);
    host.set_blocks(1, message_blocks(&[("user", "Q1"), ("assistant", "A1")]));
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    // Remote user blocks project a companion attachments metadata row alongside the prompt.
    view.read_with(cx, |view, cx| {
        assert_eq!(view.transcript.read(cx).source_rows().len(), 3);
    });

    // Advance host to rev 2 (6 rows) so the poll returns history = Some(6 rows).
    host.set_blocks(
        2,
        message_blocks(&[
            ("user", "Q1"),
            ("assistant", "A1"),
            ("user", "Q2"),
            ("assistant", "A2"),
        ]),
    );
    view.update(cx, |view, cx| view.poll_remote(cx));

    // A new turn starts while the refresh is in flight and grows the transcript to 8 rows.
    view.update(cx, |view, cx| {
        view.turn.begin();
        view.transcript.update(cx, |t, cx| {
            t.patch(
                3,
                vec![
                    transcript_row("user", "Q2"),
                    transcript_row("assistant", "A2"),
                    transcript_row("user", "Q3"),
                    transcript_row("assistant", "A3"),
                    transcript_row("assistant", "A3 tail"),
                ],
                cx,
            );
        });
    });

    // The earlier refresh resolves with 6 rows; it must not truncate the active turn's 8 rows.
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        assert_eq!(view.transcript.read(cx).source_rows().len(), 8);
        view.transcript.update(cx, |t, cx| {
            t.patch(7, vec![transcript_row("assistant", "A3 streamed")], cx);
        });
        assert_eq!(
            view.transcript.read(cx).source_rows()[7].text,
            "A3 streamed"
        );
        view.turn.finish_turn();
    });

    // Even after the turn has finished (busy == false), a stale refresh from an earlier
    // submission generation must still be ignored.
    host.set_blocks(
        3,
        message_blocks(&[
            ("user", "Q1"),
            ("assistant", "A1"),
            ("user", "Q2"),
            ("assistant", "A2"),
            ("user", "Q3"),
            ("assistant", "A3 streamed"),
        ]),
    );
    host.poll(&view, cx);
    host.set_blocks(
        4,
        message_blocks(&[("user", "Stale"), ("assistant", "Old")]),
    );
    view.update(cx, |view, cx| {
        view.poll_remote(cx);
        view.turn.begin();
        view.turn.finish_turn();
    });
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert_eq!(view.transcript.read(cx).source_rows().len(), 9);
        assert_eq!(
            view.transcript.read(cx).source_rows()[8].text,
            "A3 streamed"
        );
    });

    // A newer refresh started after finish_refresh() supersedes an older in-flight refresh,
    // regardless of which background HTTP response arrives first.
    host.set_blocks(
        5,
        message_blocks(&[
            ("user", "Q1"),
            ("assistant", "A1"),
            ("user", "Q2"),
            ("assistant", "A2"),
            ("user", "Q3"),
            ("assistant", "A3 streamed"),
        ]),
    );
    host.poll(&view, cx);
    let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = changes.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&view, move |_, _: &SessionChanged, _| {
            counted.fetch_add(1, Ordering::Relaxed);
        })
    });
    // Refresh #1 holds rev 5 and asks with revision=5; refresh #2 starts with snapshot=None
    // and asks with revision=None.
    host.reply_for_revision(
        Some(5),
        6,
        message_blocks(&[("user", "Older"), ("assistant", "One")]),
    );
    host.reply_for_revision(
        None,
        7,
        message_blocks(&[
            ("user", "Q1"),
            ("assistant", "A1"),
            ("user", "Q2"),
            ("assistant", "A2"),
            ("user", "Q3"),
            ("assistant", "Final"),
        ]),
    );
    view.update(cx, |view, cx| {
        view.refresh_remote_snapshot(cx);
        view.remote_state.finish_refresh();
        view.refresh_remote_snapshot(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        changes.load(Ordering::Relaxed),
        1,
        "only the superseding refresh publishes"
    );
    view.read_with(cx, |view, cx| {
        assert!(!view.remote_state.refreshing());
        assert_eq!(view.transcript.read(cx).source_rows().len(), 9);
        assert_eq!(view.transcript.read(cx).source_rows()[8].text, "Final");
    });
}

#[gpui::test]
fn unload_history_during_non_initial_remote_poll_never_leaves_chat_blank(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    host.set_blocks(
        1,
        message_blocks(&[("user", "Saved question"), ("assistant", "Saved answer")]),
    );
    let view = host.conversation(cx);
    host.wait(&view, cx, true);
    view.update(cx, |view, cx| {
        view.composer
            .input()
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        view.transcript.update(cx, |t, cx| t.visible(false, cx));
        assert_eq!(view.transcript.read(cx).source_rows().len(), 3);
    });

    // Non-initial poll with unchanged revision (history == None): unload_history must not
    // suspend the transcript mid-refresh and leave reopening blank.
    view.update(cx, |view, cx| {
        view.poll_remote(cx);
        assert!(!view.turn.loading());
        assert!(!view.unload_history(cx));
    });
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert!(!view.turn.history_unloaded());
        assert_eq!(view.transcript.read(cx).source_rows().len(), 3);
    });

    // Once the poll settles, unload_history succeeds and load() restores the transcript.
    view.update(cx, |view, cx| {
        assert!(view.unload_history(cx));
        assert!(view.turn.history_unloaded());
        assert!(view.transcript.read(cx).source_rows().is_empty());
        assert!(view.remote_state.snapshot_for_test().is_none());
        view.load(cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert!(!view.turn.history_unloaded());
        assert_eq!(view.transcript.read(cx).source_rows().len(), 3);
    });

    // Defensive check: even if history is already unloaded when an unchanged poll resolves
    // with history == None, it must not clear history_unloaded or restore snapshot.
    view.update(cx, |view, cx| {
        view.poll_remote(cx);
        assert!(view.transcript.update(cx, |t, cx| t.suspend_history(cx)));
        view.turn.set_history_unloaded(true);
        view.release_remote_snapshot();
    });
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert!(view.turn.history_unloaded());
        assert!(view.remote_state.snapshot_for_test().is_none());
        assert!(view.transcript.read(cx).source_rows().is_empty());
    });
    view.update(cx, |view, cx| view.load(cx));
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert!(!view.turn.history_unloaded());
        assert_eq!(view.transcript.read(cx).source_rows().len(), 3);
        assert_eq!(
            view.transcript.read(cx).source_rows()[2].text,
            "Saved answer"
        );
    });
}

fn dispatched(host: &HostFixture) -> Vec<serde_json::Value> {
    host.requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request["method"] == "commands.dispatch")
        .map(|request| request["params"].clone())
        .collect()
}

#[gpui::test]
fn an_app_launch_sends_its_prompt_as_the_new_remote_conversations_first_turn(
    cx: &mut TestAppContext,
) {
    let host = HostFixture::new(false, false);
    // As sessions.start leaves it: a blank host handle whose prompt is recorded
    // on its binding, recoverable if the app exits before the host has it.
    let (summary, settings) = {
        let store = locked(&host.store).unwrap();
        let mut summary = store.create("codex", &host.summary.cwd).unwrap();
        let settings = Settings {
            model: Some("gpt-test".into()),
            ..Default::default()
        };
        store
            .configure_agent(summary.id, "codex", &settings)
            .unwrap();
        store
            .prepare_app_prompt(summary.id, "request", "Report the current branch", false)
            .unwrap();
        summary.has_messages = true;
        (summary, settings)
    };
    assert!(summary.id < 0, "remote handles are negative");
    let view = cx.update(|cx| {
        cx.new(|cx| {
            let mut view = Conversation::new(summary.clone(), host.store.clone(), cx);
            view.remote_state.set_client_for_test(host.client.clone());
            view.install_app_launch(settings, true, cx);
            view
        })
    });
    host.wait(&view, cx, true);
    let commands = dispatched(&host);
    let kinds: Vec<_> = commands
        .iter()
        .map(|c| c["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["create", "send"], "{commands:?}");
    assert_eq!(commands[1]["text"], "Report the current branch");
    // The local draft's ID is not a host block; naming it would be refused.
    assert!(commands[1].get("draftBlockId").is_none(), "{commands:?}");
    cx.update(|cx| {
        let view = view.read(cx);
        // A Mono's completion check waits for a settled child with messages.
        assert!(!view.turn.busy());
        assert!(view.summary.has_messages);
        assert!(view.composer.input().read(cx).text().is_empty());
    });
    let store = locked(&host.store).unwrap();
    assert!(store.follow_ups(summary.id).unwrap().draft.is_none());
    assert_eq!(
        store
            .remote_session(summary.id)
            .unwrap()
            .unwrap()
            .session_id
            .as_deref(),
        Some("host-session")
    );
}

#[gpui::test]
fn a_mono_send_waits_for_the_remote_conversation_to_load(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    let view = cx.update(|cx| {
        cx.new(|cx| {
            let mut view = Conversation::new(host.summary.clone(), host.store.clone(), cx);
            view.remote_state.set_client_for_test(host.client.clone());
            view.mono_external_send("Check the logs".into(), false, cx)
                .unwrap();
            view
        })
    });
    host.wait(&view, cx, true);
    let commands = dispatched(&host);
    assert!(
        commands
            .iter()
            .any(|c| c["type"] == "send" && c["text"] == "Check the logs"),
        "{commands:?}"
    );
    cx.update(|cx| assert!(!view.read(cx).mono_external_pending()));
}

/// The app quit after `sessions.start` answered `accepted: true` and before
/// the prompt reached the host: the next load of the conversation sends it,
/// once, and a later load does not send it again.
#[gpui::test]
fn a_remote_launch_left_unsent_by_a_restart_is_sent_on_load(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    let summary = {
        let store = locked(&host.store).unwrap();
        let summary = store.create("codex", &host.summary.cwd).unwrap();
        let settings = Settings {
            model: Some("gpt-test".into()),
            ..Default::default()
        };
        store
            .configure_agent(summary.id, "codex", &settings)
            .unwrap();
        store
            .prepare_app_prompt(summary.id, "request", "Report the current branch", false)
            .unwrap();
        summary
    };
    // No install_app_launch: the view that would have called it is gone.
    let open = |cx: &mut TestAppContext| {
        let view = cx.update(|cx| {
            cx.new(|cx| {
                let mut view = Conversation::new(summary.clone(), host.store.clone(), cx);
                view.remote_state.set_client_for_test(host.client.clone());
                view.load_remote(cx);
                view
            })
        });
        host.wait(&view, cx, true);
        view
    };
    let view = open(cx);
    let commands = dispatched(&host);
    let kinds: Vec<_> = commands
        .iter()
        .map(|c| c["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["create", "send"], "{commands:?}");
    assert_eq!(commands[1]["text"], "Report the current branch");
    cx.update(|cx| {
        let view = view.read(cx);
        assert!(view.summary.has_messages, "{}", view.turn.status());
        assert!(view.composer.input().read(cx).text().is_empty());
    });
    {
        let store = locked(&host.store).unwrap();
        assert!(store.follow_ups(summary.id).unwrap().draft.is_none());
        assert!(!store.draft_sessions().unwrap().contains(&summary.id));
    }
    drop(view);
    open(cx);
    assert_eq!(dispatched(&host).len(), 2, "the launch was sent again");
}

/// A launch whose commands reached the outbox before the app quit is offered
/// again with those same command IDs, which the host answers from its
/// receipts; it is never journaled a second time with new ones.
#[gpui::test]
fn a_remote_launch_already_in_the_outbox_is_not_sent_twice(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    let summary = {
        let store = locked(&host.store).unwrap();
        let summary = store.create("codex", &host.summary.cwd).unwrap();
        store
            .prepare_app_prompt(summary.id, "request", "Report the current branch", false)
            .unwrap();
        let mut remote = store.remote_session(summary.id).unwrap().unwrap();
        remote.outbox = vec![
            json!({"type":"create","commandId":"journaled-create","projectId":"project","harness":"codex","model":"codex:gpt-test","modelSettings":{},"runtimeMode":"supervised"}),
            json!({"type":"send","commandId":"journaled-send","text":"Report the current branch","attachments":[]}),
        ];
        let launch = remote.launch.as_mut().unwrap();
        launch.command = Some("journaled-send".into());
        launch.offered = true;
        store.save_remote_session(&remote).unwrap();
        summary
    };
    let view = cx.update(|cx| {
        cx.new(|cx| {
            let mut view = Conversation::new(summary.clone(), host.store.clone(), cx);
            view.remote_state.set_client_for_test(host.client.clone());
            view.load_remote(cx);
            view
        })
    });
    host.wait(&view, cx, true);
    let ids: Vec<_> = dispatched(&host)
        .iter()
        .map(|c| c["commandId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["journaled-create", "journaled-send"]);
    let store = locked(&host.store).unwrap();
    let remote = store.remote_session(summary.id).unwrap().unwrap();
    assert!(remote.outbox.is_empty() && remote.launch.is_none());
}

/// A draft launch (`draft: true`) resumed after a restart is saved as a host
/// draft, as it would have been, not sent.
#[gpui::test]
fn a_remote_draft_launch_left_unsent_is_saved_as_a_draft_on_load(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    let summary = {
        let store = locked(&host.store).unwrap();
        let summary = store.create("codex", &host.summary.cwd).unwrap();
        store
            .configure_agent(
                summary.id,
                "codex",
                &Settings {
                    model: Some("gpt-test".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .prepare_app_prompt(summary.id, "request", "Draft the release notes", true)
            .unwrap();
        summary
    };
    let view = cx.update(|cx| {
        cx.new(|cx| {
            let mut view = Conversation::new(summary.clone(), host.store.clone(), cx);
            view.remote_state.set_client_for_test(host.client.clone());
            view.load_remote(cx);
            view
        })
    });
    host.wait(&view, cx, true);
    let commands = dispatched(&host);
    let kinds: Vec<_> = commands
        .iter()
        .map(|c| c["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["create", "draft"], "{commands:?}");
    assert_eq!(commands[1]["text"], "Draft the release notes");
}

/// Review finding 4: two views (or a view and the startup sweep) that load
/// the same unsent launch at once send its first turn once, not once each.
#[gpui::test]
fn two_views_loading_one_unsent_launch_send_it_once(cx: &mut TestAppContext) {
    let host = HostFixture::new(false, false);
    let summary = {
        let store = locked(&host.store).unwrap();
        let summary = store.create("codex", &host.summary.cwd).unwrap();
        let settings = Settings {
            model: Some("gpt-test".into()),
            ..Default::default()
        };
        store
            .configure_agent(summary.id, "codex", &settings)
            .unwrap();
        store
            .prepare_app_prompt(summary.id, "request", "Report the current branch", false)
            .unwrap();
        summary
    };
    let views: Vec<_> = (0..2)
        .map(|_| {
            cx.update(|cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary.clone(), host.store.clone(), cx);
                    view.remote_state.set_client_for_test(host.client.clone());
                    view.load_remote(cx);
                    view
                })
            })
        })
        .collect();
    for view in &views {
        host.wait(view, cx, true);
    }
    cx.run_until_parked();
    let sends: Vec<_> = dispatched(&host)
        .into_iter()
        .filter(|c| c["type"] == "send")
        .collect();
    assert_eq!(sends.len(), 1, "{sends:?}");
    assert_eq!(sends[0]["text"], "Report the current branch");
}
