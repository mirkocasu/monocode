use super::*;
use crate::store::desktop_contract;
use crate::transcript::Role;

#[test]
fn desktop_operator_access_restores_only_from_submitted_user_messages() {
    for (block, enabled) in [
        (
            json!({"role":"user", "text":"Start a session", "monocode":true}),
            true,
        ),
        (json!({"role":"user", "text":"/mono Start a session"}), true),
        (
            json!({"role":"user", "text":"/monocode Start a session"}),
            true,
        ),
        (
            json!({"role":"user", "text":"Start a session", "monocode":true, "draft":true}),
            false,
        ),
        (
            json!({"role":"user", "text":"Start a session", "monocode":true, "internal":true}),
            false,
        ),
        (
            json!({"role":"assistant", "text":"/mono Start a session", "monocode":true}),
            false,
        ),
        (json!({"role":"user", "text":"Start a session"}), false),
    ] {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let (id, _) = saved(&store, json!([block]));
        assert_eq!(store.history_record(id).unwrap().1, enabled);
    }
}

#[test]
fn saved_turn_metrics_reload_with_the_same_revision() {
    // Without exact float parsing these reload one ULP away, and the next
    // save reports the conversation as changed in another window.
    let store = Store::open(Path::new(":memory:")).unwrap();
    let id = store.create("codex", "/project").unwrap().id;
    let blocks = [95.12525746447635, 99.55200675204587, 98.15813953488373]
        .map(|percent| {
            json!({"id":percent.to_string(),"role":"assistant","text":"Done",
            "turnMetrics":{"cacheHitPercent":percent}})
        })
        .to_vec();
    store.store_blocks(id, &blocks).unwrap();
    assert!(HistoryRevision::of(&blocks).matches(&store.session_blocks(id).unwrap()));
}

#[test]
fn streamed_indexed_mono_load_preserves_projection_and_revision_guards() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    desktop_contract::tests::create_mono_tables(&store.conn);
    let blocks = (0..1_000)
        .map(|i| {
            json!({
                "id":format!("block-{i}"), "role":if i % 2 == 0 { "user" } else { "assistant" },
                "text":format!("Saved message {i}: 🙂 café 漢字"),
                "future":{"preserved":true,"ordinal":i},
            })
        })
        .collect::<Vec<_>>();
    for blocks in [Vec::new(), blocks] {
        let id = store.create("codex", "/project").unwrap().id;
        let original = store.persisted_session_id(id).unwrap();
        store
            .conn
            .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
            .unwrap();
        store.store_blocks(id, &blocks).unwrap();
        let mut loaded = store.load(id).unwrap();
        assert_eq!(loaded.rows, blocks::project(&blocks).unwrap());
        let from = loaded.begin(Role::User);
        loaded.append("Continue the same conversation");
        store.write_rows(id, from, &loaded.rows[from..]).unwrap();
        assert_eq!(&store.session_blocks(id).unwrap()[..blocks.len()], &blocks);
        store.conn.execute("UPDATE mono_blocks SET block_json=json_set(block_json,'$.future.external',true) WHERE session_id=?1 AND seq=1", [&original]).unwrap();
        let error = store
            .write_rows(id, from, &loaded.rows[from..])
            .unwrap_err();
        assert!(error.contains("changed in another window"), "{error}");
    }
}

/// An indexed Mono saved by one store and found by a second one that has
/// chosen no window or revision yet, as a newly opened app would.
fn indexed_mono(turns: usize) -> (tempfile::TempDir, Store, i64, String, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    desktop_contract::tests::create_mono_tables(&store.conn);
    let blocks = (0..turns)
        .flat_map(|turn| {
            [
                json!({"id":format!("prompt-{turn}"),"role":"user","text":format!("Question {turn}"),
                       "sentAt":turn,"startedAt":turn,"durationMs":5,
                       "turnModel":{"harness":"codex","id":"codex:model","name":"Model"}}),
                json!({"id":format!("answer-{turn}"),"role":"assistant","text":format!("Answer {turn}")}),
            ]
        })
        .collect::<Vec<_>>();
    let id = store.create("codex", "/project").unwrap().id;
    let original = store.persisted_session_id(id).unwrap();
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
        .unwrap();
    store.store_blocks(id, &blocks).unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    let id = store
        .sessions()
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .find(|id| store.persisted_session_id(*id).unwrap() == original)
        .unwrap();
    (dir, store, id, original, blocks)
}

#[test]
fn desktop_habit_reports_are_dated_by_their_run() {
    let rows = blocks::project(&[
        json!({"id":"habit","role":"assistant","text":"Report","monoHabit":{"at":1792224228054u64,"id":"h"}}),
        json!({"id":"sent","role":"assistant","text":"Reply","sentAt":5,"monoHabit":{"at":9}}),
    ])
    .unwrap();
    assert_eq!(rows[0].sent_at, Some(1792224228054));
    assert_eq!(rows[1].sent_at, Some(5), "an explicit send time wins");
}

#[test]
fn a_long_indexed_mono_opens_on_its_newest_turns_and_pages_older_ones() {
    let (_dir, store, id, _, blocks) = indexed_mono(25);

    let window = store.load(id).unwrap();
    assert_eq!(window.rows, blocks::project(&blocks[30..]).unwrap());
    assert_eq!(window.rows[0].text, "Question 15");
    let turns = store.turn_receipts(id).unwrap();
    assert!(turns.contains_key(&1), "receipts count from the window");
    assert_eq!(turns[&1].started_at, Some(15));

    let before = store.history_before(id).unwrap().unwrap();
    let page = store.load_before(id, before, false).unwrap();
    assert_eq!(page.rows, blocks::project(&blocks[10..30]).unwrap());
    assert_eq!(page.turns[&1].started_at, Some(5));
    let last = store.load_before(id, page.before.unwrap(), false).unwrap();
    assert_eq!(last.rows, blocks::project(&blocks[..10]).unwrap());
    assert_eq!(last.before, None);
    let all = store.load_before(id, before, true).unwrap();
    assert_eq!(all.rows, blocks::project(&blocks[..30]).unwrap());
    assert_eq!(all.before, None);

    // The window stays put once rows are numbered from it.
    let mut grown = Transcript {
        rows: window.rows.clone(),
    };
    let from = grown.begin(Role::User);
    grown.append("Continue");
    store.write_rows(id, from, &grown.rows[from..]).unwrap();
    assert_eq!(store.load(id).unwrap().rows, grown.rows);
    assert_eq!(store.history_before(id).unwrap(), Some(before));
}

#[test]
fn window_saves_never_rewrite_or_drop_turns_before_it() {
    let (dir, store, id, original, blocks) = indexed_mono(25);
    let older = |store: &Store| {
        let mut query = store
            .conn
            .prepare("SELECT seq,block_json FROM mono_blocks WHERE session_id=?1 AND block_id GLOB '*-[0-9]' ORDER BY seq")
            .unwrap();
        query
            .query_map([&original], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let before = older(&store);
    assert_eq!(before.len(), 20, "turns 0-9 sit before the window");

    // Rewriting the window's first message re-sequences the window only.
    let mut window = store.load(id).unwrap();
    window.rows[0].text = "Edited question".into();
    store.write_rows(id, 0, &window.rows[..1]).unwrap();
    let mut inserted = store.session_blocks(id).unwrap();
    inserted.insert(
        1,
        json!({"id":"inserted","role":"assistant","text":"Inserted"}),
    );
    store.store_blocks(id, &inserted).unwrap();

    assert_eq!(older(&store), before);
    assert_eq!(store.all_blocks(id).unwrap()[..30], blocks[..30]);
    assert_eq!(store.session_blocks(id).unwrap(), inserted);
    assert_eq!(
        store.session_blocks(id).unwrap()[0]["text"],
        "Edited question"
    );
    let turns: i64 = store
        .conn
        .query_row(
            "SELECT count(*) FROM mono_turns WHERE session_id=?1",
            [&original],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(turns, 25);
    drop(store);
    let store = Store::open(&dir.path().join("monocode.db")).unwrap();
    let id = store
        .sessions()
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .find(|id| store.persisted_session_id(*id).unwrap() == original)
        .unwrap();
    // A store opened after the insertion still sees all 25 turns in order.
    let page = store
        .load_before(id, store.history_before(id).unwrap().unwrap(), true)
        .unwrap();
    assert_eq!(page.rows, blocks::project(&blocks[..30]).unwrap());
}

#[test]
fn desktop_sidebar_recovers_only_hidden_launches_of_listed_callers_without_history_reads() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    store.conn.execute_batch("CREATE TABLE orchestration_workers(session_id TEXT PRIMARY KEY, lead_id TEXT NOT NULL)").unwrap();
    for (id, cwd, hidden, user) in [
        ("listed-caller", "/project", false, true),
        ("app-listed-caller-review-task", "/project", true, true),
        ("app-listed-caller-other-project", "/other", true, true),
        ("mono-conversation", "/project", true, true),
        ("app-mono-conversation-task", "/project", true, true),
        ("blank-caller", "/project", false, false),
        ("app-blank-caller-task", "/project", true, true),
        ("worker", "/project", false, true),
        ("app-worker-task", "/project", true, true),
        ("inbox", "/project", false, true),
    ] {
        store.conn.execute("INSERT INTO sessions(id,cwd,harness,model,runtime_mode,title,blocks_json,created_at,updated_at,has_user_message,sidebar_hidden) VALUES(?1,?2,'codex','codex:model','supervised',?1,'not JSON',1,2,?3,?4)", params![id,cwd,user,hidden]).unwrap();
    }
    store
        .conn
        .execute(
            "INSERT INTO orchestration_workers VALUES('worker','listed-caller')",
            [],
        )
        .unwrap();
    store
        .conn
        .execute("UPDATE sessions SET inbox_ask='ask' WHERE id='inbox'", [])
        .unwrap();
    let schema_version: i64 = store
        .conn
        .query_row("PRAGMA schema_version", [], |r| r.get(0))
        .unwrap();
    drop(store);
    let original = std::fs::read(&path).unwrap();
    let store = Store::open_read_only(&path).unwrap();
    let sessions = store.sessions().unwrap();
    let ids: HashSet<_> = sessions
        .iter()
        .map(|s| store.persisted_session_id(s.id).unwrap())
        .collect();
    assert_eq!(
        ids,
        HashSet::from([
            "listed-caller".into(),
            "app-listed-caller-review-task".into(),
            "blank-caller".into()
        ])
    );
    let metadata = store.session_sidebar_metadata(&["/project".into()]);
    let child = store
        .resolve_existing_session_id("app-listed-caller-review-task")
        .unwrap();
    let parent = store.resolve_existing_session_id("listed-caller").unwrap();
    assert!(metadata.sidebar_hidden.contains(&child));
    assert_eq!(metadata.started_by[&child], parent);
    assert_eq!(
        store
            .conn
            .query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        schema_version
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!path.with_file_name("monocode.db.gpui.json").exists());
}

#[test]
fn desktop_workspace_snapshot_restores_existing_ids_and_keeps_native_override() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap();
    let original = store.persisted_session_id(session.id).unwrap();
    let source = json!({"projectCwd":"/project","activeTabId":"saved-tab","tabs":[
        {"id":"saved-tab","focusedId":original,"layout":{"type":"leaf","id":original}},
        {"id":"stale-tab","layout":{"type":"leaf","id":"999999"}}
    ]});
    store
        .conn
        .execute(
            "INSERT INTO workspace_snapshot VALUES(1,?1,1)",
            [source.to_string()],
        )
        .unwrap();
    assert_eq!(
        store.resolve_existing_session_id(&original),
        Some(session.id)
    );
    assert_eq!(store.resolve_existing_session_id("999999"), None);
    let workspace: Value = parse(&store.ui_state().unwrap().unwrap()).unwrap();
    assert_eq!(workspace["tabs"], json!([session.id]));
    assert_eq!(workspace["active"], session.id);
    assert_eq!(workspace["desktop_workspace_snapshot"], source);
    store
        .save_ui_state(r#"{"project":"/native","tabs":[]}"#)
        .unwrap();
    let workspace: Value = parse(&store.ui_state().unwrap().unwrap()).unwrap();
    assert_eq!(workspace["project"], "/native");
    assert_eq!(workspace["tabs"], json!([]));
    assert_eq!(workspace["desktop_workspace_snapshot"], source);
}

#[test]
fn a_workspace_built_from_the_desktop_snapshot_keeps_the_square_frame_off() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .conn
        .execute(
            "INSERT INTO workspace_snapshot VALUES(1,?1,1)",
            [json!({"projectCwd":"/project","tabs":[]}).to_string()],
        )
        .unwrap();
    let workspace: Value = parse(&store.ui_state().unwrap().unwrap()).unwrap();
    assert_eq!(workspace["new_layout_boxy"], false);
    assert_eq!(workspace["classic_layout"], false);
}

#[test]
fn a_saved_workspace_is_migrated_once_when_the_store_hands_it_out() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .save_ui_state(
            &json!({
                "classic_layout": true,
                "preferences": {
                    "empty_session_games": true,
                    "terminal_in_panel": true,
                    "collapsed_project_rail": "hidden",
                },
            })
            .to_string(),
        )
        .unwrap();
    let first: Value = parse(&store.ui_state().unwrap().unwrap()).unwrap();
    assert_eq!(first["new_layout_boxy"], true);
    assert_eq!(first["classic_layout"], false);
    assert_eq!(first["preferences"]["empty_session"], "games");
    assert_eq!(first["preferences"]["terminal_placement"], "panel");
    assert!(first["preferences"].get("collapsed_project_rail").is_none());
    store.save_ui_state(&first.to_string()).unwrap();
    let second: Value = parse(&store.ui_state().unwrap().unwrap()).unwrap();
    assert_eq!(second, first);
}

#[test]
fn search_connections_share_the_same_read_only_preference_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("monocode.db")).unwrap();
    let reader = store.search_reader().unwrap().unwrap();
    assert!(std::ptr::eq(
        store.desktop_preferences(),
        reader.desktop_preferences()
    ));
    assert!(reader.create("codex", "/project").is_err());
}

#[test]
fn original_desktop_schema_opens_without_schema_or_history_migration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let schema = desktop_contract::tests::original_desktop_schema();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(schema).unwrap();
    conn.execute("INSERT INTO sessions VALUES('old-string-id','/project','codex','codex:old','{}','supervised','Old title','thread','[{\"id\":\"u\",\"role\":\"user\",\"text\":\"Old history\"}]',1,2)",[]).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA schema_version", [], |r| r.get(0))
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    let store = Store::open(&path).unwrap();
    let session = store.sessions().unwrap().pop().unwrap();
    assert_eq!(
        store.persisted_session_id(session.id).unwrap(),
        "old-string-id"
    );
    assert_eq!(store.load(session.id).unwrap().rows[0].text, "Old history");
    assert_eq!(
        conn.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        version
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!path.with_file_name("monocode.db.gpui.json").exists());
}

#[test]
fn original_desktop_schema_keeps_queued_follow_ups_in_the_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(desktop_contract::tests::original_desktop_schema())
        .unwrap();
    conn.execute(
        "INSERT INTO sessions VALUES('old-string-id','/project','codex','codex:old','{}','supervised','Old title','thread','[{\"id\":\"u1\",\"role\":\"user\",\"text\":\"Prompt\",\"providerTurnId\":\"turn\"}]',1,2)",
        [],
    )
    .unwrap();
    let store = Store::open(&path).unwrap();
    let session = store.sessions().unwrap().pop().unwrap().id;
    let mut state = crate::follow_up::State::default();
    for (revision, text) in [(1, "First"), (2, "Second")] {
        state.revision = revision;
        state.messages.push(crate::follow_up::Message {
            id: format!("q{revision}"),
            text: text.into(),
            ..Default::default()
        });
        store.save_follow_ups(session, &state).unwrap();
    }
    let saved: crate::follow_up::State =
        parse(&store.setting(&keys::follow_up(session)).unwrap().unwrap()).unwrap();
    assert_eq!(saved.revision, 2);
    assert_eq!(saved.messages.len(), 2);

    let loaded = store.follow_ups(session).unwrap();
    assert!(loaded.paused);
    assert_eq!(
        loaded
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        ["First", "Second"]
    );
    drop(store);

    let reopened = Store::open(&path).unwrap();
    let opened = reopened.open_conversation(session, true).unwrap();
    assert!(opened.follow_ups.paused);
    assert_eq!(
        opened
            .follow_ups
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        ["First", "Second"]
    );
    assert_eq!(
        reopened
            .follow_ups(session)
            .unwrap()
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        ["First", "Second"]
    );
    assert!(reopened.edit_queue_empty(session).is_err());
    assert!(reopened
        .prepare_edit_last_turn(session, &opened.transcript.rows, None)
        .is_err());

    let mut next_turn = Transcript::default();
    next_turn.begin_prompt(Role::User, Some(10), "First");
    reopened
        .deliver_follow_up(session, opened.transcript.rows.len(), &next_turn.rows, "q1")
        .unwrap();
    let remaining = reopened.follow_ups(session).unwrap();
    assert!(remaining.paused);
    assert_eq!(
        remaining
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        ["Second"]
    );
    assert!(reopened.edit_queue_empty(session).is_err());

    let after_first = reopened.load(session).unwrap().rows.len();
    let mut final_turn = Transcript::default();
    final_turn.begin_prompt(Role::User, Some(20), "Second");
    reopened
        .deliver_follow_up(session, after_first, &final_turn.rows, "q2")
        .unwrap();
    let empty = reopened.follow_ups(session).unwrap();
    assert!(!empty.paused);
    assert!(empty.messages.is_empty());
    reopened.edit_queue_empty(session).unwrap();
}

#[test]
fn indexed_blocks_follow_the_desktop_turn_search_and_draft_rules() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, original) = saved(&store, json!([]));
    desktop_contract::tests::create_mono_tables(&store.conn);
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
        .unwrap();
    let blocks = vec![
        json!({"id":"b1","role":"user","text":"Plan it"}),
        json!({"id":"b2","role":"assistant","text":"Done"}),
        json!({"id":"b3","role":"handoff","text":"Secret handoff note"}),
        json!({"id":"b4","role":"assistant","text":"Continuing"}),
        json!({"id":"b5","role":"tool","tool":{"title":"Shell","preview":{"title":"cargo test"}}}),
        json!({"id":"b6","role":"assistant","text":"Not a draft","draft":true}),
    ];
    store.store_blocks(id, &blocks).unwrap();
    let turns: Vec<i64> = store
        .conn
        .prepare("SELECT seq FROM mono_turns WHERE session_id=?1 ORDER BY seq")
        .unwrap()
        .query_map([&original], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        turns,
        [1, 3, 4],
        "the handoff and its successor each open a turn"
    );
    let indexed = |block: &str| -> (String, bool) {
        store
            .conn
            .query_row(
                "SELECT search_text,is_draft FROM mono_blocks WHERE session_id=?1 AND block_id=?2",
                params![original, block],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(indexed("b3").0, "", "a handoff is not searchable");
    assert_eq!(indexed("b5").0, "shell\ncargo test");
    assert!(!indexed("b6").1, "only a user block can be a draft");
}

#[test]
fn indexed_mono_history_stays_in_its_desktop_tables_with_block_ids_intact() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, json!([]));
    desktop_contract::tests::create_mono_tables(&store.conn);
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&source])
        .unwrap();
    let blocks = vec![
        json!({"id":"mono-prompt","role":"user","text":"Mono history","future":"keep"}),
        json!({"id":"mono-answer","role":"assistant","text":"Original answer"}),
        json!({"id":"mono-draft","role":"user","text":"Draft","draft":true}),
    ];
    let tx = store.conn.unchecked_transaction().unwrap();
    store.store_blocks(id, &blocks).unwrap();
    tx.commit().unwrap();
    let first_raw: String = store
        .conn
        .query_row(
            "SELECT block_json FROM mono_blocks WHERE block_id='mono-prompt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let t = store.load(id).unwrap();
    assert_eq!(t.rows[0].text, "Mono history");
    let mut state = store.follow_ups(id).unwrap();
    state.draft = None;
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    let mut t = store.load(id).unwrap();
    let from = t.begin(Role::User);
    t.append("Continue");
    let store = store;
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [&source],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "[]"
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT block_json FROM mono_blocks WHERE block_id='mono-prompt'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        first_raw
    );
    assert_eq!(store.session_blocks(id).unwrap()[0], blocks[0]);
    assert_eq!(
        store.session_blocks(id).unwrap().last().unwrap()["text"],
        "Continue"
    );
}

#[test]
fn desktop_open_uses_existing_records_and_does_not_rewrite_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let row = store.create("codex", "/project").unwrap();
    let id = store.persisted_session_id(row.id).unwrap();
    assert!(id.parse::<i64>().is_err());
    assert_eq!(store.sessions().unwrap().len(), 1);
    drop(store);
    let original = std::fs::read(&path).unwrap();
    let store = Store::open(&path).unwrap();
    assert_eq!(store.sessions().unwrap()[0].id, row.id);
    assert_eq!(store.persisted_session_id(row.id).unwrap(), id);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!table_exists(&store.conn, "native_sessions").unwrap());
}

#[test]
fn a_state_change_on_a_schema_without_its_column_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let id = store.create("codex", "/project").unwrap().id;
    store
        .conn
        .execute_batch("ALTER TABLE sessions DROP COLUMN archived; ALTER TABLE sessions DROP COLUMN has_user_message;")
        .unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    let error = store.set_archived(id, true).unwrap_err();
    assert!(error.contains("sessions.archived"), "{error}");
    assert!(!store.sessions().unwrap()[0].archived);
    // A column that only summarises the history is not required to save it.
    let rows = [Row {
        role: Role::User,
        text: "Still saved".into(),
        first: true,
        sent_at: None,
        action: None,
    }];
    store.write_rows(id, 0, &rows).unwrap();
    assert_eq!(store.load(id).unwrap().rows, rows);
}

#[test]
fn a_read_only_store_refuses_every_kind_of_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let id = store.create("codex", "/project").unwrap().id;
    store.save_setting("kept", "1").unwrap();
    drop(store);
    let store = Store::open_read_only(&path).unwrap();
    assert!(store.set_archived(id, true).is_err());
    assert!(store.save_setting("kept", "2").is_err());
    assert!(store.set_reminders(&[id], 5).is_err());
    assert!(store.title(id, "Renamed").is_err());
    assert!(store.create("codex", "/project").is_err());
    assert!(store
        .record_contribution(&crate::contributions::Contribution {
            session: id,
            kind: crate::contributions::Kind::Commit,
            reference: "abc".into(),
            at: 1,
            additions: 1,
            deletions: 0,
        })
        .is_err());
    assert_eq!(store.setting("kept").unwrap().as_deref(), Some("1"));
}

fn saved(store: &Store, blocks: Value) -> (i64, String) {
    let original = "existing-session-uuid";
    store.conn.execute("INSERT INTO sessions(id,cwd,harness,model,model_settings,runtime_mode,title,provider_session_id,
        blocks_json,created_at,updated_at,has_user_message,provider_account_id)
        VALUES(?1,'/project','codex','codex:model-one','{\"reasoningEffort\":\"high\",\"futureSetting\":\"keep\"}',
        'auto-accept-edits','Original title','provider-thread',?2,100,200,1,'account-original')",
        params![original,blocks.to_string()]).unwrap();
    let session = store
        .sessions()
        .unwrap()
        .into_iter()
        .find(|s| store.persisted_session_id(s.id).unwrap() == original)
        .unwrap();
    (session.id, original.into())
}

#[test]
fn desktop_model_and_effort_decode_and_round_trip_without_rewriting_the_title() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, json!([]));
    store.conn.execute(
        "UPDATE sessions SET model='codex:gpt-6.1-sol',model_settings=?2,title='codex · Fix sidebar' WHERE id=?1",
        params![source, r#"{"reasoningEffort":"xhigh","serviceTier":"default"}"#],
    ).unwrap();
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(settings.model.as_deref(), Some("gpt-6.1-sol"));
    assert_eq!(settings.effort.as_deref(), Some("xhigh"));
    settings.effort = Some("high".into());
    store.save_agent_settings(id, &settings).unwrap();
    let saved = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(saved.model, settings.model);
    assert_eq!(saved.effort, settings.effort);
    let (model, title, controls): (String, String, String) = store
        .conn
        .query_row(
            "SELECT model,title,model_settings FROM sessions WHERE id=?1",
            [&source],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(model, "codex:gpt-6.1-sol");
    assert_eq!(title, "codex · Fix sidebar");
    let controls: Value = parse(&controls).unwrap();
    assert_eq!(controls["reasoningEffort"], "high");
    assert_eq!(controls["serviceTier"], "default");
}

#[test]
fn effort_is_stored_under_the_key_the_desktop_reads_for_the_provider() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, json!([]));
    let controls = |store: &Store| -> Value {
        let raw: String = store
            .conn
            .query_row(
                "SELECT model_settings FROM sessions WHERE id=?1",
                [&source],
                |row| row.get(0),
            )
            .unwrap();
        parse(&raw).unwrap()
    };
    store
        .conn
        .execute(
            "UPDATE sessions SET model_settings='{}' WHERE id=?1",
            [&source],
        )
        .unwrap();
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(settings.effort, None);
    settings.effort = Some("low".into());
    settings.model_settings.clear();
    store.save_agent_settings(id, &settings).unwrap();
    assert_eq!(controls(&store)["reasoningEffort"], "low");
    assert!(controls(&store).get("effort").is_none());

    // A generic key left by an older build must not hide the desktop's value.
    store
        .conn
        .execute(
            r#"UPDATE sessions SET model_settings='{"effort":"low","reasoningEffort":"xhigh"}' WHERE id=?1"#,
            [&source],
        )
        .unwrap();
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(settings.effort.as_deref(), Some("xhigh"));
    settings.effort = None;
    store.save_agent_settings(id, &settings).unwrap();
    assert!(controls(&store).get("reasoningEffort").is_none());
}

#[test]
fn writes_are_visible_in_desktop_tables_and_preserve_rich_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let original = json!([
        {"id":"prompt","role":"user","text":"Original 🙂","startedAt":100,
            "attachments":[{"id":"a","path":"/image.png","mimeType":"image/png","kind":"image","size":50}],
            "turnModel":{"harness":"codex","id":"codex:model-one","name":"Model"},
            "futureMetadata":{"keep":[1,2,3]}},
        {"id":"hidden","role":"user","text":"Internal","internal":true,"unknown":"preserve"},
        {"id":"image","role":"image","text":"","image":{"path":"/generated.png","future":"keep"}},
        {"id":"tool","role":"tool","text":"Read file","tool":{"callId":"call","kind":"read","title":"Read file",
            "status":"completed","detail":"🙂".repeat(30000),"preview":{"path":"/source.rs"},"futureToolField":[1,2]}},
        {"id":"reply","role":"assistant","text":"Original reply","artifactCards":[{"id":"document","future":true}]}
    ]);
    let (id, source) = saved(&store, original.clone());
    let mut t = store.load(id).unwrap();
    let from = t.rows.len();
    t.begin(Role::User);
    t.append("New turn");
    t.begin(Role::Assistant);
    t.append("New reply");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    let raw: String = store
        .conn
        .query_row(
            "SELECT blocks_json FROM sessions WHERE id=?1",
            [&source],
            |r| r.get(0),
        )
        .unwrap();
    let blocks: Vec<Value> = parse(&raw).unwrap();
    assert_eq!(&blocks[..5], original.as_array().unwrap());
    assert_eq!(blocks[5]["role"], "user");
    assert_eq!(blocks[6]["text"], "New reply");
    t.append(" continued");
    store
        .write_rows(id, t.rows.len() - 1, &t.rows[t.rows.len() - 1..])
        .unwrap();
    let blocks = store.session_blocks(id).unwrap();
    assert_eq!(blocks[6]["text"], "New reply continued");
    assert_eq!(&blocks[..5], original.as_array().unwrap());
    store.title(id, "Renamed").unwrap();
    store.set_pinned(&[id], true).unwrap();
    store.set_archived(id, true).unwrap();
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(settings.account.id, "account-original");
    assert_eq!(settings.model.as_deref(), Some("model-one"));
    settings.effort = Some("low".into());
    store.save_agent_settings(id, &settings).unwrap();
    let (title,pinned,archived,controls,provider,model):(String,bool,bool,String,String,String)=store.conn.query_row(
        "SELECT title,pinned,archived,model_settings,provider_session_id,model FROM sessions WHERE id=?1",[&source],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).unwrap();
    assert_eq!(title, "Renamed");
    assert!(pinned && archived);
    assert_eq!(provider, "provider-thread");
    assert_eq!(model, "codex:model-one");
    let controls: Value = parse(&controls).unwrap();
    assert_eq!(controls["futureSetting"], "keep");
    assert_eq!(controls["reasoningEffort"], "low");
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.persisted_session_id(id).unwrap(), source);
    assert_eq!(
        store
            .load(id)
            .unwrap()
            .rows
            .iter()
            .filter(|r| r.first && r.role == Role::User)
            .count(),
        2
    );
}

#[test]
fn concurrent_desktop_changes_are_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    let t = store.load(id).unwrap();
    let other = Connection::open(&path).unwrap();
    let changed = json!([{"id":"u","role":"user","text":"Edited in desktop","futureField":42}]);
    other
        .execute(
            "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
            params![source, changed.to_string()],
        )
        .unwrap();
    let error = store.write_rows(id, 0, &t.rows).unwrap_err();
    assert!(error.contains("changed in another window"));
    assert_eq!(
        store.session_blocks(id).unwrap(),
        changed.as_array().unwrap().clone()
    );
    assert!(store.save_follow_ups(id, &Default::default()).is_err());
}

#[test]
fn configuring_the_same_provider_preserves_its_resume_id() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, _) = saved(&store, json!([]));
    let settings = store.agent_settings(id).unwrap().unwrap();
    store.configure_agent(id, "codex", &settings).unwrap();
    assert_eq!(
        store.sessions().unwrap()[0].provider_id.as_deref(),
        Some("provider-thread")
    );
    store
        .reset_provider_id_if(id, Some("another-thread"))
        .unwrap();
    assert_eq!(
        store.sessions().unwrap()[0].provider_id.as_deref(),
        Some("provider-thread")
    );
    store.change_provider(id, "claude").unwrap();
    assert_eq!(store.sessions().unwrap()[0].provider, "claude");
    assert!(store.sessions().unwrap()[0].provider_id.is_none());
}

#[test]
fn deferred_steer_is_visible_to_an_already_open_queue_reader() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let writer = Store::open(&path).unwrap();
    let (id, _) = saved(&writer, json!([]));
    let mut state = writer.follow_ups(id).unwrap();
    for id in ["B", "C"] {
        state.messages.push(crate::follow_up::Message {
            id: id.into(),
            ..Default::default()
        });
    }
    writer.save_follow_ups(id, &state).unwrap();
    let reader = Store::open(&path).unwrap();
    let reader_id = reader.sessions().unwrap()[0].id;
    assert!(!reader.follow_ups(reader_id).unwrap().messages[0].deferred);
    state.messages[0].deferred = true;
    state.revision += 1;
    writer.save_follow_ups(id, &state).unwrap();
    let messages = reader.follow_ups(reader_id).unwrap().messages;
    assert_eq!(
        messages
            .iter()
            .map(|m| (m.id.as_str(), m.deferred))
            .collect::<Vec<_>>(),
        [("B", true), ("C", false)]
    );
}

#[test]
fn concurrent_queue_changes_are_preserved_and_transaction_is_rolled_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let (id, source) = saved(&store, json!([]));
    let mut state = store.follow_ups(id).unwrap();
    state.revision += 1;
    let other = Connection::open(&path).unwrap();
    let queued = json!([{"id":"desktop-message","text":"Keep this","future":true}]).to_string();
    other
        .execute(
            "UPDATE sessions SET queued_messages_json=?2 WHERE id=?1",
            params![source, queued],
        )
        .unwrap();
    assert!(store
        .save_follow_ups(id, &state)
        .unwrap_err()
        .contains("queue changed"));
    let raw: String = other
        .query_row(
            "SELECT queued_messages_json FROM sessions WHERE id=?1",
            [&source],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw, queued);
    // The failed save releases its transaction and permits a fresh load/save.
    let mut fresh = store.follow_ups(id).unwrap();
    fresh.revision += 1;
    store.save_follow_ups(id, &fresh).unwrap();
    assert_eq!(store.follow_ups(id).unwrap().messages[0].text, "Keep this");
}

#[test]
fn an_empty_queue_is_not_paused_whatever_the_stored_queue_status() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("monocode.db")).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Sent"}]));
    store
        .conn
        .execute(
            "UPDATE sessions SET queue_status='paused' WHERE id=?1",
            [&source],
        )
        .unwrap();
    assert!(!store.follow_ups(id).unwrap().paused);
}

#[test]
fn drafts_queues_and_receipts_keep_desktop_metadata_and_do_not_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let (id, source) = saved(
        &store,
        json!([
            {"id":"u","role":"user","text":"Sent"},
            {"id":"draft","role":"user","text":"Unsent","draft":true,"futureDraft":"keep"}
        ]),
    );
    let queued = json!([{"id":"queued","text":"Next","attachments":[{"id":"image","path":"/image.png","future":"keep"}],"futureQueue":true}]);
    store
        .conn
        .execute(
            "UPDATE sessions SET queued_messages_json=?2,is_draft=1 WHERE id=?1",
            params![source, queued.to_string()],
        )
        .unwrap();
    let mut t = store.load(id).unwrap();
    let mut state = store.follow_ups(id).unwrap();
    assert!(state.paused);
    assert_eq!(state.messages.len(), 1);
    assert_eq!(state.draft.as_ref().unwrap().text, "Unsent");
    state.messages[0].text = "Edited queued text".into();
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    let raw: String = store
        .conn
        .query_row(
            "SELECT queued_messages_json FROM sessions WHERE id=?1",
            [&source],
            |r| r.get(0),
        )
        .unwrap();
    let queue: Value = parse(&raw).unwrap();
    assert_eq!(queue[0]["futureQueue"], true);
    assert_eq!(queue[0]["attachments"], queued[0]["attachments"]);
    assert_eq!(store.session_blocks(id).unwrap()[1]["futureDraft"], "keep");
    let from = t.begin(Role::User);
    t.append("Edited queued text");
    store
        .deliver_follow_up(id, from, &t.rows[from..], "queued")
        .unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    assert!(store.follow_ups(id).unwrap().messages.is_empty());
    let raw: String = store
        .conn
        .query_row(
            "SELECT queued_messages_json FROM sessions WHERE id=?1",
            [&source],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw, "[]");
    assert_eq!(
        store.delivered_messages(id, &["queued"]).unwrap(),
        ["queued".to_string()].into()
    );
}

#[test]
fn notes_reminders_search_and_read_only_connections_use_the_same_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let (id, source) = saved(
        &store,
        json!([{"id":"u","role":"user","text":"A searchable message"}]),
    );
    store.conn.execute("INSERT INTO notes(id,slug,title,body,tags_json,source_session_id,source_cwd,created_at,updated_at,artifact_kind)
        VALUES('existing-note','stable-slug','Note','Body','[\"tag\"]',?1,'/project',1,2,'document')",[&source]).unwrap();
    let mut note = store.notes().unwrap().pop().unwrap();
    assert_eq!(note.source_session, id);
    note.body = "Edited note".into();
    store.save_note(&note).unwrap();
    let (slug, body, kind): (String, String, String) = store
        .conn
        .query_row(
            "SELECT slug,body,artifact_kind FROM notes WHERE id='existing-note'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (slug.as_str(), body.as_str(), kind.as_str()),
        ("stable-slug", "Edited note", "document")
    );
    store.set_reminders(&[id], 1000).unwrap();
    let source_reminder: String = store
        .conn
        .query_row("SELECT session_id FROM session_reminders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(source_reminder, source);
    assert_eq!(store.take_due_reminders(2000).unwrap().len(), 1);
    assert!(store.take_due_reminders(2000).unwrap().is_empty());
    let reader = store.search_reader().unwrap().unwrap();
    let (hits, _) = reader
        .search_sessions(
            "searchable",
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
    assert!(!hits.is_empty());
    assert!(reader.title(id, "Must not write").is_err());
    store.delete(id).unwrap().forget();
    assert_eq!(
        store
            .conn
            .query_row("SELECT count(*) FROM sessions WHERE id=?1", [source], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert!(store.reminders().unwrap().is_empty());
}

#[test]
fn history_revision_covers_original_rich_metadata_without_owning_it() {
    fn owns_nothing<T: Copy>() {}
    owns_nothing::<HistoryRevision>();
    let blocks = vec![
        json!({"id":"u","role":"user","text":"same", "future":{"attachment":"x".repeat(1_000_000)}}),
    ];
    let revision = HistoryRevision::of(&blocks);
    assert!(revision.matches(&blocks));
    let mut changed = blocks.clone();
    changed[0]["future"]["attachment"] = json!("another source attachment");
    assert!(!revision.matches(&changed));
    assert!(!revision.matches(&[]));
}

#[test]
fn history_revision_ignores_object_key_order_and_source_whitespace() {
    let first: Vec<Value> =
        parse(r#"[{"id":"u","text":"same","future":{"a":1,"b":true}}]"#).unwrap();
    let second: Vec<Value> =
        parse(r#"[ { "future": {"b": true, "a": 1}, "text": "same", "id": "u" } ]"#).unwrap();
    assert_eq!(first, second);
    assert_eq!(HistoryRevision::of(&first), HistoryRevision::of(&second));
    let arrays = vec![json!(["a", "bc"])];
    assert_ne!(
        HistoryRevision::of(&arrays),
        HistoryRevision::of(&[json!(["ab", "c"])])
    );
}

#[test]
fn equivalent_desktop_json_can_be_saved_without_losing_rich_source_fields() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, original) = saved(
        &store,
        json!([{"id":"u","role":"user","text":"Original","future":{"x":42}}]),
    );
    let history = store.load(id).unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
            params![
                original,
                r#"[ { "future": {"x": 42}, "text": "Original", "role": "user", "id": "u" } ]"#
            ],
        )
        .unwrap();
    store.write_rows(id, 0, &history.rows).unwrap();
    assert_eq!(
        store.session_blocks(id).unwrap()[0]["future"],
        json!({"x":42})
    );
}

#[test]
fn history_revision_keeps_numeric_types_and_normalizes_float_zero() {
    let negative = vec![json!(-0.0)];
    let positive = vec![json!(0.0)];
    assert_eq!(negative, positive);
    assert_eq!(
        HistoryRevision::of(&negative),
        HistoryRevision::of(&positive)
    );
    assert_ne!(
        HistoryRevision::of(&positive),
        HistoryRevision::of(&[json!(0)])
    );
}

#[test]
fn existing_side_questions_import_their_exact_source_bound_without_writes() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let thread = json!({
        "id":"saved-side", "sourceEndBlockId":"answer", "createdAt":30, "updatedAt":40,
        "status":"error", "harness":"claude", "model":"claude:claude-opus-4-6",
        "modelSettings":{"reasoningEffort":"high","futureSetting":"preserved"},
        "providerThreadId":"original-provider-side-id", "error":"Saved failure", "futureField":42,
        "messages":[
            {"id":"side-question","role":"user","text":"Why that choice?","createdAt":31},
            {"id":"side-answer","role":"assistant","text":"Fallback answer","createdAt":32,
                "blocks":[{"id":"rich-side-answer","role":"assistant","text":"Rich side answer"}]}
        ]
    });
    let original = json!([
        {"id":"question","role":"user","text":"Main question","btwThreads":[thread.clone(),
            {"id":"missing-bound","sourceEndBlockId":"absent","messages":[]},
            {"id":"future-bound","sourceEndBlockId":"later-answer","messages":[]}]},
        {"id":"private","role":"reasoning","text":"Private main reasoning"},
        {"id":"hidden","role":"assistant","text":"Internal instruction","internal":true},
        {"id":"answer","role":"assistant","text":"Original main answer"},
        {"id":"later-question","role":"user","text":"Later question"},
        {"id":"later-answer","role":"assistant","text":"Later answer"}
    ]);
    let (session, source) = saved(&store, original.clone());
    let schema: i64 = store
        .conn
        .query_row("PRAGMA schema_version", [], |row| row.get(0))
        .unwrap();
    let imported = store.desktop_side_threads(session).unwrap();
    assert_eq!(imported.len(), 1);
    let imported = &imported[0];
    assert_eq!(imported.id, "saved-side");
    assert_eq!(imported.provider, "claude");
    assert_eq!(imported.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(imported.model_settings["futureSetting"], "preserved");
    assert_eq!(imported.status, "error");
    assert_eq!(imported.error.as_deref(), Some("Saved failure"));
    assert_eq!(imported.original, thread);
    assert_eq!(imported.rows[0].sent_at, Some(31));
    assert_eq!(
        imported
            .rows
            .iter()
            .map(|row| row.text.as_str())
            .collect::<String>(),
        "Why that choice?Rich side answer"
    );
    assert!(imported.snapshot.contains("Original main answer"));
    assert!(!imported.snapshot.contains("Later answer"));
    assert!(!imported.snapshot.contains("Private main reasoning"));
    assert!(!imported.snapshot.contains("Internal instruction"));
    let after: String = store
        .conn
        .query_row(
            "SELECT blocks_json FROM sessions WHERE id=?1",
            [&source],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parse::<Value>(&after).unwrap(), original);
    assert_eq!(
        store
            .conn
            .query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        schema
    );
    assert!(store
        .setting(&keys::side_questions(session))
        .unwrap()
        .is_none());
}

#[test]
fn desktop_turn_receipts_restore_exact_model_timing_metrics_and_projected_offsets() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let source = json!([
        {"id":"hidden","role":"system","text":"","future":true},
        {"id":"first","role":"user","text":"Saved prompt","sentAt":90,"startedAt":100,
         "durationMs":9500,"providerTurnId":"provider-turn",
         "turnModel":{"harness":"claude","id":"claude:old-model","name":"Saved Model","future":true},
         "turnMetrics":{"inputTokens":100,"outputTokens":20,"cacheReadTokens":40,"cacheHitPercent":40,"future":1},
         "noteCard":{"id":"note-one","title":"Saved context"}},
        {"id":"answer","role":"assistant","text":"Saved answer"},
        {"id":"second","role":"user","text":"Completion","internal":true,"startedAt":20000,"durationMs":0,
         "turnModel":{"harness":"codex","id":"codex:actual-model","name":"Actual Model"}},
        {"id":"reply","role":"assistant","text":"Done"},
        {"id":"legacy","role":"user","text":"Unknown old model"},
        {"id":"legacy-answer","role":"assistant","text":"Old answer"}
    ]);
    let (id, original) = saved(&store, source.clone());
    let raw: String = store
        .conn
        .query_row(
            "SELECT blocks_json FROM sessions WHERE id=?1",
            [&original],
            |row| row.get(0),
        )
        .unwrap();
    let history = store.load(id).unwrap();
    let receipts = store.turn_receipts(id).unwrap();
    let first = history
        .rows
        .iter()
        .rposition(|row| row.role == Role::User && row.text == "Saved prompt")
        .unwrap()
        + 1;
    let second = history
        .rows
        .iter()
        .position(|row| row.role == Role::MonoSystem)
        .unwrap()
        + 1;
    assert!(
        second > 3,
        "hidden note metadata contributes to row offsets"
    );
    let receipt = &receipts[&first];
    assert_eq!(receipt.provider, "claude");
    assert_eq!(receipt.model, "Saved Model");
    assert_eq!(receipt.model_id.as_deref(), Some("claude:old-model"));
    assert_eq!(receipt.provider_turn_id.as_deref(), Some("provider-turn"));
    assert_eq!(receipt.started_at, Some(100));
    assert_eq!(receipt.duration_ms, 9500);
    assert_eq!(receipt.completed_at, Some(9600));
    assert_eq!(receipt.metrics.unwrap().cache_hit_percent, Some(40.));
    assert_eq!(receipt.metrics.unwrap().cache_write_tokens, 0);
    assert_eq!(
        history.rows[first - 1].sent_at,
        Some(90),
        "send and start times remain distinct"
    );
    assert!(receipts[&second].has_duration(), "measured zero is present");
    assert_eq!(receipts[&second].completed_at, Some(20000));
    assert_eq!(
        receipts.len(),
        2,
        "legacy model/time are not fabricated from the current picker"
    );
    assert_eq!(
        store.session_blocks(id).unwrap(),
        source.as_array().unwrap().clone()
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [&original],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        raw,
        "reading metadata never rewrites source JSON"
    );
}

#[test]
fn loading_settings_never_decodes_the_history() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, original) = saved(
        &store,
        json!([{"id":"first","role":"user","text":"Hello","startedAt":100,"durationMs":10,
            "turnModel":{"harness":"claude","name":"Saved Model"}}]),
    );
    assert_eq!(store.turn_receipts(id).unwrap().len(), 1);
    store
        .conn
        .execute(
            "UPDATE sessions SET blocks_json='not json' WHERE id=?1",
            [&original],
        )
        .unwrap();
    assert!(
        store.agent_settings(id).unwrap().is_some(),
        "the settings come from the session's own columns"
    );
    assert!(store.turn_receipts(id).is_err());
}

#[test]
fn receipts_left_in_the_old_settings_sidecar_are_not_read_back() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, _) = saved(
        &store,
        json!([{"id":"first","role":"user","text":"Hello","startedAt":100,"durationMs":10,
            "turnModel":{"harness":"claude","name":"Saved Model"}}]),
    );
    let stale = crate::agent::TurnInfo {
        provider: "codex".into(),
        model: "Stale Model".into(),
        ..Default::default()
    };
    store
        .save_setting(
            &crate::store::keys::agent(id),
            &json!({"turns": {"99": stale}}).to_string(),
        )
        .unwrap();
    let receipts = store.turn_receipts(id).unwrap();
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    assert!(!receipts.contains_key(&99));
    assert!(receipts
        .values()
        .all(|receipt| receipt.model == "Saved Model"));
    store
        .save_agent_settings(id, &store.agent_settings(id).unwrap().unwrap())
        .unwrap();
    assert_eq!(store.turn_receipts(id).unwrap().len(), receipts.len());
}

#[test]
fn fresh_native_turn_receipts_persist_source_fields_without_changing_saved_provenance() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap();
    let mut transcript = Transcript::default();
    let prompt = transcript.begin(Role::User);
    transcript.rows[prompt].sent_at = Some(100);
    transcript.append("New request");
    let turn = transcript.begin(Role::Assistant);
    transcript.append("Answer");
    store.write_rows(session.id, 0, &transcript.rows).unwrap();
    let mut receipts = crate::agent::TurnReceipts::from([(
        turn,
        crate::agent::TurnInfo {
            provider: "codex".into(),
            model: "Chosen Model".into(),
            started_at: Some(100),
            ..Default::default()
        },
    )]);
    store.save_turn_receipts(session.id, &receipts).unwrap();
    let initial = store.session_blocks(session.id).unwrap();
    assert_eq!(initial[0]["startedAt"], 100);
    assert!(
        initial[0]["durationMs"].is_null(),
        "a live turn has no invented duration"
    );
    let receipt = receipts.get_mut(&turn).unwrap();
    receipt.model_id = Some("actual-model".into());
    receipt.provider_turn_id = Some("provider-turn".into());
    receipt.duration_ms = 5000;
    receipt.duration_known = true;
    receipt.completed_at = Some(5100);
    receipt.metrics = Some(crate::agent::TurnMetrics {
        input_tokens: 25,
        output_tokens: 10,
        api_duration_ms: Some(1200),
        ..Default::default()
    });
    store.save_turn_receipts(session.id, &receipts).unwrap();
    let source = store.session_blocks(session.id).unwrap();
    assert_eq!(
        source[0]["turnModel"],
        json!({"harness":"codex","id":"codex:actual-model","name":"Chosen Model"})
    );
    assert_eq!(source[0]["providerTurnId"], "provider-turn");
    assert_eq!(source[0]["durationMs"], 5000);
    assert_eq!(source[0]["turnMetrics"]["outputTokens"], 10);
    assert_eq!(source[0]["turnMetrics"]["apiDurationMs"], 1200);
    let restored = store.turn_receipts(session.id).unwrap();
    assert_eq!(restored[&turn].completed_at, Some(5100));
    assert_eq!(restored[&turn].metrics.unwrap().api_duration_ms, Some(1200));
    assert_eq!(store.load(session.id).unwrap().rows, transcript.rows);
    receipts.get_mut(&turn).unwrap().model = "Wrong later picker".into();
    store.save_turn_receipts(session.id, &receipts).unwrap();
    assert_eq!(
        store.session_blocks(session.id).unwrap(),
        source,
        "existing source turn provenance is immutable"
    );
    assert_eq!(
        store.turn_receipts(session.id).unwrap()[&turn].model,
        "Chosen Model"
    );
}

#[test]
fn turn_cost_fields_round_trip_through_turn_receipts() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let session = store.create("claude", "/project").unwrap();
    let mut transcript = crate::transcript::Transcript::default();
    let prompt = transcript.begin_prompt(Role::User, Some(1_000), "Hi");
    let turn = prompt + 1;
    transcript.begin(Role::Assistant);
    transcript.append("Hello");
    store.write_rows(session.id, 0, &transcript.rows).unwrap();
    let mut receipts = crate::agent::TurnReceipts::default();
    receipts.insert(
        turn,
        crate::agent::TurnInfo {
            provider: "claude".into(),
            model: "Opus".into(),
            started_at: Some(1_000),
            duration_ms: 2_000,
            duration_known: true,
            completed_at: Some(3_000),
            metrics: Some(crate::agent::TurnMetrics {
                input_tokens: 100,
                output_tokens: 40,
                cost_usd: Some(0.12),
                total_cost_usd: Some(0.45),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    store.save_turn_receipts(session.id, &receipts).unwrap();
    let restored = store.turn_receipts(session.id).unwrap();
    let metrics = restored[&turn].metrics.unwrap();
    assert_eq!(metrics.cost_usd, Some(0.12));
    assert_eq!(metrics.total_cost_usd, Some(0.45));
}

#[test]
fn reported_cache_lifetime_survives_reopening_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let id = store.create("claude", "/project").unwrap().id;
    let usage = crate::context::Usage {
        used: 1_200,
        window: Some(200_000),
        cache_ttl_ms: Some(3_600_000),
        cost_total_usd: None,
        compaction_window: None,
    };
    store.save_context_usage(id, &usage).unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.context_usage(id).unwrap(), Some(usage));
}

#[test]
fn a_reloaded_five_minute_cache_still_compacts_after_it_lapses() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let id = store.create("claude", "/project").unwrap().id;
    let usage = crate::context::Usage {
        used: 150_000,
        window: Some(200_000),
        cache_ttl_ms: Some(5 * 60_000),
        cost_total_usd: None,
        compaction_window: None,
    };
    store.save_context_usage(id, &usage).unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    let reloaded = store.context_usage(id).unwrap().unwrap();
    assert_eq!(reloaded.cache_ttl_ms, Some(5 * 60_000));
    let preferences = crate::context::ClaudeAutoCompact {
        enabled: true,
        window: None,
    };
    let last_activity = 1_000_000;
    assert!(crate::context::compact_before_send(
        preferences,
        reloaded.used,
        reloaded.cache_ttl_ms,
        last_activity,
        last_activity + 7 * 60_000,
    ));
}

#[test]
fn indexed_mono_turn_receipts_restore_and_save_in_the_original_block_table() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, original) = saved(&store, json!([]));
    desktop_contract::tests::create_mono_tables(&store.conn);
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
        .unwrap();
    let source = vec![
        json!({"id":"mono-prompt","role":"user","text":"Saved Mono","startedAt":100,"durationMs":7000,
          "turnModel":{"harness":"codex","id":"codex:model","name":"Saved Model"},"future":{"keep":true}}),
        json!({"id":"mono-answer","role":"assistant","text":"Done"}),
    ];
    store.store_blocks(id, &source).unwrap();
    let mut transcript = store.load(id).unwrap();
    assert_eq!(store.turn_receipts(id).unwrap()[&1].model, "Saved Model");
    let start = transcript.begin(Role::MonoSystem);
    transcript.rows[start].sent_at = Some(9000);
    transcript.append("Follow up");
    let turn = transcript.begin(Role::Assistant);
    transcript.append("New report");
    store
        .write_rows(id, start, &transcript.rows[start..])
        .unwrap();
    let receipts = crate::agent::TurnReceipts::from([(
        turn,
        crate::agent::TurnInfo {
            provider: "claude".into(),
            model: "New Model".into(),
            model_id: Some("new-model".into()),
            started_at: Some(9000),
            duration_ms: 2000,
            duration_known: true,
            ..Default::default()
        },
    )]);
    store.save_turn_receipts(id, &receipts).unwrap();
    assert_eq!(store.session_blocks(id).unwrap()[0], source[0]);
    assert_eq!(store.session_blocks(id).unwrap()[2]["durationMs"], 2000);
    assert_eq!(
        store.turn_receipts(id).unwrap()[&turn].completed_at,
        Some(11000)
    );
    assert_eq!(store.load(id).unwrap().rows, transcript.rows);
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [&original],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "[]"
    );
}

#[test]
fn fresh_receipt_preserves_the_matching_desktop_model_id_spelling() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, original) = saved(&store, json!([]));
    store
        .conn
        .execute(
            "UPDATE sessions SET harness='claude',model='claude:sonnet-4.6' WHERE id=?1",
            [&original],
        )
        .unwrap();
    let mut transcript = Transcript::default();
    transcript.begin(Role::User);
    transcript.append("New request");
    let turn = transcript.begin(Role::Assistant);
    store.write_rows(id, 0, &transcript.rows).unwrap();
    let receipts = crate::agent::TurnReceipts::from([(
        turn,
        crate::agent::TurnInfo {
            provider: "claude".into(),
            model: "Sonnet 4.6".into(),
            model_id: Some("claude-sonnet-4-6".into()),
            started_at: transcript.rows[0].sent_at,
            ..Default::default()
        },
    )]);
    store.save_turn_receipts(id, &receipts).unwrap();
    assert_eq!(
        store.session_blocks(id).unwrap()[0]["turnModel"]["id"],
        "claude:sonnet-4.6"
    );
}
#[test]
fn desktop_steers_restore_the_original_turn_without_needing_model_metadata() {
    let turns = project_turns(&[
        json!({"id":"first","role":"user","text":"what","startedAt":100}),
        json!({"id":"progress","role":"assistant","text":"Opening thought"}),
        json!({"id":"steer","role":"user","text":"is","sentAt":110}),
        json!({"id":"answer","role":"assistant","text":"Final answer"}),
        json!({"id":"next","role":"user","text":"Next turn","startedAt":200}),
    ])
    .unwrap();
    assert_eq!(turns[&1].joined_turn, None);
    assert_eq!(turns[&3].joined_turn, Some(1));
    assert_eq!(turns[&5].joined_turn, None);
}
#[test]
fn a_steer_with_an_earlier_turns_start_still_joins_the_running_turn() {
    // Saved by a receipt keyed to the wrong row: the steer carried a start
    // from before it was sent, and reopening split it from its turn.
    let turns = project_turns(&[
        json!({"id":"old","role":"user","text":"merge it","sentAt":500,"startedAt":500}),
        json!({"id":"done","role":"assistant","text":"Merged"}),
        json!({"id":"first","role":"user","text":"windows fails","sentAt":1_000_000,"startedAt":1_000_000}),
        json!({"id":"work","role":"assistant","text":"Checking"}),
        json!({"id":"steer","role":"user","text":"is it the pr","sentAt":1_017_000,"startedAt":500}),
        json!({"id":"answer","role":"assistant","text":"Shared test code"}),
    ])
    .unwrap();
    assert_eq!(turns[&5].joined_turn, Some(3));
    assert_eq!(turns[&5].started_at, None);
}

fn every_session_key(id: i64) -> Vec<String> {
    vec![
        keys::agent(id),
        keys::follow_up(id),
        keys::remote_agent(id),
        keys::started_by(id),
        keys::orchestration(id),
        keys::edit_recovery(id),
        keys::mono_context(id),
        keys::app_receipt(id, "request"),
        keys::operator_receipt(id, "request"),
        keys::app_launch(id, "request"),
        keys::side_questions(id),
        keys::visual_discovery(id, "pi", "account"),
        keys::contributions_scanned(id),
        format!("{}{id}", keys::LEGACY_CONTRIBUTIONS_SCANNED),
        keys::work_stamp(id),
        keys::session_edits(id),
        keys::in_flight(id),
        keys::composer_draft(id),
        keys::cache_ttl(id),
    ]
}

#[test]
fn deleting_a_session_removes_every_key_and_file_tree_it_owns() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("monocode.db")).unwrap();
    let doomed = store.create("codex", "/project").unwrap().id;
    let kept = store.create("codex", "/project").unwrap().id;
    assert_eq!(keys::OWNED.len(), every_session_key(doomed).len());
    for id in [doomed, kept] {
        for key in every_session_key(id) {
            store.save_setting(&key, "{}").unwrap();
        }
    }
    store.save_started_link(doomed, kept).unwrap();
    store.save_started_link(kept, doomed).unwrap();

    let persisted = store.persisted_session_id(doomed).unwrap();
    let composer = crate::follow_up::composer_messages_dir(dir.path(), doomed);
    let kept_composer = crate::follow_up::composer_messages_dir(dir.path(), kept);
    let thread = store.thread_dir(doomed).unwrap().unwrap();
    let checkpoints = crate::checkpoint::Store::new(dir.path().join("checkpoints"));
    let recordings = [
        checkpoints_dir(dir.path(), &doomed.to_string()),
        checkpoints_dir(dir.path(), &persisted),
    ];
    let kept_recording = checkpoints_dir(dir.path(), &kept.to_string());
    for folder in [&composer, &kept_composer, &thread, &kept_recording]
        .into_iter()
        .chain(&recordings)
    {
        std::fs::create_dir_all(folder.join("nested")).unwrap();
        std::fs::write(folder.join("nested/file"), "x").unwrap();
    }

    store.delete(doomed).unwrap().forget_in(&checkpoints);

    for key in every_session_key(doomed) {
        assert_eq!(store.setting(&key).unwrap(), None, "{key}");
    }
    for key in every_session_key(kept) {
        assert!(store.setting(&key).unwrap().is_some(), "{key}");
    }
    assert!(!store.started_links().unwrap().contains_key(&doomed));
    assert_eq!(store.started_links().unwrap()[&kept], doomed);
    for folder in [&composer, &thread].into_iter().chain(&recordings) {
        assert!(!folder.exists(), "{}", folder.display());
    }
    assert!(kept_composer.exists() && kept_recording.exists());
    assert!(store.session(doomed).unwrap().is_none());
}

fn checkpoints_dir(root: &Path, name: &str) -> PathBuf {
    root.join("checkpoints").join(name)
}

#[test]
fn a_session_another_process_created_resolves_from_its_handle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let other = Connection::open(&path).unwrap();
    other
        .execute(
            "INSERT INTO sessions(id,cwd,harness,model,model_settings,runtime_mode,title,blocks_json,
             created_at,updated_at,has_user_message) VALUES('later-uuid','/project','codex','codex:m','{}',
             'auto-accept-edits','Later','[]',1,2,1)",
            [],
        )
        .unwrap();
    let id = handle("later-uuid");
    assert_eq!(store.persisted_session_id(id).unwrap(), "later-uuid");
    assert_eq!(store.resolve_session_id("later-uuid").unwrap(), id);
    assert_eq!(store.session(id).unwrap().unwrap().title, "Later");
}

#[test]
fn a_session_another_process_deleted_no_longer_resolves_by_its_desktop_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let id = store.create("codex", "/project").unwrap().id;
    let original = store.persisted_session_id(id).unwrap();
    assert_eq!(store.resolve_existing_session_id(&original), Some(id));
    Connection::open(&path)
        .unwrap()
        .execute("DELETE FROM sessions WHERE id=?1", [&original])
        .unwrap();
    assert_eq!(store.resolve_existing_session_id(&original), None);
}

#[test]
fn sidecar_values_are_read_from_the_file_so_processes_do_not_overwrite_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let one = Store::open(&path).unwrap();
    let two = Store::open(&path).unwrap();
    one.save_setting("key", "first").unwrap();
    assert_eq!(two.setting("key").unwrap().as_deref(), Some("first"));
    two.save_setting("key", "second").unwrap();
    // The value one last saw is not what the file holds, so saving it again
    // must not be skipped as unchanged.
    one.save_setting("key", "first").unwrap();
    assert_eq!(two.setting("key").unwrap().as_deref(), Some("first"));

    one.update_setting("map", |old| {
        assert_eq!(old, None);
        Ok("one".into())
    })
    .unwrap();
    two.update_setting("map", |old| Ok(format!("{}+two", old.unwrap())))
        .unwrap();
    assert_eq!(one.setting("map").unwrap().as_deref(), Some("one+two"));
}

#[test]
fn title_search_skips_archived_and_empty_sessions() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (live, _) = saved(&store, json!([{"id":"u","role":"user","text":"Hello"}]));
    store.title(live, "Quartz notes").unwrap();
    let archived = store.create("codex", "/project").unwrap().id;
    store
        .store_blocks(archived, &[json!({"id":"u","role":"user","text":"Hello"})])
        .unwrap();
    store.title(archived, "Quartz archive").unwrap();
    store.set_archived(archived, true).unwrap();
    let empty = store.create("codex", "/project").unwrap().id;
    store.title(empty, "Quartz empty").unwrap();
    let (hits, _) = store.search_sessions("quartz", Default::default()).unwrap();
    let titles: Vec<_> = hits.iter().map(|hit| hit.title.as_str()).collect();
    assert_eq!(titles, ["Quartz notes"]);
}

#[test]
fn a_new_session_card_names_the_session_by_its_desktop_id() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (host, _) = saved(&store, json!([]));
    let (child, child_original) = {
        let session = store.create("codex", "/project").unwrap();
        let original = store.persisted_session_id(session.id).unwrap();
        (session.id, original)
    };
    let mut transcript = crate::transcript::Transcript::default();
    transcript.begin(Role::MonoCard);
    transcript.append(
        &json!({"id":"card","type":"session","sessionId":child,"note":"Review"}).to_string(),
    );
    store.write_rows(host, 0, &transcript.rows).unwrap();
    let blocks = store.session_blocks(host).unwrap();
    assert_eq!(blocks[0]["monoCard"]["sessionId"], json!(child_original));
    assert!(blocks[0]["monoCard"].get("id").is_none());
    let rows = store.load(host).unwrap().rows;
    let card: Value = parse(&rows[0].text).unwrap();
    assert_eq!(card["sessionId"], json!(child));
}

#[test]
fn a_failed_write_leaves_the_revision_and_queue_caches_as_they_were() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, _) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    store.load(id).unwrap();
    let result: Result<(), String> = store.transaction(|| {
        store.store_blocks(id, &[json!({"id":"u","role":"user","text":"Changed"})])?;
        Err("later statement failed".into())
    });
    assert!(result.is_err());
    let blocks = store.current_blocks(id).unwrap();
    assert_eq!(blocks[0]["text"], "Original");
    store
        .store_blocks(id, &[json!({"id":"u","role":"user","text":"Next"})])
        .unwrap();
    assert_eq!(store.current_blocks(id).unwrap()[0]["text"], "Next");
}

#[test]
fn one_session_lookup_matches_the_listing_for_local_hidden_and_missing_sessions() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, _) = saved(&store, json!([{"id":"u","role":"user","text":"Hello"}]));
    let listed = store.sessions().unwrap().into_iter().find(|s| s.id == id);
    let one = store.session(id).unwrap().unwrap();
    let listed = listed.unwrap();
    assert_eq!(
        (
            one.id,
            one.title,
            one.provider,
            one.has_messages,
            one.updated_at
        ),
        (
            listed.id,
            listed.title,
            listed.provider,
            listed.has_messages,
            listed.updated_at
        )
    );
    assert!(store.session(handle("no-such-session")).unwrap().is_none());
    assert!(store.session(-5).unwrap().is_none());
    let (inbox, source) = {
        let created = store.create("codex", "/project").unwrap();
        (created.id, store.persisted_session_id(created.id).unwrap())
    };
    store
        .conn
        .execute(
            "UPDATE sessions SET inbox_ask='question' WHERE id=?1",
            [&source],
        )
        .unwrap();
    assert!(store.sessions().unwrap().iter().all(|s| s.id != inbox));
    assert!(store.session(inbox).unwrap().is_none());
}

#[test]
fn delivered_messages_are_found_anywhere_in_the_history_with_one_lookup() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, _) = saved(
        &store,
        json!([
            {"id":"a","role":"user","text":"One","appRequestId":"first"},
            {"id":"b","role":"assistant","text":"Reply"},
            {"id":"c","role":"user","text":"Two","appRequestId":"second"},
        ]),
    );
    let found = store
        .delivered_messages(id, &["first", "second", "third"])
        .unwrap();
    assert_eq!(found, ["first".to_string(), "second".to_string()].into());
    assert!(store.delivered_messages(id, &[]).unwrap().is_empty());
    assert!(store.delivered_messages(-4, &["first"]).unwrap().is_empty());

    let indexed = Store::open(Path::new(":memory:")).unwrap();
    desktop_contract::tests::create_mono_tables(&indexed.conn);
    let (id, source) = saved(&indexed, json!([]));
    indexed
        .conn
        .execute(
            "INSERT INTO mono_transcripts(session_id) VALUES(?1)",
            [&source],
        )
        .unwrap();
    indexed
        .store_blocks(
            id,
            &[json!({"id":"a","role":"user","text":"One","appRequestId":"old"})],
        )
        .unwrap();
    assert_eq!(
        indexed.delivered_messages(id, &["old", "new"]).unwrap(),
        ["old".to_string()].into()
    );
}

#[test]
fn delivery_receipt_is_saved_with_the_user_message() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("monocode.db");
    let db = Store::open(&path).unwrap();
    let session = db.create("codex", "/project").unwrap();
    let row = crate::transcript::Row {
        role: Role::User,
        text: "hello".into(),
        first: true,
        sent_at: None,
        action: None,
    };
    db.deliver_follow_up(session.id, 0, std::slice::from_ref(&row), "message-1")
        .unwrap();
    drop(db);
    let db = Store::open(&path).unwrap();
    assert_eq!(db.load(session.id).unwrap().rows, vec![row]);
    assert_eq!(
        db.delivered_messages(session.id, &["message-1"]).unwrap(),
        ["message-1".to_string()].into()
    );
}

#[test]
fn clearing_a_queued_message_field_is_saved_and_steer_and_send_time_return() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let (id, _) = saved(&store, json!([]));
    let mut state = store.follow_ups(id).unwrap();
    state.messages.push(crate::follow_up::Message {
        id: "queued".into(),
        text: "Next".into(),
        error: Some("Could not send".into()),
        mode: Some("queue".into()),
        steer: true,
        sent_at: Some(42),
        ..Default::default()
    });
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    let read = store.follow_ups(id).unwrap().messages.remove(0);
    assert_eq!(read.error.as_deref(), Some("Could not send"));
    assert_eq!(read.mode.as_deref(), Some("queue"));
    assert!(read.steer);
    assert_eq!(read.sent_at, Some(42));

    state.messages[0].error = None;
    state.messages[0].mode = None;
    state.messages[0].steer = false;
    state.messages[0].sent_at = None;
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    drop(store);
    let read = Store::open(&path)
        .unwrap()
        .follow_ups(id)
        .unwrap()
        .messages
        .remove(0);
    assert_eq!(read.error, None);
    assert_eq!(read.mode, None);
    assert!(!read.steer);
    assert_eq!(read.sent_at, None);
}

#[test]
fn queued_attachment_copies_go_when_their_message_does() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("monocode.db")).unwrap();
    let (id, _) = saved(&store, json!([]));
    let original = dir.path().join("design.txt");
    std::fs::write(&original, "content").unwrap();
    let mut state = store.follow_ups(id).unwrap();
    state.messages.push(crate::follow_up::Message {
        id: "queued".into(),
        text: "See file".into(),
        attachments: vec![original],
        ..Default::default()
    });
    state.retain_attachments(id, store.data_dir()).unwrap();
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    let copy = state.messages[0].attachments[0].clone();
    assert!(copy.exists());
    state.messages.clear();
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    assert!(!copy.exists());
    assert!(!crate::follow_up::composer_messages_dir(dir.path(), id).exists());
}

#[test]
fn remote_sessions_answer_local_column_accessors_without_errors() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let project = store
        .remember_remote_project("env", &json!({"id":"project","cwd":"/host/repo"}))
        .unwrap();
    let remote = store.create("codex", &project.key).unwrap();
    assert!(remote.id < 0);
    assert_eq!(store.context_usage(remote.id).unwrap(), None);
    store.provider_id(remote.id, "thread").unwrap();
    store.reset_provider_id(remote.id).unwrap();
    store.reset_provider_id_if(remote.id, None).unwrap();
    store
        .save_context_usage(
            remote.id,
            &crate::context::Usage {
                used: 5,
                window: None,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!store
        .replace_title(remote.id, "Other title", "New")
        .unwrap());
    assert!(store
        .replace_title(remote.id, &remote.title, "Renamed")
        .unwrap());
    assert_eq!(store.session(remote.id).unwrap().unwrap().title, "Renamed");
}

#[test]
fn a_save_counts_internal_and_draft_user_blocks_for_the_sidebar_flag() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, json!([]));
    let flag = |store: &Store| -> bool {
        store
            .conn
            .query_row(
                "SELECT has_user_message FROM sessions WHERE id=?1",
                [&source],
                |r| r.get(0),
            )
            .unwrap()
    };
    store.store_blocks(id, &[]).unwrap();
    assert!(!flag(&store));
    let internal = json!({"id":"i","role":"user","internal":true,"text":"Context"});
    store
        .store_blocks(id, std::slice::from_ref(&internal))
        .unwrap();
    assert!(flag(&store));
    store
        .store_blocks(
            id,
            &[json!({"id":"d","role":"user","draft":true,"text":"Draft"})],
        )
        .unwrap();
    assert!(flag(&store));
}

#[test]
fn streaming_tail_flush_skips_prefix_reparse_and_remerge() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap().id;
    let mut t = Transcript::default();
    for i in 0..80 {
        t.begin(Role::User);
        t.append(&format!("Prompt {i}"));
        t.begin(Role::Assistant);
        t.append(&format!("Answer {i}"));
    }
    store.write_rows(session, 0, &t.rows).unwrap();
    let tail = t.begin(Role::Assistant);
    t.append("Streaming token 1");
    store.shared.full_block_parses.set(0);
    store.shared.merged_blocks_count.set(0);
    store.write_rows(session, tail, &t.rows[tail..]).unwrap();
    assert_eq!(store.shared.full_block_parses.get(), 0);
    assert_eq!(store.shared.merged_blocks_count.get(), 0);

    t.append(" token 2");
    store.shared.full_block_parses.set(0);
    store.shared.merged_blocks_count.set(0);
    store.shared.blob_reads.set(0);
    store.shared.session_updates.set(0);
    store.write_rows(session, tail, &t.rows[tail..]).unwrap();
    assert_eq!(store.shared.full_block_parses.get(), 0);
    assert_eq!(store.shared.merged_blocks_count.get(), 1);
    assert_eq!(
        store.shared.blob_reads.get(),
        0,
        "unchanged DB skips re-reading blocks_json"
    );
    assert_eq!(
        store.shared.session_updates.get(),
        1,
        "blob + metadata + updated_at coalesce into one UPDATE"
    );
    // A no-op flush with identical tail rows skips rewriting blocks_json completely.
    store.shared.blob_reads.set(0);
    store.shared.session_updates.set(0);
    store.write_rows(session, tail, &t.rows[tail..]).unwrap();
    assert_eq!(store.shared.blob_reads.get(), 0);
    assert_eq!(store.shared.session_updates.get(), 0);
    assert_eq!(store.load(session).unwrap().rows, t.rows);
}

#[test]
fn interleaved_busy_regular_sessions_stay_zero_read_and_single_update() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let mut sessions = Vec::new();
    for s in 0..3 {
        let id = store.create("claude", "/project").unwrap().id;
        let mut t = Transcript::default();
        t.begin(Role::User);
        t.append(&format!("Prompt {s}"));
        t.begin(Role::Assistant);
        t.append("Start");
        store.write_rows(id, 0, &t.rows).unwrap();
        sessions.push((id, t));
    }
    // Warm each session's cache entry after all creations have run.
    for (id, t) in &mut sessions {
        let tail = t.rows.len() - 1;
        t.append(" warm");
        store.write_rows(*id, tail, &t.rows[tail..]).unwrap();
    }
    store.shared.full_block_parses.set(0);
    store.shared.blob_reads.set(0);
    store.shared.session_updates.set(0);
    for round in 0..4 {
        for (id, t) in &mut sessions {
            let tail = t.rows.len() - 1;
            t.append(&format!(" chunk-{round}"));
            store.write_rows(*id, tail, &t.rows[tail..]).unwrap();
        }
    }
    assert_eq!(store.shared.full_block_parses.get(), 0);
    assert_eq!(store.shared.blob_reads.get(), 0);
    assert_eq!(store.shared.session_updates.get(), 12);

    // An external connection edit still triggers conflict detection immediately.
    let (id, t) = &sessions[0];
    let original = store.persisted_session_id(*id).unwrap();
    let other = Connection::open(&path).unwrap();
    other
        .execute(
            "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
            params![
                original,
                r#"[{"id":"ext","role":"user","text":"External"}]"#
            ],
        )
        .unwrap();
    let err = store.write_rows(*id, 0, &t.rows).unwrap_err();
    assert!(err.contains("changed in another window"), "{err}");
}

#[test]
fn block_cache_keeps_encoded_histories_within_a_byte_budget() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let big = "x".repeat(MAX_BLOCK_CACHE_BYTES / 3);
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let id = store.create("codex", "/project").unwrap().id;
        let mut t = Transcript::default();
        t.begin(Role::User);
        t.append("Prompt");
        t.begin(Role::Assistant);
        t.append(&big);
        store.write_rows(id, 0, &t.rows).unwrap();
        sessions.push((id, t));
    }
    {
        let cache = store.shared.block_cache.borrow();
        assert_eq!(cache.order, [sessions[1].0, sessions[2].0]);
        assert!(cache.bytes <= MAX_BLOCK_CACHE_BYTES);
        let newest = &cache.entries[&sessions[2].0];
        let original = store.persisted_session_id(sessions[2].0).unwrap();
        let raw: String = store
            .conn
            .query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [original],
                |r| r.get(0),
            )
            .unwrap();
        // One encoded copy of the history, without a parsed tree beside it.
        assert!(newest.stored_as(&raw));
        assert!(newest.bytes() < raw.len());
    }

    // An evicted history still takes a streamed write, from a full read.
    let (id, mut t) = sessions.swap_remove(0);
    let tail = t.begin(Role::Assistant);
    t.append("More");
    store.shared.full_block_parses.set(0);
    store.write_rows(id, tail, &t.rows[tail..]).unwrap();
    assert_eq!(store.shared.full_block_parses.get(), 1);
    assert_eq!(store.load(id).unwrap().rows, t.rows);
    let cache = store.shared.block_cache.borrow();
    assert_eq!(cache.order.last(), Some(&id));
    assert!(cache.order.len() == 1 || cache.bytes <= MAX_BLOCK_CACHE_BYTES);
}

#[test]
fn block_cache_skips_a_history_stored_in_another_format() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let id = store.create("codex", "/project").unwrap().id;
    let original = store.persisted_session_id(id).unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
            params![original, r#"[ {"id":"u","role":"user","text":"Prompt"} ]"#],
        )
        .unwrap();
    let mut t = store.load(id).unwrap();
    assert!(store.shared.block_cache.borrow().entries.is_empty());
    let tail = t.begin(Role::Assistant);
    t.append("Answer");
    store.write_rows(id, tail, &t.rows[tail..]).unwrap();
    assert_eq!(store.load(id).unwrap().rows, t.rows);
    assert!(store.shared.block_cache.borrow().entries.contains_key(&id));
}

#[test]
fn read_only_stores_do_not_keep_parsed_histories() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.db");
    let writer = Store::open(&path).unwrap();
    let session = writer.create("codex", "/project").unwrap().id;
    let mut t = Transcript::default();
    t.begin(Role::User);
    t.append("Prompt");
    t.begin(Role::Assistant);
    t.append("Answer");
    writer.write_rows(session, 0, &t.rows).unwrap();
    assert_eq!(writer.load(session).unwrap().rows, t.rows);
    assert_eq!(writer.shared.block_cache.borrow().entries.len(), 1);

    let reader = Store::open_read_only(&path).unwrap();
    assert_eq!(reader.load(session).unwrap().rows, t.rows);
    assert_eq!(
        reader
            .open_conversation(session, false)
            .unwrap()
            .transcript
            .rows,
        t.rows
    );
    assert!(reader.shared.block_cache.borrow().entries.is_empty());
}

#[test]
fn open_conversation_parses_history_once_and_matches_individual_reads() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap().id;
    let mut t = Transcript::default();
    t.begin_prompt(Role::User, Some(100), "/mono run");
    t.begin(Role::Assistant);
    t.append("Done");
    store.write_rows(session, 0, &t.rows).unwrap();
    store
        .save_follow_ups(
            session,
            &crate::follow_up::State {
                revision: 1,
                messages: vec![crate::follow_up::Message {
                    id: "q1".into(),
                    text: "Next".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();
    store.shared.full_block_parses.set(0);
    let opened = store.open_conversation(session, true).unwrap();
    assert_eq!(store.shared.full_block_parses.get(), 1);
    assert_eq!(opened.transcript.rows, t.rows);
    assert!(opened.settings.unwrap().operator_enabled);
    assert_eq!(opened.follow_ups.messages.len(), 1);

    store.shared.full_block_parses.set(0);
    let follow_ups = store.follow_ups(session).unwrap();
    assert_eq!(store.shared.full_block_parses.get(), 1);
    assert_eq!(follow_ups.messages.len(), 1);
}

#[test]
fn open_conversation_keeps_history_when_agent_settings_are_malformed() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap().id;
    let mut t = Transcript::default();
    t.begin(Role::User);
    t.append("Hello");
    store.write_rows(session, 0, &t.rows).unwrap();
    store
        .save_setting(&keys::agent(session), r#"{"revision":"not a number"}"#)
        .unwrap();
    assert!(store.agent_settings(session).is_err());

    let opened = store.open_conversation(session, true).unwrap();
    assert_eq!(opened.transcript.rows, t.rows);
    assert!(opened.settings.is_none());
}

fn edit_tool_row(path: &str) -> Row {
    let mut call = crate::tool::ToolCall::new("edit", "Edit");
    call.state = crate::tool::ToolState::Completed;
    call.input = json!({ "file_path": path }).to_string();
    Row {
        role: Role::Tool,
        text: serde_json::to_string(&call).unwrap(),
        first: true,
        sent_at: None,
        action: None,
    }
}

fn create_indexed_session_with_edits(
    store: &Store,
    old_edit: &str,
    new_edit: &str,
) -> (i64, String) {
    desktop_contract::tests::create_mono_tables(&store.conn);
    let id = store.create("codex", "/project").unwrap().id;
    let mut transcript = Transcript::default();
    transcript.rows.push(edit_tool_row(old_edit));
    for turn in 0..25 {
        transcript.begin_prompt(Role::User, Some(turn), "question");
        transcript.begin(Role::Assistant);
        transcript.append("answer");
    }
    transcript.rows.push(edit_tool_row(new_edit));
    store.write_rows(id, 0, &transcript.rows).unwrap();
    let mut blocks = store.session_blocks(id).unwrap();
    for block in blocks.iter_mut().filter(|block| block["role"] == "user") {
        block["startedAt"] = block["sentAt"].clone();
    }
    let original = store.persisted_session_id(id).unwrap();
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
        .unwrap();
    store.store_blocks(id, &blocks).unwrap();
    (id, original)
}

#[test]
fn open_conversation_recovers_session_edits_when_sidecar_is_malformed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let (id, _) = create_indexed_session_with_edits(&store, "/project/old.rs", "/project/new.rs");
    store
        .save_setting(&keys::session_edits(id), "{not valid json")
        .unwrap();
    assert!(store.session_edits(id).is_err());
    drop(store);

    let store = Store::open(&path).unwrap();
    let opened = store.open_conversation(id, true).unwrap();
    assert!(opened.before.is_some());
    assert!(!opened.transcript.rows.is_empty());
    assert_eq!(opened.edits, ["/project/new.rs", "/project/old.rs"]);
    assert_eq!(
        store.session_edits(id).unwrap(),
        Some(vec![
            "/project/new.rs".to_owned(),
            "/project/old.rs".to_owned()
        ])
    );
}

#[test]
fn read_only_open_conversation_includes_edits_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let writer = Store::open(&path).unwrap();
    let blob = writer.create("codex", "/project").unwrap().id;
    let mut t = Transcript::default();
    t.begin(Role::User);
    t.append("Edit file");
    t.rows.push(edit_tool_row("/project/file.rs"));
    writer.write_rows(blob, 0, &t.rows).unwrap();
    let expected_blob_rows = writer.load(blob).unwrap().rows;
    let (indexed, _) =
        create_indexed_session_with_edits(&writer, "/project/old.rs", "/project/new.rs");
    assert_eq!(writer.session_edits(blob).unwrap(), None);
    assert_eq!(writer.session_edits(indexed).unwrap(), None);
    drop(writer);

    let reader = Store::open_read_only(&path).unwrap();
    let opened_blob = reader.open_conversation(blob, true).unwrap();
    assert_eq!(opened_blob.transcript.rows, expected_blob_rows);
    assert_eq!(opened_blob.edits, ["/project/file.rs"]);
    assert_eq!(reader.session_edits(blob).unwrap(), None);

    let opened_indexed = reader.open_conversation(indexed, true).unwrap();
    assert!(opened_indexed.before.is_some());
    assert_eq!(opened_indexed.edits, ["/project/new.rs", "/project/old.rs"]);
    assert_eq!(reader.session_edits(indexed).unwrap(), None);
    assert!(reader
        .add_session_edits(blob, &["/project/file.rs".into()])
        .is_err());
}

#[test]
fn open_conversation_handles_edit_backfill_and_older_page_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let (id, original) =
        create_indexed_session_with_edits(&store, "/project/old.rs", "/project/new.rs");
    drop(store);

    let store = Store::open(&path).unwrap();
    store
        .shared
        .sidecar
        .execute_batch(
            "CREATE TRIGGER block_session_edits BEFORE INSERT ON settings
             WHEN NEW.key LIKE 'session-edits:%'
             BEGIN SELECT RAISE(ABORT, 'sidecar full'); END;",
        )
        .unwrap();
    let opened = store.open_conversation(id, true).unwrap();
    assert!(opened.before.is_some());
    assert_eq!(opened.edits, ["/project/new.rs", "/project/old.rs"]);
    assert_eq!(store.session_edits(id).unwrap(), None);

    store
        .conn
        .execute(
            "UPDATE mono_blocks SET block_json='{' WHERE session_id=?1 AND seq=1",
            [&original],
        )
        .unwrap();
    assert!(store
        .restored_session_edits(id, &opened.transcript.rows)
        .is_err());
    let fallback = store.open_conversation(id, true).unwrap();
    assert_eq!(fallback.transcript.rows, opened.transcript.rows);
    assert_eq!(fallback.edits, ["/project/new.rs"]);
}

#[test]
fn search_reader_skips_sidecar_and_search_skips_non_matching_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open(&path).unwrap();
    let hit = store.create("codex", "/project").unwrap().id;
    let miss_blob = store.create("codex", "/project").unwrap().id;
    let miss_mono = store.create("codex", "/project").unwrap().id;
    desktop_contract::tests::create_mono_tables(&store.conn);
    let original_mono = store.persisted_session_id(miss_mono).unwrap();
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original_mono])
        .unwrap();

    let mut t = Transcript::default();
    t.begin(Role::User);
    t.append("needle in blob");
    store.write_rows(hit, 0, &t.rows).unwrap();
    let mut t_miss = Transcript::default();
    t_miss.begin(Role::User);
    t_miss.append("unrelated conversation");
    store.write_rows(miss_blob, 0, &t_miss.rows).unwrap();
    store.write_rows(miss_mono, 0, &t_miss.rows).unwrap();

    let reader = store.search_reader().unwrap().unwrap();
    assert_eq!(reader.shared.sidecar_opens.get(), 0);
    reader.shared.search_projected_sessions.set(0);
    let (hits, _) = reader
        .search_sessions("needle", Default::default())
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(reader.shared.search_projected_sessions.get(), 1);
}

#[test]
fn detach_worktree_decodes_settings_only_for_matching_sessions() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let matched = store.create("codex", "/repo").unwrap().id;
    store
        .save_agent_settings(
            matched,
            &Settings {
                worktree_cwd: Some("/repo-wt/feat".into()),
                ..Default::default()
            },
        )
        .unwrap();
    for ix in 0..5 {
        let other = store.create("codex", &format!("/other-{ix}")).unwrap().id;
        store
            .save_setting(&keys::agent(other), "{not valid json")
            .unwrap();
    }
    store.shared.detach_agent_decodes.set(0);
    let detached = store.detach_worktree("/repo-wt/feat", "/repo").unwrap();
    assert_eq!(detached.len(), 1);
    assert_eq!(detached[0].0.id, matched);
    // 1 decode in read_agent + 1 inside save_agent, never for the 5 unrelated sessions.
    assert_eq!(store.shared.detach_agent_decodes.get(), 2);
}

#[test]
fn context_owner_matches_and_session_queries_skip_hidden_launches() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let s = store.create("codex", "/repo-a").unwrap().id;
    let original = store.persisted_session_id(s).unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET sidebar_hidden=1 WHERE id=?1",
            [&original],
        )
        .unwrap();
    assert!(store
        .context_owner_matches(s, "codex", crate::accounts::DEFAULT)
        .unwrap());
    assert!(!store
        .context_owner_matches(s, "claude", crate::accounts::DEFAULT)
        .unwrap());
    // A launch whose caller is not listed shows nowhere, so it holds nothing.
    assert!(!store.has_session_in_path("/repo-a").unwrap());
    let item = crate::session_groups::parse_github_work_item("https://github.com/acme/app/pull/42")
        .unwrap();
    store.set_work_item(s, Some(&item)).unwrap();
    assert!(store.linked_sessions().unwrap().is_empty());

    let shown = store.create("codex", "/repo-b").unwrap().id;
    store
        .conn
        .execute(
            "UPDATE sessions SET has_user_message=1 WHERE id=?1",
            [store.persisted_session_id(shown).unwrap()],
        )
        .unwrap();
    assert!(store.has_session_in_path("/repo-b").unwrap());
    assert!(!store.has_session_in_path("/repo-c").unwrap());
    store.set_work_item(shown, Some(&item)).unwrap();
    let linked = store.linked_sessions().unwrap();
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].0, shown);
}

#[test]
fn block_cache_merges_continuation_chunks_and_zero_row_drafts_identically() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap().id;
    let mut t = Transcript::default();
    t.begin(Role::User);
    t.append("Prompt");
    t.begin(Role::Assistant);
    t.append("first chunk");
    store.write_rows(session, 0, &t.rows).unwrap();

    // Append a continuation chunk (first = false) starting at the previous block's end.
    let cont_at = t.rows.len();
    t.rows.push(Row {
        role: Role::Assistant,
        text: " second chunk".into(),
        first: false,
        sent_at: None,
        action: None,
    });
    store
        .write_rows(session, cont_at, &t.rows[cont_at..])
        .unwrap();
    let reloaded = store.load(session).unwrap().rows;
    assert_eq!(reloaded.len(), 2);
    assert_eq!(reloaded[1].text, "first chunk second chunk");

    // A zero-row draft block at the tail must not block merging into the user prompt.
    let s2 = store.create("codex", "/project").unwrap().id;
    let mut t2 = Transcript::default();
    t2.begin(Role::User);
    t2.append("Hello");
    store.write_rows(s2, 0, &t2.rows).unwrap();
    store
        .save_follow_ups(
            s2,
            &crate::follow_up::State {
                draft: Some(crate::follow_up::Message {
                    id: "d1".into(),
                    text: "draft".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let cont2 = t2.rows.len();
    t2.rows.push(Row {
        role: Role::User,
        text: " continued".into(),
        first: false,
        sent_at: None,
        action: None,
    });
    store.load(s2).unwrap();
    store.write_rows(s2, cont2, &t2.rows[cont2..]).unwrap();
    let reloaded2 = store.load(s2).unwrap().rows;
    assert_eq!(reloaded2.len(), 1);
    assert_eq!(reloaded2[0].text, "Hello continued");
}

#[test]
fn search_prefilter_finds_synthetic_tool_labels_and_indexed_native_input() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let blob = store.create("codex", "/project").unwrap().id;
    let mut t_blob = Transcript::default();
    t_blob.begin(Role::User);
    t_blob.append("check files");
    let glob = serde_json::to_string(&crate::tool::ToolCall {
        id: "call-1".into(),
        name: "Glob".into(),
        input: r#"{"pattern":"*.rs"}"#.into(),
        output: "".into(),
        state: crate::tool::ToolState::Completed,
        panel: None,
        display: None,
    })
    .unwrap();
    let tool_ix = t_blob.begin(Role::Tool);
    t_blob.rows[tool_ix].text = glob;
    store.write_rows(blob, 0, &t_blob.rows).unwrap();

    let (hits, _) = store.search_sessions("List", Default::default()).unwrap();
    assert_eq!(hits.len(), 1);

    desktop_contract::tests::create_mono_tables(&store.conn);
    let mono = store.create("codex", "/project").unwrap().id;
    let original = store.persisted_session_id(mono).unwrap();
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
        .unwrap();
    let user = json!({
        "id": "u1",
        "role": "user",
        "text": "check secret"
    });
    let block = json!({
        "id": "b1",
        "role": "tool",
        "text": "Read",
        "tool": {
            "callId": "c1",
            "nativeName": "Read",
            "nativeInput": "{\"file_path\":\"/secret/unique-flag-xyz.rs\"}",
            "title": "Read",
            "status": "completed",
            "kind": "read"
        }
    });
    store.store_blocks(mono, &[user, block]).unwrap();
    let (hits, _) = store
        .search_sessions("unique-flag-xyz", Default::default())
        .unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn read_cache_upsert_note_populates_when_uninitialized() {
    let cache = super::super::ReadCache::default();
    let note = crate::notes::Note {
        id: "n1".into(),
        slug: "runbook".into(),
        slug_pending: false,
        title: "Runbook".into(),
        body: "Step 1".into(),
        tags: vec![],
        source_session_id: None,
        source_cwd: None,
        created_at: 1,
        updated_at: 1,
    };
    cache.upsert_note(note);
    let applied = cache.apply_notes_to_turn("Use @note/runbook").unwrap();
    assert!(applied.contains("Step 1"));
}

#[test]
fn a_notes_list_read_before_a_save_does_not_overwrite_it() {
    let cache = super::super::ReadCache::default();
    let note = |id: &str, updated_at| crate::notes::Note {
        id: id.into(),
        slug: id.into(),
        slug_pending: false,
        title: id.into(),
        body: format!("body of {id}"),
        tags: vec![],
        source_session_id: None,
        source_cwd: None,
        created_at: 1,
        updated_at,
    };
    let revision = cache.notes_revision();
    cache.upsert_note(note("fresh", 5));
    cache.set_notes(vec![note("old", 1)], revision);
    let applied = cache.apply_notes_to_turn("@note/fresh @note/old").unwrap();
    assert!(applied.contains("body of fresh") && !applied.contains("body of old"));

    let revision = cache.notes_revision();
    cache.remove_note("fresh");
    cache.set_notes(vec![note("fresh", 5)], revision);
    assert!(!cache
        .apply_notes_to_turn("@note/fresh")
        .unwrap()
        .contains("body of fresh"));

    cache.set_notes(vec![note("old", 1)], cache.notes_revision());
    assert!(cache
        .apply_notes_to_turn("@note/old")
        .unwrap()
        .contains("body of old"));
}

#[test]
fn recording_names_cover_the_handle_and_the_persisted_id_of_every_session() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let kept = store.create("claude", "/tmp").unwrap().id;
    let deleted = store.create("claude", "/tmp").unwrap().id;
    let persisted = store.persisted_session_id(kept).unwrap();
    let _ = store.delete(deleted).unwrap();

    let names = store.recording_names().unwrap();

    assert!(names.contains(&kept.to_string()) && names.contains(&persisted));
    assert!(!names.contains(&deleted.to_string()));
}
