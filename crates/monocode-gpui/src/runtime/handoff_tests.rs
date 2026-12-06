use super::mock_provider::Fixture;
use super::*;
use monocode_core::tool::{ToolCall, ToolState};
use monocode_core::transcript::Role as RowRole;

fn transfer(rows: &[Row]) -> Option<ToolCall> {
    rows.iter()
        .filter(|row| row.role == RowRole::Tool)
        .filter_map(|row| serde_json::from_str::<ToolCall>(&row.text).ok())
        .find(ToolCall::is_handoff)
}

/// A Codex app-server that starts a thread and answers "Answer" to one turn.
const ANSWERS_ONCE: &str = r#"import json, sys
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    value = json.loads(line)
    method = value.get('method')
    if method == 'initialize':
        send({'id': value['id'], 'result': {}})
    elif method == 'thread/start':
        send({'id': value['id'], 'result': {'thread': {'id': 'thread'}}})
    elif method == 'turn/start':
        send({'id': value['id'], 'result': {'turn': {'id': 'turn'}}})
        send({'method': 'item/agentMessage/delta', 'params': {'itemId': 'answer', 'delta': 'Answer'}})
        send({'method': 'turn/completed', 'params': {'turn': {'status': 'completed'}}})
        break
"#;

#[test]
fn a_provider_switch_shows_its_transfer_before_the_new_provider_answers() {
    let fixture = Fixture::new("handoff");
    let binary = fixture.mock_provider(ANSWERS_ONCE);
    let store = Store::open(&fixture.0.join("sessions.db")).unwrap();
    let summary = store.create("codex", fixture.0.to_str().unwrap()).unwrap();
    let session = summary.id;
    let store = Database::new(store);
    let worker_store = store.clone();
    let (updates, receive) = async_channel::bounded(64);
    let (_controls, control_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        run_turn_using(
            TurnInput {
                summary,
                prompt: "Carry on".into(),
                launch: TurnRequest {
                    text_only: true,
                    ..Default::default()
                },
                settings: Settings {
                    pending_provider_switch: Some(monocode_core::agent::ProviderSwitch {
                        from: "claude".into(),
                        model_label: "Opus 5.5".into(),
                        skip_outgoing_recap: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            control_rx,
            worker_store,
            Arc::new(AtomicBool::new(false)),
            updates,
            |_| Some(binary.clone()),
        );
    });
    let mut running_seen = false;
    let final_status = loop {
        let update = receive
            .recv_blocking()
            .expect("Runtime closed before its final update");
        if let Some(tool) = transfer(&update.rows)
            && tool.state == ToolState::Running
        {
            assert_eq!(tool.summary().0.label(), "Transferring from Opus 5.5");
            assert!(
                update.rows.iter().all(|row| row.text != "Answer"),
                "the transfer shows before the new provider answers"
            );
            running_seen = true;
        }
        if update.finished() {
            break update.status;
        }
    };
    worker.join().unwrap();
    assert_eq!(final_status, "Ready");
    assert!(running_seen);
    let saved = locked(&store).unwrap().load(session).unwrap();
    let settled = transfer(&saved.rows).unwrap();
    assert_eq!(settled.state, ToolState::Completed);
    assert_eq!(settled.summary().0.label(), "Transferred from Opus 5.5");
    assert!(saved.rows.iter().any(|row| row.text == "Answer"));
}

fn edit(state: ToolState) -> Row {
    let mut tool = ToolCall::new("edit", "Edit");
    tool.state = state;
    tool.input = r#"{"file_path":"/repo/a.rs"}"#.into();
    Row {
        role: RowRole::Tool,
        text: serde_json::to_string(&tool).unwrap(),
        first: true,
        sent_at: None,
        action: None,
    }
}

#[test]
fn only_a_finished_edit_earns_the_outgoing_recap() {
    assert!(!handoff::has_edits(&[]));
    assert!(!handoff::has_edits(&[edit(ToolState::Failed)]));
    assert!(!handoff::has_edits(&[edit(ToolState::Cancelled)]));
    assert!(!handoff::has_edits(&[edit(ToolState::Running)]));
    assert!(handoff::has_edits(&[
        edit(ToolState::Failed),
        edit(ToolState::Completed)
    ]));
}

#[test]
fn the_outgoing_provider_is_found_through_the_seam_the_turn_uses() {
    let fixture = Fixture::new("handoff-seam");
    let binary = fixture.mock_provider(ANSWERS_ONCE);
    let store = Store::open(&fixture.0.join("sessions.db")).unwrap();
    let summary = store.create("codex", fixture.0.to_str().unwrap()).unwrap();
    store
        .write_rows(summary.id, 0, &[edit(ToolState::Completed)])
        .unwrap();
    let store = Database::new(store);
    let (updates, receive) = async_channel::bounded(64);
    let (_controls, control_rx) = std::sync::mpsc::channel();
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let resolve_asked = asked.clone();
    let worker = std::thread::spawn(move || {
        run_turn_using(
            TurnInput {
                summary,
                prompt: "Carry on".into(),
                launch: TurnRequest {
                    text_only: true,
                    ..Default::default()
                },
                settings: Settings {
                    pending_provider_switch: Some(monocode_core::agent::ProviderSwitch {
                        from: "claude".into(),
                        provider_id: Some("outgoing-session".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            control_rx,
            store,
            Arc::new(AtomicBool::new(false)),
            updates,
            move |kind| {
                resolve_asked.lock().unwrap().push(kind);
                (kind == Kind::Codex).then(|| binary.clone())
            },
        );
    });
    while !receive
        .recv_blocking()
        .expect("Runtime closed before its final update")
        .finished()
    {}
    worker.join().unwrap();
    assert_eq!(*asked.lock().unwrap(), [Kind::Claude, Kind::Codex]);
}

#[test]
fn a_switch_without_edits_never_asks_for_the_outgoing_provider() {
    let source = monocode_core::agent::ProviderSwitch {
        from: "claude".into(),
        provider_id: Some("outgoing-session".into()),
        ..Default::default()
    };
    handoff::prepare(
        1,
        &source,
        "/repo",
        "Carry on",
        &[],
        None,
        Arc::new(AtomicBool::new(false)),
        &|_| panic!("no recap, no lookup"),
    );
}
