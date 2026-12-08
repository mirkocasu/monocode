use super::panels::HabitField;
use super::*;
use crate::input;
use crate::shell::scratch_dir::ScratchDir;
use gpui::{AppContext, Entity};
use gpui::{TestAppContext, WindowHandle};
use monocode_core::mono::Launch;
use monocode_core::mono::habits::Habit;
use monocode_core::store::Store;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};
struct Setup {
    window: WindowHandle<Shell>,
    manager: Entity<Monos>,
    id: String,
    project: String,
    session: i64,
    root: PathBuf,
    store: Database,
}
/// The test folders, removed with the app: after the work a test leaves
/// pending has run on them.
#[derive(Default)]
struct Folders(Vec<ScratchDir>);
impl gpui::Global for Folders {}

#[gpui::test]
fn missing_document_uses_error_cards_without_moving_content(cx: &mut TestAppContext) {
    let s = setup(cx);
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    visual.refresh().unwrap();
    let body = visual.debug_bounds("main-pane-frame").unwrap();
    s.manager.update(visual, |m, cx| {
        m.roster.failed_reports.insert("failed-report".into());
        m.open_document("deleted-document", cx);
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert_eq!(
        s.manager
            .read_with(visual, |m, _| m.error.clone())
            .as_deref(),
        Some("Document unavailable. It may have been deleted.")
    );
    let error = visual.debug_bounds("mono-error").unwrap();
    let viewport = s
        .window
        .update(visual, |_, w, _| w.viewport_size())
        .unwrap();
    assert_eq!(error.top(), px(12.));
    assert_eq!(error.right(), viewport.width - px(12.));
    assert_eq!(error.size.width, px(360.));
    assert_eq!(visual.debug_bounds("main-pane-frame").unwrap(), body);

    let close = visual.debug_bounds("mono-error-close").unwrap();
    visual.simulate_click(close.center(), Default::default());
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(visual.debug_bounds("mono-error").is_none());
    s.manager.read_with(visual, |m, _| {
        assert!(m.error.is_none());
        assert!(m.roster.failed_reports.is_empty());
        assert!(
            m.surfaces.editor.section.is_some(),
            "dismissing an error keeps settings open"
        );
        assert_eq!(m.roster.active.as_deref(), Some(s.id.as_str()));
    });
}

#[gpui::test]
fn saved_desktop_mono_opens_in_actual_manager_without_replacing_its_conversation(
    cx: &mut TestAppContext,
) {
    let db = Store::open(std::path::Path::new(":memory:")).unwrap();
    let session = db.create("codex", "/saved-project").unwrap();
    let original = db.persisted_session_id(session.id).unwrap();
    let settings = Settings {
        model: Some("gpt-6.1-sol".into()),
        access: AccessMode::Auto,
        ..Default::default()
    };
    db.configure_agent(session.id, "codex", &settings).unwrap();
    let mut roster = Roster::default();
    roster.monos.push(Mono {
        id: "desktop-original-mono".into(),
        session_id: Some(session.id),
        name: "Big Boss".into(),
        mascot: "ghost".into(),
        color: 0xe25a9e,
        projects: vec!["/saved-project".into()],
        ..Default::default()
    });
    roster.save(&db).unwrap();
    let summaries = db.sessions().unwrap();
    let store = Database::new(db);
    let database = store.clone();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| {
                Shell::new(
                    database,
                    summaries,
                    "/saved-project".into(),
                    None,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
    });
    cx.run_until_parked();
    let manager = window
        .update(cx, |shell, _, _| shell.mono_manager())
        .unwrap();
    window
        .update(cx, |_, window, cx| {
            manager.update(cx, |m, cx| m.open("desktop-original-mono", window, cx));
        })
        .unwrap();
    cx.run_until_parked();
    cx.update(|cx| {
        manager.update(cx, |m, cx| {
            m.ensure_chat("desktop-original-mono", cx);
            let mono = m.current().unwrap();
            assert_eq!(mono.id, "desktop-original-mono");
            assert_eq!(mono.session_id, Some(session.id));
            assert_eq!(mono.name, "Big Boss");
            assert_eq!(mono.mascot, "ghost");
            let chat = m.roster.chats[&mono.id].read(cx);
            assert_eq!(chat.summary().id, session.id);
            assert_eq!(chat.summary().provider, "codex");
            assert_eq!(chat.settings().model.as_deref(), Some("gpt-6.1-sol"));
            assert_eq!(m.roster.chats.len(), 1);
        });
    });
    let db = locked(&store).unwrap();
    assert_eq!(db.sessions().unwrap().len(), 1);
    assert_eq!(db.persisted_session_id(session.id).unwrap(), original);
}

#[gpui::test]
fn settings_reset_restores_only_mono_soul_and_name(cx: &mut TestAppContext) {
    let s = setup(cx);
    mono::files::save(&s.root, &s.id, None, "SOUL.md", "# Custom soul", None).unwrap();
    mono::files::save(&s.root, &s.id, None, "MEMORY.md", "Keep this memory", None).unwrap();
    let before = cx.update(|cx| {
        s.manager.update(cx, |m, cx| {
            m.roster.get_mut(&s.id).unwrap().name = "Custom name".into();
            m.save(cx);
            m.roster.get(&s.id).unwrap().clone()
        })
    });
    cx.run_until_parked();
    let _reset = cx.update(|cx| s.manager.update(cx, |m, cx| m.reset_defaults(&s.id, cx)));
    cx.run_until_parked();
    let roster = Roster::load(&locked(&s.store).unwrap()).unwrap();
    let after = roster.get(&s.id).unwrap();
    assert!(after.name.is_empty());
    assert_eq!(after.session_id, before.session_id);
    assert_eq!(after.projects, before.projects);
    assert_eq!(after.habit_sessions, before.habit_sessions);
    let files = mono::files::load(&s.root, &s.id, None).unwrap();
    assert_eq!(files.soul.as_deref(), Some(mono::DEFAULT_SOUL));
    assert_eq!(files.memory, "Keep this memory");
}

#[gpui::test]
fn detail_pages_slide_over_the_overview_and_back_without_recreating_content(
    cx: &mut TestAppContext,
) {
    for kind in ["markdown", "html", "session"] {
        cx.update(|cx| cx.set_reduce_motion(true));
        let s = setup(cx);
        let session = s
            .window
            .update(cx, |shell, _, _| shell.workspace.active.unwrap())
            .unwrap();
        s.window
            .update(cx, |_, _, cx| {
                s.manager.update(cx, |m, cx| {
                    m.surfaces.editor.section = None;
                    m.surfaces.overview.tab = OverviewTab::Documents;
                    m.roster
                        .get_mut(&s.id)
                        .unwrap()
                        .documents
                        .push(mono::Document {
                            id: "slide-document".into(),
                            kind: kind.into(),
                            title: "Slide document".into(),
                            summary: String::new(),
                            body: String::new(),
                            created_at: 1,
                            updated_at: 1,
                        });
                    locked(&s.store)
                        .unwrap()
                        .save_mono_body(
                            &s.id,
                            "slide-document",
                            "# Document\n\nKeep this reader alive.",
                        )
                        .unwrap();
                    m.open_document("slide-document", cx);
                    cx.notify();
                });
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
        visual.run_until_parked();
        visual.update(|_, cx| cx.set_reduce_motion(false));
        let action = if kind == "session" {
            json!({"type":"session", "sessionId":session})
        } else {
            json!({"type":"document", "documentId":"slide-document"})
        };
        s.window
            .update(visual, |_, _, cx| {
                s.manager
                    .update(cx, |m, cx| m.card_action(&s.id, &action, cx))
            })
            .unwrap();
        visual.run_until_parked();
        let page: &'static str = Box::leak(
            format!(
                "mono-detail-page-{}",
                if kind == "session" {
                    format!("session:{session}")
                } else {
                    "document:slide-document".into()
                }
            )
            .into_boxed_str(),
        );
        let advance = |visual: &mut gpui::VisualTestContext, ms| {
            let details = s
                .manager
                .read_with(visual, |m, _| m.surfaces.overview.details.clone());
            details.update(visual, |d, cx| d.elapsed(Duration::from_millis(ms), cx));
            visual
                .update_window(s.window.into(), |_, w, cx| {
                    w.simulate_next_frame(cx);
                    w.draw(cx).clear(cx);
                })
                .unwrap();
        };
        advance(visual, 70);
        let stack = visual.debug_bounds("mono-detail-stack").unwrap();
        let incoming = visual.debug_bounds(page).unwrap();
        assert!(incoming.left() > stack.left() && incoming.left() < stack.right());
        assert_eq!(
            incoming.size, stack.size,
            "sliding pages keep their full layout size"
        );
        assert!(visual.debug_bounds("mono-detail-base").unwrap().left() < stack.left());
        advance(visual, 1000);
        assert_eq!(visual.debug_bounds(page).unwrap().left(), stack.left());
        let reader = s.manager.read_with(visual, |m, cx| match kind {
            "html" => m.surfaces.docs.html["slide-document"].view.entity_id(),
            "session" => m
                .owner
                .upgrade()
                .unwrap()
                .read(cx)
                .mono_session_entity(session)
                .unwrap()
                .entity_id(),
            _ => m.surfaces.docs.markdown["slide-document"].view.entity_id(),
        });
        assert_eq!(
            s.manager
                .read_with(visual, |m, cx| m.native_detail_content(cx)),
            kind == "html"
        );
        let back = visual.debug_bounds("mono-page-back").unwrap().center();
        visual.simulate_click(back, Default::default());
        visual.run_until_parked();
        advance(visual, 70);
        let outgoing = visual
            .debug_bounds(page)
            .expect("Back keeps the outgoing page mounted");
        assert!(outgoing.left() > stack.left() && outgoing.left() < stack.right());
        advance(visual, 1000);
        assert!(visual.debug_bounds(page).is_none());
        assert_eq!(
            visual.debug_bounds("mono-detail-base").unwrap().left(),
            stack.left()
        );
        assert!(
            !s.manager
                .read_with(visual, |m, cx| m.native_detail_content(cx))
        );

        visual.update(|_, cx| cx.set_reduce_motion(true));
        s.window
            .update(visual, |_, _, cx| {
                s.manager
                    .update(cx, |m, cx| m.card_action(&s.id, &action, cx))
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(visual.debug_bounds(page).unwrap().left(), stack.left());
        s.manager.read_with(visual, |m, cx| {
            let reopened = match kind {
                "html" => m.surfaces.docs.html["slide-document"].view.entity_id(),
                "session" => m
                    .owner
                    .upgrade()
                    .unwrap()
                    .read(cx)
                    .mono_session_entity(session)
                    .unwrap()
                    .entity_id(),
                _ => m.surfaces.docs.markdown["slide-document"].view.entity_id(),
            };
            assert_eq!(reader, reopened);
        });
        visual.update(|_, cx| cx.set_reduce_motion(false));
        s.window
            .update(visual, |_, w, cx| {
                s.manager.update(cx, |m, cx| {
                    m.close(cx);
                    m.open(&s.id, w, cx);
                });
            })
            .unwrap();
        visual.run_until_parked();
        assert!(
            visual.debug_bounds(page).is_none(),
            "returning to a Mono must not replay an old page's exit"
        );
        assert_eq!(
            visual.debug_bounds("mono-detail-base").unwrap().left(),
            stack.left()
        );
    }
}
fn setup(cx: &mut TestAppContext) -> Setup {
    let dir = ScratchDir::new("native-monos");
    let project = dir.to_string_lossy().to_string();
    let store = Database::new(Store::open(&dir.join("native.sqlite")).unwrap());
    cx.update(|cx| cx.default_global::<Folders>().0.push(dir));
    let db = store.clone();
    let cwd = project.clone();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| Shell::new(db, Vec::new(), cwd, None, window, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    let manager = window
        .update(cx, |shell, _, cx| {
            shell.workspace.right_panel_open = true;
            cx.notify();
            shell.mono_manager()
        })
        .unwrap();
    let handle: gpui::AnyWindowHandle = window.into();
    handle
        .update(cx, |_, w, cx| {
            manager.update(cx, |m, cx| m.create(vec![project.clone()], w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    let (id, session, root) = cx.update(|cx| {
        let m = manager.read(cx);
        let mono = m.current().unwrap();
        (mono.id.clone(), mono.session_id.unwrap(), m.root.clone())
    });
    Setup {
        window,
        manager,
        id,
        project,
        session,
        root,
        store,
    }
}

/// Runs reach no provider: no catalog probe, no turn, no inbox.
fn hold_runs(m: &mut Monos) {
    m.scheduler.run_hooks = scheduler::RunHooks {
        dispatch: |_, _, _| false,
        inbox: Some(|_, _| Box::pin(async { Vec::new() })),
    };
}
/// The Mono's chat as the store has it while the chat isn't loaded.
fn unload_chat(s: &Setup, provider: &str, settings: &Settings, cx: &mut TestAppContext) {
    let db = s.store.lock().unwrap();
    db.configure_agent(s.session, provider, settings).unwrap();
    drop(db);
    s.manager.update(cx, |m, _| {
        m.roster.remove_chat(&s.id);
    });
}

#[gpui::test]
fn heartbeat_runs_keep_the_monos_selected_permissions(cx: &mut TestAppContext) {
    for mode in [
        AccessMode::ReadOnly,
        AccessMode::Supervised,
        AccessMode::AutoAcceptEdits,
        AccessMode::Auto,
        AccessMode::FullAccess,
    ] {
        let s = setup(cx);
        s.manager.update(cx, |m, cx| {
            hold_runs(m);
            m.roster.chats[&s.id].update(cx, |chat, _| chat.settings_mut().access = mode);
            m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
        });
        cx.run_until_parked();
        s.manager.read_with(cx, |m, cx| {
            assert!(m.error.is_none(), "heartbeat failed: {:?}", m.error);
            let run = &m.scheduler.running[&m
                .scheduler
                .active_run
                .expect("heartbeat session was created")];
            assert_eq!(run.view.read(cx).settings().access, mode);
            assert!(
                !run.view.read(cx).is_busy(),
                "the fixture must not start a provider"
            );
        });
    }
}

#[gpui::test]
fn background_runs_and_child_launches_use_the_model_picked_after_a_switch(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.roster.chats[&s.id].update(cx, |chat, cx| {
            // A saved Claude chat: the stored settings and live model agree.
            chat.mono_config(Kind::Claude, Some("fable".into()), Default::default(), cx)
                .unwrap();
            chat.settings_mut().model = Some("fable".into());
            // Stop the run before triage swaps in a heartbeat model.
            chat.settings_mut().usage_limit = Some(Default::default());
            chat.mono_config(
                Kind::Codex,
                Some("gpt-6.2-astra".into()),
                Default::default(),
                cx,
            )
            .unwrap();
        });
        m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        assert!(m.error.is_none(), "run failed: {:?}", m.error);
        let run = &m.scheduler.running[&m.scheduler.active_run.expect("run session was created")];
        assert_eq!(
            run.view.read(cx).mono_model().as_deref(),
            Some("gpt-6.2-astra")
        );
    });

    let started = call(
        &s,
        "after-switch",
        "sessions.start",
        json!({"project":s.project,"prompt":"Follow up","draft":true}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    let child = started["sessionId"].as_i64().unwrap();
    s.window
        .update(cx, |shell, _, cx| {
            let view = shell.mono_session_entity(child).expect("child session");
            assert_eq!(view.read(cx).summary().provider, "codex");
            assert_eq!(view.read(cx).mono_model().as_deref(), Some("gpt-6.2-astra"));
        })
        .unwrap();
}

#[gpui::test]
fn runs_of_a_mono_whose_chat_is_not_loaded_use_its_stored_settings(cx: &mut TestAppContext) {
    let s = setup(cx);
    let stored = Settings {
        access: AccessMode::Supervised,
        model: Some("stored-model".into()),
        revision: 1_000,
        ..Default::default()
    };
    unload_chat(&s, "claude", &stored, cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        assert!(m.error.is_none(), "heartbeat failed: {:?}", m.error);
        let run = m.scheduler.running[&m.scheduler.active_run.unwrap()]
            .view
            .read(cx);
        assert_eq!(run.summary().provider, "claude");
        assert_eq!(run.settings().access, AccessMode::Supervised);
        assert_eq!(run.settings().model.as_deref(), Some("stored-model"));
    });
}

#[gpui::test]
fn a_heartbeat_picks_its_triage_model_from_the_seams_catalog(cx: &mut TestAppContext) {
    static DISPATCHED_WITH: Mutex<Option<(Option<String>, Option<String>)>> = Mutex::new(None);
    let haiku = monocode_core::catalog::Model {
        alias_target: None,
        id: "haiku".into(),
        name: "Haiku".into(),
        efforts: vec!["low".into()],
        default_effort: None,
        fast: false,
        thinking: false,
        default: false,
        tiers: vec![],
        controls: vec![],
    };
    let fake = Arc::new(crate::outside::fake::Fake {
        models: vec![haiku],
        ..Default::default()
    });
    let s = setup(cx);
    cx.update(|cx| crate::outside::install(fake.clone(), cx));
    let stored = Settings {
        model: Some("stored-model".into()),
        revision: 1_000,
        ..Default::default()
    };
    unload_chat(&s, "claude", &stored, cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.scheduler.run_hooks.dispatch = |view, _, _| {
            let settings = view.settings();
            *DISPATCHED_WITH.lock().unwrap() =
                Some((settings.model.clone(), settings.effort.clone()));
            false
        };
        m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
    });
    cx.run_until_parked();
    assert_eq!(
        *DISPATCHED_WITH.lock().unwrap(),
        Some((Some("haiku".into()), Some("low".into())))
    );
}

#[gpui::test]
fn a_heartbeat_keeps_the_monos_model_when_no_seam_answers(cx: &mut TestAppContext) {
    let s = setup(cx);
    let stored = Settings {
        model: Some("stored-model".into()),
        revision: 1_000,
        ..Default::default()
    };
    unload_chat(&s, "claude", &stored, cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        let run = m.scheduler.running[&m.scheduler.active_run.unwrap()]
            .view
            .read(cx);
        assert_eq!(run.settings().model.as_deref(), Some("stored-model"));
    });
}

#[gpui::test]
fn a_run_for_a_removed_mono_leaves_the_scheduler_free(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.start_heartbeat("removed-mono", "Check for follow-ups".into(), cx);
        assert_eq!(m.scheduler.active_run, None);
    });
}

#[gpui::test]
fn starting_a_habit_from_a_card_adopts_legacy_agents_folder(cx: &mut TestAppContext) {
    let s = setup(cx);
    let data = crate::shell::scratch_dir::ScratchDir::new("mono-card-adopt");
    let agents = data.join("agents");
    let old = agents.join("old-card-mono");
    std::fs::create_dir_all(old.join("memory")).unwrap();
    std::fs::write(old.join("MEMORY.md"), "- old note").unwrap();
    std::fs::write(
        old.join("habits.json"),
        r#"[{"id":"existing","name":"Existing habit","instructions":"Check","schedule":{"scheduleKind":"daily","time":"09:00"}}]"#,
    )
    .unwrap();
    std::fs::write(
        agents.join("index.json"),
        format!(
            r#"{{"agents":[{{"id":"old-card-mono","projects":[{:?}]}}]}}"#,
            s.project
        ),
    )
    .unwrap();
    let root = data.join("monos");
    let card_mono = "migrated-card-mono".to_string();
    s.manager.update(cx, |m, cx| {
        m.root = root.clone();
        m.roster.data.monos.push(Mono {
            id: card_mono.clone(),
            projects: vec![s.project.clone()],
            legacy_project: Some(s.project.clone()),
            ..Default::default()
        });
        // Start a habit from a card before ever opening the migrated Mono.
        m.card_action(
            &card_mono,
            &json!({
                "type": "habit",
                "id": "suggested-1",
                "name": "Card habit",
                "instructions": "Run checks",
                "schedule": {"scheduleKind": "daily", "time": "10:00"}
            }),
            cx,
        );
    });
    cx.run_until_parked();
    assert!(!agents.exists(), "legacy agents/ root was adopted");
    let habits = habits::load_for(&root, &card_mono, Some(&s.project)).unwrap();
    let names: Vec<_> = habits.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, vec!["Existing habit", "Card habit"]);
    let files = mono::files::load(&root, &card_mono, Some(&s.project)).unwrap();
    assert_eq!(files.memory, "- old note");
}

#[gpui::test]
fn a_running_habit_is_never_ended_by_the_clock(cx: &mut TestAppContext) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut habit = Habit::new(
            "Long".into(),
            "Watch the build".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let day = 24 * 60 * 60 * 1000;
    s.manager.update(cx, |m, cx| {
        let run = m.scheduler.active_run.expect("the habit runs");
        m.check_habits(now + day, cx);
        let running = &m.scheduler.running[&run];
        assert_eq!(running.failure, None, "only the user's Stop ends a run");
    });
}

/// Rows and a yield for a run's view, as a provider reports an answer that
/// leaves a background task running.
fn yield_run(view: &Entity<crate::conversation::Conversation>, cx: &mut gpui::App) {
    yield_run_with(view, "The dev server is up.", cx);
}
fn yield_run_with(
    view: &Entity<crate::conversation::Conversation>,
    reply: &str,
    cx: &mut gpui::App,
) {
    use monocode_core::transcript::{Role, Row};
    let row = |role, text: &str| Row {
        role,
        text: text.into(),
        first: true,
        sent_at: None,
        action: None,
    };
    view.update(cx, |v, cx| {
        v.set_busy_for_test(true);
        v.transcript()
            .clone()
            .update(cx, |t, cx| t.streaming(true, cx));
        let mut update = crate::runtime::Update::rows(
            0,
            &[
                row(Role::User, "Watch the build"),
                row(Role::Assistant, reply),
            ],
            "Streaming…",
        );
        update.background = Some(vec![monocode_core::provider::BackgroundTask {
            id: "dev".into(),
            description: "Dev server".into(),
            agent: false,
            command: Some("npm run dev".into()),
            started_at: monocode_core::time::now_ms(),
        }]);
        update.yielded = Some(true);
        v.apply_background_update_for_test(update, cx);
    });
}

/// What a self-woken run does next: `Some(text)` writes a new answer at
/// `at`, and `yielded` is the provider's flag after it.
fn wake_run(
    view: &Entity<crate::conversation::Conversation>,
    at: usize,
    answer: Option<&str>,
    yielded: bool,
    cx: &mut gpui::App,
) {
    use monocode_core::transcript::{Role, Row};
    view.update(cx, |v, cx| {
        let mut update = match answer {
            Some(text) => crate::runtime::Update::rows(
                at,
                &[Row {
                    role: Role::Assistant,
                    text: text.into(),
                    first: true,
                    sent_at: None,
                    action: None,
                }],
                "Streaming…",
            ),
            None => crate::runtime::Update::status("Streaming…"),
        };
        update.yielded = Some(yielded);
        v.apply_background_update_for_test(update, cx);
    });
}
/// How many times a report holding `needle` was handed to the Mono's chat,
/// whether still waiting or already written.
fn reports_with(m: &Monos, mono: &str, needle: &str, cx: &gpui::App) -> usize {
    let waiting = m
        .roster
        .data
        .monos
        .iter()
        .find(|x| x.id == mono)
        .map_or(0, |x| {
            x.pending_reports
                .iter()
                .filter(|r| r.contains(needle))
                .count()
        });
    let written = m.roster.chats.get(mono).map_or(0, |chat| {
        chat.read(cx)
            .mono_rows(cx)
            .iter()
            .filter(|row| row.text.contains(needle))
            .count()
    });
    waiting + written
}

#[gpui::test]
fn a_recorded_run_reports_the_answer_it_writes_after_its_wake(cx: &mut TestAppContext) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut habit = Habit::new(
            "Tests".into(),
            "Run the tests".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the habit runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    cx.update(|cx| yield_run_with(&view, "Started the tests, waiting.", cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    let count = |cx: &mut TestAppContext, needle: &str| {
        s.manager
            .read_with(cx, |m, cx| reports_with(m, &s.id, needle, cx))
    };
    assert_eq!(count(cx, "Started the tests"), 1);

    // The wake works: nothing is reported, and the run stays recorded.
    cx.update(|cx| wake_run(&view, 0, None, false, cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    assert_eq!(count(cx, "Tests passed"), 0);

    // It answers and yields again: that final answer is reported, once.
    cx.update(|cx| wake_run(&view, 2, Some("Tests passed."), true, cx));
    for _ in 0..2 {
        s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
        cx.run_until_parked();
    }
    assert_eq!(count(cx, "Tests passed"), 1);
    assert_eq!(count(cx, "Started the tests"), 1);
    s.manager.read_with(cx, |m, _| {
        assert!(m.scheduler.running[&run].recorded, "the turn stays open");
    });

    // The real end adds nothing, and the history keeps the final answer.
    view.update(cx, |v, cx| {
        let mut end = crate::runtime::Update::status("Ready");
        end.background = Some(Vec::new());
        end.end = Some(crate::runtime::End::Ready);
        v.apply_background_update_for_test(end, cx);
    });
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    assert_eq!(count(cx, "Tests passed"), 1);
    s.manager.read_with(cx, |m, _| {
        assert!(!m.scheduler.running.contains_key(&run));
    });
    let habit = habits::load(&s.root, &s.id).unwrap().remove(0);
    assert_eq!(habit.runs.len(), 1, "one run, recorded once");
    assert_eq!(habit.runs[0].report.as_deref(), Some("Tests passed."));
    assert_eq!(habit.last_outcome, Some(habits::Outcome::Posted));
}

#[gpui::test]
fn a_recorded_run_reports_the_answer_written_by_the_turns_real_end(cx: &mut TestAppContext) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut habit = Habit::new(
            "Tests".into(),
            "Run the tests".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the habit runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    cx.update(|cx| yield_run_with(&view, "Started the tests, waiting.", cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();

    // The wake answers and the turn ends in one step, without a second yield.
    view.update(cx, |v, cx| {
        let mut update = crate::runtime::Update::rows(
            2,
            &[monocode_core::transcript::Row {
                role: monocode_core::transcript::Role::Assistant,
                text: "Tests passed.".into(),
                first: true,
                sent_at: None,
                action: None,
            }],
            "Ready",
        );
        update.background = Some(Vec::new());
        update.end = Some(crate::runtime::End::Ready);
        v.apply_background_update_for_test(update, cx);
    });
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        assert!(!m.scheduler.running.contains_key(&run));
        assert_eq!(reports_with(m, &s.id, "Tests passed", cx), 1);
    });
}

#[gpui::test]
fn a_card_a_recorded_run_makes_after_its_wake_reaches_the_chat_once(cx: &mut TestAppContext) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut habit = Habit::new(
            "Tests".into(),
            "Run the tests".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the habit runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    cx.update(|cx| yield_run_with(&view, "Started the tests, waiting.", cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    let count = |cx: &mut TestAppContext, needle: &str| {
        s.manager
            .read_with(cx, |m, cx| reports_with(m, &s.id, needle, cx))
    };

    // A card made after the wake, with an answer that follows it.
    cx.update(|cx| wake_run(&view, 0, None, false, cx));
    s.manager.update(cx, |m, cx| {
        m.hold_card(
            run,
            &s.id,
            json!({"id":"c1","type":"document","title":"Results"}),
        );
        m.habit_changed(run, cx);
    });
    cx.update(|cx| wake_run(&view, 2, Some("Tests passed."), true, cx));
    for _ in 0..2 {
        s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
        cx.run_until_parked();
    }
    assert_eq!(count(cx, "\"id\":\"c1\""), 1);
    assert_eq!(count(cx, "Tests passed"), 1);

    // A card with no new prose is handed over at the real end.
    s.manager.update(cx, |m, _| {
        m.hold_card(
            run,
            &s.id,
            json!({"id":"c2","type":"document","title":"More"}),
        );
    });
    view.update(cx, |v, cx| {
        let mut end = crate::runtime::Update::status("Ready");
        end.background = Some(Vec::new());
        end.end = Some(crate::runtime::End::Ready);
        v.apply_background_update_for_test(end, cx);
    });
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    assert_eq!(count(cx, "\"id\":\"c2\""), 1);
    assert_eq!(count(cx, "\"id\":\"c1\""), 1);
}

#[gpui::test]
fn a_quiet_heartbeat_that_yielded_is_discarded_at_its_real_end(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
    });
    cx.run_until_parked();
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the heartbeat runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    cx.update(|cx| yield_run_with(&view, "NOTHING_TO_REPORT", cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert!(m.scheduler.running[&run].recorded);
        assert!(m.roster.data.hidden_sessions.contains(&run), "still in use");
    });
    view.update(cx, |v, cx| {
        let mut end = crate::runtime::Update::status("Ready");
        end.background = Some(Vec::new());
        end.end = Some(crate::runtime::End::Ready);
        v.apply_background_update_for_test(end, cx);
    });
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert!(!m.scheduler.running.contains_key(&run));
        assert!(
            !m.roster.data.hidden_sessions.contains(&run),
            "the quiet heartbeat leaves no hidden session"
        );
    });
}

#[gpui::test]
fn a_quiet_heartbeat_that_posts_a_card_after_its_wake_is_kept(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
    });
    cx.run_until_parked();
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the heartbeat runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    cx.update(|cx| yield_run_with(&view, "NOTHING_TO_REPORT", cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    s.manager.update(cx, |m, _| {
        m.hold_card(
            run,
            &s.id,
            json!({"id":"c1","type":"document","title":"Notes"}),
        );
    });
    view.update(cx, |v, cx| {
        let mut end = crate::runtime::Update::status("Ready");
        end.background = Some(Vec::new());
        end.end = Some(crate::runtime::End::Ready);
        v.apply_background_update_for_test(end, cx);
    });
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        assert!(!m.scheduler.running.contains_key(&run));
        assert_eq!(reports_with(m, &s.id, "\"id\":\"c1\"", cx), 1);
        assert!(
            m.roster.data.hidden_sessions.contains(&run),
            "the card may point at the session"
        );
    });
}

#[gpui::test]
fn a_wake_that_grows_the_same_row_reports_only_the_new_text(cx: &mut TestAppContext) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut habit = Habit::new(
            "Tests".into(),
            "Run the tests".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the habit runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    cx.update(|cx| yield_run_with(&view, "Started the tests, waiting.", cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();

    // The wake appends to the answer's own row.
    cx.update(|cx| {
        wake_run(
            &view,
            1,
            Some("Started the tests, waiting. Tests passed."),
            true,
            cx,
        )
    });
    for _ in 0..2 {
        s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
        cx.run_until_parked();
    }
    s.manager.read_with(cx, |m, cx| {
        assert_eq!(reports_with(m, &s.id, "Started the tests", cx), 1);
        assert_eq!(reports_with(m, &s.id, "Tests passed", cx), 1);
    });
    let habit = habits::load(&s.root, &s.id).unwrap().remove(0);
    assert_eq!(
        habit.runs[0].report.as_deref(),
        Some("Started the tests, waiting. Tests passed.")
    );
}

#[gpui::test]
fn a_quiet_heartbeat_that_reports_after_its_wake_is_kept(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
    });
    cx.run_until_parked();
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the heartbeat runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    cx.update(|cx| yield_run_with(&view, "NOTHING_TO_REPORT", cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    cx.update(|cx| wake_run(&view, 2, Some("The deploy failed."), true, cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    view.update(cx, |v, cx| {
        let mut end = crate::runtime::Update::status("Ready");
        end.background = Some(Vec::new());
        end.end = Some(crate::runtime::End::Ready);
        v.apply_background_update_for_test(end, cx);
    });
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        assert_eq!(reports_with(m, &s.id, "The deploy failed", cx), 1);
        assert!(m.roster.data.hidden_sessions.contains(&run), "it reported");
    });
}

#[gpui::test]
fn a_run_whose_answer_yielded_to_a_task_no_longer_blocks_the_schedule(cx: &mut TestAppContext) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        for (name, run_requested) in [("Long", true), ("Next", false)] {
            let mut habit = Habit::new(
                name.into(),
                "Watch the build".into(),
                habits::Schedule::default(),
                now,
            )
            .unwrap();
            habit.run_requested = run_requested;
            habits::update(&m.root, &s.id, |all| {
                all.push(habit.clone());
                Ok(())
            })
            .unwrap();
        }
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let (first, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the habit runs");
        (session, m.scheduler.running[&session].view.clone())
    });

    // The answer yields; the dev server keeps the turn open.
    cx.update(|cx| yield_run(&view, cx));
    s.manager.update(cx, |m, cx| m.habit_changed(first, cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        assert_eq!(m.scheduler.active_run, None, "the schedule moves on");
        let run = &m.scheduler.running[&first];
        assert!(run.recorded);
        assert!(run.view.read(cx).is_busy(), "its turn and task go on");
        assert_eq!(run.failure, None);
    });
    let recorded = || {
        habits::load(&s.root, &s.id)
            .unwrap()
            .iter()
            .map(|h| (h.name.clone(), h.runs.len()))
            .collect::<Vec<_>>()
    };
    assert_eq!(recorded(), [("Long".into(), 1), ("Next".into(), 0)]);

    // The next habit is claimed while the first one's task still runs.
    s.manager.update(cx, |m, cx| {
        let mut all = habits::load(&m.root, &s.id).unwrap();
        all[1].run_requested = true;
        habits::update(&m.root, &s.id, |stored| {
            *stored = all.clone();
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let second = s.manager.read_with(cx, |m, _| {
        m.scheduler.active_run.expect("the next habit runs")
    });
    assert_ne!(second, first);

    // The first run's real end records nothing and leaves the second alone.
    view.update(cx, |v, cx| {
        let mut end = crate::runtime::Update::status("Ready");
        end.background = Some(Vec::new());
        end.end = Some(crate::runtime::End::Ready);
        v.apply_background_update_for_test(end, cx);
    });
    s.manager.update(cx, |m, cx| m.habit_changed(first, cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert!(!m.scheduler.running.contains_key(&first));
        assert_eq!(m.scheduler.active_run, Some(second));
    });
    let runs = recorded();
    assert_eq!(runs[0], ("Long".into(), 1), "the first run counts once");
    assert_eq!(runs[1].1, 0, "the second is still running");
}

#[gpui::test]
fn only_a_run_waiting_on_an_unanswered_approval_is_stopped_after_twelve_hours(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut habit = Habit::new(
            "Ask".into(),
            "Do the thing".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let hour = 60 * 60 * 1000;
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the habit runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    view.update(cx, |v, cx| {
        v.set_busy_for_test(true);
        v.push_approval_for_test(
            monocode_core::agent::Approval {
                instance: monocode_core::agent::next_approval_instance(),
                id: "approve-1".into(),
                title: "Run tests".into(),
                detail: "cargo test".into(),
                can_remember: false,
                remember_scope: None,
            },
            cx,
        );
    });
    s.manager.update(cx, |m, cx| {
        m.check_habits(now, cx);
        m.check_habits(now + 11 * hour, cx);
        assert_eq!(m.scheduler.running[&run].failure, None);
        m.check_habits(now + 13 * hour, cx);
        assert!(!m.scheduler.running.contains_key(&run), "the run is over");
        assert_eq!(m.scheduler.active_run, None);
    });
    cx.run_until_parked();
    let habit = habits::load(&s.root, &s.id).unwrap().remove(0);
    assert_eq!(habit.last_outcome, Some(habits::Outcome::Failed));
    assert_eq!(
        habit.last_error.as_deref(),
        Some("Habit timed out while waiting for work or an answer"),
    );

    // Work that waits on no one is never timed.
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut habit = Habit::new(
            "Ask".into(),
            "Do the thing".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    s.manager.update(cx, |m, cx| {
        let run = m.scheduler.active_run.expect("the habit runs");
        m.check_habits(now + 13 * hour, cx);
        m.check_habits(now + 26 * hour, cx);
        assert_eq!(
            m.scheduler.running[&run].failure, None,
            "work is never timed"
        );
    });
}

#[gpui::test]
fn a_run_working_beside_a_recorded_run_waiting_on_an_approval_is_never_timed(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    let hour = 60 * 60 * 1000;
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        for name in ["First", "Second"] {
            let mut habit = Habit::new(
                name.into(),
                "Do the thing".into(),
                habits::Schedule::default(),
                now,
            )
            .unwrap();
            habit.run_requested = name == "First";
            habits::update(&m.root, &s.id, |all| {
                all.push(habit.clone());
                Ok(())
            })
            .unwrap();
        }
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let (first, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the habit runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    // Its answer yields, then a background subagent asks for an approval.
    cx.update(|cx| yield_run(&view, cx));
    s.manager.update(cx, |m, cx| m.habit_changed(first, cx));
    cx.run_until_parked();
    view.update(cx, |v, cx| {
        v.push_approval_for_test(
            monocode_core::agent::Approval {
                instance: monocode_core::agent::next_approval_instance(),
                id: "approve-1".into(),
                title: "Run tests".into(),
                detail: "cargo test".into(),
                can_remember: false,
                remember_scope: None,
            },
            cx,
        );
    });
    s.manager.update(cx, |m, cx| {
        let mut all = habits::load(&m.root, &s.id).unwrap();
        all[1].run_requested = true;
        habits::update(&m.root, &s.id, |stored| {
            *stored = all.clone();
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let second = s.manager.read_with(cx, |m, _| {
        m.scheduler.active_run.expect("the next habit runs")
    });
    assert_ne!(second, first);

    // The second run works; only the first one waits on a person.
    s.manager.update(cx, |m, cx| {
        m.check_habits(now + hour, cx);
        m.check_habits(now + 13 * hour, cx);
        m.check_habits(now + 26 * hour, cx);
        assert_eq!(m.scheduler.running[&second].failure, None);
        assert_eq!(m.scheduler.active_run, Some(second));
        assert_eq!(m.scheduler.running[&first].failure, None);
    });
}

#[gpui::test]
fn deleting_a_mono_waiting_on_a_child_releases_the_scheduler_for_other_monos(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let second = "second-mono".to_string();
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut h1 = Habit::new(
            "First".into(),
            "Start child".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        h1.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(h1.clone());
            Ok(())
        })
        .unwrap();
        m.roster.data.monos.push(Mono {
            id: second.clone(),
            projects: vec![s.project.clone()],
            ..Default::default()
        });
        let mut h2 = Habit::new(
            "Second".into(),
            "Run next".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        h2.run_requested = true;
        habits::update(&m.root, &second, |all| {
            all.push(h2.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    // Parent habit run is active; attach a child launch with notifyOnComplete so
    // habit_changed keeps the run waiting for its child.
    let run_session = s.manager.read_with(cx, |m, _| {
        m.scheduler.active_run.expect("first habit is active")
    });
    let child = s
        .store
        .lock()
        .unwrap()
        .create("codex", &s.project)
        .unwrap()
        .id;
    s.manager.update(cx, |m, cx| {
        m.roster
            .get_mut(&s.id)
            .unwrap()
            .launches
            .push(mono::Launch {
                session_id: child,
                cwd: s.project.clone(),
                title: "Child".into(),
                harness: "codex".into(),
                model: None,
                origin: mono::Origin {
                    session: run_session,
                    turn: 1,
                },
                notify_on_complete: true,
                completed: false,
                dismissed: false,
            });
        m.habit_changed(run_session, cx);
        assert_eq!(
            m.scheduler.active_run,
            Some(run_session),
            "waiting for child holds the slot"
        );
        // Deleting the Mono must detach the wait and release the scheduler slot.
        m.remove_mono(&s.id, cx);
        assert_eq!(m.scheduler.active_run, None);
        assert!(m.scheduler.running.is_empty());
        // Now the second Mono's habit must run instead of staying queued.
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        let active = m
            .scheduler
            .active_run
            .expect("second Mono's habit acquired the slot");
        assert_eq!(m.scheduler.running[&active].mono, second);
    });
}

#[gpui::test]
fn deleting_a_mono_during_async_run_creation_discards_the_session_and_frees_slot(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let before_sessions = s.store.lock().unwrap().sessions().unwrap().len();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.start_heartbeat(&s.id, "Check for follow-ups".into(), cx);
        assert_eq!(m.scheduler.active_run, Some(-1));
        // Delete the Mono before the background session creation finishes.
        m.remove_mono(&s.id, cx);
        assert_eq!(
            m.scheduler.active_run, None,
            "slot is freed immediately on deletion"
        );
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert_eq!(m.scheduler.active_run, None);
        assert!(m.scheduler.running.is_empty());
    });
    assert_eq!(
        s.store.lock().unwrap().sessions().unwrap().len(),
        before_sessions,
        "the orphaned session was discarded"
    );
}

#[gpui::test]
fn heartbeat_candidates_share_one_skip_set(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        let mut other = m.roster.get(&s.id).unwrap().clone();
        other.id = "second-mono".into();
        m.roster.data.monos.push(other);
        for mono in &mut m.roster.data.monos {
            mono.heartbeat_minutes = 30;
        }
        let beats = m.heartbeat_candidates(cx);
        assert_eq!(beats.len(), 2);
        assert!(Arc::ptr_eq(&beats[0].skip, &beats[1].skip));
    });
}

/// A session of the Mono's project known by summary only, as after a restart.
fn summary_only_session(s: &Setup, cx: &mut TestAppContext) -> (i64, Entity<Shell>) {
    let session = s
        .store
        .lock()
        .unwrap()
        .create("codex", &s.project)
        .unwrap()
        .id;
    let owner = cx.update(|cx| s.manager.read(cx).owner.upgrade().unwrap());
    owner.update(cx, |shell, cx| shell.mono_track_sessions(vec![session], cx));
    cx.run_until_parked();
    (session, owner)
}

#[gpui::test]
fn checking_a_session_for_a_folder_or_card_does_not_load_it(cx: &mut TestAppContext) {
    let s = setup(cx);
    let (session, owner) = summary_only_session(&s, cx);
    let moved = call(
        &s,
        "move",
        "folders.move",
        json!({"sessionId": session}),
        cx,
    );
    assert_eq!(moved.recv().unwrap().unwrap()["moved"], true);
    let card = call(
        &s,
        "card",
        "chat.card",
        json!({"type": "session", "sessionId": session}),
        cx,
    );
    assert_eq!(card.recv().unwrap().unwrap()["state"], "draft");
    let stopped = call(
        &s,
        "stop",
        "sessions.stop",
        json!({"sessionId": session}),
        cx,
    );
    assert!(stopped.recv().unwrap().is_ok());
    cx.update(|cx| assert!(owner.read(cx).mono_session_entity(session).is_none()));
}

#[gpui::test]
fn writing_an_artifact_drops_the_copy_opened_before(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, _| {
        m.surfaces.docs.work.documents.insert(
            "plan".into(),
            mono::Document {
                id: "plan".into(),
                kind: "document".into(),
                title: "Old plan".into(),
                summary: String::new(),
                body: "Old steps".into(),
                created_at: 1,
                updated_at: 1,
            },
        );
    });
    let written = call(
        &s,
        "write",
        "artifacts.write",
        json!({"id": "plan", "title": "New plan", "body": "Steps"}),
        cx,
    );
    assert!(written.recv().unwrap().is_ok());
    s.manager.read_with(cx, |m, _| {
        assert!(!m.surfaces.docs.work.documents.contains_key("plan"));
    });
}

#[gpui::test]
fn merged_pull_request_cards_are_not_polled(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    s.manager.update(cx, |m, cx| {
        let chat = m.roster.chats[&s.id].clone();
        let card =
            json!({"id": "pr-card", "type": "pr", "repo": "o/r", "number": 7, "state": "MERGED"});
        chat.update(cx, |v, cx| {
            v.mono_post(RowRole::MonoCard, card.to_string(), cx)
        })
        .unwrap();
        m.refresh_cards(cx);
        assert!(!m.cards.refresh.contains_key("pr-card"));
    });
}

fn isolated_git(args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args);
    command
}

#[test]
fn mono_git_test_isolates_git_config() {
    let command = isolated_git(&["init", "-q", "."]);
    let envs: HashMap<_, _> = command
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
        .collect();
    assert_eq!(envs.get("GIT_CONFIG_GLOBAL"), Some(&"/dev/null"));
    assert_eq!(envs.get("GIT_CONFIG_NOSYSTEM"), Some(&"1"));
}

#[gpui::test]
fn closing_the_details_panel_stops_watching_git(cx: &mut TestAppContext) {
    for still in [false, true] {
        cx.update(|cx| cx.set_reduce_motion(still));
        details_panel_stops_watching_git(cx);
    }
}
fn details_panel_stops_watching_git(cx: &mut TestAppContext) {
    let s = setup(cx);
    let init = isolated_git(&["init", "-q", &s.project]).status().unwrap();
    assert!(init.success());
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    s.manager
        .update(visual, |m, cx| m.select_overview(OverviewTab::Changes, cx));
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_secs(1));
    visual.refresh().unwrap();
    assert!(
        s.manager
            .read_with(visual, |m, _| m.surfaces.project_changes.watching())
    );
    s.window
        .update(visual, |shell, window, cx| {
            shell.close_mono_overview(window, cx)
        })
        .unwrap();
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_secs(1));
    visual.refresh().unwrap();
    assert!(
        !s.manager
            .read_with(visual, |m, _| m.surfaces.project_changes.watching())
    );
    s.manager
        .update(visual, |_, cx| cx.emit(ShowDetails(s.id.clone())));
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_secs(1));
    visual.refresh().unwrap();
    assert!(
        s.manager
            .read_with(visual, |m, _| m.surfaces.project_changes.watching()),
        "opening it again watches again"
    );
}

#[gpui::test]
fn a_checkout_that_left_the_mono_lets_its_changes_surface_go(cx: &mut TestAppContext) {
    let s = setup(cx);
    let other = s.root.join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    let other = other.to_string_lossy().into_owned();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    s.manager
        .update(visual, |m, cx| m.select_overview(OverviewTab::Changes, cx));
    visual.run_until_parked();
    visual.refresh().unwrap();
    let roots = |visual: &mut gpui::VisualTestContext| {
        s.manager
            .read_with(visual, |m, _| m.surfaces.project_changes.surface_roots())
    };
    assert_eq!(roots(visual), std::slice::from_ref(&s.project));
    s.manager.update(visual, |m, cx| {
        m.roster.get_mut(&s.id).unwrap().projects = vec![s.project.clone(), other.clone()];
        cx.notify();
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    // A commit message in progress keeps the unselected checkout's surface.
    s.manager
        .read_with(visual, |m, _| {
            m.surfaces.project_changes.surface_changes(&s.project)
        })
        .unwrap()
        .update(visual, |c, cx| c.write_message("Half-written commit", cx));
    s.window
        .update(visual, |_, window, cx| {
            s.manager.update(cx, |m, cx| {
                m.select_change_project(&s.id, &other, &other, window, cx);
            });
        })
        .unwrap();
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert_eq!(roots(visual).len(), 2);
    // Removing the unselected project must still drop its surface while the selected stays.
    s.manager.update(visual, |m, cx| {
        m.roster.get_mut(&s.id).unwrap().projects = vec![other.clone()];
        cx.notify();
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert_eq!(
        roots(visual),
        [other],
        "the removed project's Git model, list and review are not kept"
    );
}

#[gpui::test]
fn switching_checkouts_keeps_only_the_one_with_a_commit_message(cx: &mut TestAppContext) {
    let s = setup(cx);
    let other = s.root.join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    let other = other.to_string_lossy().into_owned();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    s.manager.update(visual, |m, cx| {
        m.roster.get_mut(&s.id).unwrap().projects = vec![s.project.clone(), other.clone()];
        m.select_overview(OverviewTab::Changes, cx);
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    let select = |root: &str, visual: &mut gpui::VisualTestContext| {
        s.window
            .update(visual, |_, window, cx| {
                s.manager.update(cx, |m, cx| {
                    m.select_change_project(&s.id, root, root, window, cx);
                });
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        let mut roots = s
            .manager
            .read_with(visual, |m, _| m.surfaces.project_changes.surface_roots());
        roots.sort();
        roots
    };
    assert_eq!(select(&other, visual), std::slice::from_ref(&other));
    assert_eq!(select(&s.project, visual), std::slice::from_ref(&s.project));
    let changes = s
        .manager
        .read_with(visual, |m, _| {
            m.surfaces.project_changes.surface_changes(&s.project)
        })
        .unwrap();
    changes.update(visual, |c, cx| c.write_message("Half-written commit", cx));
    let mut both = vec![s.project.clone(), other.clone()];
    both.sort();
    assert_eq!(
        select(&other, visual),
        both,
        "a checkout with a commit message in progress keeps it"
    );
    assert_eq!(
        s.manager.read_with(visual, |m, _| {
            m.surfaces
                .project_changes
                .surface_changes(&s.project)
                .map(|c| c.entity_id())
        }),
        Some(changes.entity_id())
    );
}

#[gpui::test]
fn expired_app_receipts_are_deleted_on_the_first_tick_and_then_daily(cx: &mut TestAppContext) {
    let s = setup(cx);
    let expired = json!(["f", {"Ok": 1}, 1]).to_string();
    let live = json!(["f", {"Ok": 2}, monocode_core::time::now_ms()]).to_string();
    let key = |request: &str| monocode_core::store::keys::app_receipt(s.session, request);
    let stored = |request: &str| s.store.lock().unwrap().setting(&key(request)).unwrap();
    let save = |request: &str, value: &str| {
        s.store
            .lock()
            .unwrap()
            .save_setting(&key(request), value)
            .unwrap()
    };
    save("first", &expired);
    save("live", &live);
    s.manager.update(cx, |m, cx| m.tick(cx));
    cx.run_until_parked();
    assert_eq!(stored("first"), None);
    assert_eq!(stored("live"), Some(live.clone()));
    save("second", &expired);
    s.manager.update(cx, |m, cx| m.tick(cx));
    cx.run_until_parked();
    assert_eq!(
        stored("second"),
        Some(expired.clone()),
        "receipts are swept once a day, not every tick"
    );
    let now = cx.executor().now();
    s.manager.update(cx, |m, cx| {
        let due = m.host.receipts_due.unwrap();
        assert_eq!(due - now, Duration::from_secs(24 * 60 * 60));
        m.host.receipts_due = Some(now);
        m.tick(cx)
    });
    cx.run_until_parked();
    assert_eq!(stored("second"), None);
    assert_eq!(stored("live"), Some(live));
}

#[gpui::test]
fn monos_tick_idles_without_monos_and_wakes_when_one_is_added(cx: &mut TestAppContext) {
    let dir = ScratchDir::new("native-monos-idle-tick");
    let project = dir.to_string_lossy().to_string();
    let store = Database::new(Store::open(&dir.join("native.sqlite")).unwrap());
    cx.update(|cx| cx.default_global::<Folders>().0.push(dir));
    let db = store.clone();
    let cwd = project.clone();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| Shell::new(db, Vec::new(), cwd, None, window, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    let manager = window
        .update(cx, |shell, _, _| shell.mono_manager())
        .unwrap();

    // First 10s tick sweeps receipts, skips habit scheduling, and parks idle.
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    manager.read_with(cx, |m, _| {
        assert_eq!(m.scheduler.ticks, 1);
        assert_eq!(m.scheduler.schedule_passes, 0);
        assert!(m.scheduler.tick_idle);
    });

    // No further wakeups occur while no Monos exist.
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    manager.read_with(cx, |m, _| {
        assert_eq!(m.scheduler.ticks, 1);
        assert_eq!(m.scheduler.schedule_passes, 0);
    });

    // Direct check_habits with an empty roster also spawns no scheduling pass.
    manager.update(cx, |m, cx| {
        m.check_habits(monocode_core::time::now_ms(), cx)
    });
    cx.run_until_parked();
    manager.read_with(cx, |m, _| {
        assert_eq!(m.scheduler.schedule_passes, 0);
        assert!(!m.scheduler.scheduling);
    });

    // Adding a Mono wakes the tick job and resumes periodic scheduling.
    let handle: gpui::AnyWindowHandle = window.into();
    handle
        .update(cx, |_, w, cx| {
            manager.update(cx, |m, cx| m.create(vec![project.clone()], w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    let after_create = manager.read_with(cx, |m, _| {
        assert!(!m.scheduler.tick_idle);
        assert!(m.scheduler.ticks >= 2);
        assert!(m.scheduler.schedule_passes >= 1);
        m.scheduler.ticks
    });
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    manager.read_with(cx, |m, _| {
        assert!(m.scheduler.ticks > after_create);
    });

    // Turning Monos off parks the tick again until re-enabled.
    let off = crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
        monos: false,
        ..Default::default()
    });
    manager.update(cx, |m, cx| m.set_preferences(off, cx));
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    let after_off = manager.read_with(cx, |m, _| {
        assert!(m.scheduler.tick_idle);
        m.scheduler.ticks
    });
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    manager.read_with(cx, |m, _| {
        assert_eq!(m.scheduler.ticks, after_off);
    });

    let on = crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
        monos: true,
        ..Default::default()
    });
    manager.update(cx, |m, cx| m.set_preferences(on, cx));
    cx.run_until_parked();
    manager.read_with(cx, |m, _| {
        assert!(!m.scheduler.tick_idle);
        assert!(m.scheduler.ticks > after_off);
    });
}

#[gpui::test]
fn removing_a_mono_lets_its_chat_and_subscriptions_go(cx: &mut TestAppContext) {
    let s = setup(cx);
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.refresh().unwrap();
    let chat_baseline = s
        .manager
        .read_with(visual, |m, _| m.roster.chat_observation_count());
    let mut after = Vec::new();
    for _ in 0..2 {
        s.window
            .update(visual, |_, window, cx| {
                s.manager
                    .update(cx, |m, cx| m.create(vec![s.project.clone()], window, cx))
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        let (id, chat) = s.manager.read_with(visual, |m, _| {
            let id = m.active_id().unwrap().to_owned();
            let chat = m.open_chat(&id).unwrap().downgrade();
            (id, chat)
        });
        assert!(
            s.manager
                .read_with(visual, |m, _| m.roster.chat_observation_count())
                > chat_baseline
        );
        s.manager.update(visual, |m, cx| m.remove_mono(&id, cx));
        visual.run_until_parked();
        visual.refresh().unwrap();
        assert!(
            chat.upgrade().is_none(),
            "the removed Mono's chat is released"
        );
        s.manager.read_with(visual, |m, _| {
            assert_eq!(m.roster.chat_observation_count(), chat_baseline);
            after.push(m.subscription_count());
        });
    }
    assert_eq!(
        after[0], after[1],
        "adding and removing a Mono leaves nothing behind"
    );
}

#[gpui::test]
fn an_unchanged_changes_summary_announces_nothing(cx: &mut TestAppContext) {
    let s = setup(cx);
    let reload = |cx: &mut TestAppContext| {
        s.manager.update(cx, |m, cx| {
            m.surfaces.project_changes.expire();
            let mono = m.current().unwrap().clone();
            m.ensure_changes_summary(&mono, cx);
        });
        cx.run_until_parked();
    };
    reload(cx);
    let events = Arc::new(Mutex::new(0));
    let counter = events.clone();
    let _changed = cx.update(|cx| {
        cx.subscribe(&s.manager, move |_, _: &Changed, _| {
            *counter.lock().unwrap() += 1
        })
    });
    reload(cx);
    assert_eq!(*events.lock().unwrap(), 0);
}

#[gpui::test]
fn the_changes_summary_reloads_on_session_events_not_frames(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let loads = |cx: &mut TestAppContext| {
        s.manager
            .read_with(cx, |m, _| m.surfaces.project_changes.summary_loads)
    };
    s.manager
        .update(cx, |m, _| m.surfaces.project_changes.expire());
    let expired = loads(cx);
    for _ in 0..4 {
        cx.refresh().unwrap();
        cx.run_until_parked();
    }
    assert_eq!(loads(cx), expired, "drawing the Mono reloads nothing");
    s.manager.update(cx, |m, cx| {
        let id = s.id.clone();
        m.chat_changed(&id, cx);
    });
    cx.run_until_parked();
    assert_eq!(loads(cx), expired + 1, "its session changing does");
}

#[gpui::test]
fn a_changes_summary_overtaken_while_loading_loads_again(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let loads = |cx: &mut TestAppContext| {
        s.manager
            .read_with(cx, |m, _| m.surfaces.project_changes.summary_loads)
    };
    s.manager.update(cx, |m, cx| {
        m.surfaces.project_changes.expire();
        m.refresh_changes_summary(cx);
        m.surfaces.project_changes.supersede();
    });
    let started = loads(cx);
    cx.run_until_parked();
    assert_eq!(loads(cx), started + 1, "the stale result is loaded again");
}

fn notifications(s: &Setup, cx: &mut TestAppContext) -> (Arc<Mutex<usize>>, gpui::Subscription) {
    let count = Arc::new(Mutex::new(0));
    let counter = count.clone();
    let subscription =
        cx.update(|cx| cx.observe(&s.manager, move |_, _| *counter.lock().unwrap() += 1));
    (count, subscription)
}

#[gpui::test]
fn typing_in_an_editor_redraws_only_pages_that_read_it(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let soul = Field::File(format!("{}:SOUL.md", s.id));
    let (editor, search) = s.manager.update(cx, |m, cx| {
        (
            m.field(soul, "Markdown", String::new(), cx),
            m.field(Field::SessionSearch, "Search", String::new(), cx),
        )
    });
    let (count, _observe) = notifications(&s, cx);
    editor.update(cx, |f, cx| f.set_text("Kind and brief".into(), cx));
    cx.run_until_parked();
    assert_eq!(*count.lock().unwrap(), 0);
    search.update(cx, |f, cx| f.set_text("fix".into(), cx));
    cx.run_until_parked();
    assert!(*count.lock().unwrap() > 0);
}

#[gpui::test]
fn a_typed_name_is_saved_once_typing_pauses(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let name = s
        .manager
        .update(cx, |m, cx| m.field(Field::Name, "Name", String::new(), cx));
    for text in ["A", "Ad", "Ada"] {
        name.update(cx, |f, cx| f.set_text(text.into(), cx));
    }
    let saved = |s: &Setup| {
        Roster::load(&s.store.lock().unwrap())
            .unwrap()
            .get(&s.id)
            .unwrap()
            .name
            .clone()
    };
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert_eq!(m.roster.get(&s.id).unwrap().name, "Ada")
    });
    assert_ne!(saved(&s), "Ada", "typing alone writes nothing");
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    assert_eq!(saved(&s), "Ada");
}

#[gpui::test]
fn typing_a_name_announces_a_label_and_queues_one_write(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let seen = Arc::new(Mutex::new((0, 0)));
    let log = seen.clone();
    let _events = cx.update(|cx| {
        cx.subscribe(&s.manager, move |_, change: &Changed, _| {
            let mut counts = log.lock().unwrap();
            match change {
                Changed::Label => counts.0 += 1,
                Changed::Roster => counts.1 += 1,
                Changed::Chat(_) => {}
            }
        })
    });
    let before = s.manager.read_with(cx, |m, _| m.roster.writes_sent);
    let name = s
        .manager
        .update(cx, |m, cx| m.field(Field::Name, "Name", String::new(), cx));
    let typed = "Ada Lovelace";
    for end in 1..=typed.len() {
        name.update(cx, |f, cx| f.set_text(typed[..end].into(), cx));
    }
    cx.run_until_parked();
    assert_eq!(*seen.lock().unwrap(), (typed.len(), 0));
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    assert_eq!(
        *seen.lock().unwrap(),
        (typed.len(), 0),
        "saving the finished name announces nothing more"
    );
    let sent = s.manager.read_with(cx, |m, _| m.roster.writes_sent);
    assert_eq!(sent - before, 1);
    let stored = Roster::load(&s.store.lock().unwrap()).unwrap();
    assert_eq!(stored.get(&s.id).unwrap().name, typed);
}

#[gpui::test]
fn saves_made_while_a_write_is_pending_share_one_write(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let before = s.manager.read_with(cx, |m, _| m.roster.writes_sent);
    s.manager.update(cx, |m, cx| {
        for ix in 0..10 {
            m.roster.get_mut(&s.id).unwrap().heartbeat_minutes = 10 + ix;
            m.save(cx);
        }
    });
    cx.run_until_parked();
    let sent = s.manager.read_with(cx, |m, _| m.roster.writes_sent);
    assert_eq!(sent - before, 1);
    let stored = Roster::load(&s.store.lock().unwrap()).unwrap();
    assert_eq!(stored.get(&s.id).unwrap().heartbeat_minutes, 19);
}

#[gpui::test]
fn a_write_queued_behind_a_failed_one_tries_again(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let path = PathBuf::from(&s.project).join("native.sqlite");
    let before = s.manager.update(cx, |m, cx| {
        m.store = Database::new(Store::open_read_only(&path).unwrap());
        let before = m.roster.writes_sent;
        m.roster.get_mut(&s.id).unwrap().heartbeat_minutes = 41;
        m.save(cx);
        m.roster.get_mut(&s.id).unwrap().heartbeat_minutes = 42;
        m.save(cx);
        before
    });
    cx.run_until_parked();
    let (sent, error) = s
        .manager
        .read_with(cx, |m, _| (m.roster.writes_sent, m.error.clone()));
    assert!(error.is_some());
    assert_eq!(sent - before, 2, "the second save is not dropped");
}

#[gpui::test]
fn session_search_ignores_surrounding_spaces(cx: &mut TestAppContext) {
    let s = setup(cx);
    let (session, _) = summary_only_session(&s, cx);
    s.manager.update(cx, |m, cx| {
        m.roster
            .get_mut(&s.id)
            .unwrap()
            .launches
            .push(mono::Launch {
                session_id: session,
                cwd: s.project.clone(),
                title: "Fix the parser".into(),
                harness: "codex".into(),
                model: None,
                origin: Default::default(),
                notify_on_complete: false,
                completed: false,
                dismissed: false,
            });
        m.surfaces.overview.tab = OverviewTab::Sessions;
        m.surfaces.overview.route = None;
        cx.notify();
    });
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    s.manager.update(visual, |m, cx| {
        // The harness ends the text a session is searched by.
        m.surfaces.editor.fields[&Field::SessionSearch]
            .update(cx, |f, cx| f.set_text("codex ".into(), cx));
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(
        visual
            .debug_bounds(format!("mono-launch-{session}").leak())
            .is_some()
    );
}

#[gpui::test]
fn the_activity_tab_keeps_its_turn_when_older_turns_load(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let row = |role: &str, text: &str| monocode_core::transcript::Row {
        role: role.into(),
        text: text.into(),
        first: true,
        sent_at: None,
        action: None,
    };
    let transcript = s.manager.read_with(cx, |m, cx| {
        m.roster.chats[&s.id].read(cx).transcript().clone()
    });
    transcript.update(cx, |t, cx| {
        t.replace_history(
            vec![
                row("user", "Newest question"),
                row("tool", "Read the file"),
                row("assistant", "Done"),
            ],
            cx,
        );
        let older = vec![
            row("user", "Older question"),
            row("assistant", "Older answer"),
        ];
        t.set_history_pager(
            Some(1),
            Some(Arc::new(move |_, _| {
                Ok(monocode_core::store::HistoryPage {
                    rows: older.clone(),
                    turns: Default::default(),
                    before: None,
                })
            })),
        );
        cx.emit(crate::transcript::MonoResponseAction::Activity(0));
    });
    cx.run_until_parked();
    transcript.update(cx, |t, cx| t.reveal_saved_search(0, "", cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        let rows = transcript.read(cx).history_rows();
        assert_eq!(rows.len(), 5, "the older page loaded");
        let start = m.activity_start(cx).unwrap();
        assert_eq!(rows[start].text, "Newest question");
    });
}

#[gpui::test]
fn the_activity_tab_keeps_its_view_across_prepend_and_switches_across_monos(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let row = |role: &str, text: &str| monocode_core::transcript::Row {
        role: role.into(),
        text: text.into(),
        first: true,
        sent_at: None,
        action: None,
    };
    let transcript = s.manager.read_with(visual, |m, cx| {
        m.roster.chats[&s.id].read(cx).transcript().clone()
    });
    transcript.update(visual, |t, cx| {
        t.replace_history(
            vec![
                row("user", "Newest question"),
                row("tool", "Read the file"),
                row("assistant", "Done"),
            ],
            cx,
        );
        let older = vec![
            row("user", "Older question"),
            row("assistant", "Older answer"),
        ];
        t.set_history_pager(
            Some(1),
            Some(Arc::new(move |_, _| {
                Ok(monocode_core::store::HistoryPage {
                    rows: older.clone(),
                    turns: Default::default(),
                    before: None,
                })
            })),
        );
        cx.emit(crate::transcript::MonoResponseAction::Activity(0));
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    let first_view_id = s.manager.read_with(visual, |m, _| {
        m.surfaces
            .overview
            .activity
            .as_ref()
            .unwrap()
            .view
            .entity_id()
    });

    transcript.update(visual, |t, cx| t.reveal_saved_search(0, "", cx));
    visual.run_until_parked();
    visual.refresh().unwrap();
    s.manager.read_with(visual, |m, cx| {
        let shown = m.surfaces.overview.activity.as_ref().unwrap();
        assert_eq!(shown.mono, s.id);
        assert_eq!(shown.turn, 0);
        assert_eq!(m.activity_start(cx), Some(2));
        assert_eq!(
            shown.view.entity_id(),
            first_view_id,
            "prepending older turns keeps the Activity TranscriptView"
        );
    });

    let handle: gpui::AnyWindowHandle = s.window.into();
    handle
        .update(visual, |_, w, cx| {
            s.manager
                .update(cx, |m, cx| m.create(vec![s.project.clone()], w, cx))
        })
        .unwrap();
    visual.run_until_parked();
    let (second_id, second_transcript) = s.manager.read_with(visual, |m, cx| {
        let id = m.current().unwrap().id.clone();
        (
            id.clone(),
            m.roster.chats[&id].read(cx).transcript().clone(),
        )
    });
    assert_ne!(second_id, s.id);
    s.manager.read_with(visual, |m, _| {
        assert!(m.surfaces.overview.activity.is_none())
    });

    second_transcript.update(visual, |t, cx| {
        t.replace_history(
            vec![
                row("user", "Second question"),
                row("tool", "Read the file"),
                row("assistant", "Done"),
            ],
            cx,
        );
        cx.emit(crate::transcript::MonoResponseAction::Activity(0));
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    s.manager.read_with(visual, |m, _| {
        let shown = m.surfaces.overview.activity.as_ref().unwrap();
        assert_eq!(shown.mono, second_id);
        assert_ne!(
            shown.view.entity_id(),
            first_view_id,
            "switching Monos builds a separate Activity TranscriptView even for matching content"
        );
    });
}

#[gpui::test]
fn saving_again_after_a_conflict_keeps_the_editors_text(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let soul = Field::File(format!("{}:SOUL.md", s.id));
    s.manager.update(cx, |m, cx| {
        m.surfaces.editor.section = Some(SettingsSection::Soul);
        let _ = m.soul_page(cx);
    });
    let path = PathBuf::from(mono::files::load(&s.root, &s.id, None).unwrap().dir).join("SOUL.md");
    std::fs::write(&path, "# Soul\nWritten by the agent.\n").unwrap();
    let edit = |text: &str, cx: &mut TestAppContext| {
        s.manager.update(cx, |m, cx| {
            m.surfaces.editor.fields[&soul].update(cx, |f, cx| f.set_text(text.into(), cx));
            m.save_open_file(cx);
        });
        cx.run_until_parked();
    };
    edit("# Soul\nMine.\n", cx);
    assert!(s.manager.read_with(cx, |m, _| m.error.is_some()));
    s.manager.update(cx, |m, _| m.error = None);
    edit("# Soul\nMine, again.\n", cx);
    s.manager.read_with(cx, |m, _| assert_eq!(m.error, None));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Soul\nMine, again.\n"
    );
}

#[gpui::test]
fn clearing_a_conversation_while_it_loads_keeps_it_cleared(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    s.manager.update(cx, |m, cx| {
        m.roster.remove_chat(&s.id);
        m.ensure_chat(&s.id, cx);
        m.clear_conversation(&s.id, cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        let session = m.roster.get(&s.id).unwrap().session_id.unwrap();
        assert_ne!(session, s.session);
        assert_eq!(m.roster.chats[&s.id].read(cx).summary().id, session);
    });
}

#[gpui::test]
fn clearing_a_conversation_while_its_first_chat_is_made_leaves_no_stray_session(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    cx.run_until_parked();
    let sessions = |s: &Setup| s.store.lock().unwrap().sessions().unwrap().len();
    let before = sessions(&s);
    s.manager.update(cx, |m, cx| {
        m.roster.remove_chat(&s.id);
        m.roster.get_mut(&s.id).unwrap().session_id = None;
        m.ensure_chat(&s.id, cx);
        m.clear_conversation(&s.id, cx);
    });
    cx.run_until_parked();
    assert_eq!(sessions(&s), before + 1, "only the chat it kept");
}

#[gpui::test]
fn removing_a_mono_closes_its_floating_panel_and_forgets_it(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    s.manager
        .update(cx, |m, cx| m.open_floating(s.id.clone(), cx));
    cx.run_until_parked();
    s.manager.update(cx, |m, cx| {
        assert!(m.floating_shows(&s.id, cx));
        m.roster.inflight.insert(
            s.id.clone(),
            Message {
                id: "queued".into(),
                text: "Hello".into(),
                sent_at: None,
                internal: false,
                error: None,
                attachments: Vec::new(),
            },
        );
        m.remove_mono(&s.id, cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, cx| {
        assert!(!m.floating_shows(&s.id, cx));
        assert!(m.roster.inflight.is_empty());
        assert!(!m.surfaces.backgrounds.contains_key(&s.id));
        assert!(
            !m.surfaces
                .editor
                .file_versions
                .keys()
                .any(|k| k.starts_with(&s.id))
        );
        assert!(
            !m.surfaces
                .editor
                .fields
                .keys()
                .any(|k| matches!(k, Field::File(_)))
        );
    });
}

fn habits_file(s: &Setup) -> PathBuf {
    let dir = mono::files::load(&s.root, &s.id, None).unwrap().dir;
    PathBuf::from(dir).join("habits.json")
}

#[gpui::test]
fn a_run_that_fails_to_start_gives_its_habit_back(cx: &mut TestAppContext) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let s = setup(cx);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut habit = Habit::new(
        "Triage".into(),
        "Look at the inbox".into(),
        habits::Schedule::default(),
        now,
    )
    .unwrap();
    habit.next_run_at = now - 1_000;
    habits::update(&s.root, &s.id, |all| {
        all.push(habit.clone());
        Ok(())
    })
    .unwrap();
    unload_chat(&s, "codex", &Settings::default(), cx);
    // The stored settings can't be read, so the run cannot start.
    s.store
        .lock()
        .unwrap()
        .save_setting(&monocode_core::store::keys::agent(s.session), "not json")
        .unwrap();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.tick(cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert!(m.error.is_some());
        assert_eq!(m.scheduler.active_run, None);
    });
    let saved = habits::load(&s.root, &s.id).unwrap();
    assert_eq!(saved[0].running_since, None);
    assert!(saved[0].runs.is_empty(), "the next tick records nothing");
}

#[gpui::test]
fn an_idle_tick_writes_no_habits_and_draws_no_frame(cx: &mut TestAppContext) {
    use std::os::unix::fs::MetadataExt;
    use std::time::{SystemTime, UNIX_EPOCH};
    let s = setup(cx);
    s.manager.update(cx, |m, cx| m.tick(cx));
    cx.run_until_parked();
    assert!(!habits_file(&s).exists(), "no habits, no file");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let habit = Habit::new(
        "Later".into(),
        "Not yet".into(),
        habits::Schedule::default(),
        now,
    )
    .unwrap();
    habits::update(&s.root, &s.id, |all| {
        all.push(habit.clone());
        Ok(())
    })
    .unwrap();
    let written = std::fs::metadata(habits_file(&s)).unwrap().ino();
    let frames = Arc::new(Mutex::new(0));
    let counter = frames.clone();
    let _observe =
        cx.update(|cx| cx.observe(&s.manager, move |_, _| *counter.lock().unwrap() += 1));
    s.manager.update(cx, |m, cx| {
        m.scheduler.clock_minute = monocode_core::time::now_ms() / 60_000;
        m.tick(cx);
    });
    cx.run_until_parked();
    assert_eq!(std::fs::metadata(habits_file(&s)).unwrap().ino(), written);
    assert_eq!(*frames.lock().unwrap(), 0);
}

#[gpui::test]
fn a_recorded_run_that_never_ends_costs_the_tick_nothing(cx: &mut TestAppContext) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        let mut habit = Habit::new(
            "Long".into(),
            "Watch the build".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, &s.id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    let (run, view) = s.manager.read_with(cx, |m, _| {
        let session = m.scheduler.active_run.expect("the habit runs");
        (session, m.scheduler.running[&session].view.clone())
    });
    s.manager.update(cx, |m, _| {
        m.roster.active = Some(s.id.clone());
        m.scheduler.clock_minute = now / 60_000;
        assert!(m.clock_labels_moved(now), "a working run counts seconds");
    });
    cx.update(|cx| yield_run(&view, cx));
    s.manager.update(cx, |m, cx| m.habit_changed(run, cx));
    cx.run_until_parked();
    s.manager.update(cx, |m, _| {
        assert!(m.scheduler.running[&run].recorded);
        assert!(m.needs_tick());
        // Nothing on the pages counts a recorded run's time.
        for later in [now + 1_000, now + 2_000, now + 3_000] {
            assert!(!m.clock_labels_moved(later), "no redraw per tick");
        }
    });
}

#[gpui::test]
fn only_the_first_pass_records_runs_a_restart_interrupted(cx: &mut TestAppContext) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    let claimed = |id: &str| {
        let mut habit = Habit::new(
            "Claimed".into(),
            "Elsewhere".into(),
            habits::Schedule::default(),
            now,
        )
        .unwrap();
        habit.id = id.into();
        habit.running_since = Some(now - 60_000);
        habit
    };
    habits::update(&s.root, &s.id, |all| {
        all.push(claimed("left-over"));
        Ok(())
    })
    .unwrap();
    s.manager.update(cx, |m, cx| m.tick(cx));
    cx.run_until_parked();
    let saved = habits::load(&s.root, &s.id).unwrap();
    assert_eq!(saved[0].running_since, None);
    assert_eq!(saved[0].last_outcome, Some(habits::Outcome::Interrupted));
    // The desktop app sharing habits.json claims a habit while this app runs.
    habits::update(&s.root, &s.id, |all| {
        all.push(claimed("desktop-run"));
        Ok(())
    })
    .unwrap();
    s.manager.update(cx, |m, cx| m.tick(cx));
    cx.run_until_parked();
    let saved = habits::load(&s.root, &s.id).unwrap();
    assert_eq!(saved[1].running_since, Some(now - 60_000));
    assert!(saved[1].runs.is_empty());
}

#[gpui::test]
fn a_habit_left_claimed_by_a_failed_write_is_recovered_by_the_next_pass(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    let s = setup(cx);
    s.manager.update(cx, |m, cx| m.tick(cx));
    cx.run_until_parked();
    let now = monocode_core::time::now_ms();
    let mut habit = Habit::new(
        "Claimed".into(),
        "Here".into(),
        habits::Schedule::default(),
        now,
    )
    .unwrap();
    habit.running_since = Some(now - 60_000);
    habits::update(&s.root, &s.id, |all| {
        all.push(habit.clone());
        Ok(())
    })
    .unwrap();
    let dir = habits_file(&s).parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    s.manager.update(cx, |m, cx| {
        m.release_habit(s.id.clone(), habit.id.clone(), cx)
    });
    cx.run_until_parked();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    s.manager.read_with(cx, |m, _| assert!(m.error.is_some()));
    assert_eq!(
        habits::load(&s.root, &s.id).unwrap()[0].running_since,
        habit.running_since
    );
    s.manager.update(cx, |m, cx| m.tick(cx));
    cx.run_until_parked();
    let saved = habits::load(&s.root, &s.id).unwrap();
    assert_eq!(saved[0].running_since, None);
    assert_eq!(saved[0].last_outcome, Some(habits::Outcome::Interrupted));
}

#[gpui::test]
fn a_heartbeat_waiting_for_the_inbox_holds_up_no_habit(cx: &mut TestAppContext) {
    use monocode_core::mono::heartbeat;
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    let later = now + 2 * heartbeat::IDLE_MS;
    let seeded = now - 1_000;
    heartbeat::update(&s.root, &s.id, |state| state.last_run_at = seeded).unwrap();
    // A session of the Mono's project, left alone by `later`.
    let left = s
        .store
        .lock()
        .unwrap()
        .create("codex", &s.project)
        .unwrap()
        .id;
    let mut rows = monocode_core::transcript::Transcript::default();
    rows.begin(monocode_core::transcript::Role::User);
    rows.append("lets do option B");
    s.store
        .lock()
        .unwrap()
        .write_rows(left, 0, &rows.rows)
        .unwrap();
    let handle: gpui::AnyWindowHandle = s.window.into();
    handle
        .update(cx, |_, w, cx| {
            s.manager
                .update(cx, |m, cx| m.create(vec![s.project.clone()], w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    let other = cx.update(|cx| s.manager.read(cx).current().unwrap().id.clone());
    assert_ne!(other, s.id);
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        m.scheduler.run_hooks.inbox = Some(|_, _| Box::pin(std::future::pending()));
        // Only the first Mono beats; the second one has a habit due.
        m.roster.get_mut(&other).unwrap().heartbeat_minutes = 0;
        m.check_habits(later, cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert!(m.scheduler.beating, "the heartbeat waits for its inbox");
        assert!(!m.scheduler.scheduling);
        assert_eq!(m.scheduler.active_run, None);
    });
    let mut habit = Habit::new(
        "Triage".into(),
        "Look at the builds".into(),
        habits::Schedule::default(),
        later,
    )
    .unwrap();
    habit.next_run_at = later - 1_000;
    habits::update(&s.root, &other, |all| {
        all.push(habit.clone());
        Ok(())
    })
    .unwrap();
    s.manager.update(cx, |m, cx| m.check_habits(later, cx));
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert!(m.error.is_none(), "{:?}", m.error);
        let run = &m.scheduler.running[&m.scheduler.active_run.expect("the habit runs")];
        assert_eq!(
            (run.mono.as_str(), run.habit.as_deref()),
            (other.as_str(), Some(habit.id.as_str()))
        );
    });

    // Past its deadline the heartbeat goes ahead without inbox lines, and
    // waits for the habit before it runs.
    cx.executor().advance_clock(Duration::from_secs(61));
    cx.run_until_parked();
    let state = heartbeat::load(&s.root, &s.id).unwrap();
    assert_eq!(state.last_run_at, later);
    assert_eq!(
        state.inbox_since(),
        seeded,
        "the inbox is read from where it stopped"
    );
    let habit_run = s.manager.update(cx, |m, cx| {
        assert!(!m.scheduler.beating);
        let (mono, text) = m
            .scheduler
            .beat_ready
            .clone()
            .expect("a heartbeat is ready");
        assert_eq!(mono, s.id);
        assert!(text.contains("lets do option B"), "{text}");
        // As when the habit's run ends.
        let habit_run = m.scheduler.active_run.take().unwrap();
        m.check_habits(monocode_core::time::now_ms(), cx);
        habit_run
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert_eq!(m.scheduler.beat_ready, None);
        let run = m.scheduler.active_run.expect("the heartbeat runs");
        assert_ne!(run, habit_run);
        let run = &m.scheduler.running[&run];
        assert_eq!(
            (run.mono.as_str(), run.habit.as_deref()),
            (s.id.as_str(), None)
        );
    });
}

#[gpui::test]
fn a_prepared_heartbeat_waits_for_a_busy_mono_and_is_dropped_once_heartbeats_are_off(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    s.manager.update(cx, |m, cx| {
        hold_runs(m);
        // Prepared while a habit ran; the user then wrote to the Mono.
        m.scheduler.beat_ready = Some((s.id.clone(), "Check for follow-ups".into()));
        m.roster.get_mut(&s.id).unwrap().outbox.push(Message {
            id: "queued".into(),
            text: "Are you there?".into(),
            sent_at: None,
            internal: false,
            error: None,
            attachments: Vec::new(),
        });
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    s.manager.update(cx, |m, cx| {
        assert_eq!(m.scheduler.active_run, None, "the Mono's chat goes first");
        assert!(m.scheduler.beat_ready.is_some());
        let mono = m.roster.get_mut(&s.id).unwrap();
        mono.outbox.clear();
        mono.heartbeat_minutes = 0;
        m.check_habits(now, cx);
    });
    cx.run_until_parked();
    s.manager.read_with(cx, |m, _| {
        assert!(m.error.is_none(), "{:?}", m.error);
        assert_eq!(m.scheduler.active_run, None, "heartbeats were turned off");
        assert_eq!(m.scheduler.beat_ready, None);
    });
}

fn call(
    s: &Setup,
    request: &str,
    action: &str,
    input: Value,
    cx: &mut TestAppContext,
) -> mpsc::Receiver<Result<Value, String>> {
    let (reply, rx) = mpsc::channel();
    let call = mono::bridge::Call {
        session: s.session,
        request_id: request.into(),
        action: action.into(),
        input,
        reply,
    };
    s.manager.update(cx, |m, cx| m.app_call(call, cx));
    cx.run_until_parked();
    rx
}
#[gpui::test]
fn the_settings_dialog_is_centred_with_navigation_rows_aligned(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let dialog = visual.debug_bounds("mono-settings-dialog").unwrap();
    let nav = visual.debug_bounds("mono-settings-navigation").unwrap();
    let viewport = s
        .window
        .update(visual, |_, w, _| w.viewport_size())
        .unwrap();
    assert!(dialog.size.width <= viewport.width);
    assert!((dialog.center().x - viewport.width / 2.).abs() <= px(1.));
    assert!(nav.left() >= dialog.left() && nav.right() < dialog.right());
    let rows = [
        (
            "mono-settings-General",
            "mono-settings-icon-General",
            "mono-settings-label-General",
        ),
        (
            "mono-settings-Soul",
            "mono-settings-icon-Soul",
            "mono-settings-label-Soul",
        ),
        (
            "mono-settings-Memory",
            "mono-settings-icon-Memory",
            "mono-settings-label-Memory",
        ),
    ];
    let mut shapes = Vec::new();
    for (row, icon, label) in rows {
        let row = visual.debug_bounds(row).unwrap();
        let icon = visual.debug_bounds(icon).unwrap();
        let label = visual.debug_bounds(label).unwrap();
        assert!(row.left() >= nav.left() && row.right() <= nav.right());
        assert!(icon.left() > row.left() && label.left() >= icon.right());
        shapes.push((
            row.size.height,
            icon.left() - row.left(),
            label.left() - icon.right(),
        ));
    }
    assert!(
        shapes.windows(2).all(|pair| pair[0] == pair[1]),
        "navigation rows differ: {shapes:?}"
    );
    let look = visual.debug_bounds("mono-look").unwrap();
    assert_eq!(look.size.width, look.size.height);
    let name = visual.debug_bounds("mono-name-field").unwrap();
    assert!(name.size.width > name.size.height);
}

#[gpui::test]
fn settings_color_popover_follows_its_mascot_when_the_window_resizes(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| {
        crate::shell::bind_keys(cx);
        crate::popover::bind(cx);
    });
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let face = visual.debug_bounds("mono-look").unwrap();
    visual.simulate_click(face.center(), Default::default());
    visual.run_until_parked();
    for size in [
        gpui::size(px(1300.), px(900.)),
        gpui::size(px(1050.), px(760.)),
    ] {
        visual.simulate_resize(size);
        visual.run_until_parked();
        let face = visual.debug_bounds("mono-look").unwrap();
        let picker = visual.debug_bounds("mono-settings-look-picker").unwrap();
        assert!((picker.center().x - face.center().x).abs() <= px(1.));
        assert!(picker.top() >= face.bottom());
    }
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.update(|_, cx| {
        let m = s.manager.read(cx);
        assert!(m.surfaces.overlays.picker.is_none());
        assert!(m.surfaces.editor.section.is_some());
    });
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.update(|_, cx| assert!(s.manager.read(cx).surfaces.editor.section.is_none()));
}

#[gpui::test]
fn memory_editor_saves_with_enter_and_stays_open_for_the_next_fact(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(input::bind);
    s.window
        .update(cx, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = Some(SettingsSection::Memory);
                m.surfaces.editor.memory_adding = true;
                cx.notify();
            })
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    s.window
        .update(visual, |_, w, cx| {
            let field = s.manager.read(cx).surfaces.editor.fields[&Field::NewMemory].clone();
            w.focus(&field.focus_handle(cx), cx);
        })
        .unwrap();
    visual.simulate_input("Keep UI aligned with React.");
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    assert!(
        mono::files::read(&s.root, &s.id, None, "MEMORY.md")
            .unwrap()
            .text
            .unwrap()
            .contains("Keep UI aligned with React.")
    );
    visual.update(|_, cx| {
        let m = s.manager.read(cx);
        assert!(m.surfaces.editor.memory_adding);
        assert!(
            m.surfaces.editor.fields[&Field::NewMemory]
                .read(cx)
                .text()
                .is_empty()
        );
    });
}

#[gpui::test]
fn overview_activity_returns_to_its_previous_tab_and_uses_the_shared_reveal(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    s.window
        .update(cx, |_, window, cx| {
            s.manager.update(cx, |m, cx| {
                m.select_overview(OverviewTab::Documents, cx);
                assert!(m.surfaces.overview.reveal.is_some());
                m.select_overview(OverviewTab::Activity, cx);
                assert!(m.surfaces.overview.previous == OverviewTab::Documents);
                m.select_overview(m.surfaces.overview.previous, cx);
                assert!(m.surfaces.overview.tab == OverviewTab::Documents);
                cx.set_reduce_motion(true);
                assert!(
                    m.surfaces
                        .overview
                        .reveal
                        .as_ref()
                        .unwrap()
                        .progress(OverviewTab::Documents, window, cx)
                        .is_none()
                );
            });
        })
        .unwrap();
}

#[gpui::test]
fn floating_chat_opens_after_releasing_the_manager_and_shares_the_runtime(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| {
        s.manager
            .update(cx, |m, cx| m.open_floating(s.id.clone(), cx))
    });
    cx.run_until_parked();
    cx.update(|cx| {
        s.manager
            .update(cx, |m, cx| m.open_floating(s.id.clone(), cx))
    });
    cx.run_until_parked();
    cx.update(|cx| {
        let manager = s.manager.read(cx);
        assert_eq!(manager.floating.windows.len(), 1);
        assert_eq!(manager.roster.chats.len(), 1);
        assert!(manager.roster.chats.contains_key(&s.id));
        // The panel owns the chat; the workspace draws a placeholder rather
        // than the same transcript in a second window.
        assert!(manager.floating_shows(&s.id, cx));
    });
    cx.update(|cx| {
        s.manager
            .update(cx, |m, cx| m.hide_floating(&s.id.clone(), cx))
    });
    cx.run_until_parked();
    cx.update(|cx| assert!(!s.manager.read(cx).floating_shows(&s.id, cx)));
}

fn switch_model_keys() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd-."
    } else {
        "ctrl-."
    }
}

#[gpui::test]
fn switch_model_opens_the_recent_models_in_the_monos_composer(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(crate::shell::bind_keys);
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let chat = s.manager.read_with(visual, |m, _| m.chat().unwrap());
    s.window
        .update(visual, |_, window, cx| {
            window.focus(&chat.read(cx).input().focus_handle(cx), cx)
        })
        .unwrap();
    visual.run_until_parked();
    visual.simulate_keystrokes(switch_model_keys());
    visual.run_until_parked();
    assert!(
        chat.read_with(visual, |chat, _| chat.mono_menus_open().1),
        "Cmd+. opens the recent models over the Mono's composer"
    );
    visual.simulate_keystrokes(switch_model_keys());
    visual.run_until_parked();
    assert!(!chat.read_with(visual, |chat, _| chat.mono_menus_open().1));
}

#[gpui::test]
fn switch_model_opens_the_recent_models_in_the_floating_chat(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(crate::shell::bind_keys);
    cx.update(|cx| {
        s.manager
            .update(cx, |m, cx| m.open_floating(s.id.clone(), cx))
    });
    cx.run_until_parked();
    let (panel, chat) = cx.update(|cx| {
        let manager = s.manager.read(cx);
        (
            manager.floating.windows[0],
            manager.roster.chats[&s.id].clone(),
        )
    });
    let visual = &mut gpui::VisualTestContext::from_window(panel, cx);
    visual.run_until_parked();
    visual.simulate_keystrokes(switch_model_keys());
    visual.run_until_parked();
    assert!(
        chat.read_with(visual, |chat, _| chat.mono_menus_open().1),
        "Cmd+. opens the recent models in the floating Mono chat"
    );
    // The workspace leaves a chat that a floating panel owns alone.
    s.window
        .update(visual, |shell, _, cx| {
            assert!(shell.shortcut_conversation(cx).is_none())
        })
        .unwrap();
}

fn change_effort_keys() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd-/"
    } else {
        "ctrl-/"
    }
}

fn effort_model() -> monocode_core::catalog::Model {
    monocode_core::catalog::Model {
        alias_target: None,
        id: "gpt-effort".into(),
        name: "GPT Effort".into(),
        efforts: vec!["low".into(), "high".into()],
        default_effort: Some("high".into()),
        fast: false,
        thinking: false,
        default: true,
        tiers: Vec::new(),
        controls: Vec::new(),
    }
}

#[gpui::test]
fn change_effort_opens_the_effort_menu_in_the_monos_composer(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(crate::shell::bind_keys);
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let chat = s.manager.read_with(visual, |m, _| m.chat().unwrap());
    chat.update(visual, |chat, cx| {
        chat.use_catalog_model(effort_model());
        cx.notify();
    });
    s.window
        .update(visual, |_, window, cx| {
            window.focus(&chat.read(cx).input().focus_handle(cx), cx)
        })
        .unwrap();
    visual.run_until_parked();
    visual.simulate_keystrokes(change_effort_keys());
    visual.run_until_parked();
    assert!(
        chat.read_with(visual, |chat, _| chat.mono_menus_open().1),
        "Cmd+/ opens the effort menu over the Mono's composer"
    );
    visual.simulate_keystrokes(change_effort_keys());
    visual.run_until_parked();
    assert!(!chat.read_with(visual, |chat, _| chat.mono_menus_open().1));
}

#[gpui::test]
fn change_effort_opens_the_effort_menu_in_the_floating_chat(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(crate::shell::bind_keys);
    cx.update(|cx| {
        s.manager
            .update(cx, |m, cx| m.open_floating(s.id.clone(), cx))
    });
    cx.run_until_parked();
    let (panel, chat) = cx.update(|cx| {
        let manager = s.manager.read(cx);
        (
            manager.floating.windows[0],
            manager.roster.chats[&s.id].clone(),
        )
    });
    chat.update(cx, |chat, cx| {
        chat.use_catalog_model(effort_model());
        cx.notify();
    });
    let visual = &mut gpui::VisualTestContext::from_window(panel, cx);
    visual.run_until_parked();
    visual.simulate_keystrokes(change_effort_keys());
    visual.run_until_parked();
    assert!(
        chat.read_with(visual, |chat, _| chat.mono_menus_open().1),
        "Cmd+/ opens the effort menu in the floating Mono chat"
    );
    // The workspace leaves a chat that a floating panel owns alone.
    s.window
        .update(visual, |shell, _, cx| {
            assert!(shell.shortcut_conversation(cx).is_none())
        })
        .unwrap();
}

#[gpui::test]
fn a_floating_panel_tells_the_shell_only_when_its_selection_changes(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| {
        s.manager
            .update(cx, |m, cx| m.open_floating(s.id.clone(), cx))
    });
    cx.run_until_parked();
    let syncs = |cx: &mut TestAppContext| s.manager.read_with(cx, |m, _| m.floating.shell_syncs);
    let opened = syncs(cx);
    assert!(opened > 0, "the shell hears about the panel it now shows");
    for _ in 0..5 {
        s.manager.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
    assert_eq!(syncs(cx), opened, "a repaint is not a selection change");
    cx.update(|cx| {
        s.manager.update(cx, |m, cx| {
            let other = m.create_floating(Vec::new(), cx);
            m.open_floating(other, cx);
        })
    });
    cx.run_until_parked();
    assert!(syncs(cx) > opened, "a panel on another Mono is a change");
}

#[gpui::test]
fn floating_chat_leaves_the_workspace_selection_alone(cx: &mut TestAppContext) {
    let s = setup(cx);
    let other = cx.update(|cx| {
        s.manager.update(cx, |m, cx| {
            let before = m.roster.active.clone();
            let id = m.create_floating(Vec::new(), cx);
            assert_eq!(
                m.roster.active, before,
                "a panel's new Mono stays out of the workspace"
            );
            m.open_floating(id.clone(), cx);
            assert_eq!(m.roster.active, before);
            id
        })
    });
    cx.run_until_parked();
    cx.update(|cx| {
        let manager = s.manager.read(cx);
        assert!(manager.floating_shows(&other, cx));
        assert!(!manager.floating_shows(&s.id, cx));
    });
}

#[gpui::test]
fn note_actions_preserve_tags_when_updating_the_body(cx: &mut TestAppContext) {
    let s = setup(cx);
    let note = call(
        &s,
        "note-create",
        "notes.write",
        json!({"title":"QA note","body":"First","tags":["work","mono"]}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    let updated = call(
        &s,
        "note-update",
        "notes.write",
        json!({"id":note["id"],"title":"QA note","body":"Second"}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    assert_eq!(updated["tags"], json!(["work", "mono"]));
    assert_eq!(updated["body"], "Second");
}
#[gpui::test]
fn identity_and_context_editors_survive_switches_and_save_to_their_own_files(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    cx.update(|cx| {
        s.manager.update(cx, |m, cx| {
            m.surfaces.editor.section = Some(SettingsSection::Soul);
            let _ = m.soul_page(cx);
            let key = Field::File(format!("{}:SOUL.md", s.id));
            m.surfaces.editor.fields[&key].update(cx, |f, cx| {
                f.set_text("# Soul\nKeep replies concise.\n".into(), cx)
            });
            m.save_open_file(cx);
        })
    });
    cx.run_until_parked();
    assert_eq!(
        mono::files::read(&s.root, &s.id, None, "SOUL.md")
            .unwrap()
            .text
            .as_deref(),
        Some("# Soul\nKeep replies concise.\n")
    );
    let saved = Roster::load(&locked(&s.store).unwrap()).unwrap();
    assert_eq!(saved.monos.len(), 1);
    assert_eq!(saved.monos[0].session_id, Some(s.session));
    assert!(saved.hidden_sessions.contains(&s.session));
    let handle: gpui::AnyWindowHandle = s.window.into();
    handle
        .update(cx, |_, w, cx| {
            s.manager
                .update(cx, |m, cx| m.create(vec![s.project.clone()], w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    cx.update(|cx| {
        s.manager.update(cx, |m, cx| {
            let mono = m.current().unwrap().clone();
            assert_ne!(mono.id, s.id);
            assert_ne!(mono.mascot, m.roster.get(&s.id).unwrap().mascot);
            m.surfaces.editor.section = Some(SettingsSection::Soul);
            let _ = m.soul_page(cx);
            let key = Field::File(format!("{}:SOUL.md", mono.id));
            assert!(
                !m.surfaces.editor.fields[&key]
                    .read(cx)
                    .text()
                    .contains("Keep replies concise")
            );
        })
    });
}
#[gpui::test]
fn app_receipt_lookup_does_not_wait_for_storage_on_the_ui_thread(cx: &mut TestAppContext) {
    let s = setup(cx);
    let store = s.store.clone();
    let (held, acquired) = mpsc::sync_channel(0);
    let (release, released) = mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = store.lock().unwrap();
        held.send(()).unwrap();
        // A regression must fail rather than hang the whole test suite.
        released.recv_timeout(Duration::from_secs(2)).is_ok()
    });
    acquired.recv().unwrap();
    let (reply, response) = mpsc::channel();
    let call = mono::bridge::Call {
        session: s.session,
        request_id: "contended-lookup".into(),
        action: "sessions.list".into(),
        input: json!({}),
        reply,
    };
    s.manager
        .update(cx, |manager, cx| manager.app_call(call, cx));
    assert!(response.try_recv().is_err());
    let _ = release.send(());
    assert!(
        holder.join().unwrap(),
        "app request blocked the UI waiting for the store"
    );
    cx.run_until_parked();
    assert!(response.try_recv().unwrap().is_ok());
}

#[gpui::test]
fn durable_app_receipts_survive_cache_eviction_and_invalid_receipts_do_not_repeat_mutations(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let input = json!({"name":"Digest","instructions":"Summarize changes","schedule":{"kind":"daily","time":"09:00"}});
    let first = call(&s, "durable-habit", "habits.add", input.clone(), cx)
        .try_recv()
        .unwrap()
        .unwrap();
    s.manager.update(cx, |m, _| m.host.ledger.forget_cached());
    let retry = call(&s, "durable-habit", "habits.add", input, cx)
        .try_recv()
        .unwrap()
        .unwrap();
    assert_eq!(first, retry);
    assert_eq!(habits::load(&s.root, &s.id).unwrap().len(), 1);
    assert!(
        call(
            &s,
            "durable-habit",
            "habits.add",
            json!({"name":"different"}),
            cx
        )
        .try_recv()
        .unwrap()
        .is_err()
    );
    let key = monocode_core::store::keys::app_receipt(s.session, "corrupt-habit");
    locked(&s.store)
        .unwrap()
        .save_setting(&key, "invalid receipt")
        .unwrap();
    let error = call(&s, "corrupt-habit", "habits.add", json!({"name":"Another","instructions":"Summarize changes","schedule":{"kind":"daily","time":"09:00"}}), cx).try_recv().unwrap().unwrap_err();
    assert!(error.contains("Could not read app result"));
    assert_eq!(habits::load(&s.root, &s.id).unwrap().len(), 1);
}

#[gpui::test]
fn app_actions_are_project_scoped_and_mutation_retries_are_idempotent(cx: &mut TestAppContext) {
    let s = setup(cx);
    assert!(
        call(
            &s,
            "outside",
            "sessions.list",
            json!({"project":"/not-assigned"}),
            cx
        )
        .try_recv()
        .unwrap()
        .is_err()
    );
    let input = json!({"name":"Morning digest","instructions":"Summarize changes without editing","schedule":{"kind":"daily","time":"09:00"}});
    let first = call(&s, "habit", "habits.add", input.clone(), cx)
        .try_recv()
        .unwrap()
        .unwrap();
    let retry = call(&s, "habit", "habits.add", input, cx)
        .try_recv()
        .unwrap()
        .unwrap();
    assert_eq!(first, retry);
    assert_eq!(habits::load(&s.root, &s.id).unwrap().len(), 1);
    assert!(
        call(&s, "habit", "habits.add", json!({"name":"different"}), cx)
            .try_recv()
            .unwrap()
            .is_err()
    );
    let start=call(&s,"draft","sessions.start",json!({"project":s.project,"prompt":"Review the project","title":"Review draft","draft":true}),cx).try_recv().unwrap().unwrap();
    let child = start["sessionId"].as_i64().unwrap();
    cx.update(|cx| {
        let m = s.manager.read(cx);
        assert_eq!(m.roster.get(&s.id).unwrap().launches.len(), 1);
        let owner = m.owner.upgrade().unwrap();
        let view = owner.read(cx).mono_session_entity(child).unwrap();
        // A draft launch opens with its prompt in the composer.
        assert!(view.read(cx).has_unsent_draft());
        assert_eq!(
            view.read(cx).input().read(cx).text().as_ref(),
            "Review the project"
        );
        assert_eq!(
            locked(&s.store)
                .unwrap()
                .composer_draft(child)
                .unwrap()
                .unwrap()
                .text,
            "Review the project"
        );
        assert!(!view.read(cx).is_busy());
        assert!(m.hidden_session(child));
    });
}
#[gpui::test]
fn mono_launches_ignore_tab_reveal_and_keep_the_current_chat(cx: &mut TestAppContext) {
    let s = setup(cx);
    let before = s
        .window
        .update(cx, |shell, _, _| shell.workspace.open_sessions())
        .unwrap();
    for show in [false, true] {
        s.manager
            .update(cx, |m, cx| m.sidebar_preferences(&s.id, show, false, cx));
        let started = call(
            &s,
            if show {
                "listed-reveal"
            } else {
                "hidden-reveal"
            },
            "sessions.start",
            json!({"project":s.project,"prompt":"Test quietly","draft":true,"reveal":true}),
            cx,
        )
        .try_recv()
        .unwrap()
        .unwrap();
        let child = started["sessionId"].as_i64().unwrap();
        s.window
            .update(cx, |shell, _, cx| {
                assert_eq!(
                    shell.workspace.open_sessions(),
                    before,
                    "a Mono launch must not create or select a tab"
                );
                assert!(
                    shell.mono_session_entity(child).is_some(),
                    "the background session still exists"
                );
                let m = s.manager.read(cx);
                assert_eq!(m.roster.active.as_deref(), Some(s.id.as_str()));
                assert_eq!(m.hidden_session(child), !show);
            })
            .unwrap();
    }
}

#[gpui::test]
fn a_launch_card_follows_its_project_being_renamed(cx: &mut TestAppContext) {
    let s = setup(cx);
    let started = call(
        &s,
        "launch-card",
        "sessions.start",
        json!({"project":s.project,"prompt":"Check the build","draft":true}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    let child = started["sessionId"].as_i64().unwrap();
    s.manager.update(cx, |m, cx| m.refresh_cards(cx));
    cx.run_until_parked();
    let shown = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let chat = s.manager.read(cx).chat().unwrap();
            let transcript = chat.read(cx).transcript();
            transcript
                .read(cx)
                .launch_view(child)
                .map(|v| v.project.clone())
        })
    };
    assert_eq!(
        shown(cx).as_deref(),
        Some(monocode_core::util::paths::basename(&s.project).as_str())
    );
    cx.update(|cx| {
        let appearances = crate::appearances::Appearances::global(cx);
        appearances.update(cx, |appearances, cx| {
            let appearance = monocode_core::project_appearance::ProjectAppearance {
                name: "Atlas".into(),
                ..Default::default()
            };
            appearances.set(s.project.clone(), appearance, cx)
        });
    });
    cx.run_until_parked();
    assert_eq!(shown(cx).as_deref(), Some("Atlas"));
}

#[gpui::test]
fn internal_completion_queue_stays_hidden_until_delivery_fails(cx: &mut TestAppContext) {
    let s = setup(cx);
    let handle: gpui::AnyWindowHandle = s.window.into();
    handle
        .update(cx, |_, window, cx| {
            s.manager.update(cx, |m, cx| {
                m.dismiss_settings(window, cx);
                m.roster.get_mut(&s.id).unwrap().outbox.push(Message {
                    id: "completion".into(),
                    text: "[Delegated work completed]".into(),
                    internal: true,
                    sent_at: None,
                    error: None,
                    attachments: Vec::new(),
                });
                // Keep the notification queued without starting a provider.
                m.configure_chat(&s.id, cx);
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(
        visual.debug_bounds("mono-internal-queue").is_none(),
        "a routine completion must not flash a Pending card in the composer"
    );
    s.manager.update(visual, |m, cx| {
        m.roster.get_mut(&s.id).unwrap().outbox[0].error = Some("Delivery failed".into());
        m.configure_chat(&s.id, cx);
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(
        visual.debug_bounds("mono-internal-queue").is_some(),
        "a failed notification keeps its retry and discard controls"
    );
}

#[gpui::test]
fn sidebar_hidden_launches_still_list_in_the_mono_panel_after_a_restart(cx: &mut TestAppContext) {
    let s = setup(cx);
    let started = call(
        &s,
        "hidden-launch",
        "sessions.start",
        json!({"project":s.project,"prompt":"Review quietly","title":"Quiet review","draft":true}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    let child = started["sessionId"].as_i64().unwrap();
    let owner = cx.update(|cx| s.manager.read(cx).owner.upgrade().unwrap());
    cx.update(|cx| {
        assert!(s.manager.read(cx).hidden_session(child));
        owner.update(cx, |shell, _| shell.mono_forget_session(child));
        assert!(owner.read(cx).mono_session_view(child, cx).is_none());
    });
    s.manager.update(cx, |m, cx| m.configure_chat(&s.id, cx));
    cx.run_until_parked();
    cx.update(|cx| {
        let view = owner
            .read(cx)
            .mono_session_view(child, cx)
            .expect("the launch lists again");
        assert!(view.title.contains("Quiet review"), "{}", view.title);
        assert!(
            owner
                .update(cx, |shell, cx| shell.ensure_session(child, cx))
                .is_some()
        );
        assert!(s.manager.read(cx).hidden_session(child));
    });
}
#[gpui::test]
fn mono_app_launch_visibility_can_be_toggled_and_survives_roster_reload(cx: &mut TestAppContext) {
    let s = setup(cx);
    let started = call(
        &s,
        "visibility-draft",
        "sessions.start",
        json!({"project":s.project,"prompt":"Review quietly","draft":true}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    let child = started["sessionId"].as_i64().unwrap();
    cx.update(|cx| assert!(s.manager.read(cx).hidden_session(child)));
    s.manager
        .update(cx, |m, cx| m.sidebar_preferences(&s.id, true, true, cx));
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(!s.manager.read(cx).hidden_session(child));
        assert!(s.manager.read(cx).is_mono_session(s.session));
    });
    assert!(
        mono::Roster::load(&locked(&s.store).unwrap())
            .unwrap()
            .get(&s.id)
            .unwrap()
            .show_started_sessions_in_sidebar
    );
    s.manager
        .update(cx, |m, cx| m.sidebar_preferences(&s.id, false, false, cx));
    cx.run_until_parked();
    cx.update(|cx| assert!(s.manager.read(cx).hidden_session(child)));
    assert!(
        !mono::Roster::load(&locked(&s.store).unwrap())
            .unwrap()
            .get(&s.id)
            .unwrap()
            .show_started_sessions_in_sidebar
    );
}
#[gpui::test]
fn a_folder_the_user_named_like_the_mono_is_not_taken_over(cx: &mut TestAppContext) {
    let s = setup(cx);
    let (kept, owner) = summary_only_session(&s, cx);
    let label = cx.update(|cx| s.manager.read(cx).roster.get(&s.id).unwrap().label());
    let user_folder = cx.update(|cx| {
        let mut groups = owner.read(cx).mono_groups(&s.project);
        let id = groups
            .create_folder(&[kept], monocode_core::util::ids::new_id())
            .unwrap();
        groups.rename_folder(&id, &label);
        owner.update(cx, |shell, cx| {
            shell.mono_apply_groups(s.project.clone(), groups, cx)
        });
        id
    });
    s.manager
        .update(cx, |m, cx| m.sidebar_preferences(&s.id, true, true, cx));
    let start = |name: &str, cx: &mut TestAppContext| {
        let started = call(
            &s,
            name,
            "sessions.start",
            json!({"project":s.project,"prompt":"Review","draft":true}),
            cx,
        )
        .try_recv()
        .unwrap()
        .unwrap();
        started["sessionId"].as_i64().unwrap()
    };
    let (first, second) = (start("first", cx), start("second", cx));
    cx.run_until_parked();
    cx.update(|cx| {
        let groups = owner.read(cx).mono_groups(&s.project);
        assert_eq!(groups.folder(&user_folder).unwrap().session_ids, [kept]);
        let own = groups.folder_of(first).expect("grouped").id.clone();
        assert_ne!(own, user_folder);
        assert_eq!(groups.folder_of(second).unwrap().id, own);
        let mono = s.manager.read(cx).roster.get(&s.id).unwrap().clone();
        let key = monocode_core::util::paths::path_key(&s.project);
        assert_eq!(mono.sidebar_folders.get(&key), Some(&own));
    });
    assert_eq!(
        mono::Roster::load(&locked(&s.store).unwrap())
            .unwrap()
            .get(&s.id)
            .unwrap()
            .sidebar_folders
            .len(),
        1
    );
}
#[gpui::test]
fn queued_messages_are_saved_before_dispatch_and_do_not_run_while_blocked(cx: &mut TestAppContext) {
    let s = setup(cx);
    let message = monocode_core::util::ids::new_id();
    cx.update(|cx| {
        s.manager.update(cx, |m, cx| {
            m.roster.get_mut(&s.id).unwrap().outbox.push(Message {
                sent_at: None,
                id: message.clone(),
                text: "Keep this queued".into(),
                internal: false,
                error: Some("Retry required".into()),
                attachments: Vec::new(),
            });
            m.save(cx);
            m.configure_chat(&s.id, cx);
        })
    });
    cx.run_until_parked();
    let saved = Roster::load(&locked(&s.store).unwrap()).unwrap();
    assert_eq!(saved.monos[0].outbox[0].id, message);
    assert_eq!(
        locked(&s.store)
            .unwrap()
            .load(s.session)
            .unwrap()
            .rows
            .len(),
        0
    );
}

#[gpui::test]
fn chat_composer_matches_the_session_box_and_opens_the_model_list(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let handle: gpui::AnyWindowHandle = s.window.into();
    handle
        .update(cx, |_, w, cx| {
            s.manager.update(cx, |m, cx| m.dismiss_settings(w, cx));
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let field = visual.debug_bounds("mono-composer").unwrap();
    let send = visual.debug_bounds("mono-send").unwrap();
    let attach = visual.debug_bounds("mono-attach").unwrap();
    let model = visual.debug_bounds("mono-model").unwrap();
    // A click anywhere in the box, toolbar included, focuses the field.
    let toolbar = visual.debug_bounds("mono-composer-toolbar").unwrap();
    for point in [
        gpui::point(toolbar.center().x, toolbar.top() + px(13.)),
        gpui::point(send.left() - px(4.), toolbar.top() + px(13.)),
    ] {
        handle.update(visual, |_, w, cx| w.blur(cx)).unwrap();
        visual.simulate_click(point, Default::default());
        visual.run_until_parked();
        let chat = visual.update(|_, cx| s.manager.read(cx).chat().unwrap());
        assert!(
            handle
                .update(visual, |_, w, cx| chat
                    .read(cx)
                    .input()
                    .focus_handle(cx)
                    .is_focused(w))
                .unwrap(),
            "a click at {point:?} focuses the composer"
        );
    }
    // One line: the session composer's 84px box; send sits 10px above the border.
    assert_eq!(field.size.height, px(84.));
    assert_eq!(field.bottom() - send.bottom(), px(11.));
    // The session composer's box: the model picker and send inside it,
    // attach underneath on the left.
    assert!(field.contains(&send.center()));
    assert!(field.contains(&model.center()));
    assert!(model.right() < send.left());
    assert!(attach.top() >= field.bottom());
    assert_eq!(attach.size, gpui::size(px(26.), px(26.)));
    let meter = visual.debug_bounds("mono-context-meter").unwrap();
    assert!(
        (f32::from(meter.center().x) - f32::from(send.center().x)).abs() < 0.5,
        "the context meter sits under send: {meter:?} vs {send:?}"
    );
    let chat = visual.update(|_, cx| s.manager.read(cx).chat().unwrap());
    for draft in [
        "".to_owned(),
        "First line\nSecond line".to_owned(),
        "A message that wraps automatically. ".repeat(40),
        "".to_owned(),
    ] {
        chat.update(visual, |chat, cx| {
            chat.input()
                .update(cx, |input, cx| input.set_text(draft, cx));
        });
        visual.run_until_parked();
        visual.refresh().unwrap();
        let field = visual.debug_bounds("mono-composer").unwrap();
        let send = visual.debug_bounds("mono-send").unwrap();
        let attach = visual.debug_bounds("mono-attach").unwrap();
        assert!(field.contains(&send.center()));
        assert!(attach.top() >= field.bottom());
    }
    handle
        .update(visual, |_, w, cx| {
            chat.update(cx, |c, cx| c.toggle_model_menu(w, cx))
        })
        .unwrap();
    visual.run_until_parked();
    visual.update(|_, cx| {
        let (models, menu) = chat.read(cx).mono_menus_open();
        assert!(models, "the trigger opens the model list itself");
        assert!(!menu, "not the session composer's settings menu");
    });
}

#[gpui::test]
fn details_tabs_share_the_session_titlebar_in_both_layouts(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| {
        cx.set_reduce_motion(true);
        crate::shell::bind_keys(cx);
    });
    let session = s
        .window
        .update(cx, |shell, w, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.focus_active(w, cx);
                cx.notify();
            });
            shell.workspace.active.unwrap()
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    for classic in [false, true] {
        s.window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_boxy_frame(classic);
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        let panel = visual.debug_bounds("right-panel-frame").unwrap();
        let tabs = visual.debug_bounds("mono-overview-tabs").unwrap();
        let toggle = visual.debug_bounds("toggle-right-panel").unwrap();
        let title_tabs = visual.debug_bounds("title-tab-strip").unwrap();
        assert!((tabs.top() - title_tabs.top()).abs() <= px(0.5));
        assert_eq!(tabs.size.height, px(TITLE_BAR_HEIGHT));
        assert_eq!(
            tabs.left(),
            panel.left() + px(if classic { 6. } else { 7. })
        );
        let activity = visual.debug_bounds("mono-activity").unwrap();
        let search = visual.debug_bounds("titlebar-file-search").unwrap();
        assert_eq!(search.left() - activity.right(), px(6.));
        assert_eq!(toggle.left() - search.right(), px(4.));
        assert!(tabs.bottom() <= panel.top() + px(if classic { TITLE_BAR_HEIGHT } else { 0. }));
        assert_eq!(
            visual.debug_bounds("mono-dashboard").unwrap().top(),
            panel.top() + px(if classic { TITLE_BAR_HEIGHT } else { 0. })
        );
        assert!(
            visual.debug_bounds("mono-overview-toggle").is_none(),
            "only the shell owns the panel toggle"
        );
        assert!(title_tabs.right() <= tabs.left());
        s.window
            .update(visual, |shell, w, cx| shell.open(session, w, cx))
            .unwrap();
        visual.run_until_parked();
        if !s
            .window
            .update(visual, |shell, _, _| shell.workspace.right_panel_open)
            .unwrap()
        {
            let button = visual.debug_bounds("toggle-right-panel").unwrap();
            visual.simulate_click(button.center(), Default::default());
            visual.run_until_parked();
        }
        assert_eq!(
            visual.debug_bounds("toggle-right-panel").unwrap(),
            toggle,
            "the toggle stays put when changing tab types"
        );
        let selector = if classic {
            "right-panel-explorer"
        } else {
            "project-tabs-separator"
        };
        assert_eq!(
            visual.debug_bounds(selector).unwrap().center().y,
            tabs.center().y
        );
        s.window
            .update(visual, |_, w, cx| {
                s.manager.update(cx, |m, cx| m.open(&s.id, w, cx))
            })
            .unwrap();
        visual.run_until_parked();
    }
}

#[gpui::test]
fn titlebar_details_tabs_switch_pages_and_keep_activity_and_habit_actions(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    s.window
        .update(cx, |shell, _, cx| {
            shell.workspace.set_right_panel_width(400.);
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                cx.notify();
            })
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    for (selector, tab) in [
        ("mono-overview-Documents", OverviewTab::Documents),
        ("mono-overview-Habits", OverviewTab::Habits),
    ] {
        let button = visual.debug_bounds(selector).unwrap();
        visual.simulate_click(button.center(), Default::default());
        visual.run_until_parked();
        assert!(
            s.manager
                .read_with(visual, |m, _| m.surfaces.overview.tab == tab)
        );
        assert!(visual.debug_bounds(selector).unwrap().size.width > px(26.));
    }
    let add = visual.debug_bounds("mono-new-habit").unwrap();
    visual.simulate_click(add.center(), Default::default());
    visual.run_until_parked();
    assert!(s.manager.read_with(visual, |m, _| matches!(
        m.surfaces.overview.route,
        Some(Route::NewHabit)
    )));
    assert!(visual.debug_bounds("mono-overview-tabs").is_some());
    let sessions = visual.debug_bounds("mono-overview-Sessions").unwrap();
    visual.simulate_click(sessions.center(), Default::default());
    visual.run_until_parked();
    assert!(
        s.manager
            .read_with(visual, |m, _| m.surfaces.overview.route.is_none()
                && m.surfaces.overview.tab == OverviewTab::Sessions)
    );
    for expected in [OverviewTab::Activity, OverviewTab::Sessions] {
        let activity = visual.debug_bounds("mono-activity").unwrap();
        visual.simulate_click(activity.center(), Default::default());
        visual.run_until_parked();
        assert!(
            s.manager
                .read_with(visual, |m, _| m.surfaces.overview.tab == expected)
        );
    }
}

#[gpui::test]
fn titlebar_divider_resizes_mono_details_and_closed_panels_keep_the_corner(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    s.window
        .update(cx, |shell, _, cx| {
            // The titlebar divider belongs to the rounded frame.
            shell.workspace.set_boxy_frame(false);
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                cx.notify();
            })
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    for width in [220., 280., 400., 500.] {
        s.window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_right_panel_width(width);
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            visual
                .debug_bounds("project-tabs-separator")
                .unwrap()
                .left(),
            visual.debug_bounds("right-panel-frame").unwrap().left()
        );
        let activity = visual.debug_bounds("mono-activity").unwrap();
        let toggle = visual.debug_bounds("toggle-right-panel").unwrap();
        assert!(
            activity.right() < toggle.left(),
            "Mono controls fit the session sidebar's minimum width"
        );
    }
    let start = visual
        .debug_bounds("titlebar-right-panel-resize")
        .unwrap()
        .center();
    let end = start - gpui::point(px(40.), px(0.));
    visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
    visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
    visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
    visual.run_until_parked();
    s.window
        .update(visual, |shell, _, _| {
            assert_eq!(shell.workspace.right_panel_width(), 540.);
        })
        .unwrap();
    assert_eq!(
        visual
            .debug_bounds("project-tabs-separator")
            .unwrap()
            .left(),
        visual.debug_bounds("right-panel-frame").unwrap().left()
    );
    for classic in [false, true] {
        s.window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_boxy_frame(classic);
                shell.git.update(cx, |g, cx| g.set_project("~".into(), cx));
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        let open = visual.debug_bounds("toggle-right-panel").unwrap();
        visual.simulate_click(open.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("mono-overview-tabs").is_none());
        assert!(visual.debug_bounds("mono-overview-panel").is_none());
        assert_eq!(visual.debug_bounds("toggle-right-panel").unwrap(), open);
        visual.simulate_click(open.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("mono-overview-tabs").is_some());
    }
}

#[gpui::test]
fn opening_a_session_card_uses_the_shared_sidebar_state(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let session = s
        .window
        .update(cx, |shell, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                cx.notify();
            });
            shell.workspace.active.unwrap()
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let toggle = visual.debug_bounds("toggle-right-panel").unwrap();
    visual.simulate_click(toggle.center(), Default::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("right-panel-frame").is_none());
    s.window
        .update(visual, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.card_action(&s.id, &json!({"type":"session", "sessionId":session}), cx);
            })
        })
        .unwrap();
    visual.run_until_parked();
    let details = visual.debug_bounds("right-panel-frame").unwrap();
    assert!(s.manager.read_with(
        visual,
        |m, _| matches!(m.surfaces.overview.route, Some(Route::Session(id)) if id == session)
    ));
    s.window
        .update(visual, |shell, w, cx| {
            assert!(shell.workspace.right_panel_open);
            shell.open(session, w, cx);
        })
        .unwrap();
    visual.run_until_parked();
    assert_eq!(visual.debug_bounds("right-panel-frame").unwrap(), details);
}

#[gpui::test]
fn a_session_open_in_mono_details_keeps_its_history(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let session = s
        .window
        .update(cx, |shell, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                cx.notify();
            });
            shell.workspace.active.unwrap()
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    s.window
        .update(visual, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.card_action(&s.id, &json!({"type":"session", "sessionId":session}), cx);
            })
        })
        .unwrap();
    visual.run_until_parked();
    // The details panel shows this session, so memory trimming must not
    // release its transcript while the Mono view is active.
    s.window
        .update(visual, |shell, _, cx| {
            assert!(shell.workspace.right_panel_open);
            let chat = shell.ensure_session(session, cx).unwrap();
            assert!(chat.read(cx).history_loaded());
            assert!(!chat.update(cx, |chat, cx| chat.unload_history(cx)));
        })
        .unwrap();
}

#[gpui::test]
fn long_habit_draft_keeps_fields_and_schedule_inside_the_scrolling_page(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| {
        cx.set_reduce_motion(true);
        input::bind(cx);
        crate::popover::bind(cx);
    });
    s.window
        .update(cx, |shell, _, cx| {
            shell.workspace.set_right_panel_width(220.);
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.surfaces.overview.tab = OverviewTab::Habits;
                m.surfaces.overview.route = Some(Route::NewHabit);
                cx.notify();
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    s.manager.update(visual, |m, cx| {
        m.surfaces.editor.fields[&Field::Habit(HabitField::Name)].update(cx, |f, cx| {
            f.set_text(
                "A long but valid habit name that fills the narrow panel".into(),
                cx,
            )
        });
        m.surfaces.editor.fields[&Field::Habit(HabitField::Instructions)].update(cx, |f, cx| {
            f.set_text(
                "Report useful updates on the current project.\n".repeat(65),
                cx,
            )
        });
        m.surfaces.editor.fields[&Field::Habit(HabitField::Kind)]
            .update(cx, |f, cx| f.set_text("weekly".into(), cx));
        cx.notify();
    });
    visual.run_until_parked();
    let body = visual.debug_bounds("mono-habit-editor").unwrap();
    let name = visual.debug_bounds("mono-habit-name-field").unwrap();
    let schedule = visual.debug_bounds("mono-habit-schedule").unwrap();
    let prompt = visual.debug_bounds("mono-habit-prompt-field").unwrap();
    let create = visual.debug_bounds("mono-habit-save").unwrap();
    assert!(name.size.height >= px(36.));
    assert!(schedule.top() >= name.bottom());
    assert!(prompt.top() > schedule.bottom());
    assert!(prompt.size.height >= px(300.));
    assert!(prompt.size.height <= px(328.));
    for bounds in [name, schedule, prompt] {
        assert!(bounds.left() >= body.left());
        assert!(bounds.right() <= body.right() + px(1.));
    }
    assert!(create.bottom() <= body.top());
    let day = visual.debug_bounds("mono-habit-weekday-picker").unwrap();
    assert!(day.left() >= schedule.left());
    assert!(day.right() <= schedule.right() + px(1.));
    visual.simulate_click(day.center(), Default::default());
    visual.run_until_parked();
    // Escape returns focus to the trigger; arrow keys reopen the list with
    // the current weekday highlighted, and Enter retains that selection.
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    assert!(
        s.manager
            .read_with(visual, |m, _| m.surfaces.overlays.picker.is_none())
    );
    visual.simulate_keystrokes("down");
    visual.run_until_parked();
    assert!(
        s.manager
            .read_with(visual, |m, _| m.surfaces.overlays.picker.is_some())
    );
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    assert_eq!(
        s.manager.read_with(visual, |m, cx| m
            .value(&Field::Habit(HabitField::Weekday), cx)),
        "1"
    );
    assert!(
        s.manager
            .read_with(visual, |m, _| m.surfaces.overlays.picker.is_none())
    );
    visual.simulate_click(day.center(), Default::default());
    visual.run_until_parked();
    let saturday = visual.debug_bounds("menu-action-6").unwrap();
    visual.simulate_click(saturday.center(), Default::default());
    visual.run_until_parked();
    assert_eq!(
        s.manager.read_with(visual, |m, cx| m
            .value(&Field::Habit(HabitField::Weekday), cx)),
        "6"
    );
    // Invalid schedules keep the full draft in place instead of navigating away.
    s.manager.update(visual, |m, cx| {
        m.surfaces.editor.fields[&Field::Habit(HabitField::Time)]
            .update(cx, |f, cx| f.set_text("25:00".into(), cx));
    });
    visual.run_until_parked();
    visual.simulate_click(create.center(), Default::default());
    visual.run_until_parked();
    assert!(s.manager.read_with(visual, |m, _| m.surfaces.overview.route
        == Some(Route::NewHabit)));
    assert!(s.manager.read_with(visual, |m, cx| {
        m.surfaces.editor.fields[&Field::Habit(HabitField::Instructions)]
            .read(cx)
            .text()
            .len()
            > 2000
    }));
    assert!(habits::load(&s.root, &s.id).unwrap().is_empty());
    s.manager.update(visual, |m, cx| {
        m.surfaces.editor.fields[&Field::Habit(HabitField::Time)]
            .update(cx, |f, cx| f.set_text("09:00".into(), cx));
    });
    visual.run_until_parked();
    visual.simulate_click(create.center(), Default::default());
    visual.run_until_parked();
    let saved = habits::load(&s.root, &s.id).unwrap();
    assert_eq!(saved.len(), 1);
    assert!(saved[0].instructions.len() > 2000);
    assert_eq!(saved[0].schedule.schedule_kind, "weekly");
    assert_eq!(saved[0].schedule.day_of_week, 6);
    assert!(
        s.manager
            .read_with(visual, |m, _| m.surfaces.overview.route.is_none())
    );
}

#[gpui::test]
fn habit_detail_preserves_long_content_history_and_actions_without_edit_fields(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let mut h = Habit::new(
        "A long habit title that should truncate before the action buttons".into(),
        "Review changes and report anything that needs attention.".into(),
        habits::Schedule::default(),
        monocode_core::time::now_ms(),
    )
    .unwrap();
    h.id = "layout-history".into();
    h.runs.push(habits::Run {
        at: monocode_core::time::now_ms() - 60_000,
        duration_ms: 72_000,
        outcome: habits::Outcome::Posted,
        report: Some("**Result**\n\nThe project is ready to review.".into()),
        error: None,
    });
    habits::update(&s.root, &s.id, |all| {
        all.push(h.clone());
        Ok(())
    })
    .unwrap();
    s.window
        .update(cx, |shell, _, cx| {
            shell.workspace.set_right_panel_width(280.);
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.surfaces.overview.tab = OverviewTab::Habits;
                m.scheduler.habits = vec![h.clone()];
                m.surfaces.overview.route = Some(Route::Habit(h.id.clone()));
                cx.notify();
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    assert!(s.manager.read_with(visual, |m, _| {
        !m.surfaces
            .editor
            .fields
            .contains_key(&Field::Habit(HabitField::Name))
    }));
    let body = visual.debug_bounds("mono-habit-editor").unwrap();
    let description = visual.debug_bounds("mono-habit-instructions").unwrap();
    let row_id = format!("mono-habit-history-{}-{}", h.id, h.runs[0].at);
    let row = visual
        .debug_bounds(Box::leak(row_id.into_boxed_str()))
        .unwrap();
    assert!(row.top() > description.bottom());
    assert!(description.right() <= body.right());
    for selector in ["mono-habit-run", "mono-habit-toggle", "mono-habit-delete"] {
        let action = visual.debug_bounds(selector).unwrap();
        assert!(action.bottom() <= body.top());
        assert!(action.right() <= body.right());
    }
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    assert!(
        visual
            .debug_bounds(Box::leak(
                format!("mono-habit-report-{}-{}", h.id, h.runs[0].at).into_boxed_str()
            ))
            .is_some()
    );
    let toggle = visual.debug_bounds("mono-habit-toggle").unwrap();
    visual.simulate_click(toggle.center(), Default::default());
    visual.run_until_parked();
    assert!(!habits::load(&s.root, &s.id).unwrap()[0].enabled);
    assert!(s.manager.read_with(visual, |m, _| m.surfaces.overview.route
        == Some(Route::Habit(h.id.clone()))));
    let remove = visual.debug_bounds("mono-habit-delete").unwrap();
    visual.simulate_click(remove.center(), Default::default());
    visual.run_until_parked();
    assert!(habits::load(&s.root, &s.id).unwrap().is_empty());
    assert!(
        s.manager
            .read_with(visual, |m, _| m.surfaces.overview.route.is_none())
    );
}

#[gpui::test]
fn an_open_run_report_is_parsed_once_and_dropped_when_closed(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let mut h = Habit::new(
        "Report".into(),
        "Report on the project.".into(),
        habits::Schedule::default(),
        monocode_core::time::now_ms(),
    )
    .unwrap();
    h.id = "parsed-report".into();
    let at = monocode_core::time::now_ms() - 60_000;
    h.runs.push(habits::Run {
        at,
        duration_ms: 1_000,
        outcome: habits::Outcome::Posted,
        report: Some("**Result**\n\nAll good.\n\n- one\n- two".into()),
        error: None,
    });
    s.window
        .update(cx, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.surfaces.overview.tab = OverviewTab::Habits;
                m.scheduler.habits = vec![h.clone()];
                m.surfaces.overview.route = Some(Route::Habit(h.id.clone()));
                cx.notify();
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let row_id: &'static str = format!("mono-habit-history-{}-{at}", h.id).leak();
    let key = (h.id.clone(), at);
    let row = visual.debug_bounds(row_id).unwrap();
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    let parsed = s.manager.read_with(visual, |m, _| {
        let rows = &m.scheduler.ui.expanded[&key];
        assert!(!rows.is_empty());
        rows.as_ptr() as usize
    });
    s.manager.update(visual, |_, cx| cx.notify());
    visual.run_until_parked();
    assert_eq!(
        s.manager
            .read_with(visual, |m, _| m.scheduler.ui.expanded[&key].as_ptr()
                as usize),
        parsed,
        "a redraw reuses the parsed report"
    );
    let row = visual.debug_bounds(row_id).unwrap();
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    assert!(
        s.manager
            .read_with(visual, |m, _| m.scheduler.ui.expanded.is_empty())
    );
}

#[gpui::test]
fn an_open_run_report_draws_its_code_blocks(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let mut h = Habit::new(
        "Report".into(),
        "Report on the project.".into(),
        habits::Schedule::default(),
        monocode_core::time::now_ms(),
    )
    .unwrap();
    h.id = "code-report".into();
    let at = monocode_core::time::now_ms() - 60_000;
    h.runs.push(habits::Run {
        at,
        duration_ms: 1_000,
        outcome: habits::Outcome::Posted,
        report: Some("Run this:\n\n```sh\ncargo test\n```\n\n- one\n- two".into()),
        error: None,
    });
    s.window
        .update(cx, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.surfaces.overview.tab = OverviewTab::Habits;
                m.scheduler.habits = vec![h.clone()];
                m.surfaces.overview.route = Some(Route::Habit(h.id.clone()));
                cx.notify();
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let row_id: &'static str = format!("mono-habit-history-{}-{at}", h.id).leak();
    let row = visual.debug_bounds(row_id).unwrap();
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    assert!(
        visual.debug_bounds("code-line-0").is_some(),
        "a fenced block in a report is drawn"
    );
}

#[gpui::test]
fn new_habit_click_transfers_composer_focus_after_the_animated_page_mounts(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(false));
    s.window
        .update(cx, |_, window, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.surfaces.overview.tab = OverviewTab::Habits;
                m.surfaces.overview.route = None;
                m.focus_active(window, cx);
                cx.notify();
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    s.window
        .update(visual, |_, window, cx| {
            s.manager.read_with(cx, |m, cx| {
                assert!(
                    m.chat()
                        .unwrap()
                        .read(cx)
                        .input()
                        .focus_handle(cx)
                        .is_focused(window)
                );
            });
        })
        .unwrap();
    let advance_focus_frame = |visual: &mut gpui::VisualTestContext| {
        visual
            .update_window(s.window.into(), |_, window, cx| {
                // Use the untyped window context: callbacks and drawing may
                // update the root Shell, so it must not already be borrowed.
                // Parking executor tasks does not deliver platform frame callbacks.
                // Flush the requested next frame before drawing its focused field.
                assert!(window.simulate_next_frame(cx) > 0);
                window.draw(cx).clear(cx);
            })
            .unwrap();
        visual.run_until_parked();
    };
    // Follow the actual header action, with the old composer still focused.
    let add = visual.debug_bounds("mono-new-habit").unwrap();
    visual.simulate_click(add.center(), Default::default());
    visual.run_until_parked();
    advance_focus_frame(visual);
    s.window
        .update(visual, |_, window, cx| {
            s.manager.read_with(cx, |m, cx| {
                assert_eq!(m.surfaces.overview.route, Some(Route::NewHabit));
                assert!(
                    m.surfaces.editor.fields[&Field::Habit(HabitField::Name)]
                        .focus_handle(cx)
                        .is_focused(window)
                );
                assert!(
                    !m.chat()
                        .unwrap()
                        .read(cx)
                        .input()
                        .focus_handle(cx)
                        .is_focused(window)
                );
            });
        })
        .unwrap();
    let page = "mono-detail-page-new-habit";
    assert!(visual.debug_bounds(page).is_some());
    // Complete the real page transition, then leave/reopen through its controls.
    for reopen in [false, true] {
        visual
            .update_window(s.window.into(), |_, window, cx| {
                let details = s.manager.read(cx).surfaces.overview.details.clone();
                details.update(cx, |v, cx| v.elapsed(std::time::Duration::from_secs(1), cx));
                window.draw(cx).clear(cx);
            })
            .unwrap();
        let back = visual.debug_bounds("mono-page-back").unwrap();
        visual.simulate_click(back.center(), Default::default());
        visual.run_until_parked();
        assert!(
            s.manager
                .read_with(visual, |m, _| m.surfaces.overview.route.is_none())
        );
        if !reopen {
            let add = visual.debug_bounds("mono-new-habit").unwrap();
            visual.simulate_click(add.center(), Default::default());
            visual.run_until_parked();
            advance_focus_frame(visual);
            s.window
                .update(visual, |_, window, cx| {
                    s.manager.read_with(cx, |m, cx| {
                        assert!(
                            m.surfaces.editor.fields[&Field::Habit(HabitField::Name)]
                                .focus_handle(cx)
                                .is_focused(window)
                        )
                    });
                })
                .unwrap();
        }
    }
}

#[gpui::test]
fn sidebar_mono_only_marks_unread_replies_and_swaps_the_mark_for_options_on_hover(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    s.window
        .update(cx, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.close(cx);
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    let unread_selector: &'static str =
        Box::leak(format!("mono-rail-unread-{}", s.id).into_boxed_str());
    let options_selector: &'static str =
        Box::leak(format!("mono-rail-options-{}", s.id).into_boxed_str());
    let row_selector: &'static str = Box::leak(format!("mono-rail-{}", s.id).into_boxed_str());
    let away = gpui::point(px(5.), px(5.));
    visual.simulate_mouse_move(away, None, Default::default());
    visual.run_until_parked();
    visual.refresh().unwrap();
    let row = visual.debug_bounds(row_selector).unwrap();
    assert!(visual.debug_bounds(unread_selector).is_none());
    assert!(visual.debug_bounds(options_selector).is_none());
    // Check the painted output too: an idle Mono used to paint a gray
    // status dot here, even with no unread reply and no pointer over it.
    s.window
        .update(visual, |_, window, _| {
            let scale = window.scale_factor();
            assert!(!window.painted_quads().iter().any(|quad| {
                let bounds = quad.bounds;
                bounds.left().0 >= f32::from(row.right() - px(28.)) * scale
                    && bounds.right().0 <= f32::from(row.right() - px(4.)) * scale
                    && bounds.top().0 >= f32::from(row.top()) * scale
                    && bounds.bottom().0 <= f32::from(row.bottom()) * scale
                    && (3. * scale..=8. * scale).contains(&bounds.size.width.0)
                    && (3. * scale..=8. * scale).contains(&bounds.size.height.0)
            }));
        })
        .unwrap();

    let post = |role, text: &str, visual: &mut gpui::VisualTestContext| {
        s.window
            .update(visual, |_, _, cx| {
                let chat = s.manager.read(cx).roster.chats[&s.id].clone();
                chat.update(cx, |v, cx| v.mono_post(role, text.into(), cx))
                    .unwrap();
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
    };
    post(RowRole::User, "My question", visual);
    assert!(visual.debug_bounds(unread_selector).is_none());
    post(RowRole::Assistant, "A new reply", visual);
    let unread = visual
        .debug_bounds(unread_selector)
        .expect("an unseen assistant reply has an accent circle");
    assert_eq!(unread.size, gpui::size(px(6.), px(6.)));
    assert!(visual.debug_bounds(options_selector).is_none());
    let before_hover = visual.debug_bounds(row_selector).unwrap();
    visual.simulate_mouse_move(before_hover.center(), None, Default::default());
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(
        visual.debug_bounds(unread_selector).is_none(),
        "options replace the unread circle on hover"
    );
    let options = visual.debug_bounds(options_selector).unwrap();
    assert_eq!(options.size, gpui::size(px(24.), px(24.)));
    assert_eq!(options.center(), unread.center());
    assert_eq!(visual.debug_bounds(row_selector).unwrap(), before_hover);
    visual.simulate_click(options.center(), Default::default());
    visual.run_until_parked();
    s.manager.read_with(visual, |m, _| {
        assert!(
            m.surfaces.overlays.menu.is_some(),
            "the hover action opens Mono options"
        );
        assert!(m.roster.active.is_none(), "options must not open the Mono");
    });

    s.window
        .update(visual, |_, window, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.overlays.menu = None;
                m.open(&s.id, window, cx);
            });
        })
        .unwrap();
    visual.simulate_mouse_move(away, None, Default::default());
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(visual.debug_bounds(unread_selector).is_none());
    s.window
        .update(visual, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                assert_eq!(
                    m.roster.get(&s.id).unwrap().seen_rows,
                    m.roster.chats[&s.id].read(cx).mono_rows(cx).len()
                );
                m.close(cx);
            });
        })
        .unwrap();
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(
        visual.debug_bounds(unread_selector).is_none(),
        "a reply stays read when the Mono closes"
    );
}

#[gpui::test]
fn sidebar_right_click_opens_mono_menu_outside_the_mono_and_edits_its_look(
    cx: &mut TestAppContext,
) {
    cx.update(input::bind);
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    // Leave the Mono, as when a session is open: only the rail remains.
    s.window
        .update(cx, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.roster.active = None;
                cx.notify();
            })
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let row = s
        .manager
        .read_with(visual, |m, _| m.surfaces.rail.bounds[&s.id].get())
        .expect("the sidebar lists the Mono");
    let at = row.center();
    visual.simulate_event(gpui::MouseDownEvent {
        position: at,
        button: MouseButton::Right,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    visual.simulate_event(gpui::MouseUpEvent {
        position: at,
        button: MouseButton::Right,
        modifiers: Default::default(),
        click_count: 1,
    });
    visual.run_until_parked();
    // The options menu opens beside the pointer with ten mascots and nine
    // presets plus the custom swatch, all in single rows.
    let first = visual
        .debug_bounds("mono-mascot-0")
        .expect("right-click opens the Mono's menu");
    let last = visual.debug_bounds("mono-mascot-9").unwrap();
    assert_eq!(first.top(), last.top());
    assert_eq!(first.size.height, px(32.));
    assert!(first.left() >= at.x);
    let custom = visual.debug_bounds("mono-custom-color").unwrap();
    assert_eq!(
        visual.debug_bounds("mono-color-0").unwrap().top(),
        custom.top()
    );
    let pink = visual.debug_bounds("mono-color-4").unwrap().center();
    visual.simulate_click(pink, Default::default());
    visual.run_until_parked();
    let color = s
        .manager
        .read_with(visual, |m, _| m.roster.get(&s.id).unwrap().color);
    assert_eq!(color, mono::COLORS_MONO[4]);
    // Enter in the name field commits and closes the menu.
    let name = visual.debug_bounds("mono-options-name").unwrap();
    visual.simulate_click(name.center(), Default::default());
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    s.manager
        .read_with(visual, |m, _| assert!(m.surfaces.overlays.menu.is_none()));
    visual.refresh().unwrap();
    visual
        .update_window(s.window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
    assert!(visual.debug_bounds("mono-mascot-0").is_none());
}

#[gpui::test]
fn habits_and_documents_search_like_sessions(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let habit = |id: &str, name: &str| {
        let mut h = Habit::new(
            name.into(),
            "Do the work.".into(),
            habits::Schedule::default(),
            monocode_core::time::now_ms(),
        )
        .unwrap();
        h.id = id.into();
        h
    };
    let document = |id: &str, title: &str| mono::Document {
        id: id.into(),
        kind: "markdown".into(),
        title: title.into(),
        summary: String::new(),
        body: String::new(),
        created_at: 1,
        updated_at: 1,
    };
    s.window
        .update(cx, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.surfaces.overview.tab = OverviewTab::Habits;
                m.scheduler.habits = vec![
                    habit("digest", "Morning digest"),
                    habit("report", "Weekly report"),
                ];
                let documents = &mut m.roster.get_mut(&s.id).unwrap().documents;
                documents.push(document("plan", "Launch plan"));
                documents.push(document("summary", "Release summary"));
                cx.notify();
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    let search = |visual: &mut gpui::VisualTestContext, key: Field, text: &str| {
        s.manager.update(visual, |m, cx| {
            m.surfaces.editor.fields[&key].update(cx, |f, cx| f.set_text(text.into(), cx));
        });
        visual.run_until_parked();
    };
    assert!(visual.debug_bounds("mono-habit-report").is_some());
    search(visual, Field::HabitSearch, "DIGEST");
    assert!(visual.debug_bounds("mono-habit-digest").is_some());
    assert!(visual.debug_bounds("mono-habit-report").is_none());

    s.manager.update(visual, |m, cx| {
        m.select_overview(OverviewTab::Documents, cx)
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("mono-document-plan").is_some());
    search(visual, Field::DocumentSearch, "release");
    assert!(visual.debug_bounds("mono-document-plan").is_none());
    assert!(visual.debug_bounds("mono-document-summary").is_some());
}

#[gpui::test]
fn a_rejected_session_start_leaves_no_session_behind(cx: &mut TestAppContext) {
    let s = setup(cx);
    let before = locked(&s.store).unwrap().sessions().unwrap().len();
    let too_long = "t".repeat(161);
    let error = call(
        &s,
        "long-title",
        "sessions.start",
        json!({"project":s.project,"prompt":"Review","title":too_long,"draft":true}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap_err();
    assert!(error.contains("title"), "{error}");
    let error = call(
        &s,
        "no-worktree",
        "sessions.start",
        json!({"project":s.project,"prompt":"Review","workspaceMode":"worktree","draft":true}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap_err();
    assert!(!error.is_empty());
    assert_eq!(
        locked(&s.store).unwrap().sessions().unwrap().len(),
        before,
        "a failed start must not leave an empty session in the sidebar"
    );
    assert!(
        s.manager
            .read_with(cx, |m, _| m.roster.get(&s.id).unwrap().launches.is_empty())
    );
}

#[gpui::test]
fn read_only_calls_leave_no_receipt_and_documents_list_without_bodies(cx: &mut TestAppContext) {
    let s = setup(cx);
    call(
        &s,
        "write",
        "artifacts.write",
        json!({"id":"plan","title":"Plan","body":"A long body","summary":"Short"}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    let listed = call(&s, "list", "artifacts.list", json!({}), cx)
        .try_recv()
        .unwrap()
        .unwrap();
    assert_eq!(listed[0]["title"], "Plan");
    assert_eq!(listed[0]["summary"], "Short");
    assert!(listed[0].get("body").is_none(), "{listed}");
    let read = call(&s, "read", "artifacts.read", json!({"id":"plan"}), cx)
        .try_recv()
        .unwrap()
        .unwrap();
    assert_eq!(read["body"], "A long body");
    let store = locked(&s.store).unwrap();
    for request in ["list", "read"] {
        let key = monocode_core::store::keys::app_receipt(s.session, request);
        assert!(store.setting(&key).unwrap().is_none(), "{request}");
    }
    let key = monocode_core::store::keys::app_receipt(s.session, "write");
    assert!(store.setting(&key).unwrap().is_some());
}

#[gpui::test]
fn a_written_document_body_lives_in_its_own_row_not_in_the_roster(cx: &mut TestAppContext) {
    let s = setup(cx);
    let body = "Steps ".repeat(5000);
    call(
        &s,
        "write",
        "artifacts.write",
        json!({"id":"plan","title":"Plan","body":body}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    s.manager.read_with(cx, |m, _| {
        let held = &m.roster.get(&s.id).unwrap().documents;
        assert!(held.iter().all(|d| d.body.is_empty()));
    });
    let store = locked(&s.store).unwrap();
    assert_eq!(
        store.mono_body(&s.id, "plan").unwrap().as_deref(),
        Some(body.as_str())
    );
    let roster = store.setting("mono-roster").unwrap().unwrap();
    assert!(roster.contains("\"Plan\"") && !roster.contains("Steps Steps"));
    drop(store);
    let read = call(&s, "read", "artifacts.read", json!({"id":"plan"}), cx)
        .try_recv()
        .unwrap()
        .unwrap();
    assert_eq!(read["body"], body);
}

#[gpui::test]
fn rewriting_the_open_document_shows_its_new_body(cx: &mut TestAppContext) {
    let s = setup(cx);
    let write = |request: &str, body: &str, cx: &mut TestAppContext| {
        call(
            &s,
            request,
            "artifacts.write",
            json!({"id":"plan","title":"Plan","body":body}),
            cx,
        )
        .try_recv()
        .unwrap()
        .unwrap();
    };
    write("first", "Step one", cx);
    s.manager.update(cx, |m, cx| {
        m.open_document("plan", cx);
        m.surfaces.overview.route = Some(Route::Document("plan".into()));
    });
    cx.run_until_parked();
    write("second", "Step two", cx);
    s.manager.read_with(cx, |m, _| {
        let open = m
            .surfaces
            .docs
            .work
            .documents
            .get("plan")
            .expect("the open reader reloads");
        assert_eq!(open.body, "Step two");
    });
}

#[gpui::test]
fn a_visual_the_roster_keeps_without_a_body_is_read_from_the_chat(cx: &mut TestAppContext) {
    let s = setup(cx);
    let source =
        json!({"id":"deploys","title":"Deploys","source":"return () => visual.text('Ready');"})
            .to_string();
    locked(&s.store)
        .unwrap()
        .write_rows(
            s.session,
            0,
            &[monocode_core::transcript::Row {
                role: "visual".into(),
                text: source.clone(),
                first: true,
                sent_at: Some(10),
                action: None,
            }],
        )
        .unwrap();
    s.manager.update(cx, |m, _| {
        m.roster
            .get_mut(&s.id)
            .unwrap()
            .documents
            .push(mono::Document {
                id: "visual:deploys".into(),
                kind: "visual".into(),
                title: "Deploys".into(),
                summary: String::new(),
                body: String::new(),
                created_at: 10,
                updated_at: 10,
            });
    });
    let read = call(
        &s,
        "read",
        "artifacts.read",
        json!({"id":"visual:deploys"}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    let body: Value = serde_json::from_str(read["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["title"], "Deploys");
}

#[gpui::test]
fn a_start_retried_after_its_receipt_expired_does_not_launch_again(cx: &mut TestAppContext) {
    let s = setup(cx);
    let input = json!({"project":s.project,"prompt":"Review","draft":true});
    let first = call(&s, "start", "sessions.start", input.clone(), cx)
        .try_recv()
        .unwrap()
        .unwrap();
    let key = monocode_core::store::keys::app_receipt(s.session, "start");
    let fingerprint = monocode_core::app_access::ledger::fingerprint("sessions.start", &input);
    locked(&s.store)
        .unwrap()
        .save_setting(&key, &json!([fingerprint, {"Ok": first}, 0]).to_string())
        .unwrap();
    s.manager.update(cx, |m, _| m.host.ledger.forget_cached());
    let again = call(&s, "start", "sessions.start", input, cx)
        .try_recv()
        .unwrap()
        .unwrap();
    assert_eq!(again["sessionId"], first["sessionId"]);
    s.manager.read_with(cx, |m, _| {
        assert_eq!(m.roster.get(&s.id).unwrap().launches.len(), 1);
    });
}

#[gpui::test]
fn a_long_document_list_builds_only_the_rows_in_view(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.window
        .update(cx, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.surfaces.overview.route = None;
                let documents = &mut m.roster.get_mut(&s.id).unwrap().documents;
                for ix in 0..300 {
                    documents.push(mono::Document {
                        id: format!("doc{ix}"),
                        kind: "markdown".into(),
                        title: format!("Document {ix}"),
                        summary: String::new(),
                        body: String::new(),
                        created_at: 1,
                        updated_at: 1,
                    });
                }
                m.select_overview(OverviewTab::Documents, cx);
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    visual.refresh().unwrap();
    let newest = visual
        .debug_bounds("mono-document-doc299")
        .expect("newest first");
    let next = visual.debug_bounds("mono-document-doc298").unwrap();
    assert_eq!(next.top() - newest.bottom(), px(6.), "cards keep their gap");
    assert!(visual.debug_bounds("mono-document-doc0").is_none());
}

fn chat_row(role: &str, text: &str) -> monocode_core::transcript::Row {
    monocode_core::transcript::Row {
        role: role.into(),
        text: text.into(),
        first: true,
        sent_at: None,
        action: None,
    }
}

#[gpui::test]
fn mono_document_and_session_cards_are_one_line_like_react(cx: &mut TestAppContext) {
    use gpui::{Bounds, WindowBounds, WindowOptions, point, size};
    use monocode_core::tool::{ToolCall, ToolState};
    cx.update(|cx| cx.set_reduce_motion(true));
    let start = serde_json::to_string(&ToolCall {
        id: "t".into(),
        name: "Bash".into(),
        input: r#"{"command":"monocode app sessions.start --json {}"}"#.into(),
        output: r#"{"ok":true,"result":{"sessionId":7,"accepted":true}}"#.into(),
        state: ToolState::Completed,
        panel: None,
        display: None,
    })
    .unwrap();
    let window = cx.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(900.), px(600.)),
                ))),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|cx| {
                    let mut view = crate::transcript::TranscriptView::new();
                    view.mono_mode("cat", 0xe86b5f, "MonoCat", crate::monos::cards::CARDS);
                    view.patch(
                        0,
                        vec![
                            chat_row("user", "Start one and write it up"),
                            chat_row("tool", &start),
                            chat_row("assistant", "Started it."),
                            chat_row(
                                "mono-card",
                                r#"{"id":"c","type":"document","documentId":"d","title":"Test Document"}"#,
                            ),
                        ],
                        cx,
                    );
                    view.set_launches(
                        HashMap::from([(
                            7,
                            crate::transcript::LaunchView {
                                title: "Fix the composer".into(),
                                state: "working",
                                harness: "codex".into(),
                                cwd: "/tmp/project".into(),
                                project: "project".into(),
                            },
                        )]),
                        cx,
                    );
                    view
                })
            },
        )
        .unwrap()
    });
    let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    let document = visual.debug_bounds("mono-artifact-card").unwrap();
    let session = visual.debug_bounds("mono-launch-card-7").unwrap();
    // A document card is 38px tall; a session card pads its project chip; both
    // are at most 384px wide.
    assert_eq!(document.size.height, px(38.));
    assert!(document.size.width < px(384.));
    assert_eq!(session.size.height, px(40.));
    assert!(session.size.width <= px(384.));
}

#[gpui::test]
fn a_streaming_chat_notifies_the_monos_only_when_what_they_show_changes(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let chat = s
        .manager
        .read_with(cx, |m, _| m.roster.chats[&s.id].clone());
    chat.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    let (count, _observe) = notifications(&s, cx);
    for _ in 0..3 {
        chat.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
    assert_eq!(
        *count.lock().unwrap(),
        0,
        "streamed updates leave the Monos"
    );
    chat.update(cx, |chat, cx| {
        chat.set_busy_for_test(true);
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(
        *count.lock().unwrap(),
        1,
        "a turn starting shows on the Mono"
    );
}

#[gpui::test]
fn a_chat_change_tells_the_shell_which_chat_changed(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let _events = cx.update(|cx| {
        cx.subscribe(&s.manager, move |_, change: &Changed, _| {
            log.lock().unwrap().push(match change {
                Changed::Roster | Changed::Label => None,
                Changed::Chat(view) => Some(view.entity_id()),
            });
        })
    });
    let chat = s.manager.update(cx, |m, cx| {
        let id = s.id.clone();
        m.chat_changed(&id, cx);
        m.roster.chats[&s.id].entity_id()
    });
    assert_eq!(seen.lock().unwrap().as_slice(), [Some(chat)]);
}

#[gpui::test]
fn monos_of_an_in_memory_store_share_one_folder_under_the_data_dir(cx: &mut TestAppContext) {
    let make = |cx: &mut TestAppContext| {
        let store =
            crate::store::Database::new(Store::open(std::path::Path::new(":memory:")).unwrap());
        cx.new(|cx| {
            Monos::new(
                store,
                gpui::WeakEntity::new_invalid(),
                crate::settings::Preferences::default(),
                None,
                crate::ui::AnchorSlot::default(),
                cx,
            )
        })
    };
    let (first, second) = (make(cx), make(cx));
    let expected = cx.update(|cx| crate::services::data_dir(cx).join("monos"));
    first.read_with(cx, |monos, _| assert_eq!(monos.root, expected));
    second.read_with(cx, |monos, _| assert_eq!(monos.root, expected));
}

#[gpui::test]
fn contributions_for_skips_landed_check_outside_live(cx: &mut TestAppContext) {
    use monocode_core::contributions::{Contribution, Kind};

    let db = Store::open(std::path::Path::new(":memory:")).unwrap();
    let session = db.create("codex", "/nonexistent-checkout").unwrap().id;
    let today = chrono::Local::now().date_naive();
    let now = monocode_core::time::now_ms();
    db.record_contribution(&Contribution {
        session,
        kind: Kind::Commit,
        reference: "abc1234".into(),
        at: now,
        additions: 5,
        deletions: 1,
    })
    .unwrap();
    db.record_contribution(&Contribution {
        session,
        kind: Kind::Opened,
        reference: "acme/app#42".into(),
        at: now,
        additions: 0,
        deletions: 0,
    })
    .unwrap();
    let store = crate::store::Database::new(db);
    let monos = cx.new(|cx| {
        Monos::new(
            store,
            gpui::WeakEntity::new_invalid(),
            crate::settings::Preferences::default(),
            None,
            crate::ui::AnchorSlot::default(),
            cx,
        )
    });
    let mono = Mono {
        id: "mono-r2-13".into(),
        session_id: Some(session),
        name: "Checker".into(),
        ..Default::default()
    };
    monos.update(cx, |m, cx| {
        let _ = m.contributions_for(&mono, today, cx);
    });
    cx.run_until_parked();
    monos.update(cx, |m, cx| {
        let loaded = m
            .surfaces
            .overview
            .contributions
            .get(&mono.id)
            .expect("contributions loaded");
        assert!(
            loaded.landed_checked.is_none(),
            "non-live tests must not run check_landed / gh pr view"
        );
        let (days, merged_today) = m.contributions_for(&mono, today, cx);
        let day = days.last().unwrap();
        assert_eq!(day.commits, 1);
        assert_eq!(day.opened, 1);
        assert_eq!(merged_today, 0);
    });
}

#[gpui::test]
fn open_pull_request_cards_are_not_polled_without_live_outside(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.run_until_parked();
    s.manager.update(cx, |m, cx| {
        let chat = m.roster.chats[&s.id].clone();
        let card =
            json!({"id": "pr-card", "type": "pr", "repo": "o/r", "number": 7, "state": "OPEN"});
        chat.update(cx, |v, cx| {
            v.mono_post(RowRole::MonoCard, card.to_string(), cx)
        })
        .unwrap();
        m.refresh_cards(cx);
        assert!(
            !m.cards.refresh.contains_key("pr-card"),
            "open PR cards must not poll gh outside live mode"
        );
    });
    cx.run_until_parked();
}

#[gpui::test]
fn heartbeat_skips_inbox_fetch_without_live_outside(cx: &mut TestAppContext) {
    use monocode_core::mono::heartbeat;
    let s = setup(cx);
    let now = monocode_core::time::now_ms();
    let later = now + 2 * heartbeat::IDLE_MS;
    let seeded = now - 1_000;
    heartbeat::update(&s.root, &s.id, |state| state.last_run_at = seeded).unwrap();
    let left = s
        .store
        .lock()
        .unwrap()
        .create("codex", &s.project)
        .unwrap()
        .id;
    let mut rows = monocode_core::transcript::Transcript::default();
    rows.begin(monocode_core::transcript::Role::User);
    rows.append("lets do option B");
    s.store
        .lock()
        .unwrap()
        .write_rows(left, 0, &rows.rows)
        .unwrap();
    s.manager.update(cx, |m, cx| {
        m.scheduler.run_hooks.dispatch = |_, _, _| false;
        assert!(m.scheduler.run_hooks.inbox.is_none());
        m.check_habits(later, cx);
    });
    cx.run_until_parked();
    let state = heartbeat::load(&s.root, &s.id).unwrap();
    assert_eq!(state.last_run_at, later);
    assert_eq!(
        state.inbox_since(),
        seeded,
        "non-live heartbeat must skip default inbox fetch and leave inbox cursor at seeded"
    );
    s.manager.read_with(cx, |m, _| {
        assert!(m.error.is_none(), "{:?}", m.error);
        assert!(
            m.scheduler.active_run.is_some(),
            "heartbeat still runs with local session leads"
        );
    });
}

#[gpui::test]
fn mono_change_review_tracks_visibility_and_releases_on_exit_and_delete(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    let repo_dir = s.root.join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let repo = repo_dir.to_string_lossy().into_owned();
    assert!(
        isolated_git(&["init", "-q", &repo])
            .status()
            .unwrap()
            .success()
    );
    let file = repo_dir.join("note.txt");
    std::fs::write(&file, "v1\n").unwrap();
    assert!(
        isolated_git(&["-C", &repo, "add", "note.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        isolated_git(&[
            "-C",
            &repo,
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ])
        .status()
        .unwrap()
        .success()
    );
    std::fs::write(&file, "v1\nv2\n").unwrap();

    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    s.manager.update(visual, |m, cx| {
        m.surfaces.editor.section = None;
        m.roster.get_mut(&s.id).unwrap().projects = vec![repo.clone()];
        m.select_overview(OverviewTab::Changes, cx);
    });
    visual.run_until_parked();
    visual.refresh().unwrap();

    // Open All Changes: ReviewPane must become visible and actually load files.
    let changes = s
        .manager
        .read_with(visual, |m, _| {
            m.surfaces.project_changes.surface_changes(&repo)
        })
        .expect("changes surface created");
    changes.update(visual, |_, cx| {
        cx.emit(crate::changes::ChangesEvent::OpenDiff {
            cwd: repo.clone(),
            path: None,
            staged: false,
        });
    });
    visual.run_until_parked();
    visual.refresh().unwrap();

    let review = s.manager.read_with(visual, |m, cx| {
        assert_eq!(m.surfaces.overview.route, Some(Route::Review));
        let review = m
            .surfaces
            .overview
            .review
            .clone()
            .expect("review pane opened");
        assert!(
            review.read(cx).visible(),
            "ReviewPane must be visible when Route::Review opens"
        );
        assert_eq!(
            review.read(cx).active_files(),
            Some(1),
            "ReviewPane must load modified files instead of sticking on spinner"
        );
        review
    });

    // Back button leaves Route::Review and hides the ReviewPane.
    let back = visual.debug_bounds("mono-page-back").unwrap().center();
    visual.simulate_click(back, Default::default());
    visual.run_until_parked();
    visual.refresh().unwrap();
    s.manager.read_with(visual, |m, cx| {
        assert!(m.surfaces.overview.route.is_none());
        assert!(
            !review.read(cx).visible(),
            "leaving Route::Review via Back must hide ReviewPane"
        );
    });

    // Single-file diff in default Editor mode must also make its embedded FileEditor visible.
    changes.update(visual, |_, cx| {
        cx.emit(crate::changes::ChangesEvent::OpenDiff {
            cwd: repo.clone(),
            path: Some(file.to_string_lossy().into_owned()),
            staged: false,
        });
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    let editor = review.read_with(visual, |r, cx| {
        assert!(r.visible());
        let editor = r.active_editor().expect("single-file diff opens editor");
        assert!(
            editor.read(cx).is_visible(),
            "embedded FileEditor must become visible with ReviewPane"
        );
        editor
    });

    // Switching Overview tab away from Changes hides ReviewPane and its FileEditor.
    s.manager
        .update(visual, |m, cx| m.select_overview(OverviewTab::Overview, cx));
    visual.run_until_parked();
    visual.refresh().unwrap();
    s.manager.read_with(visual, |m, cx| {
        assert!(m.surfaces.overview.route.is_none());
        assert!(!review.read(cx).visible());
        assert!(!editor.read(cx).is_visible());
    });

    // Reopen review, then close/reopen the right details panel.
    s.manager
        .update(visual, |m, cx| m.select_overview(OverviewTab::Changes, cx));
    visual.run_until_parked();
    visual.refresh().unwrap();
    let changes = s
        .manager
        .read_with(visual, |m, _| {
            m.surfaces.project_changes.surface_changes(&repo)
        })
        .unwrap();
    changes.update(visual, |_, cx| {
        cx.emit(crate::changes::ChangesEvent::OpenDiff {
            cwd: repo.clone(),
            path: None,
            staged: false,
        });
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(review.read_with(visual, |r, _| r.visible()));

    s.window
        .update(visual, |shell, window, cx| {
            shell.close_mono_overview(window, cx)
        })
        .unwrap();
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(
        !review.read_with(visual, |r, _| r.visible()),
        "closing details panel must hide ReviewPane"
    );
    s.manager
        .update(visual, |_, cx| cx.emit(ShowDetails(s.id.clone())));
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert!(
        review.read_with(visual, |r, _| r.visible()),
        "reopening details panel on Route::Review must restore ReviewPane visibility"
    );

    // Closing the Mono hides and clears overview.review and route.
    s.manager.update(visual, |m, cx| m.close(cx));
    visual.run_until_parked();
    s.manager.read_with(visual, |m, cx| {
        assert!(!review.read(cx).visible());
        assert!(m.surfaces.overview.review.is_none());
        assert!(m.surfaces.overview.route.is_none());
    });

    // Reopen Mono, open review again, then delete the active Mono: must stop watching and drop review.
    s.window
        .update(visual, |_, window, cx| {
            s.manager.update(cx, |m, cx| {
                m.open(&s.id, window, cx);
                m.select_overview(OverviewTab::Changes, cx);
            });
        })
        .unwrap();
    visual.run_until_parked();
    visual.refresh().unwrap();
    let changes = s
        .manager
        .read_with(visual, |m, _| {
            m.surfaces.project_changes.surface_changes(&repo)
        })
        .unwrap();
    changes.update(visual, |_, cx| {
        cx.emit(crate::changes::ChangesEvent::OpenDiff {
            cwd: repo.clone(),
            path: None,
            staged: false,
        });
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    let deleted_review = s
        .manager
        .read_with(visual, |m, _| m.surfaces.overview.review.clone())
        .expect("review reopened");
    assert!(deleted_review.read_with(visual, |r, _| r.visible()));
    s.manager.update(visual, |m, cx| m.remove_mono(&s.id, cx));
    visual.run_until_parked();
    s.manager.read_with(visual, |m, cx| {
        assert!(
            !deleted_review.read(cx).visible(),
            "deleting active Mono must hide its ReviewPane"
        );
        assert!(
            m.surfaces.overview.review.is_none(),
            "deleting active Mono must clear overview.review"
        );
        assert!(
            m.surfaces.overview.route.is_none(),
            "deleting active Mono must clear overview.route"
        );
        assert!(!m.surfaces.project_changes.watching());
        assert!(m.surfaces.project_changes.surface_roots().is_empty());
    });
}

const DOCUMENT_BODY: &str = "# QA note\n\nSelect this text.\n\nThen keep reading.";

/// Drag across the whole prose row reading `text` with real mouse events,
/// then wait out the selection menu's delay.
fn drag_select(
    visual: &mut gpui::VisualTestContext,
    reader: &Entity<crate::transcript::TranscriptView>,
    text: &str,
) {
    crate::transcript::selection::drag_across_prose(visual, reader, text);
    visual.refresh().unwrap();
}

/// The selection menu is open with Copy alone, and Cmd+C copies `expected`.
#[track_caller]
fn assert_copy_menu_and_cmd_c(visual: &mut gpui::VisualTestContext, expected: &str) {
    assert!(
        visual.debug_bounds("selection-copy").is_some(),
        "the selection menu offers Copy"
    );
    assert!(
        visual.debug_bounds("selection-chat").is_none()
            && visual.debug_bounds("selection-note").is_none(),
        "documents leave out the conversation actions"
    );
    visual.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("stale".into())));
    visual.simulate_keystrokes("cmd-c");
    visual.run_until_parked();
    assert_eq!(
        visual
            .update(|_, cx| cx.read_from_clipboard())
            .and_then(|item| item.text())
            .as_deref(),
        Some(expected),
        "Cmd+C copies the selection"
    );
}

#[gpui::test]
fn document_text_drag_selects_and_copies_from_the_menu_and_cmd_c(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_reduce_motion(true);
        crate::input::bind(cx);
    });
    let s = setup(cx);
    s.window
        .update(cx, |_, _, cx| {
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.roster
                    .get_mut(&s.id)
                    .unwrap()
                    .documents
                    .push(mono::Document {
                        id: "qa-note".into(),
                        kind: "markdown".into(),
                        title: "QA note".into(),
                        summary: String::new(),
                        body: String::new(),
                        created_at: 1,
                        updated_at: 1,
                    });
                locked(&s.store)
                    .unwrap()
                    .save_mono_body(&s.id, "qa-note", DOCUMENT_BODY)
                    .unwrap();
                m.card_action(
                    &s.id,
                    &json!({"type":"document", "documentId":"qa-note"}),
                    cx,
                );
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    visual.refresh().unwrap();
    let reader = s.manager.read_with(visual, |m, _| {
        m.surfaces.docs.markdown["qa-note"].view.clone()
    });
    drag_select(visual, &reader, "Select this text.");
    assert_copy_menu_and_cmd_c(visual, "Select this text.");

    // The menu's Copy writes the same text.
    visual.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("stale".into())));
    let copy = visual.debug_bounds("selection-copy").unwrap().center();
    visual.simulate_click(copy, Default::default());
    visual.run_until_parked();
    assert_eq!(
        visual
            .update(|_, cx| cx.read_from_clipboard())
            .and_then(|item| item.text())
            .as_deref(),
        Some("Select this text.")
    );
}

#[gpui::test]
fn document_selection_survives_unrelated_shared_store_writes(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_reduce_motion(true);
        crate::input::bind(cx);
    });
    let dir = ScratchDir::new("native-monos-doc-select");
    let path = dir.join("monocode.db");
    let project = dir.to_string_lossy().to_string();
    let db = Store::open(&path).unwrap();
    let session = db.create("codex", &project).unwrap();
    let original = db.persisted_session_id(session.id).unwrap();
    let mut roster = Roster::default();
    roster.monos.push(Mono {
        id: "desk-mono".into(),
        session_id: Some(session.id),
        name: "Desk".into(),
        projects: vec![project.clone()],
        ..Default::default()
    });
    roster.save(&db).unwrap();
    let summaries = db.sessions().unwrap();
    // The Tauri app writes the same database from its own process/connection.
    let sql_path = path.clone();
    let exec_sql = move |sql: &str| {
        let output = std::process::Command::new("sqlite3")
            .arg(&sql_path)
            .arg(sql)
            .output()
            .expect("sqlite3 available on macOS");
        assert!(
            output.status.success(),
            "sqlite3 failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let quote_sql = |text: &str| format!("'{}'", text.replace('\'', "''"));
    let note = |id: &str, body: &str, updated: i64| {
        let id = quote_sql(id);
        let body = quote_sql(body);
        exec_sql(&format!(
            "INSERT INTO notes(id,slug,title,body,tags_json,created_at,updated_at,content_kind,artifact_kind)
             VALUES({id},{id},{id},{body},'[]',10,{updated},'artifact','document')
             ON CONFLICT(id) DO UPDATE SET body=excluded.body, updated_at=excluded.updated_at;"
        ));
    };
    let cards = |ids: &[&str], updated: i64| {
        let cards: Vec<Value> = ids
            .iter()
            .map(|id| json!({"id":id,"kind":"document","title":id,"summary":""}))
            .collect();
        let blocks = json!([{"id":"user","role":"user","text":"Write it","artifactCards":cards}])
            .to_string();
        exec_sql(&format!(
            "UPDATE sessions SET blocks_json={}, updated_at={updated} WHERE id={};",
            quote_sql(&blocks),
            quote_sql(&original)
        ));
    };
    note("desk-note", DOCUMENT_BODY, 20);
    cards(&["desk-note"], 100);

    let store = Database::new(db);
    let database = store.clone();
    let cwd = project.clone();
    let window = cx.update(|cx| {
        cx.default_global::<Folders>().0.push(dir);
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| Shell::new(database, summaries, cwd, None, window, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    let manager = window
        .update(cx, |shell, window, cx| {
            shell.workspace.right_panel_open = true;
            let manager = shell.mono_manager();
            manager.update(cx, |m, cx| m.open("desk-mono", window, cx));
            manager
        })
        .unwrap();
    cx.run_until_parked();
    // Opening reads the work once; read it again past the throttle so the
    // desktop document is listed before the test opens it.
    cx.update(|cx| {
        manager.update(cx, |m, cx| {
            m.expire_work_check();
            m.refresh_work("desk-mono", cx);
        })
    });
    cx.run_until_parked();
    window
        .update(cx, |_, _, cx| {
            manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                assert!(
                    m.current()
                        .unwrap()
                        .documents
                        .iter()
                        .any(|d| d.id == "desk-note"),
                    "the desktop document is listed"
                );
                m.card_action(
                    "desk-mono",
                    &json!({"type":"document", "documentId":"desk-note"}),
                    cx,
                );
            })
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    visual.refresh().unwrap();
    let reader = manager.read_with(visual, |m, _| {
        m.surfaces.docs.markdown["desk-note"].view.clone()
    });
    drag_select(visual, &reader, "Select this text.");
    assert_copy_menu_and_cmd_c(visual, "Select this text.");

    let refresh = |visual: &mut gpui::VisualTestContext| {
        manager.update(visual, |m, cx| {
            m.expire_work_check();
            m.refresh_work("desk-mono", cx);
        });
        visual.run_until_parked();
        visual.refresh().unwrap();
    };
    // Another document arrives from the desktop app: this one is untouched.
    note("other-note", "Something else.", 40);
    cards(&["desk-note", "other-note"], 200);
    refresh(visual);
    assert_eq!(
        manager.read_with(visual, |m, _| m.current().unwrap().documents.len()),
        2,
        "the write landed"
    );
    assert_copy_menu_and_cmd_c(visual, "Select this text.");
    manager.read_with(visual, |m, _| {
        assert_eq!(
            m.surfaces.docs.markdown["desk-note"].view.entity_id(),
            reader.entity_id(),
            "an unrelated refresh keeps the open reader"
        );
    });
    // A plain chat-side save that changes no document keeps it too.
    manager.update(visual, |m, cx| m.refresh_cards(cx));
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert_copy_menu_and_cmd_c(visual, "Select this text.");

    // When the document's own text changes, the reader shows the new text.
    note("desk-note", "# QA note\n\nEdited elsewhere.", 60);
    cards(&["desk-note", "other-note"], 300);
    refresh(visual);
    let edited = manager.read_with(visual, |m, _| {
        m.surfaces.docs.markdown["desk-note"].view.clone()
    });
    assert_ne!(edited.entity_id(), reader.entity_id());
    assert!(
        edited
            .read_with(visual, |view, _| view.prose_key("Edited elsewhere."))
            .is_some()
    );

    // Deleted on the desktop: its reader, selection and menu go with it...
    drag_select(visual, &edited, "Edited elsewhere.");
    assert_copy_menu_and_cmd_c(visual, "Edited elsewhere.");
    exec_sql("DELETE FROM notes WHERE id='desk-note';");
    refresh(visual);
    manager.read_with(visual, |m, _| {
        assert!(!m.surfaces.docs.work.documents.contains_key("desk-note"));
        assert!(
            !m.surfaces.docs.markdown.contains_key("desk-note"),
            "the reader is dropped"
        );
        // Its page goes back to the Documents list (`forget_document`).
        assert_eq!(m.surfaces.overview.route, None);
    });
    // ...so a note created again under the same id and body starts fresh.
    let create = |created: i64| {
        let body = quote_sql("# QA note\n\nEdited elsewhere.");
        exec_sql(&format!(
            "INSERT INTO notes(id,slug,title,body,tags_json,created_at,updated_at,content_kind,artifact_kind)
             VALUES('desk-note','desk-note','desk-note',{body},'[]',{created},{created},'artifact','document');"
        ));
    };
    create(77);
    refresh(visual);
    manager.update(visual, |m, cx| {
        m.card_action(
            "desk-mono",
            &json!({"type":"document", "documentId":"desk-note"}),
            cx,
        )
    });
    visual.run_until_parked();
    visual.refresh().unwrap();
    let recreated = manager.read_with(visual, |m, _| {
        m.surfaces.docs.markdown["desk-note"].view.clone()
    });
    assert_ne!(recreated.entity_id(), edited.entity_id());
    assert!(
        visual.debug_bounds("selection-copy").is_none(),
        "the old selection's menu is not revived"
    );

    // Deleted and created again between two polls: its creation time alone
    // tells the new note from the old one.
    drag_select(visual, &recreated, "Edited elsewhere.");
    assert_copy_menu_and_cmd_c(visual, "Edited elsewhere.");
    exec_sql("DELETE FROM notes WHERE id='desk-note';");
    create(88);
    refresh(visual);
    let again = manager.read_with(visual, |m, _| {
        m.surfaces.docs.markdown["desk-note"].view.clone()
    });
    assert_ne!(again.entity_id(), recreated.entity_id());
    assert!(visual.debug_bounds("selection-copy").is_none());
}

#[gpui::test]
fn the_activity_reader_belongs_to_its_mono_and_chat(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_reduce_motion(true));
    let s = setup(cx);
    let handle: gpui::AnyWindowHandle = s.window.into();
    // Show the current Mono's first turn as its activity, after giving that
    // turn `reasoning`, and return the reader and the text it shows.
    let show = |cx: &mut TestAppContext, reasoning: Option<&str>| {
        handle
            .update(cx, |_, window, cx| {
                s.manager.update(cx, |m, cx| {
                    m.surfaces.editor.section = None;
                    if let Some(text) = reasoning {
                        let transcript = m.chat().unwrap().read(cx).transcript().clone();
                        transcript.update(cx, |t, cx| {
                            t.patch(
                                0,
                                vec![monocode_core::transcript::Row {
                                    role: monocode_core::transcript::Role::Reasoning,
                                    text: text.into(),
                                    first: true,
                                    sent_at: None,
                                    action: None,
                                }],
                                cx,
                            )
                        });
                    }
                    m.surfaces.overview.activity_turn = Some(0);
                    m.surfaces.overview.tab = OverviewTab::Activity;
                    let mono = m.current().unwrap().clone();
                    let _ = m.overview_panel(&mono, window, cx);
                    let activity = m.surfaces.overview.activity.as_ref().unwrap();
                    (
                        activity.view.entity_id(),
                        activity.view.read(cx).history_rows()[0].text.clone(),
                    )
                })
            })
            .unwrap()
    };
    let (alpha, _) = show(cx, Some("Alpha reasoning."));
    assert_eq!(show(cx, None).0, alpha, "the same turn keeps its reader");

    // Another Mono's turn at the same position is a different turn.
    handle
        .update(cx, |_, window, cx| {
            s.manager
                .update(cx, |m, cx| m.create(vec![s.project.clone()], window, cx))
        })
        .unwrap();
    cx.run_until_parked();
    let (beta, text) = show(cx, Some("Beta reasoning."));
    assert_ne!(beta, alpha, "Mono B does not inherit Mono A's reader");
    assert_eq!(text, "Beta reasoning.");

    // Back on Mono A, its turn gets a reader of its own again.
    handle
        .update(cx, |_, window, cx| {
            s.manager.update(cx, |m, cx| m.open(&s.id, window, cx))
        })
        .unwrap();
    cx.run_until_parked();
    let (back, text) = show(cx, None);
    assert_ne!(back, beta, "Mono A does not inherit Mono B's reader");
    assert_eq!(text, "Alpha reasoning.");
}

#[gpui::test]
fn document_readers_are_bounded_and_dropped_with_their_mono(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_reduce_motion(true));
    let s = setup(cx);
    let count = super::surfaces::MAX_READERS + 3;
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    for i in 0..count {
        let id = format!("doc-{i}");
        s.manager.update(visual, |m, cx| {
            m.surfaces.editor.section = None;
            m.roster
                .get_mut(&s.id)
                .unwrap()
                .documents
                .push(mono::Document {
                    id: id.clone(),
                    kind: "markdown".into(),
                    title: id.clone(),
                    summary: String::new(),
                    body: String::new(),
                    created_at: 1,
                    updated_at: 1,
                });
            locked(&s.store)
                .unwrap()
                .save_mono_body(&s.id, &id, &format!("Document {i}."))
                .unwrap();
            m.card_action(&s.id, &json!({"type":"document", "documentId": id}), cx);
        });
        visual.run_until_parked();
        visual.refresh().unwrap();
        s.manager.read_with(visual, |m, _| {
            assert!(
                m.surfaces.docs.markdown.contains_key(&id),
                "the open document has a reader"
            );
            assert!(m.surfaces.docs.markdown.len() <= super::surfaces::MAX_READERS);
        });
    }
    // Moving to another Mono lets its readers go.
    s.manager.update(visual, |m, _| {
        m.surfaces.editor.section = None;
        m.surfaces.overview.route = None;
    });
    visual.update(|window, cx| {
        s.manager
            .update(cx, |m, cx| m.create(vec![s.project.clone()], window, cx))
    });
    visual.run_until_parked();
    s.manager.read_with(visual, |m, _| {
        assert!(m.surfaces.docs.markdown.is_empty() && m.surfaces.overview.activity.is_none())
    });
}

fn linked_file(s: &Setup) -> String {
    let path = std::path::Path::new(&s.project).join("linked.md");
    std::fs::write(&path, "# Heading\nsecond line\nthird line\n").unwrap();
    path.to_string_lossy().into_owned()
}
fn opened_file(s: &Setup, cx: &mut TestAppContext) -> Option<(String, std::ops::Range<usize>)> {
    s.window
        .update(cx, |shell, _, cx| shell.active_file_for_test(cx))
        .unwrap()
}
fn floating_panel(s: &Setup, cx: &mut TestAppContext) -> gpui::AnyWindowHandle {
    cx.update(|cx| {
        s.manager
            .update(cx, |m, cx| m.open_floating(s.id.clone(), cx))
    });
    cx.run_until_parked();
    cx.update(|cx| s.manager.read(cx).floating.windows[0])
}

/// A file link dispatched on the floating panel's window, focused or not, is
/// handed to the workspace window, which opens it at its line and column.
#[gpui::test]
fn floating_panel_file_link_opens_in_the_workspace(cx: &mut TestAppContext) {
    for blurred in [false, true] {
        let s = setup(cx);
        let path = linked_file(&s);
        let floating = floating_panel(&s, cx);
        assert!(opened_file(&s, cx).is_none());
        floating
            .update(cx, |_, w, cx| {
                if blurred {
                    w.blur(cx);
                    assert!(w.focused(cx).is_none());
                }
                w.dispatch_action(
                    Box::new(crate::file_editor::OpenPath(format!("{path}:2:3"))),
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            opened_file(&s, cx),
            Some((path, 12..12)),
            "blurred: {blurred}"
        );
    }
}

/// A real click on a file link in the floating chat's transcript opens the
/// file in the workspace window, at the link's line and column.
#[gpui::test]
fn clicking_a_transcript_link_in_the_floating_panel_opens_the_file(cx: &mut TestAppContext) {
    let s = setup(cx);
    let path = linked_file(&s);
    let floating = floating_panel(&s, cx);
    let chat = cx.update(|cx| s.manager.read(cx).roster.chats[&s.id].clone());
    let transcript = cx.update(|cx| chat.read(cx).transcript().clone());
    cx.update(|cx| {
        chat.update(cx, |c, cx| {
            c.set_has_messages_for_test(true);
            cx.notify();
        });
        transcript.update(cx, |view, cx| {
            view.patch(
                0,
                ["user", "assistant"]
                    .map(|role| monocode_core::transcript::Row {
                        role: role.into(),
                        text: if role == "user" {
                            "Where are the notes?".to_owned()
                        } else {
                            format!("[the note]({path}:2:3)")
                        },
                        first: true,
                        sent_at: None,
                        action: None,
                    })
                    .to_vec(),
                cx,
            )
        })
    });
    let visual = &mut gpui::VisualTestContext::from_window(floating, cx);
    visual.run_until_parked();
    visual.update(|_, cx| {
        chat.update(cx, |_, cx| cx.notify());
        transcript.update(cx, |_, cx| cx.notify());
    });
    visual.refresh().unwrap();
    visual.run_until_parked();
    let key = transcript
        .read_with(visual, |view, _| view.prose_key("the note"))
        .expect("the reply prose row exists");
    let selector: &'static str = Box::leak(format!("mono-prose-{key}").into_boxed_str());
    let reply = visual
        .debug_bounds(selector)
        .expect("the reply is rendered in the panel");
    let at = gpui::point(reply.left() + px(12.), reply.center().y);
    visual.simulate_click(at, Default::default());
    visual.run_until_parked();
    assert_eq!(opened_file(&s, cx), Some((path, 12..12)));
}

/// With no workspace window to hand it to, a file link in the panel does
/// nothing, and the panel keeps working.
#[gpui::test]
fn floating_panel_file_link_without_a_workspace_window_does_nothing(cx: &mut TestAppContext) {
    for closed in [false, true] {
        let s = setup(cx);
        let path = linked_file(&s);
        let floating = floating_panel(&s, cx);
        if closed {
            s.window.update(cx, |_, w, _| w.remove_window()).unwrap();
        } else {
            cx.update(|cx| s.manager.update(cx, |m, _| m.parent_window = None));
        }
        floating
            .update(cx, |_, w, cx| {
                w.dispatch_action(Box::new(crate::file_editor::OpenPath(path.clone())), cx);
            })
            .unwrap();
        cx.run_until_parked();
        if !closed {
            assert!(opened_file(&s, cx).is_none());
        }
        cx.update(|cx| assert!(s.manager.read(cx).floating_shows(&s.id, cx)));
    }
}

/// A link dispatched in a window that is not a floating panel is not forwarded.
#[gpui::test]
fn file_links_outside_floating_panels_are_left_alone(cx: &mut TestAppContext) {
    let s = setup(cx);
    let path = linked_file(&s);
    let floating = floating_panel(&s, cx);
    // A closed panel must not make other windows look like it.
    floating.update(cx, |_, w, _| w.remove_window()).unwrap();
    cx.run_until_parked();
    let other = cx.update(|cx| {
        cx.open_window(Default::default(), |_, cx| cx.new(|_| gpui::Empty))
            .unwrap()
    });
    let other: gpui::AnyWindowHandle = other.into();
    other
        .update(cx, |_, w, cx| {
            w.blur(cx);
            w.dispatch_action(Box::new(crate::file_editor::OpenPath(path.clone())), cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert!(opened_file(&s, cx).is_none());
}

/// #1141 + #986 + #1405: Mono file links resolve bare filenames from files the
/// Mono touched inside its assigned projects, and refuse targets outside its
/// allowed roots without opening a file or dismissing the Mono.
#[gpui::test]
fn mono_file_links_resolve_touched_bare_filenames_and_block_outside_roots(cx: &mut TestAppContext) {
    let s = setup(cx);
    let outside = ScratchDir::new("mono-unassigned-project");
    let forbidden = outside.join("secret.rs");
    std::fs::write(&forbidden, "top secret\n").unwrap();
    let notes_dir = std::path::Path::new(&s.project).join("docs");
    std::fs::create_dir_all(&notes_dir).unwrap();
    let notes = notes_dir.join("NOTES.md");
    std::fs::write(&notes, "line 1\nsecond line\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        &forbidden,
        std::path::Path::new(&s.project).join("escape.rs"),
    )
    .unwrap();
    cx.update(|cx| cx.default_global::<Folders>().0.push(outside));

    let chat = cx.update(|cx| s.manager.read(cx).roster.chats[&s.id].clone());
    let transcript = cx.update(|cx| chat.read(cx).transcript().clone());
    let mut read_notes = monocode_core::tool::ToolCall::new("r1", "Read");
    read_notes.input = json!({"file_path": notes}).to_string();
    read_notes.state = monocode_core::tool::ToolState::Completed;
    let mut read_forbidden = monocode_core::tool::ToolCall::new("r2", "Read");
    read_forbidden.input = json!({"file_path": forbidden}).to_string();
    read_forbidden.state = monocode_core::tool::ToolState::Completed;
    cx.update(|cx| {
        chat.update(cx, |c, _| c.set_has_messages_for_test(true));
        transcript.update(cx, |view, cx| {
            view.patch(
                0,
                vec![
                    monocode_core::transcript::Row {
                        role: monocode_core::transcript::Role::User,
                        text: "Check notes".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                    monocode_core::transcript::Row {
                        role: monocode_core::transcript::Role::Tool,
                        text: serde_json::to_string(&read_notes).unwrap(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                    monocode_core::transcript::Row {
                        role: monocode_core::transcript::Role::Tool,
                        text: serde_json::to_string(&read_forbidden).unwrap(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                ],
                cx,
            );
        });
    });

    // Unauthorized paths dispatched in the main Mono view are blocked without
    // opening any file or closing the Mono.
    let blocked_targets = [
        forbidden.to_string_lossy().into_owned(),
        "secret.rs".into(),
        "../secret.rs".into(),
        "~/should-not-open.txt".into(),
        #[cfg(unix)]
        "escape.rs".into(),
    ];
    for target in blocked_targets {
        s.window
            .update(cx, |_, w, cx| {
                w.dispatch_action(Box::new(crate::file_editor::OpenPath(target.clone())), cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            opened_file(&s, cx).is_none(),
            "unauthorized target must not open: {target}"
        );
        cx.update(|cx| {
            let m = s.manager.read(cx);
            assert!(m.is_active(&s.id), "refusal must keep the Mono active");
            assert!(
                m.error.is_some(),
                "refusal should surface an error for {target}"
            );
        });
    }

    // Bare filename of a file touched inside the Mono's project opens at :line:col!
    let floating = floating_panel(&s, cx);
    floating
        .update(cx, |_, w, cx| {
            w.dispatch_action(
                Box::new(crate::file_editor::OpenPath("NOTES.md:2:3".into())),
                cx,
            );
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        opened_file(&s, cx),
        Some((notes.to_string_lossy().into_owned(), 9..9))
    );
}

fn queued(id: &str, internal: bool, error: Option<&str>) -> Message {
    Message {
        id: id.into(),
        text: format!("{id} text"),
        sent_at: None,
        internal,
        error: error.map(Into::into),
        attachments: Vec::new(),
    }
}

#[gpui::test]
fn a_failed_message_waits_without_blocking_the_queue_behind_it(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        let chat = m.roster.chats[&s.id].clone();
        chat.update(cx, |chat, _| {
            // Fails at startup without launching a real provider.
            chat.set_test_provider("fixture");
        });
        let outbox = &mut m.roster.get_mut(&s.id).unwrap().outbox;
        outbox.push(queued(
            "failed-update",
            true,
            Some("Saving failed: disk is full"),
        ));
        outbox.push(queued("failed-user", false, Some("Delivery failed")));
        outbox.push(queued("user", false, None));
        m.roster
            .persisted_messages
            .extend(["failed-update", "failed-user", "user"].map(String::from));
        m.dispatch(&s.id, cx);
        assert_eq!(
            m.roster.inflight.get(&s.id).map(|sent| sent.id.as_str()),
            Some("user"),
            "the user's message goes out past the failed ones"
        );
        let outbox = &m.roster.get(&s.id).unwrap().outbox;
        assert!(
            outbox[0].error.is_some() && outbox[1].error.is_some(),
            "failed messages keep waiting for Retry or Discard"
        );
    });
}

#[gpui::test]
fn an_unsaved_message_still_holds_back_the_messages_behind_it(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        m.roster.chats[&s.id].update(cx, |chat, _| chat.set_test_provider("fixture"));
        let outbox = &mut m.roster.get_mut(&s.id).unwrap().outbox;
        outbox.push(queued("failed", true, Some("Delivery failed")));
        outbox.push(queued("unsaved", false, None));
        outbox.push(queued("later", false, None));
        m.roster
            .persisted_messages
            .extend(["failed", "later"].map(String::from));
        m.dispatch(&s.id, cx);
        assert!(
            !m.roster.inflight.contains_key(&s.id),
            "nothing overtakes a message that isn't saved yet"
        );
    });
}

#[gpui::test]
fn a_turn_that_failed_to_save_keeps_its_reply_out_of_the_error(cx: &mut TestAppContext) {
    let s = setup(cx);
    let reply = "The whole reply. ".repeat(400);
    s.manager.update(cx, |m, cx| {
        let chat = m.roster.chats[&s.id].clone();
        chat.update(cx, |chat, cx| {
            chat.mono_post(
                monocode_core::transcript::Role::Assistant,
                reply.clone(),
                cx,
            )
            .unwrap();
            chat.set_test_busy(false);
            chat.set_test_status(
                "database or disk is full · Saving failed: database or disk is full",
            );
        });
        m.roster
            .inflight
            .insert(s.id.clone(), queued("completion", true, None));
        m.chat_changed(&s.id, cx);
        let outbox = &m.roster.get(&s.id).unwrap().outbox;
        assert_eq!(
            outbox.len(),
            1,
            "the failed turn waits for Retry or Discard"
        );
        assert_eq!(
            outbox[0].error.as_deref(),
            Some("database or disk is full · Saving failed: database or disk is full")
        );
        assert!(
            chat.read(cx).mono_rows(cx).iter().any(|row| {
                row.role == monocode_core::transcript::Role::Assistant
                    && row.text.contains("The whole reply.")
            }),
            "the reply stays in the transcript"
        );
    });
}

#[gpui::test]
fn a_turn_whose_reply_waits_for_room_to_save_is_not_queued_to_run_again(cx: &mut TestAppContext) {
    let s = setup(cx);
    s.manager.update(cx, |m, cx| {
        m.roster.chats[&s.id].update(cx, |chat, _| {
            chat.set_test_provider("fixture");
            chat.set_test_busy(false);
            chat.set_test_reply_kept_unsaved(true);
            chat.set_test_status(
                "Saving failed: database or disk is full · The reply is kept and saves once there's room",
            );
        });
        m.roster
            .inflight
            .insert(s.id.clone(), queued("completion", true, None));
        m.chat_changed(&s.id, cx);
        assert!(
            m.roster.get(&s.id).unwrap().outbox.is_empty(),
            "the turn ran; Retry would run its prompt again"
        );
    });
}

#[gpui::test]
fn a_retried_message_waits_for_the_running_turn_instead_of_steering_into_it(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let (send, receive) = std::sync::mpsc::channel();
    s.manager.update(cx, |m, cx| {
        m.roster.chats[&s.id].update(cx, |chat, _| chat.set_test_steerable(send));
        m.roster.get_mut(&s.id).unwrap().outbox.push(queued(
            "older",
            false,
            Some("Delivery failed"),
        ));
        m.roster.persisted_messages.insert("older".into());
        m.queue_changed(&s.id, "older", false, cx);
        assert!(
            receive.try_recv().is_err(),
            "a retried message is not merged into the newer turn"
        );
        let outbox = &m.roster.get(&s.id).unwrap().outbox;
        assert!(outbox[0].id == "older" && outbox[0].error.is_none());
        // A new message still steers the running turn.
        m.roster
            .get_mut(&s.id)
            .unwrap()
            .outbox
            .push(queued("newer", false, None));
        m.roster.persisted_messages.insert("newer".into());
        m.dispatch(&s.id, cx);
        let control = receive.try_recv().unwrap();
        let monocode_core::agent::Decision::Steer(steer) = control.decision else {
            panic!("expected a steer");
        };
        assert_eq!(steer.id, "newer");
    });
}

#[gpui::test]
fn steering_failures_and_saved_errors_are_cut_to_fit_the_card(cx: &mut TestAppContext) {
    use crate::conversation::MONO_QUEUE_ERROR_LIMIT;
    let s = setup(cx);
    let huge = "x".repeat(1_500_000);
    s.manager.update(cx, |m, cx| {
        let mono = m.roster.get_mut(&s.id).unwrap();
        mono.outbox.push(queued("steered", false, None));
        // An older build saved whole errors.
        mono.outbox.push(queued("saved", false, Some(&huge)));
        m.save(cx);
        m.roster.chats[&s.id].update(cx, |chat, _| {
            chat.mono_message_failed("steered".into(), huge.clone())
        });
        m.dispatch(&s.id, cx);
        let error = m.roster.get(&s.id).unwrap().outbox[0]
            .error
            .clone()
            .unwrap();
        assert_eq!(error.chars().count(), MONO_QUEUE_ERROR_LIMIT);
    });
    cx.run_until_parked();
    let store = s.store.clone();
    let cwd = s.project.clone();
    let reopened = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| Shell::new(store, Vec::new(), cwd, None, window, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    let manager = reopened
        .update(cx, |shell, _, _| shell.mono_manager())
        .unwrap();
    manager.read_with(cx, |m, _| {
        let saved = m
            .roster
            .get(&s.id)
            .unwrap()
            .outbox
            .iter()
            .find(|q| q.id == "saved");
        assert_eq!(
            saved
                .and_then(|q| q.error.as_ref())
                .map(|e| e.chars().count()),
            Some(MONO_QUEUE_ERROR_LIMIT)
        );
    });
}

#[test]
fn queue_errors_keep_the_first_line_and_fit_the_card() {
    use crate::conversation::{MONO_QUEUE_ERROR_LIMIT, mono_short_error};
    assert_eq!(
        mono_short_error("disk is full · Saving failed\nThe whole reply"),
        "disk is full · Saving failed"
    );
    assert_eq!(mono_short_error("\n  \nLate reason\nreply"), "Late reason");
    assert_eq!(mono_short_error(""), "Failed");
    let long = mono_short_error(&"é".repeat(5_000));
    assert_eq!(long.chars().count(), MONO_QUEUE_ERROR_LIMIT);
    assert!(long.ends_with('…'));
}

#[gpui::test]
fn a_long_failure_keeps_retry_and_discard_on_screen(cx: &mut TestAppContext) {
    let s = setup(cx);
    let handle: gpui::AnyWindowHandle = s.window.into();
    let error = format!(
        "database or disk is full · Saving failed: database or disk is full {}\n{}",
        "detail ".repeat(200),
        "A long reply line.\n".repeat(400)
    );
    handle
        .update(cx, |_, window, cx| {
            s.manager.update(cx, |m, cx| {
                m.dismiss_settings(window, cx);
                m.roster.get_mut(&s.id).unwrap().outbox.push(queued(
                    "completion",
                    true,
                    Some(&error),
                ));
                m.configure_chat(&s.id, cx);
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    visual.refresh().unwrap();
    let viewport = s
        .window
        .update(visual, |_, w, _| w.viewport_size())
        .unwrap();
    let card = visual.debug_bounds("mono-internal-queue").unwrap();
    let header = visual.debug_bounds("mono-internal-queue-header").unwrap();
    let text = visual.debug_bounds("mono-internal-queue-error").unwrap();
    assert!(
        text.size.height <= px(48.),
        "error text is clamped: {text:?}"
    );
    assert!(
        card.size.height <= px(120.),
        "the card stays compact: {card:?}"
    );
    for button in [
        "mono-queue-retry-completion",
        "mono-queue-discard-completion",
    ] {
        let bounds = visual.debug_bounds(button).unwrap();
        assert!(
            bounds.top() >= px(0.) && bounds.bottom() <= viewport.height,
            "{button} {bounds:?} in viewport {viewport:?}"
        );
        assert!(
            bounds.top() >= header.top() && bounds.bottom() <= header.bottom(),
            "{button} sits in the card's header row, above the error"
        );
        assert!(bounds.bottom() <= text.top());
    }
}

#[gpui::test]
fn the_sidebar_lists_monos_that_do_not_work_on_the_open_project(cx: &mut TestAppContext) {
    let s = setup(cx);
    cx.update(|cx| cx.set_reduce_motion(true));
    s.window
        .update(cx, |shell, _, cx| {
            assert!(!shell.workspace.layout_mode().is_classic());
            s.manager.update(cx, |m, cx| {
                m.surfaces.editor.section = None;
                m.close(cx);
                let mono = m.roster.get_mut(&s.id).unwrap();
                mono.projects = vec!["/somewhere/else".into()];
                cx.notify();
            });
        })
        .unwrap();
    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    visual.refresh().unwrap();
    let row: &'static str = Box::leak(format!("mono-rail-{}", s.id).into_boxed_str());
    assert!(
        visual.debug_bounds(row).is_some(),
        "an existing Mono stays listed whichever project is open"
    );
}

#[gpui::test]
fn mono_document_open_in_workspace_opens_full_width_tab_and_preserves_mono(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| cx.set_reduce_motion(true));
    let s = setup(cx);
    let body = "# Launch Plan\n\nDetailed architecture notes for full-width reading.\n";
    let (chat, allowed_roots) = s
        .window
        .update(cx, |_, _, cx| {
            let chat = s.manager.read(cx).chat().unwrap();
            let allowed_roots = s
                .manager
                .read(cx)
                .roster
                .get(&s.id)
                .unwrap()
                .allowed_link_roots(&s.root);
            s.manager.update(cx, |m, cx| {
                let doc = mono::Document {
                    id: "plan-doc".into(),
                    kind: "markdown".into(),
                    title: "Launch Plan".into(),
                    summary: "Plan".into(),
                    body: body.into(),
                    created_at: 1,
                    updated_at: 1,
                };
                m.roster.get_mut(&s.id).unwrap().documents.push(doc.clone());
                m.surfaces.docs.work.documents.insert(doc.id.clone(), doc);
                m.surfaces.overview.route = Some(Route::Document("plan-doc".into()));
                m.surfaces.editor.section = None;
                cx.notify();
            });
            (chat, allowed_roots)
        })
        .unwrap();

    let visual = &mut gpui::VisualTestContext::from_window(s.window.into(), cx);
    visual.run_until_parked();
    visual.refresh().unwrap();

    let button = visual
        .debug_bounds("mono-open-document")
        .expect("document header offers Open in workspace");
    visual.simulate_click(button.center(), Default::default());
    visual.run_until_parked();
    visual.refresh().unwrap();

    assert!(
        visual.debug_bounds("review-tab-strip").is_some(),
        "document opened as a standalone full-width file tab"
    );
    s.window
        .update(visual, |shell, w, cx| {
            assert!(
                !s.manager.read(cx).has_active(),
                "Mono overlay closes so the workspace tab is visible"
            );
            assert_eq!(
                s.manager.read(cx).roster.chats.get(&s.id).cloned(),
                Some(chat),
                "the live Mono conversation is preserved"
            );
            let (opened_path, _) = shell
                .active_file_for_test(cx)
                .expect("the materialized document is open in the file editor");
            assert!(
                opened_path.ends_with(".md"),
                "markdown document opens as .md: {opened_path}"
            );
            assert!(
                monocode_core::files::path_within_roots(
                    std::path::Path::new(&opened_path),
                    &allowed_roots
                )
                .is_some(),
                "opened path must stay strictly inside allowed link roots (#1141)"
            );
            assert_eq!(std::fs::read_to_string(&opened_path).unwrap(), body);
            let (chat_hidden, focused) = shell
                .active_file_pane_status_for_test(w, cx)
                .expect("standalone file pane is active");
            assert!(chat_hidden, "document opens full-width (chat_hidden)");
            assert!(focused, "focus moves into the full-width document viewer");
        })
        .unwrap();
}

#[test]
fn mono_document_materialization_blocks_traversal_and_symlink_escapes() {
    let dir = ScratchDir::new("mono-doc-security");
    let mono_dir = dir.join("mono-1");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&mono_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let tricky = mono::Document {
        id: "../../etc/passwd".into(),
        kind: "markdown".into(),
        title: "../../Secret / Plan".into(),
        summary: String::new(),
        body: "safe body".into(),
        created_at: 1,
        updated_at: 1,
    };
    let name = document_workspace_filename(&tricky);
    assert!(!name.contains('/') && !name.contains('\\') && !name.contains(".."));
    assert!(name.ends_with(".md"));

    let html = mono::Document {
        id: "report".into(),
        kind: "html".into(),
        title: "Report".into(),
        summary: String::new(),
        body: "<h1>Hi</h1>".into(),
        created_at: 1,
        updated_at: 1,
    };
    assert!(document_workspace_filename(&html).ends_with(".html"));

    let allowed = vec![mono_dir.clone()];
    let written = materialize_mono_document(&mono_dir, &allowed, &tricky).unwrap();
    assert!(monocode_core::files::path_within_roots(&written, &allowed).is_some());
    assert_eq!(std::fs::read_to_string(&written).unwrap(), "safe body");

    #[cfg(unix)]
    {
        let escaped_mono = dir.join("mono-escape");
        std::fs::create_dir_all(&escaped_mono).unwrap();
        std::os::unix::fs::symlink(&outside, escaped_mono.join("documents")).unwrap();
        let allowed_escape = vec![escaped_mono.clone()];
        let err = materialize_mono_document(&escaped_mono, &allowed_escape, &tricky).unwrap_err();
        assert!(
            err.to_lowercase().contains("symlink"),
            "symlinked documents dir must be refused: {err}"
        );
        assert!(
            std::fs::read_dir(&outside).unwrap().next().is_none(),
            "nothing may be written outside allowed roots"
        );
    }
}

#[gpui::test]
fn menu_bar_status_quit_uses_app_shutdown_hook(cx: &mut TestAppContext) {
    // Menu bar Quit must route through crate::quit (defer_quit + shutdown_all),
    // never bypassing it with raw cx.quit() (#1194).
    assert!(std::ptr::fn_addr_eq(
        Monos::status_menu_quit_hook(),
        crate::quit as fn(&mut App)
    ));
    let s = setup(cx);
    // Selecting a Mono from the status action opens its floating panel cleanly.
    cx.update(|cx| {
        s.manager.update(cx, |m, cx| m.run_status_action(&s.id, cx));
    });
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| s.manager.read(cx).floating.windows.len()), 1);
}

/// A machine offering Codex with one project, until dropped. It refuses the
/// commands the real host refuses, keeps one session's transcript, and
/// records every command it accepts.
struct DescribingHost {
    url: String,
    commands: Arc<Mutex<Vec<Value>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
}
impl DescribingHost {
    fn new(environment: &str) -> Self {
        use std::io::{BufRead, Read, Write};
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let descriptor = json!({"protocolVersion": 1, "environmentId": environment, "name": "Test host", "providers": ["codex"], "capabilities": ["sessions.draft", "sessions.sync"]});
        let commands = Arc::new(Mutex::new(Vec::new()));
        let accepted = commands.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = stop.clone();
        let server = std::thread::spawn(move || {
            let mut snapshot: Option<Value> = None;
            while !done.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("host accept: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                let params = &request["params"];
                let reply = match request["method"].as_str().unwrap_or("") {
                    "environment.describe" => Ok(descriptor.clone()),
                    "projects.list" => Ok(json!([{"id": "project", "cwd": "/home/me/project"}])),
                    "models.list" => Ok(
                        json!({"models": {"codex": [{"id": "gpt-test", "name": "GPT test"}]}, "errors": {}}),
                    ),
                    "sessions.sync" => snapshot
                        .clone()
                        .map(|value| json!({"kind": "snapshot", "value": value}))
                        .ok_or("Session not found"),
                    "commands.dispatch" => {
                        let empty = json!({"session": {"blocks": []}});
                        match crate::runtime::remote::fake_host::rejects(
                            params,
                            snapshot.as_ref().unwrap_or(&empty),
                        ) {
                            Some(error) => Err(error),
                            None => {
                                if params["type"] == "create" {
                                    snapshot = Some(
                                        json!({"projectId": "project", "revision": 1, "status": "idle", "updatedAt": 1,
                                        "session": {"id": "host-session", "title": "New session", "harness": "codex", "model": params["model"], "runtimeMode": params["runtimeMode"], "modelSettings": {}, "blocks": []}}),
                                    );
                                }
                                let value = snapshot.as_mut().unwrap();
                                if matches!(params["type"].as_str(), Some("send" | "draft")) {
                                    let mut block = json!({"id": params["commandId"], "role": "user", "text": params["text"]});
                                    if params["type"] == "draft" {
                                        block["draft"] = json!(true);
                                    }
                                    value["session"]["blocks"]
                                        .as_array_mut()
                                        .unwrap()
                                        .push(block);
                                }
                                let revision = value["revision"].as_u64().unwrap() + 1;
                                value["revision"] = json!(revision);
                                accepted.lock().unwrap().push(params.clone());
                                Ok(
                                    json!({"commandId": params["commandId"], "sessionId": "host-session", "revision": revision}),
                                )
                            }
                        }
                    }
                    _ => Ok(json!({})),
                };
                let body = match reply {
                    Ok(result) => json!({"result": result}),
                    Err(error) => json!({"error": error}),
                }
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        Self {
            url,
            commands,
            stop,
            server: Some(server),
        }
    }
    /// Waits for the host to accept `count` commands.
    fn wait_for(&self, count: usize, cx: &mut TestAppContext) -> Vec<Value> {
        for _ in 0..5000 {
            cx.run_until_parked();
            let commands = self.commands.lock().unwrap().clone();
            if commands.len() >= count {
                return commands;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("host accepted only {:?}", self.commands.lock().unwrap());
    }
}
impl Drop for DescribingHost {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

#[gpui::test]
fn a_remote_launch_that_failed_its_start_check_runs_again_on_retry(cx: &mut TestAppContext) {
    let s = setup(cx);
    let environment = format!("mono-launch-{}", monocode_core::util::ids::new_id());
    let project = locked(&s.store)
        .unwrap()
        .remember_remote_project(
            &environment,
            &json!({"id": "project", "cwd": "/home/me/project", "name": "project"}),
        )
        .unwrap()
        .key;
    s.manager.update(cx, |m, _| {
        m.roster.get_mut(&s.id).unwrap().projects = vec![project.clone()];
    });
    let input = json!({"project": project, "harness": "codex", "prompt": "Run hostname", "title": "Remote session smoke test"});
    let remote_sessions = |s: &Setup| {
        locked(&s.store)
            .unwrap()
            .sessions()
            .unwrap()
            .into_iter()
            .filter(|session| session.cwd == project)
            .count()
    };
    // Input refused before the background work stores no receipt either, so
    // the corrected call with the same ID is not answered "different input".
    let mut wrong = input.clone();
    wrong["harness"] = json!("nope");
    let error = call(&s, "smoke", "sessions.start", wrong, cx)
        .try_recv()
        .unwrap()
        .unwrap_err();
    assert!(error.contains("Unknown provider"), "{error}");
    let receipt = monocode_core::store::keys::app_receipt(s.session, "smoke");
    assert_eq!(locked(&s.store).unwrap().setting(&receipt).unwrap(), None);
    // The machine is not connected yet, so the start check fails before any
    // session exists: nothing may be left behind, and the ID stays unused.
    let error = call(&s, "smoke", "sessions.start", input.clone(), cx)
        .try_recv()
        .unwrap()
        .unwrap_err();
    assert!(error.contains("Machine is no longer connected"), "{error}");
    assert_eq!(
        remote_sessions(&s),
        0,
        "a failed start leaves no placeholder"
    );
    let host = DescribingHost::new(&environment);
    let connections = s
        .window
        .read_with(cx, |shell, _| shell.remote_connections())
        .unwrap();
    connections
        .connect(String::new(), host.url.clone(), "a".repeat(43))
        .unwrap();
    // The retry runs the launch instead of replaying the failure.
    let started = call(&s, "smoke", "sessions.start", input.clone(), cx)
        .try_recv()
        .unwrap()
        .unwrap();
    let child = started["sessionId"].as_i64().unwrap();
    assert!(child < 0, "remote handles are negative");
    assert_eq!(started["accepted"], true);
    // Once it succeeded, the same ID answers with the same session.
    let again = call(&s, "smoke", "sessions.start", input, cx)
        .try_recv()
        .unwrap()
        .unwrap();
    assert_eq!(again, started);
    assert_eq!(remote_sessions(&s), 1);
    // The launch reaches the host through the real send path, once.
    let commands = host.wait_for(2, cx);
    let kinds: Vec<_> = commands.iter().map(|c| c["type"].clone()).collect();
    assert_eq!(kinds, [json!("create"), json!("send")], "{commands:?}");
    assert_eq!(commands[1]["text"], "Run hostname");
    assert_eq!(commands[0]["model"], "codex:gpt-test");
    drop(host);
}

/// After a restart a Mono's hidden child has no view, so nothing would load
/// its conversation: the window's startup sweep sends its unsent launch.
#[gpui::test]
fn a_hidden_remote_launch_left_unsent_is_sent_when_the_window_starts(cx: &mut TestAppContext) {
    let s = setup(cx);
    let environment = format!("mono-launch-{}", monocode_core::util::ids::new_id());
    let host = DescribingHost::new(&environment);
    let connections = s
        .window
        .read_with(cx, |shell, _| shell.remote_connections())
        .unwrap();
    connections
        .connect(String::new(), host.url.clone(), "a".repeat(43))
        .unwrap();
    // As `sessions.start` left it before the app quit: no view, no commands.
    let child = {
        let store = locked(&s.store).unwrap();
        let project = store
            .remember_remote_project(
                &environment,
                &json!({"id": "project", "cwd": "/home/me/project", "name": "project"}),
            )
            .unwrap();
        let child = store.create("codex", &project.key).unwrap().id;
        let settings = monocode_core::agent::Settings {
            model: Some("gpt-test".into()),
            ..Default::default()
        };
        store.configure_agent(child, "codex", &settings).unwrap();
        store
            .prepare_app_prompt(child, "launch", "Run hostname", false)
            .unwrap();
        child
    };
    s.window
        .update(cx, |shell, _, cx| {
            assert!(shell.mono_session_entity(child).is_none());
            shell.resume_remote_launches(cx);
        })
        .unwrap();
    let commands = host.wait_for(2, cx);
    let kinds: Vec<_> = commands.iter().map(|c| c["type"].clone()).collect();
    assert_eq!(kinds, [json!("create"), json!("send")], "{commands:?}");
    assert_eq!(commands[1]["text"], "Run hostname");
    // A second sweep finds nothing left to send.
    s.window
        .update(cx, |shell, _, cx| shell.resume_remote_launches(cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(host.commands.lock().unwrap().len(), 2);
}

/// `s`'s Mono's record of its launch of `child`.
fn launch_of(s: &Setup, child: i64, cx: &mut TestAppContext) -> Launch {
    cx.update(|cx| {
        s.manager
            .read(cx)
            .roster
            .get(&s.id)
            .unwrap()
            .launches
            .iter()
            .find(|l| l.session_id == child)
            .unwrap()
            .clone()
    })
}

/// A remote project for `s`'s Mono on a fresh environment.
fn remote_project(s: &Setup, cx: &mut TestAppContext) -> (String, String) {
    let environment = format!("mono-launch-{}", monocode_core::util::ids::new_id());
    let project = locked(&s.store)
        .unwrap()
        .remember_remote_project(
            &environment,
            &json!({"id": "project", "cwd": "/home/me/project", "name": "project"}),
        )
        .unwrap()
        .key;
    s.manager.update(cx, |m, _| {
        m.roster.get_mut(&s.id).unwrap().projects = vec![project.clone()];
    });
    (environment, project)
}

/// Field report, 8 Nov: with the host up, `sessions.start` answered
/// `accepted: true` and nothing reached the host, because only a conversation
/// view sent the prompt. The answer here comes from the background work,
/// before any view for the child exists, and already reports the host's
/// receipts. The process-wide connections know no machine, as when another
/// window's are the default, so the send must use the Mono's window's own.
#[gpui::test]
fn a_mono_remote_launch_reaches_its_machine_without_any_view(cx: &mut TestAppContext) {
    let s = setup(cx);
    let (environment, project) = remote_project(&s, cx);
    let host = DescribingHost::new(&environment);
    let connections = s
        .window
        .read_with(cx, |shell, _| shell.remote_connections())
        .unwrap();
    connections
        .connect(String::new(), host.url.clone(), "a".repeat(43))
        .unwrap();
    let elsewhere = std::env::temp_dir().join(format!("no-machines-{environment}"));
    monocode_core::remote::set_default_connections(Arc::new(
        monocode_core::remote::Connections::new(&elsewhere),
    ));
    let started = call(
        &s,
        "field",
        "sessions.start",
        json!({"project": project, "harness": "codex", "prompt": "Run hostname", "notifyOnComplete": true}),
        cx,
    )
    .try_recv()
    .unwrap()
    .unwrap();
    monocode_core::remote::set_default_connections(connections.clone());
    let _ = std::fs::remove_dir_all(&elsewhere);
    assert_eq!(started["accepted"], true);
    assert_eq!(started["started"], true, "{started}");
    let commands = host.commands.lock().unwrap().clone();
    let kinds: Vec<_> = commands.iter().map(|c| c["type"].clone()).collect();
    assert_eq!(kinds, [json!("create"), json!("send")], "{commands:?}");
    assert_eq!(commands[1]["text"], "Run hostname");
    let child = started["sessionId"].as_i64().unwrap();
    let store = locked(&s.store).unwrap();
    let remote = store.remote_session(child).unwrap().unwrap();
    assert_eq!(remote.session_id.as_deref(), Some("host-session"));
    assert!(remote.outbox.is_empty());
    assert!(store.follow_ups(child).unwrap().draft.is_none());
}

/// A launch its machine never confirms is offered again while the machine is
/// away, sent once it answers, and otherwise abandoned after the deadline
/// with a message to the Mono instead of silence.
#[gpui::test]
fn an_unconfirmed_remote_launch_is_offered_again_then_reported_if_it_never_starts(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let (environment, project) = remote_project(&s, cx);
    // As `sessions.start` leaves a launch whose machine stopped answering.
    let launch = |s: &Setup, request: &str, age_minutes: u64, cx: &mut TestAppContext| {
        let child = {
            let store = locked(&s.store).unwrap();
            let child = store.create("codex", &project).unwrap().id;
            store
                .configure_agent(
                    child,
                    "codex",
                    &monocode_core::agent::Settings {
                        model: Some("gpt-test".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .prepare_app_prompt(child, request, "Run hostname", false)
                .unwrap();
            // The deadline counts from when the launch was recorded.
            let mut remote = store.remote_session(child).unwrap().unwrap();
            remote.launch.as_mut().unwrap().at -= age_minutes * 60_000;
            store.save_remote_session(&remote).unwrap();
            child
        };
        s.manager.update(cx, |m, _| {
            m.roster.get_mut(&s.id).unwrap().launches.push(Launch {
                session_id: child,
                cwd: project.clone(),
                title: format!("Launch {request}"),
                harness: "codex".into(),
                model: None,
                origin: mono::Origin {
                    session: s.session,
                    turn: 0,
                },
                notify_on_complete: true,
                completed: false,
                dismissed: false,
            });
        });
        child
    };
    let watch = |s: &Setup, cx: &mut TestAppContext| {
        s.manager.update(cx, |m, cx| {
            m.host.launch_watched = None;
            m.watch_remote_launches(cx);
        });
        cx.run_until_parked();
        assert!(!cx.update(|cx| s.manager.read(cx).host.launch_watching));
    };
    // Hold the Mono's queue so its internal report stays readable in the outbox
    // instead of starting a provider turn: dispatch holds internal messages
    // while the Mono's chat is busy.
    let (steer_tx, _steer_rx) = std::sync::mpsc::channel();
    s.manager.update(cx, |m, cx| {
        m.roster.chats[&s.id].update(cx, |chat, _| chat.set_test_steerable(steer_tx));
    });
    let recent = launch(&s, "recent", 0, cx);
    let stale = launch(&s, "stale", LAUNCH_START_MINUTES + 1, cx);
    // The machine is away: the recent launch waits, the stale one ends.
    watch(&s, cx);
    assert!(!launch_of(&s, recent, cx).completed);
    assert!(
        locked(&s.store)
            .unwrap()
            .remote_app_launch(recent)
            .unwrap()
            .is_some(),
        "an unconfirmed launch is still owed"
    );
    assert!(launch_of(&s, stale, cx).completed);
    assert!(
        locked(&s.store)
            .unwrap()
            .pending_remote_app_launches()
            .unwrap()
            == vec![recent]
    );
    let heard = cx.update(|cx| {
        let manager = s.manager.read(cx);
        manager
            .roster
            .get(&s.id)
            .unwrap()
            .outbox
            .iter()
            .map(|m| m.text.clone())
            .chain(
                manager
                    .scheduler
                    .running
                    .values()
                    .flat_map(|r| r.mailbox.clone()),
            )
            .collect::<Vec<_>>()
    });
    assert!(
        heard
            .iter()
            .any(|text| text.starts_with("[Delegated session did not start]")
                && text.contains(&format!("Session {stale}"))
                && text.contains(&format!("within {LAUNCH_START_MINUTES} minutes"))),
        "{heard:?}"
    );
    assert!(
        !heard
            .iter()
            .any(|text| text.contains(&format!("Session {recent}")))
    );
    // The machine answers: the next watch sends the waiting launch, once.
    let host = DescribingHost::new(&environment);
    s.window
        .read_with(cx, |shell, _| shell.remote_connections())
        .unwrap()
        .connect(String::new(), host.url.clone(), "a".repeat(43))
        .unwrap();
    watch(&s, cx);
    let commands = host.commands.lock().unwrap().clone();
    let kinds: Vec<_> = commands.iter().map(|c| c["type"].clone()).collect();
    assert_eq!(kinds, [json!("create"), json!("send")], "{commands:?}");
    watch(&s, cx);
    assert_eq!(host.commands.lock().unwrap().len(), 2, "sent again");
    assert!(!launch_of(&s, recent, cx).completed);
}

/// Review finding 5: the app quit after the host took a launch but before
/// its receipt was stored. The retry with the same request ID resumes that
/// child; it does not start a second one.
#[gpui::test]
fn a_start_retried_after_its_receipt_was_lost_resumes_the_same_child(cx: &mut TestAppContext) {
    let s = setup(cx);
    let (environment, project) = remote_project(&s, cx);
    let host = DescribingHost::new(&environment);
    s.window
        .read_with(cx, |shell, _| shell.remote_connections())
        .unwrap()
        .connect(String::new(), host.url.clone(), "a".repeat(43))
        .unwrap();
    let input = json!({"project": project, "harness": "codex", "prompt": "Run hostname", "notifyOnComplete": true});
    let first = call(&s, "lost-receipt", "sessions.start", input.clone(), cx)
        .try_recv()
        .unwrap()
        .unwrap();
    let child = first["sessionId"].as_i64().unwrap();
    // As after a crash before the receipt was written.
    let receipt = monocode_core::store::keys::app_receipt(s.session, "lost-receipt");
    locked(&s.store)
        .unwrap()
        .delete_settings(&[receipt], None)
        .unwrap();
    s.manager.update(cx, |m, _| m.host.ledger.forget_cached());
    let retried = call(&s, "lost-receipt", "sessions.start", input, cx)
        .try_recv()
        .unwrap()
        .unwrap();
    assert_eq!(retried["sessionId"], child, "{retried}");
    let commands = host.commands.lock().unwrap().clone();
    let kinds: Vec<_> = commands.iter().map(|c| c["type"].clone()).collect();
    assert_eq!(kinds, [json!("create"), json!("send")], "{commands:?}");
    let launches = cx.update(|cx| {
        s.manager
            .read(cx)
            .roster
            .get(&s.id)
            .unwrap()
            .launches
            .iter()
            .filter(|l| l.cwd == project)
            .count()
    });
    assert_eq!(launches, 1);
}

#[gpui::test]
fn interrupted_steer_without_a_receipt_stays_failed_in_the_mono_outbox(cx: &mut TestAppContext) {
    assert_interrupted_mono_steer(Kind::Codex, cx);
}

#[gpui::test]
fn interrupted_opencode_steer_without_a_receipt_stays_failed_in_the_mono_outbox(
    cx: &mut TestAppContext,
) {
    assert_interrupted_mono_steer(Kind::OpenCode, cx);
}

#[gpui::test]
fn discarding_an_unconfirmed_steer_releases_its_hold_after_the_outbox_save(
    cx: &mut TestAppContext,
) {
    let s = setup(cx);
    let chat = s.manager.read_with(cx, |m, _| m.chat().unwrap());
    let provider = chat.update(cx, |v, _| v.start_mock_mono_turn(Kind::OpenCode));
    s.manager.update(cx, |m, cx| {
        m.enqueue(&s.id, "Discard me".into(), vec![], false, cx)
    });
    cx.run_until_parked();
    let sent = provider.try_recv().unwrap();
    chat.update(cx, |v, cx| {
        v.stop_if_busy(cx);
        v.finish_mock_mono_stop(Kind::OpenCode, cx);
    });
    cx.run_until_parked();
    // Check the ordering inside the background write, too.
    let sidecar = PathBuf::from(&s.project).join("native.sqlite.gpui.sqlite3");
    let trigger = std::process::Command::new("sqlite3")
        .arg(&sidecar)
        .arg(
            "CREATE TRIGGER guard_discard BEFORE DELETE ON pending_mono_steers
             WHEN instr((SELECT value FROM settings WHERE key='mono-roster'), OLD.message_id) > 0
             BEGIN SELECT RAISE(ABORT, 'outbox entry still saved'); END;",
        )
        .output()
        .expect("sqlite3 available");
    assert!(
        trigger.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&trigger.stderr)
    );
    s.manager.update(cx, |m, cx| {
        m.queue_changed(&s.id, &sent.id, true, cx);
        let db = locked(&s.store).unwrap();
        let roster = Roster::load(&db).unwrap();
        assert_eq!(roster.get(&s.id).unwrap().outbox[0].id, sent.id);
        assert!(
            db.prepare_mono_dispatch(s.session, &sent.id, false)
                .is_err()
        );
    });
    cx.run_until_parked();
    let reopened = Store::open(&PathBuf::from(&s.project).join("native.sqlite")).unwrap();
    assert!(
        Roster::load(&reopened)
            .unwrap()
            .get(&s.id)
            .unwrap()
            .outbox
            .is_empty()
    );
    assert_eq!(
        reopened.prepare_mono_dispatch(s.session, &sent.id, false),
        Ok(true)
    );
}

#[gpui::test]
fn restart_after_stop_holds_unconfirmed_opencode_steer(cx: &mut TestAppContext) {
    let s = setup(cx);
    let chat = s.manager.read_with(cx, |m, _| m.chat().unwrap());
    let provider = chat.update(cx, |v, _| v.start_mock_mono_turn(Kind::OpenCode));
    s.manager.update(cx, |m, cx| {
        m.enqueue(&s.id, "Keep once".into(), vec![], false, cx)
    });
    cx.run_until_parked();
    let sent = provider.try_recv().unwrap();
    assert!(matches!(
        sent.decision,
        monocode_core::agent::Decision::Steer(_)
    ));
    chat.update(cx, |v, cx| v.stop_if_busy(cx));

    // Reopen the same database without delivering the worker's completion.
    let db = Store::open(&PathBuf::from(&s.project).join("native.sqlite")).unwrap();
    db.change_provider(s.session, "fixture").unwrap();
    let db = Database::new(db);
    let reopened = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| Shell::new(db.clone(), Vec::new(), s.project.clone(), None, window, cx))
        })
        .unwrap()
    });
    reopened
        .update(cx, |shell, w, cx| {
            shell
                .mono_manager()
                .update(cx, |m, cx| m.open(&s.id, w, cx));
        })
        .unwrap();
    cx.run_until_parked();
    let store = locked(&db).unwrap();
    assert!(
        !store
            .load(s.session)
            .unwrap()
            .rows
            .iter()
            .any(|r| r.is_prompt() && r.text == "Keep once"),
        "reopening the outbox dispatched the unconfirmed steer"
    );
    let saved = Roster::load(&store).unwrap();
    let pending = &saved.get(&s.id).unwrap().outbox;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, sent.id);
    assert!(
        pending[0]
            .error
            .as_deref()
            .unwrap()
            .contains("without confirming delivery")
    );
    drop(store);

    reopened
        .update(cx, |shell, _, cx| {
            shell
                .mono_manager()
                .update(cx, |m, cx| m.queue_changed(&s.id, &sent.id, false, cx));
        })
        .unwrap();
    cx.run_until_parked();
    let store = locked(&db).unwrap();
    assert_eq!(
        store
            .load(s.session)
            .unwrap()
            .rows
            .iter()
            .filter(|r| r.is_prompt() && r.text == "Keep once")
            .count(),
        1
    );
    assert!(
        store
            .delivered_messages(s.session, &[sent.id.as_str()])
            .unwrap()
            .contains(&sent.id)
    );
}

fn assert_interrupted_mono_steer(kind: Kind, cx: &mut TestAppContext) {
    let s = setup(cx);
    let chat = s.manager.read_with(cx, |m, _| m.chat().unwrap());
    let provider = chat.update(cx, |view, _| view.start_mock_mono_turn(kind));
    s.manager.update(cx, |m, cx| {
        m.enqueue(&s.id, "Keep once".into(), vec![], false, cx)
    });
    cx.run_until_parked();
    let sent = provider.try_recv().unwrap();
    assert!(
        matches!(sent.decision, monocode_core::agent::Decision::Steer(m) if m.text == "Keep once")
    );
    chat.update(cx, |view, cx| {
        view.stop_if_busy(cx);
        view.finish_mock_mono_stop(kind, cx);
    });
    cx.run_until_parked();
    let store = locked(&s.store).unwrap();
    let transcript = store.load(s.session).unwrap();
    assert!(
        !transcript
            .rows
            .iter()
            .any(|r| r.is_prompt() && r.text == "Keep once"),
        "the interrupted steer started another turn"
    );
    let roster = Roster::load(&store).unwrap();
    let outbox = &roster.get(&s.id).unwrap().outbox;
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].id, sent.id);
    assert!(outbox[0].error.is_some());
}
