use super::*;
use crate::transcript::Role;
use habits::{Habit, Schedule};
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn identity_projects_order_and_hidden_sessions_survive_restart() {
    let temp = tempfile::tempdir().unwrap();
    let db = Store::open(&temp.path().join("native.sqlite")).unwrap();
    let mut roster = Roster::default();
    let a = roster
        .create(vec!["/one/app".into(), "/two/app".into()])
        .id
        .clone();
    let other = roster.create(vec!["/else".into()]).id.clone();
    let b = roster.create(vec!["/one/app".into()]).id.clone();
    assert!(roster.get(&a).unwrap().project(Some("app")).is_err());
    assert!(roster.get(&a).unwrap().project(Some("/outside")).is_err());
    assert!(roster.get(&a).unwrap().project(None).is_err());
    assert_eq!(roster.get(&b).unwrap().project(None).unwrap(), "/one/app");
    roster.reorder(&[b.clone(), a.clone()]);
    roster.hidden_sessions.push(17);
    roster.save(&db).unwrap();
    let saved = Roster::load(&db).unwrap();
    assert_eq!(
        saved.monos.iter().map(|m| &m.id).collect::<Vec<_>>(),
        vec![&b, &other, &a]
    );
    assert_eq!(saved.hidden_sessions, vec![17]);
    assert_ne!(saved.monos[0].mascot, saved.monos[1].mascot);
}
#[test]
fn memory_supersedes_uniquely_redacts_and_archives_before_prompt_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let id = "memory-test";
    let secret = "sk-1234567890abcdefghijklmnop";
    let entry = memory::entry(&format!("Use Rust. token={secret}"), "2026-10-19", None).unwrap();
    assert!(!entry.contains(secret));
    let first = memory::add("# User notes\n", &entry);
    assert_eq!(memory::add(&first, &entry), first);
    let new = memory::entry("Use GPUI", "2026-10-19", None).unwrap();
    let replaced = memory::replace(&first, "Use Rust", Some(&new), "2026-10-19").unwrap();
    assert!(replaced.contains("~~"));
    assert!(memory::replace(&replaced, "not present", None, "2026-10-19").is_err());
    let mut many = "# User notes\nDo not drop this user-written line.\n".to_string();
    for n in 0..205 {
        many.push_str(&memory::entry(&format!("fact number {n}"), "2026-10-18", None).unwrap());
        many.push('\n');
    }
    memory::edit(root, id, None, |_| Ok(many.clone())).unwrap();
    let file = memory::read(root, id, None).unwrap().text.unwrap();
    assert!(file.lines().count() <= 200);
    assert!(file.contains("Do not drop"));
    assert!(file.contains("fact number 204"));
    assert!(files::read(root, id, None, "memory/archive.md")
        .unwrap()
        .text
        .unwrap()
        .contains("fact number 0"));
    assert_eq!(
        memory::search(root, id, "fact number 204", None)
            .unwrap()
            .len(),
        1
    );
    assert!(memory::topic("../secret").is_err());
}
#[test]
fn a_replacement_that_overflows_memory_is_not_the_entry_archived() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let id = "memory-replace";
    let fact = |n: usize, len: usize| format!("fact {n:02} {}", "x".repeat(len));
    let mut full = String::new();
    for n in 0..47 {
        full.push_str(&memory::entry(&fact(n, 490), "2026-10-18", None).unwrap());
        full.push('\n');
    }
    assert!(full.len() <= memory::MAX_BYTES);
    memory::edit(root, id, None, |_| Ok(full.clone())).unwrap();
    let longer = memory::entry(&fact(0, 990), &memory::date(), None).unwrap();
    memory::edit(root, id, None, |old| {
        memory::replace(old, "fact 00 ", Some(&longer), &memory::date())
    })
    .unwrap();
    let file = memory::read(root, id, None).unwrap().text.unwrap();
    assert!(file.contains(&longer), "the new entry stays in MEMORY.md");
    let archive = files::read(root, id, None, "memory/archive.md")
        .unwrap()
        .text
        .unwrap();
    assert!(!archive.contains(&fact(0, 990)));
    assert!(archive.contains(&fact(1, 490)));
}
#[test]
fn habit_updates_retry_conflicts_without_losing_other_edits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let id = "habit-test";
    let now = 1_792_411_200_000;
    let a = Habit::new(
        "A".into(),
        "Report changes".into(),
        Schedule::default(),
        now,
    )
    .unwrap();
    let b = Habit::new("B".into(), "Check builds".into(), Schedule::default(), now).unwrap();
    let inject = AtomicBool::new(true);
    habits::update(root, id, |all| {
        if inject.swap(false, Ordering::SeqCst) {
            habits::update(root, id, |other| {
                other.push(b.clone());
                Ok(())
            })?;
        }
        all.push(a.clone());
        Ok(())
    })
    .unwrap();
    let all = habits::load(root, id).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, b.id);
    assert_eq!(all[1].id, a.id);
    let mut h = a;
    h.enabled = false;
    h.next_run_at = now;
    assert!(!h.due(now));
    h.run_requested = true;
    assert!(h.due(now));
    h.running_since = Some(now);
    assert!(!h.due(now));
    assert!(habits::report("`NOTHING_TO_REPORT`").is_none());
    assert!(habits::report("The build failed.\nNOTHING_TO_REPORT")
        .unwrap()
        .contains("build failed"));
}
#[test]
fn schedules_are_strictly_future_and_reject_invalid_fields() {
    let now = 1_792_411_200_000;
    for kind in ["hourly", "daily", "weekdays", "weekly"] {
        let s = Schedule {
            schedule_kind: kind.into(),
            ..Default::default()
        };
        let next = s.next(now).unwrap();
        assert!(next > now);
        assert!(next - now <= 8 * 86400000);
        assert!(s.next(next).unwrap() > next);
    }
    assert!(Schedule {
        time: "25:00".into(),
        ..Default::default()
    }
    .validate()
    .is_err());
    assert!(Schedule {
        minute: 60,
        ..Default::default()
    }
    .validate()
    .is_err());
    let s: Schedule = serde_json::from_str(r#"{"kind":"hourly","minute":15}"#).unwrap();
    assert_eq!(s.minute, 15);
}
#[test]
fn delivery_receipt_is_saved_with_the_user_message() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("native.sqlite");
    let db = Store::open(&path).unwrap();
    let session = db.create("codex", "/project").unwrap();
    let row = Row {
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
fn context_shows_how_to_delegate_without_running_help() {
    let mono = Mono {
        projects: vec!["/repo".into()],
        ..Default::default()
    };
    let files = files::AgentFiles {
        id: mono.id.clone(),
        dir: String::new(),
        soul: Some(DEFAULT_SOUL.into()),
        soul_hash: String::new(),
        memory: String::new(),
        memory_hash: String::new(),
        memory_path: String::new(),
        topics: Vec::new(),
    };
    let executable = std::path::Path::new("/Applications/Monocode.app/monocode");
    let start = r#"/Applications/Monocode.app/monocode app sessions.start --json '{"project":"<assigned path>","title":"<short title>","prompt":"<complete instructions>","notifyOnComplete":true}'"#;
    let rules = instructions(&mono, executable);
    assert!(rules.contains(start));
    assert!(rules.contains("## Be quick"));
    assert!(rules.contains("- /repo"));
    // Without system instructions, the rules ride along in the message.
    let inline = context(&mono, &files, executable, false);
    assert!(inline.contains(&rules));
    assert!(inline.contains("<soul>"));
    // With them, the message carries only what changes between turns.
    let system = context(&mono, &files, executable, true);
    assert!(!system.contains(start));
    assert!(system.contains("<soul>") && system.contains("<memory>"));
    assert!(system_instructions_supported(crate::provider::Kind::Claude));
    assert!(system_instructions_supported(crate::provider::Kind::Codex));
    assert!(!system_instructions_supported(crate::provider::Kind::Devin));
}

#[test]
fn a_resumed_codex_thread_gets_rules_it_has_not_seen_in_the_message() {
    use crate::provider::Kind;
    // A fresh thread takes them as developer instructions.
    assert!(rules_in_system(Kind::Codex, false, None, "new"));
    // Codex keeps a thread's first instructions, so a moved app CLI or
    // rules from before they lived there must come with the message.
    assert!(!rules_in_system(Kind::Codex, true, None, "new"));
    assert!(!rules_in_system(Kind::Codex, true, Some("old"), "new"));
    assert!(rules_in_system(Kind::Codex, true, Some("new"), "new"));
    // Claude's system prompt is sent with every process.
    assert!(rules_in_system(Kind::Claude, true, None, "new"));
    assert!(!rules_in_system(Kind::Devin, false, None, "new"));
}

#[test]
fn subsessions_fill_only_a_start_that_names_no_model() {
    let set = Subsessions {
        harness: Some("claude".into()),
        model: Some("opus".into()),
        effort: Some("high".into()),
    };
    let mut bare = serde_json::json!({"prompt": "x"});
    set.fill(&mut bare);
    assert_eq!(
        bare,
        serde_json::json!({"prompt": "x", "harness": "claude", "model": "opus", "effort": "high"})
    );
    for chosen in ["harness", "model", "modelSettings", "effort"] {
        let mut named = serde_json::json!({"prompt": "x", chosen: "codex"});
        let before = named.clone();
        set.fill(&mut named);
        assert_eq!(named, before, "{chosen} is the agent's own choice");
    }
    let effort_only = Subsessions {
        effort: Some("low".into()),
        ..Default::default()
    };
    let mut input = serde_json::json!({"prompt": "x"});
    effort_only.fill(&mut input);
    assert_eq!(input, serde_json::json!({"prompt": "x", "effort": "low"}));
}

#[test]
fn subsessions_normalize_away_when_everything_is_inherited() {
    assert_eq!(Subsessions::default().normalized(), None);
    let blank = Subsessions {
        harness: Some(" ".into()),
        ..Default::default()
    };
    assert_eq!(blank.normalized(), None);
    // A model without its provider can't be named.
    let orphan = Subsessions {
        model: Some("opus".into()),
        ..Default::default()
    };
    assert_eq!(orphan.normalized(), None);
}

#[test]
fn a_launch_origin_keeps_a_53_bit_session_id_and_reads_the_packed_form() {
    let shared_schema_session = (1_i64 << 52) + 12_345;
    let launch = |origin: Origin| Launch {
        session_id: 9,
        cwd: "/project".into(),
        title: "Review".into(),
        harness: "codex".into(),
        model: None,
        origin,
        notify_on_complete: true,
        completed: false,
        dismissed: false,
    };
    let origin = Origin {
        session: shared_schema_session,
        turn: 7,
    };
    let saved = serde_json::to_string(&launch(origin)).unwrap();
    let back: Launch = serde_json::from_str(&saved).unwrap();
    assert_eq!(back.origin, origin);
    assert!(back.awaits(shared_schema_session));
    assert!(
        !back.awaits(12_345),
        "the low bits alone are not the session"
    );

    let mut legacy: serde_json::Value = serde_json::from_str(&saved).unwrap();
    legacy.as_object_mut().unwrap().remove("origin");
    legacy["originTurn"] = ((3_u64 << 32) | 9).into();
    let migrated: Launch = serde_json::from_value(legacy).unwrap();
    assert_eq!(
        migrated.origin,
        Origin {
            session: 3,
            turn: 9
        }
    );

    let mut done = back;
    done.completed = true;
    assert!(!done.awaits(shared_schema_session));
}

fn written(id: &str, body: &str) -> Document {
    Document {
        id: id.into(),
        kind: "document".into(),
        title: "Plan".into(),
        summary: String::new(),
        body: body.into(),
        created_at: 1,
        updated_at: 2,
    }
}

#[test]
fn document_bodies_are_not_part_of_the_saved_roster() {
    let temp = tempfile::tempdir().unwrap();
    let db = Store::open(&temp.path().join("native.sqlite")).unwrap();
    let mut roster = Roster::default();
    let id = roster.create(vec!["/app".into()]).id.clone();
    let body = "x".repeat(200_000);
    let mono = roster.get_mut(&id).unwrap();
    mono.documents.push(written("plan", &body));
    roster.save(&db).unwrap();
    assert!(db.setting("mono-roster").unwrap().unwrap().len() < 10_000);
    let loaded = Roster::load(&db).unwrap();
    let document = &loaded.get(&id).unwrap().documents[0];
    assert_eq!((document.title.as_str(), document.updated_at), ("Plan", 2));
    assert!(document.body.is_empty());
}

#[test]
fn bodies_saved_in_the_roster_by_an_earlier_build_move_to_their_own_rows() {
    let temp = tempfile::tempdir().unwrap();
    let db = Store::open(&temp.path().join("native.sqlite")).unwrap();
    let mut roster = Roster::default();
    let id = roster.create(vec!["/app".into()]).id.clone();
    let mono = roster.get_mut(&id).unwrap();
    mono.documents.push(written("plan", "Step one"));
    let mut legacy = serde_json::to_value(&roster).unwrap();
    legacy["monos"][0]["documents"][0]["body"] = "Step one".into();
    db.save_setting("mono-roster", &legacy.to_string()).unwrap();
    let loaded = Roster::load(&db).unwrap();
    assert!(loaded.get(&id).unwrap().documents[0].body.is_empty());
    assert_eq!(
        db.mono_body(&id, "plan").unwrap().as_deref(),
        Some("Step one")
    );
    loaded.save(&db).unwrap();
    assert_eq!(
        db.mono_body(&id, "plan").unwrap().as_deref(),
        Some("Step one")
    );

    // An earlier build sharing the database edits the document again.
    legacy["monos"][0]["documents"][0]["body"] = "Step two".into();
    db.save_setting("mono-roster", &legacy.to_string()).unwrap();
    Roster::load(&db).unwrap();
    assert_eq!(
        db.mono_body(&id, "plan").unwrap().as_deref(),
        Some("Step two")
    );
}

#[test]
fn a_body_moves_to_its_row_even_when_the_desktop_also_lists_the_mono() {
    let temp = tempfile::tempdir().unwrap();
    let id = "desktop-mono";
    let preferences = crate::desktop_preferences::DesktopPreferences::from_values(&[(
        "monocode:mono-roster",
        serde_json::json!([{"id": id, "name": "Atlas"}]),
    )]);
    let db = Store::open_with_preferences(
        &temp.path().join("native.sqlite"),
        false,
        std::sync::Arc::new(preferences),
    )
    .unwrap();
    let legacy = serde_json::json!({"monos":[{"id":id,"documents":[{
        "id":"plan","kind":"document","title":"Plan","summary":"",
        "body":"Step one","createdAt":1,"updatedAt":2
    }]}],"hiddenSessions":[]});
    db.save_setting("mono-roster", &legacy.to_string()).unwrap();
    let loaded = Roster::load(&db).unwrap();
    assert_eq!(loaded.get(id).unwrap().name, "Atlas");
    assert_eq!(
        db.mono_body(id, "plan").unwrap().as_deref(),
        Some("Step one")
    );
}

/// The roster as builds from before document bodies had rows read it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct EarlierLaunch {
    session_id: i64,
    cwd: String,
    title: String,
    harness: String,
    model: Option<String>,
    origin_turn: u64,
    notify_on_complete: bool,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct EarlierDocument {
    id: String,
    kind: String,
    title: String,
    summary: String,
    body: String,
    created_at: u64,
    updated_at: u64,
}
#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct EarlierMono {
    launches: Vec<EarlierLaunch>,
    documents: Vec<EarlierDocument>,
}

#[test]
fn an_earlier_build_sharing_the_database_still_reads_the_roster() {
    let mut mono = Mono::default();
    mono.documents.push(written("plan", "Step one"));
    mono.launches.push(Launch {
        session_id: 9,
        cwd: "/project".into(),
        title: "Review".into(),
        harness: "codex".into(),
        model: None,
        origin: Origin {
            session: 3,
            turn: 9,
        },
        notify_on_complete: true,
        completed: false,
        dismissed: false,
    });
    let saved = serde_json::to_string(&mono).unwrap();
    let earlier: EarlierMono = serde_json::from_str(&saved).unwrap();
    assert_eq!(earlier.launches[0].origin_turn, (3 << 32) | 9);
    assert!(earlier.documents[0].body.is_empty());
    let back: Mono = serde_json::from_str(&saved).unwrap();
    assert_eq!(back.launches, mono.launches);
}

#[test]
fn refreshing_unchanged_work_reports_no_change_and_keeps_native_documents() {
    let mut mono = Mono::default();
    mono.documents.push(written("native", "kept"));
    let work = || (vec![written("from-chat", "")], Vec::new());
    let (documents, launches) = work();
    assert!(mono.apply_work(documents, launches).unwrap());
    let (documents, launches) = work();
    assert!(!mono.apply_work(documents, launches).unwrap());
    assert_eq!(
        mono.documents
            .iter()
            .map(|d| d.id.as_str())
            .collect::<Vec<_>>(),
        ["native", "from-chat"]
    );
    assert_eq!(mono.documents[0].body, "kept");
}
