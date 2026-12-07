use super::{Conversation, Launched, Run, SessionChanged, accounts, title};
use crate::{
    input,
    pickers::ModelPicked,
    runtime::{End, Update},
    store::{Database, locked},
};
use gpui::{Context, Focusable, TestAppContext, WindowHandle, prelude::*};
use monocode_core::{
    agent::{Control, Decision},
    provider::Kind,
    store::Store,
    transcript::{Role as RowRole, attachments},
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

fn conversation(cx: &mut TestAppContext) -> WindowHandle<Conversation> {
    let store = Store::open(Path::new(":memory:")).unwrap();
    // Fail after saving the turn, without ever launching a real provider.
    let mut summary = store
        .create("codex", "/missing/optimistic-send-project")
        .unwrap();
    summary.provider = "fixture".into();
    cx.update(|cx| {
        input::bind(cx);
        cx.open_window(Default::default(), |_, cx| {
            cx.new(|cx| {
                let mut view = Conversation::new(summary, Database::new(store), cx);
                view.turn.set_loaded(true);
                view
            })
        })
        .unwrap()
    })
}

impl Conversation {
    pub(crate) fn start_mock_mono_turn(
        &mut self,
        kind: Kind,
    ) -> std::sync::mpsc::Receiver<Control> {
        let (send, receive) = std::sync::mpsc::channel();
        self.summary.provider = kind.id().into();
        self.turn.set_controls(send);
        self.turn.set_busy(true);
        self.follow_ups.set_ready_for_test(true);
        receive
    }

    pub(crate) fn finish_mock_mono_stop(&mut self, kind: Kind, cx: &mut Context<Self>) {
        assert!(self.turn.stopping());
        self.summary.provider = "fixture".into();
        self.turn.set_stopping(false);
        self.finish_pending_follow_up(kind, false, cx);
        cx.emit(SessionChanged::Busy);
    }
}

#[gpui::test]
fn mono_messages_steer_the_ready_provider_once_and_keep_their_send_time(cx: &mut TestAppContext) {
    let window = conversation(cx);
    let (send, receive) = std::sync::mpsc::channel();
    window
        .update(cx, |view, _, cx| {
            view.summary.provider = "codex".into();
            view.configure_mono(
                monocode_core::mono::Mono::default(),
                "/tmp".into(),
                Default::default(),
                cx,
            );
            view.turn.set_busy(true);
            view.turn.set_controls(send);
            let message = monocode_core::mono::Message {
                id: "follow-up".into(),
                text: "is".into(),
                sent_at: Some(1234),
                internal: false,
                error: None,
                attachments: vec!["/tmp/image.png".into()],
            };
            assert!(
                !view.mono_dispatch(&message, cx),
                "wait for provider readiness"
            );
            view.follow_ups.set_ready_for_test(true);
            assert!(view.mono_dispatch(&message, cx));
            let control = receive.try_recv().unwrap();
            let Decision::Steer(steer) = control.decision else {
                panic!("expected a real steer");
            };
            assert_eq!(steer.id, message.id);
            assert_eq!(steer.text, "is");
            assert_eq!(steer.sent_at, Some(1234));
            assert_eq!(
                steer.attachments,
                vec![std::path::PathBuf::from("/tmp/image.png")]
            );
            assert!(view.turn.busy());
            assert!(
                !view.mono_dispatch(&message, cx),
                "do not send twice while acknowledgement is pending"
            );
            assert!(receive.try_recv().is_err());
            view.mono_message_delivered(message.id.clone(), cx);
            assert!(
                !view.mono_dispatch(&message, cx),
                "an acknowledged message cannot be resent"
            );
            let second = monocode_core::mono::Message {
                id: "next".into(),
                ..message
            };
            assert!(view.mono_dispatch(&second, cx));
            view.mono_message_failed(second.id.clone(), "Could not steer".into());
            assert_eq!(
                view.mono_take_failures(),
                vec![(second.id, "Could not steer".into())]
            );
            assert!(!view.mono.has_sending_for_test());
        })
        .unwrap();
}

#[gpui::test]
fn mono_refusal_leaves_the_outbox_head_eligible_for_the_next_turn(cx: &mut TestAppContext) {
    use monocode_core::mono::{Message, Mono};
    let window = conversation(cx);
    let (send, received) = std::sync::mpsc::channel();
    let messages = ["first", "second"].map(|text| Message {
        id: text.into(),
        text: text.into(),
        sent_at: None,
        internal: false,
        error: None,
        attachments: vec![],
    });
    window
        .update(cx, |view, _, cx| {
            view.configure_mono(
                Mono {
                    outbox: messages.to_vec(),
                    ..Default::default()
                },
                std::env::temp_dir().join(monocode_core::util::ids::new_id()),
                Default::default(),
                cx,
            );
            view.summary.has_messages = true;
            view.summary.provider = "codex".into();
            view.turn.set_busy(true);
            view.follow_ups.set_ready_for_test(true);
            view.turn.set_controls(send);
            let [head, next] = &messages;
            assert!(view.mono_dispatch(head, cx));
            let id = received.try_recv().unwrap().id;
            assert_eq!(id, head.id);
            view.follow_up_refused(&id, cx);
            assert!(
                view.mono_take_failures().is_empty(),
                "a refusal must not mark the outbox head failed"
            );
            assert!(!view.mono_dispatch(head, cx));
            assert!(!view.mono_dispatch(next, cx));
            assert!(received.try_recv().is_err());
            view.turn.set_busy(false);
            view.summary.provider = "fixture".into();
            assert!(view.mono_dispatch(head, cx));
            assert!(!view.mono_dispatch(head, cx));
            assert!(!view.mono_dispatch(next, cx));
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |view, _, cx| {
            assert!(view.mono_delivered().contains(&messages[0].id));
            assert!(!view.mono_delivered().contains(&messages[1].id));
            let rows = view.transcript.read(cx).source_rows();
            assert_eq!(
                rows.iter()
                    .filter(|r| r.is_prompt())
                    .map(|r| r.text.as_str())
                    .collect::<Vec<_>>(),
                ["first"]
            );
        })
        .unwrap();
}

#[gpui::test]
fn sending_a_picked_hash_item_links_an_unlinked_thread(cx: &mut TestAppContext) {
    let window = conversation(cx);
    let linear = monocode_core::inbox::Item {
        provider: monocode_core::inbox::Provider::Linear,
        kind: "linear".into(),
        repo: "ENG".into(),
        identifier: "ENG-12".into(),
        number: 12,
        title: "Crash on launch".into(),
        url: "https://linear.app/acme/issue/ENG-12".into(),
        state: "open".into(),
        ..Default::default()
    };
    cx.update(|cx| {
        crate::composer_completion::bind(cx);
        crate::popover::bind(cx);
        cx.set_global(crate::inbox::Catalog {
            items: vec![linear.clone()].into(),
            at: std::time::Instant::now(),
        });
    });
    window
        .update(cx, |view, window, cx| {
            window.focus(&view.composer.input().focus_handle(cx), cx);
            view.composer
                .input()
                .update(cx, |input, cx| input.set_text("Fix #crash".into(), cx));
        })
        .unwrap();
    cx.run_until_parked();
    cx.simulate_keystrokes(window.into(), "enter");
    cx.run_until_parked();
    window
        .update(cx, |view, _, cx| {
            assert_eq!(view.composer.input().read(cx).text(), "Fix #ENG-12 ");
            assert_eq!(view.summary.work_item, None);
            view.send(cx);
            assert_eq!(view.summary.work_item, Some(linear.work_item()));
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |view, _, _| {
            let stored = locked(&view.store)
                .unwrap()
                .sessions()
                .unwrap()
                .into_iter()
                .find(|s| s.id == view.summary.id)
                .unwrap()
                .work_item;
            assert_eq!(stored, Some(linear.work_item()));
        })
        .unwrap();
}

#[gpui::test]
fn sending_a_mono_message_clears_a_rejected_attachment_warning(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.configure_mono(
                monocode_core::mono::Mono::default(),
                "/tmp".into(),
                Default::default(),
                cx,
            );
            view.composer.attachments_mut().error =
                Some("Attachments must total 20 MB or less.".into());
            view.composer.attachments_mut().paths = vec!["/tmp/kept-image.png".into()];
            view.composer
                .input()
                .update(cx, |input, cx| input.set_text("Next message".into(), cx));
            view.send(cx);
            assert!(view.composer.attachments().is_empty());
            assert_eq!(view.composer.attachments().error, None);
        })
        .unwrap();
}

#[gpui::test]
fn launching_another_message_keeps_the_drafts_attachment_warning(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            let draft = std::path::PathBuf::from("/tmp/draft-image.png");
            view.composer.attachments_mut().paths = vec![draft.clone()];
            view.composer.attachments_mut().error = Some("Draft warning".into());
            let message = view.message("Queued message".into(), Vec::new(), None, cx);
            view.launch_message(message, None, cx);
            assert_eq!(view.composer.attachments().paths, vec![draft]);
            assert_eq!(
                view.composer.attachments().error.as_deref(),
                Some("Draft warning")
            );
        })
        .unwrap();
}

#[gpui::test]
fn send_paints_before_storage_and_keeps_one_message_after_startup_failure(cx: &mut TestAppContext) {
    for text in [
        "First message".to_owned(),
        "🙂 café\n".repeat(400),
        String::new(),
    ] {
        let window = conversation(cx);
        let attachment = std::path::PathBuf::from("/missing/optimistic-attachment.png");
        let sent_at = window
            .update(cx, |view, _, cx| {
                view.composer
                    .attachments_mut()
                    .paths
                    .push(attachment.clone());
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(text.clone(), cx));
                view.send(cx);
                assert!(view.turn.busy());
                assert!(view.summary.has_messages);
                assert!(view.composer.input().read(cx).text().is_empty());
                assert!(view.composer.attachments().is_empty());
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    1
                );
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.is_prompt())
                        .map(|row| row.text.as_str())
                        .collect::<String>(),
                    text
                );
                assert_eq!(rows.last().unwrap().role, RowRole::Assistant);
                let manifest = rows
                    .iter()
                    .find(|row| row.role == monocode_core::transcript::Role::Attachments)
                    .unwrap();
                assert_eq!(
                    attachments::paths(manifest).unwrap(),
                    std::slice::from_ref(&attachment)
                );
                assert!(
                    locked(&view.store)
                        .unwrap()
                        .load(view.summary.id)
                        .unwrap()
                        .rows
                        .is_empty(),
                    "the bubble must exist before the background save runs"
                );
                rows[0].sent_at
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(!view.turn.busy());
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    1
                );
                assert_eq!(
                    rows[0].sent_at, sent_at,
                    "acceptance keeps the original send time"
                );
                assert_eq!(rows.last().unwrap().role, RowRole::Error);
                assert_eq!(
                    rows,
                    locked(&view.store)
                        .unwrap()
                        .load(view.summary.id)
                        .unwrap()
                        .rows
                );
                // A later send must append after the failed message, not replace it.
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("Try again".into(), cx));
                view.send(cx);
                assert_eq!(
                    view.transcript
                        .read(cx)
                        .source_rows()
                        .iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    2
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    2
                );
                assert_eq!(
                    rows,
                    locked(&view.store)
                        .unwrap()
                        .load(view.summary.id)
                        .unwrap()
                        .rows
                );
            })
            .unwrap();
    }
}

#[gpui::test]
fn a_turn_launch_waits_only_for_its_own_sessions_writes(cx: &mut TestAppContext) {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let mut a = store.create("codex", "/missing/write-queue-a").unwrap();
    let mut b = store.create("codex", "/missing/write-queue-b").unwrap();
    a.provider = "fixture".into();
    b.provider = "fixture".into();
    let db = Database::new(store);
    let open = |summary, cx: &mut TestAppContext| {
        let db = db.clone();
        cx.update(|cx| {
            input::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, db, cx);
                    view.turn.set_loaded(true);
                    view
                })
            })
            .unwrap()
        })
    };
    let (a_id, b_id) = (a.id, b.id);
    let a = open(a, cx);
    let b = open(b, cx);
    let saved_rows = |id| locked(&db).unwrap().load(id).unwrap().rows.len();
    let send = |window: WindowHandle<Conversation>, text: &str, cx: &mut TestAppContext| {
        window
            .update(cx, |view, _, cx| {
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(text.into(), cx));
                view.send(cx);
            })
            .unwrap();
    };

    let slow_host = db.hold_writes(&[a_id]);
    let rows_when_a_wrote = Arc::new(Mutex::new(Vec::new()));
    cx.update(|cx| {
        let rows_when_a_wrote = rows_when_a_wrote.clone();
        db.write_session(cx, a_id, move |store| {
            rows_when_a_wrote
                .lock()
                .unwrap()
                .push(store.load(a_id)?.rows.len());
            Ok(())
        })
        .detach();
    });
    send(b, "B starts at once", cx);
    cx.run_until_parked();
    assert!(saved_rows(b_id) > 0, "B's turn ran behind A's host write");
    assert!(!b.read_with(cx, |view, _| view.turn.busy()).unwrap());

    send(a, "A waits for its write", cx);
    cx.run_until_parked();
    assert_eq!(saved_rows(a_id), 0);
    assert!(rows_when_a_wrote.lock().unwrap().is_empty());
    assert!(a.read_with(cx, |view, _| view.turn.busy()).unwrap());

    drop(slow_host);
    cx.run_until_parked();
    assert_eq!(*rows_when_a_wrote.lock().unwrap(), vec![0]);
    assert!(saved_rows(a_id) > 0);
    assert!(!a.read_with(cx, |view, _| view.turn.busy()).unwrap());
}

#[gpui::test]
fn worktree_setup_shows_the_prompt_immediately_and_preserves_it_on_failure(
    cx: &mut TestAppContext,
) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.settings.new_worktree = true;
            view.settings.plan = true;
            view.composer.input().update(cx, |input, cx| {
                input.set_text("Start in a worktree".into(), cx)
            });
            view.send(cx);
            assert!(view.turn.busy() && view.turn.preparing_worktree());
            assert_eq!(view.turn.status(), "Creating worktree…");
            assert!(view.composer.input().read(cx).text().is_empty());
            assert!(!view.settings.plan);
            assert_eq!(
                view.transcript.read(cx).source_rows()[0].text,
                "Start in a worktree"
            );
            view.composer
                .input()
                .update(cx, |input, cx| input.set_text("Follow up".into(), cx));
            view.send(cx);
            assert_eq!(view.follow_ups.messages_for_test()[0].text, "Follow up");
            assert_eq!(view.follow_ups.messages_for_test()[0].mode, None);
            view.composer
                .input()
                .update(cx, |input, cx| input.set_text("Unsent draft".into(), cx));
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |view, _, cx| {
            assert!(!view.turn.busy() && !view.turn.preparing_worktree());
            assert_eq!(view.composer.input().read(cx).text(), "Unsent draft");
            assert!(view.follow_ups.paused_for_test());
            assert_eq!(view.follow_ups.messages_for_test()[0].text, "Follow up");
            let rows = view.transcript.read(cx).source_rows();
            assert_eq!(rows[0].text, "Start in a worktree");
            assert_eq!(rows.last().unwrap().role, RowRole::Error);
            assert_eq!(
                rows,
                locked(&view.store)
                    .unwrap()
                    .load(view.summary.id)
                    .unwrap()
                    .rows
            );
        })
        .unwrap();
}

#[gpui::test]
fn stopping_before_the_worker_runs_keeps_the_optimistic_message(cx: &mut TestAppContext) {
    for new_worktree in [false, true] {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.settings.new_worktree = new_worktree;
                view.composer.input().update(cx, |input, cx| {
                    input.set_text("Keep this message".into(), cx)
                });
                view.send(cx);
                view.stop(cx);
                assert!(!view.turn.busy());
                assert_eq!(
                    view.transcript.read(cx).source_rows()[0].text,
                    "Keep this message"
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(!view.turn.stopping());
                assert!(!view.turn.preparing_worktree());
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.first && row.is_prompt())
                        .count(),
                    1
                );
                assert_eq!(rows[0].text, "Keep this message");
                assert_eq!(
                    rows,
                    locked(&view.store)
                        .unwrap()
                        .load(view.summary.id)
                        .unwrap()
                        .rows
                );
            })
            .unwrap();
    }
}

fn question() -> monocode_core::agent::Question {
    monocode_core::agent::Question {
        id: "q".into(),
        title: "A question".into(),
        auto_resolve_at: None,
        items: vec![monocode_core::agent::QuestionItem {
            id: "one".into(),
            prompt: "Choose one".into(),
            multiple: false,
            allow_custom: false,
            options: vec![monocode_core::agent::QuestionOption {
                id: "a".into(),
                label: "First".into(),
                description: String::new(),
                preview: None,
            }],
        }],
    }
}

fn marks_seen(
    cx: &mut TestAppContext,
    view: &gpui::Entity<Conversation>,
) -> (Arc<Mutex<usize>>, gpui::Subscription) {
    let marks = Arc::new(Mutex::new(0));
    let count = marks.clone();
    let subscription = cx.update(|cx| {
        cx.subscribe(view, move |_, event: &SessionChanged, _| {
            if matches!(event, SessionChanged::Marks) {
                *count.lock().unwrap() += 1;
            }
        })
    });
    (marks, subscription)
}

#[gpui::test]
fn a_request_resolved_by_the_host_tells_observers_even_when_another_waits(cx: &mut TestAppContext) {
    let window = conversation(cx);
    let view = window.root(cx).unwrap();
    let (marks, _subscription) = marks_seen(cx, &view);
    let approval = |id: &str| monocode_core::agent::Approval {
        instance: monocode_core::agent::next_approval_instance(),
        id: id.into(),
        title: id.into(),
        detail: String::new(),
        can_remember: false,
        remember_scope: None,
    };
    window
        .update(cx, |view, _, cx| {
            view.turn.set_busy(true);
            view.turn.push_approval(approval("first"));
            view.turn.push_approval(approval("second"));
            let mut run = run_of(view);
            let update = Update {
                approvals_resolved: vec!["second".into()],
                ..Update::status("Working…")
            };
            view.apply_update(update, &mut run, cx);
            assert_eq!(view.turn.approvals().len(), 1);
        })
        .unwrap();
    assert_eq!(*marks.lock().unwrap(), 1);
}

#[gpui::test]
fn answering_one_of_two_questions_tells_observers(cx: &mut TestAppContext) {
    let window = conversation(cx);
    let view = window.root(cx).unwrap();
    let (marks, _subscription) = marks_seen(cx, &view);
    let (controls, _decisions) = std::sync::mpsc::channel();
    window
        .update(cx, |view, _, cx| {
            view.turn.set_busy(true);
            view.turn.set_controls(controls);
            let mut run = run_of(view);
            let mut second = question();
            second.id = "second".into();
            let update = Update {
                questions: vec![question(), second],
                ..Update::status("Working…")
            };
            view.apply_update(update, &mut run, cx);
        })
        .unwrap();
    let before = *marks.lock().unwrap();
    let front = window
        .update(cx, |view, _, _| view.turn.front_question().unwrap().clone())
        .unwrap();
    front.update(cx, |_, cx| {
        cx.emit(crate::questions::Answered {
            id: "q".into(),
            answers: None,
        })
    });
    assert_eq!(*marks.lock().unwrap(), before + 1);
    window
        .update(cx, |view, _, _| assert_eq!(view.turn.questions().len(), 1))
        .unwrap();
}

#[gpui::test]
fn composer_modes_exclude_each_other(cx: &mut TestAppContext) {
    use input::Command::{Draft, Operator, Orchestrator, Plan};
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            for mode in [Draft, Plan, Operator, Orchestrator] {
                view.toggle_mode(mode, cx);
                assert_eq!(view.mode(), Some(mode));
                assert_eq!(view.turn_mode(), (mode != Draft).then_some(mode));
                assert_eq!(view.follow_ups.draft_selected(), mode == Draft);
                assert_eq!(
                    (
                        view.settings.plan,
                        view.settings.operator,
                        view.settings.orchestrator
                    ),
                    (mode == Plan, mode == Operator, mode == Orchestrator)
                );
                assert_eq!(
                    view.composer.input().read(cx).text().as_ref(),
                    format!("/{} ", mode.name())
                );
            }
            view.toggle_mode(Orchestrator, cx);
            assert_eq!(view.mode(), None);
            assert!(view.composer.input().read(cx).text().is_empty());

            view.enable_mode(Plan, cx);
            view.enable_mode(Plan, cx);
            assert_eq!(view.mode(), Some(Plan), "enabling twice keeps it on");
            view.clear_mode(Operator, cx);
            assert_eq!(view.mode(), Some(Plan), "another mode's removal is ignored");
            view.clear_mode(Plan, cx);
            assert_eq!(view.mode(), None);

            // Stored settings can carry several flags; one mode comes out.
            view.settings.operator = true;
            view.settings.plan = true;
            assert_eq!(view.turn_mode(), Some(Plan));
            view.settings.orchestrator = true;
            assert_eq!(view.turn_mode(), Some(Orchestrator));
        })
        .unwrap();
}

#[gpui::test]
fn a_queued_message_runs_in_its_own_mode_and_leaves_the_composers(cx: &mut TestAppContext) {
    use input::Command::{Operator, Plan};
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.toggle_mode(Plan, cx);
            let message = view.message("Queued".into(), Vec::new(), Some(Operator), cx);
            assert_eq!(message.mode.as_deref(), Some("operator"));
            view.launch_message(message, None, cx);
            assert!(view.turn.busy());
            assert!(view.settings.operator_enabled, "the turn ran as Operator");
            assert!(!view.turn.app_read_only(), "and not as the composer's Plan");
            assert_eq!(view.turn_mode(), Some(Plan));
        })
        .unwrap();
}

#[gpui::test]
fn completion_follows_the_project_once_the_worktree_is_gone(cx: &mut TestAppContext) {
    let window = conversation(cx);
    let cwd = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                view.composer.completion().read(cx).cwd().to_owned()
            })
            .unwrap()
    };
    let project = cwd(cx);
    window
        .update(cx, |view, _, cx| {
            view.settings.worktree_cwd = Some("/missing/removed-worktree".into());
            cx.notify();
        })
        .unwrap();
    assert_eq!(cwd(cx), "/missing/removed-worktree");
    window
        .update(cx, |view, _, cx| {
            view.settings.worktree_removed = true;
            cx.notify();
        })
        .unwrap();
    assert_eq!(cwd(cx), project, "where the next turn would run");
}

#[gpui::test]
fn questions_leave_through_the_overlays_fade_however_they_end(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            let ask = |view: &mut Conversation, cx: &mut Context<Conversation>| {
                let card = cx.new(|cx| crate::questions::QuestionCard::new(question(), cx));
                view.turn.push_question(card.clone(), Vec::new());
                card.entity_id()
            };
            let stopped = ask(view, cx);
            view.turn.set_busy(true);
            view.stop(cx);
            assert!(!view.turn.has_questions());
            assert_eq!(view.turn.question_overlay().releasing(), Some(stopped));

            let shown = ask(view, cx);
            let waiting = ask(view, cx);
            view.dismiss_questions(|card, _| card.entity_id() == waiting, cx);
            assert_eq!(view.turn.questions().len(), 1);
            assert_eq!(
                view.turn.question_overlay().releasing(),
                Some(stopped),
                "a card that was never shown has nothing to fade"
            );
            view.dismiss_questions(|card, _| card.entity_id() == shown, cx);
            assert!(!view.turn.has_questions());
            assert_eq!(view.turn.question_overlay().releasing(), Some(shown));
        })
        .unwrap();
}

#[gpui::test]
fn saving_a_draft_names_only_an_untitled_session(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.summary.title = title::placeholder(Kind::from_id(&view.summary.provider));
            assert!(view.untitled());
            // Whatever shows as "New session" is untitled, and nothing else.
            view.summary.provider = "codex".into();
            for (title, untitled) in [
                ("codex", true),
                ("Codex", true),
                ("New Codex session", true),
                ("New Claude session", false),
                ("New session", false),
            ] {
                view.summary.title = title.into();
                assert_eq!(view.untitled(), untitled, "{title}");
                assert_eq!(
                    view.display_title() == "New session",
                    untitled || title == "New session"
                );
            }
            view.rename("New parser plan".into(), cx);
            assert!(!view.untitled());
            view.composer.input().update(cx, |input, cx| {
                input.set_text("Rework the lexer".into(), cx)
            });
            view.save_message_draft(cx);
            assert!(view.follow_ups.has_draft());
            assert_eq!(view.summary.title, "New parser plan");
        })
        .unwrap();
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.summary.title = title::placeholder(Kind::from_id(&view.summary.provider));
            view.composer.input().update(cx, |input, cx| {
                input.set_text("Rework the lexer".into(), cx)
            });
            view.save_message_draft(cx);
            assert_eq!(view.summary.title, "Rework the lexer");
        })
        .unwrap();
}

#[gpui::test]
fn a_provider_pick_reads_the_handoff_brief_off_the_main_thread(cx: &mut TestAppContext) {
    let window = conversation(cx);
    let row = |role: RowRole, text: &str| monocode_core::transcript::Row {
        role,
        text: text.into(),
        first: true,
        sent_at: None,
        action: None,
    };
    let rows = vec![
        row(RowRole::User, "Fix the parser"),
        row(
            RowRole::Assistant,
            "The parser now accepts trailing commas.",
        ),
    ];
    window
        .update(cx, |view, _, cx| {
            view.summary.provider = "codex".into();
            view.transcript
                .update(cx, |transcript, cx| transcript.patch(0, rows.clone(), cx));
            let shown = view.transcript.read(cx).history_snapshot();
            let holders = Arc::strong_count(&shown);
            assert!(view.apply_model_pick(&ModelPicked(Kind::Claude, None), cx));
            let handoff = view.settings.handoff.as_ref().unwrap();
            assert_eq!(handoff.from, "codex");
            assert!(handoff.brief.is_empty(), "not read inside the click");
            assert!(view.accounts.has_handoff_brief_for_test());
            assert!(
                Arc::strong_count(&shown) > holders,
                "the brief shares the transcript's rows instead of copying them"
            );
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |view, _, _| {
            let brief = &view.settings.handoff.as_ref().unwrap().brief;
            assert!(!brief.is_empty());
            assert_eq!(*brief, monocode_core::response::handoff(&rows));
            assert!(!view.accounts.has_handoff_brief_for_test());
        })
        .unwrap();
}

#[test]
fn a_turn_launched_early_reads_the_same_handoff_brief() {
    let rows = vec![monocode_core::transcript::Row {
        role: RowRole::Assistant,
        text: "The parser now accepts trailing commas.".into(),
        first: true,
        sent_at: None,
        action: None,
    }];
    let brief = accounts::HandoffBrief::new(std::sync::Arc::new(rows.clone()), 0);
    let launched = brief.clone();
    let turn = std::thread::spawn(move || launched.text().to_owned());
    assert_eq!(
        turn.join().unwrap(),
        monocode_core::response::handoff(&rows)
    );
    assert_eq!(brief.text(), monocode_core::response::handoff(&rows));
}

fn run_of(view: &Conversation) -> Run {
    Run {
        generation: view.turn.submission_generation(),
        source_provider: view.summary.provider.clone(),
        source_account: view.settings.account.id.clone(),
        worktree_message: String::new(),
        model_id: None,
    }
}

#[gpui::test]
fn a_launch_that_waits_for_history_still_runs_with_its_own_request(cx: &mut TestAppContext) {
    use input::Command::Operator;
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            let composer = std::path::PathBuf::from("/tmp/composer-draft.png");
            view.composer.attachments_mut().paths.push(composer.clone());
            view.turn.set_loading(true);
            let mut message = view.message(
                "Queued".into(),
                vec!["/tmp/queued.png".into()],
                Some(Operator),
                cx,
            );
            message.prepared_prompt = Some("Queued, with context".into());
            assert!(matches!(
                view.launch_message(message, Some("queued-id".into()), cx),
                Launched::Deferred
            ));
            assert!(!view.turn.busy(), "history has not restored yet");
            assert_eq!(view.turn_mode(), None, "the mode is not applied early");
            view.turn.set_loading(false);
            view.run_history_actions(cx);
            assert!(view.turn.busy());
            assert_eq!(view.turn.delivering(), Some("queued-id"));
            assert!(
                view.settings.operator_enabled,
                "the deferred turn ran in its message's own mode"
            );
            assert_eq!(view.turn_mode(), None, "and the composer's mode is back");
            assert_eq!(view.composer.attachments().paths, vec![composer]);
            let manifest = view
                .transcript
                .read(cx)
                .source_rows()
                .iter()
                .find(|row| row.role == RowRole::Attachments)
                .cloned()
                .expect("the message's own files are in its turn");
            assert_eq!(
                attachments::paths(&manifest).unwrap(),
                [std::path::PathBuf::from("/tmp/queued.png")]
            );
        })
        .unwrap();
}

#[gpui::test]
fn a_launch_during_an_account_switch_is_refused_with_a_reason(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            assert!(view.ready_for_external(cx));
            assert!(view.git_actions_ready(cx));
            view.accounts.set_switching_for_test(true);
            assert!(!view.ready_for_external(cx));
            assert!(!view.git_actions_ready(cx));
            let message = view.message("Queued".into(), Vec::new(), None, cx);
            assert!(matches!(
                view.launch_message(message, None, cx),
                Launched::Refused
            ));
            assert!(!view.turn.busy());
            assert!(
                view.turn.status().contains("account"),
                "{}",
                view.turn.status()
            );
        })
        .unwrap();
}

#[gpui::test]
fn a_started_turn_carries_the_mono_and_environment_only_in_its_request(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.mono
                .insert_environment_for_test("MONO_KEY".into(), "secret".into());
            view.composer
                .insert_app_environment_for_test("APP_KEY".into(), "bridge".into());
            let before = serde_json::to_value(&view.settings).unwrap();
            view.composer
                .input()
                .update(cx, |input, cx| input.set_text("Hello".into(), cx));
            view.send(cx);
            assert!(view.turn.busy());
            assert_eq!(
                serde_json::to_value(&view.settings).unwrap(),
                before,
                "nothing a turn needs for one launch is left in the settings"
            );
        })
        .unwrap();
}

/// Compaction and rewinds run outside a turn, but a Mono chat's Codex thread
/// lives in the Mono's own home, so they need its context as much as a turn.
#[gpui::test]
fn every_provider_run_of_a_mono_chat_carries_its_mono_and_bridges(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            let mono = monocode_core::mono::Mono {
                id: "mono".into(),
                ..Default::default()
            };
            view.configure_mono(
                mono,
                "/tmp/monos".into(),
                std::collections::HashMap::from([("MONO_KEY".into(), "secret".into())]),
                cx,
            );
            view.composer
                .insert_app_environment_for_test("APP_KEY".into(), "bridge".into());
            let request = view.bridged_request();
            assert_eq!(
                request
                    .mono
                    .as_ref()
                    .map(|context| context.mono.id.as_str()),
                Some("mono")
            );
            assert_eq!(request.environment["MONO_KEY"], "secret");
            assert_eq!(request.environment["APP_KEY"], "bridge");
        })
        .unwrap();
}

#[gpui::test]
fn an_update_that_does_not_end_the_turn_still_tells_the_chrome_about_a_new_title(
    cx: &mut TestAppContext,
) {
    let window = conversation(cx);
    let view = window.root(cx).unwrap();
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
    window
        .update(cx, |view, _, cx| {
            view.turn.set_busy(true);
            let mut run = run_of(view);
            let update = Update {
                title: Some("Named by the host".into()),
                ..Update::status("Streaming…")
            };
            view.apply_update(update, &mut run, cx);
        })
        .unwrap();
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [(true, "Named by the host".to_owned())]
    );
}

#[gpui::test]
fn streamed_rows_redraw_the_transcript_without_notifying_the_conversation(cx: &mut TestAppContext) {
    let window = conversation(cx);
    cx.run_until_parked();
    let view = window.root(cx).unwrap();
    let transcript = cx.read(|cx| view.read(cx).transcript.clone());
    let notified = Arc::new(Mutex::new((0, 0)));
    let _observers = cx.update(|cx| {
        let (conversation, rows) = (notified.clone(), notified.clone());
        [
            cx.observe(&view, move |_, _| conversation.lock().unwrap().0 += 1),
            cx.observe(&transcript, move |_, _| rows.lock().unwrap().1 += 1),
        ]
    });
    window
        .update(cx, |view, _, cx| {
            view.turn.set_busy(true);
            view.turn.set_status("Streaming…");
            let mut run = run_of(view);
            for text in ["Hel", "Hello"] {
                let row = monocode_core::transcript::Row {
                    role: "assistant".into(),
                    text: text.into(),
                    first: true,
                    sent_at: None,
                    action: None,
                };
                view.apply_update(Update::rows(0, &[row], "Streaming…"), &mut run, cx);
            }
        })
        .unwrap();
    cx.run_until_parked();
    let (conversation, rows) = *notified.lock().unwrap();
    assert_eq!(conversation, 0, "the composer shows nothing that changed");
    assert_eq!(rows, 1, "the transcript redraws");
    window
        .update(cx, |view, _, cx| {
            let mut run = run_of(view);
            view.apply_update(Update::status("Running a command…"), &mut run, cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(notified.lock().unwrap().0, 1, "a new status shows");
}

#[gpui::test]
fn a_session_id_lands_on_the_provider_switch_armed_away_from_its_run(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.turn.set_busy(true);
            view.summary.provider = "codex".into();
            view.settings.pending_provider_switch = Some(monocode_core::agent::ProviderSwitch {
                from: "claude".into(),
                ..Default::default()
            });
            let mut run = run_of(view);
            run.source_provider = "claude".into();
            let update = Update {
                provider_id: Some("outgoing-session".into()),
                ..Update::status("Streaming…")
            };
            view.apply_update(update, &mut run, cx);
            assert_eq!(
                view.settings
                    .pending_provider_switch
                    .as_ref()
                    .and_then(|pending| pending.provider_id.as_deref()),
                Some("outgoing-session")
            );
            assert_eq!(view.summary.provider_id, None);

            view.settings.pending_provider_switch = None;
            let update = Update {
                provider_id: Some("stale".into()),
                ..Update::status("Streaming…")
            };
            view.apply_update(update, &mut run, cx);
            assert_eq!(
                view.summary.provider_id, None,
                "a run the conversation has moved on from reports nowhere"
            );
            run.source_provider = "codex".into();
            let update = Update {
                provider_id: Some("selected".into()),
                ..Update::status("Streaming…")
            };
            view.apply_update(update, &mut run, cx);
            assert_eq!(view.summary.provider_id.as_deref(), Some("selected"));
        })
        .unwrap();
}

#[gpui::test]
fn the_way_a_turn_ended_decides_whether_the_queue_carries_on(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            for (end, status, paused) in [
                (End::Failed, "Ready", true),
                (End::Ready, "anything the worker says", false),
            ] {
                view.turn.set_busy(true);
                view.follow_ups.set_paused_for_test(false);
                view.follow_ups
                    .set_messages_for_test(vec![monocode_core::follow_up::Message {
                        id: "queued".into(),
                        text: "Later".into(),
                        ..Default::default()
                    }]);
                let mut run = run_of(view);
                let update = Update {
                    end: Some(end),
                    ..Update::status(status)
                };
                view.apply_update(update, &mut run, cx);
                assert!(!view.turn.busy());
                assert_eq!(view.follow_ups.paused_for_test(), paused, "{end:?}");
            }
        })
        .unwrap();
}

#[gpui::test]
fn saving_the_follow_up_queue_says_only_the_queue_changed(cx: &mut TestAppContext) {
    let window = conversation(cx);
    cx.run_until_parked();
    let view = window.root(cx).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let _changes = cx.update(|cx| {
        cx.subscribe(&view, move |_, change: &SessionChanged, _| {
            log.lock().unwrap().push(*change);
        })
    });
    window
        .update(cx, |view, _, cx| view.save_follow_ups(cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(seen.lock().unwrap().as_slice(), [SessionChanged::Queue]);
}

#[gpui::test]
fn the_disabled_skills_reach_the_turn_request(cx: &mut TestAppContext) {
    let window = conversation(cx);
    cx.update(|cx| {
        cx.set_global(crate::settings::Preferences::default());
        crate::settings::Preferences::update(cx, |p| {
            p.disabled_skill_paths = vec!["/skills/slow/SKILL.md".into()]
        });
    });
    window
        .update(cx, |view, _, cx| {
            let mut request = monocode_core::agent::TurnRequest::default();
            view.equip_request(&mut request, cx);
            assert_eq!(request.disabled_skill_paths, ["/skills/slow/SKILL.md"]);
        })
        .unwrap();
}

#[gpui::test]
fn a_launch_that_arrives_while_stopping_keeps_its_whole_request(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.turn.set_stopping(true);
            let launch = super::Launch {
                request: monocode_core::agent::TurnRequest {
                    mono_message_id: Some("mono-note".into()),
                    internal_message: true,
                    prepared_prompt: Some("Context\nReport".into()),
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(matches!(
                view.launch_prompt("Report".into(), launch, cx),
                Launched::Deferred
            ));
            assert!(view.follow_ups.is_empty(), "no plain message stands in");
            assert!(!view.turn.busy());
            view.turn.set_stopping(false);
            view.run_history_actions(cx);
            assert!(view.turn.busy());
            assert_eq!(view.turn.delivering(), Some("mono-note"));
            let rows = view.transcript.read(cx).source_rows();
            let prompt = rows.iter().find(|row| row.is_prompt()).unwrap();
            assert_eq!(prompt.role, RowRole::MonoSystem);
        })
        .unwrap();
}

#[gpui::test]
fn a_plain_launch_that_arrives_while_stopping_still_queues(cx: &mut TestAppContext) {
    let window = conversation(cx);
    window
        .update(cx, |view, _, cx| {
            view.turn.set_stopping(true);
            assert!(matches!(
                view.launch_prompt("After the stop".into(), Default::default(), cx),
                Launched::Deferred
            ));
            assert_eq!(view.follow_ups.messages_for_test().len(), 1);
            assert_eq!(
                view.follow_ups.messages_for_test()[0].text,
                "After the stop"
            );
        })
        .unwrap();
}

#[gpui::test]
fn a_restored_handoff_without_its_brief_reads_it_again(cx: &mut TestAppContext) {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let summary = store.create("codex", "/missing/handoff-project").unwrap();
    let rows = vec![
        monocode_core::transcript::Row {
            role: RowRole::User,
            text: "Fix the parser".into(),
            first: true,
            sent_at: None,
            action: None,
        },
        monocode_core::transcript::Row {
            role: RowRole::Assistant,
            text: "The parser now accepts trailing commas.".into(),
            first: true,
            sent_at: None,
            action: None,
        },
    ];
    store.write_rows(summary.id, 0, &rows).unwrap();
    let saved = monocode_core::agent::Settings {
        handoff: Some(monocode_core::agent::Handoff {
            from: "claude".into(),
            brief: String::new(),
        }),
        ..Default::default()
    };
    store.configure_agent(summary.id, "codex", &saved).unwrap();
    let database = Database::new(store);
    cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
    let view = cx.update(|cx| cx.new(|cx| Conversation::new(summary, database, cx)));
    view.update(cx, |view, cx| view.load(cx));
    cx.run_until_parked();
    cx.update(|cx| {
        let handoff = view.read(cx).settings.handoff.clone().unwrap();
        assert_eq!(handoff.from, "claude");
        assert_eq!(handoff.brief, monocode_core::response::handoff(&rows));
    });
}

#[test]
fn a_handoff_brief_reads_only_the_window_it_was_armed_with() {
    let row = |role, text: &str| monocode_core::transcript::Row {
        role,
        text: text.into(),
        first: true,
        sent_at: None,
        action: None,
    };
    let all = Arc::new(vec![
        row(RowRole::User, "An older question"),
        row(RowRole::Assistant, "An older answer"),
        row(RowRole::User, "Fix the parser"),
        row(
            RowRole::Assistant,
            "The parser now accepts trailing commas.",
        ),
    ]);
    let brief = accounts::HandoffBrief::new(all.clone(), 2);
    assert_eq!(brief.text(), monocode_core::response::handoff(&all[2..]));
}
