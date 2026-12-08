use super::*;
use gpui::{TestAppContext, WindowBounds, WindowOptions, point};

fn row(role: &str, text: &str) -> Row {
    Row {
        role: role.into(),
        text: text.into(),
        first: true,
        sent_at: None,
        action: None,
    }
}

#[derive(Clone, Copy, Debug)]
enum Layout {
    Chat,
    Mono,
}

fn open(cx: &mut TestAppContext, layout: Layout) -> gpui::WindowHandle<TranscriptView> {
    cx.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(900.), px(600.)),
                ))),
                ..Default::default()
            },
            move |_, cx| {
                cx.new(|_| {
                    let mut view = TranscriptView::new();
                    match layout {
                        Layout::Chat => {}
                        Layout::Mono => view.mono_mode("cat", 0xe86b5f, "MonoCat", cards::stub()),
                    }
                    view
                })
            },
        )
        .unwrap()
    })
}

fn render(window: gpui::WindowHandle<TranscriptView>, cx: &mut TestAppContext) {
    window.update(cx, |_, _, cx| cx.notify()).unwrap();
    cx.refresh().unwrap();
    cx.run_until_parked();
}

/// The display index of the turn's WorkLine, keyed where its first row lands.
fn work_line(view: &TranscriptView, turn: usize) -> Option<usize> {
    view.rows.iter().position(|row| {
        row.key == RowKey::new(turn, Slot::WorkLine)
            && matches!(row.body, Body::WorkLine { turn: t, .. } if t == turn)
    })
}

fn earlier() -> Vec<Row> {
    vec![row("user", "Earlier"), row("assistant", "Earlier answer")]
}

/// The fold line is live from before there is any work: a started turn whose
/// host has only acknowledged the prompt shows it too.
#[gpui::test]
fn a_started_turn_shows_its_live_line_before_the_first_response_row(cx: &mut TestAppContext) {
    for layout in [Layout::Chat, Layout::Mono] {
        let window = open(cx, layout);
        window
            .update(cx, |view, _, cx| {
                view.identity("codex", "Live Model");
                view.patch(0, earlier(), cx);
                view.streaming(true, cx);
                // The host receipt: the prompt, and no response row yet.
                view.patch(2, vec![row("user", "Next")], cx);
                let at = work_line(view, 3)
                    .unwrap_or_else(|| panic!("{layout:?}: no live WorkLine under the prompt"));
                assert!(
                    view.rows[..at].iter().any(|r| r.key.at == 2),
                    "{layout:?}: the line sits under the prompt"
                );
                assert!(view.work_line_live(3), "{layout:?}: the line is live");
            })
            .unwrap();
        render(window, cx);
        if matches!(layout, Layout::Mono) {
            let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            assert!(
                visual.debug_bounds("mono-turn-ticker").is_some(),
                "a Mono's header says it is thinking"
            );
        }
        window
            .update(cx, |view, _, cx| {
                let before = work_line(view, 3).unwrap();
                view.patch(3, vec![row("reasoning", "Looking around")], cx);
                assert_eq!(
                    work_line(view, 3),
                    Some(before),
                    "{layout:?}: the first row keeps the same line in place"
                );
                assert!(view.work_line_live(3));
            })
            .unwrap();
    }
}

/// Reopening a running host turn attaches after its prompt is already stored.
#[gpui::test]
fn attaching_to_a_running_turn_shows_its_live_line(cx: &mut TestAppContext) {
    for layout in [Layout::Chat, Layout::Mono] {
        let window = open(cx, layout);
        window
            .update(cx, |view, _, cx| {
                let mut rows = earlier();
                rows.push(row("user", "Still running"));
                view.patch(0, rows, cx);
                assert_eq!(work_line(view, 3), None, "a settled prompt has no line");
                view.streaming(true, cx);
                assert!(
                    work_line(view, 3).is_some(),
                    "{layout:?}: attach shows the line"
                );
                assert!(view.work_line_live(3));
            })
            .unwrap();
        render(window, cx);
        if matches!(layout, Layout::Mono) {
            let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            assert!(visual.debug_bounds("mono-turn-ticker").is_some());
        }
    }
}

/// The placeholder belongs to the live turn only. A turn that ends without any
/// response row, and the previous turn while a new prompt is in transit, keep
/// their settled layout.
#[gpui::test]
fn the_live_line_leaves_with_the_turn_and_never_reopens_the_previous_one(cx: &mut TestAppContext) {
    for layout in [Layout::Chat, Layout::Mono] {
        let window = open(cx, layout);
        window
            .update(cx, |view, _, cx| {
                view.patch(0, earlier(), cx);
                let settled: Vec<_> = view.rows.iter().map(|r| r.key).collect();
                view.streaming(true, cx);
                assert_eq!(
                    view.rows.iter().map(|r| r.key).collect::<Vec<_>>(),
                    settled,
                    "{layout:?}: no line before the prompt arrives"
                );
                assert!(!view.work_line_live(1));
                view.patch(2, vec![row("user", "Next")], cx);
                assert!(work_line(view, 3).is_some());
                view.streaming(false, cx);
                assert_eq!(
                    work_line(view, 3),
                    None,
                    "{layout:?}: the line ends with the turn"
                );
                assert!(view.rows.iter().all(|r| r.key.at < 3));
            })
            .unwrap();
        render(window, cx);
    }
}

/// The optimistic send path already has a response row; it keeps one line.
#[gpui::test]
fn an_optimistic_prompt_keeps_a_single_live_line(cx: &mut TestAppContext) {
    for layout in [Layout::Chat, Layout::Mono] {
        let window = open(cx, layout);
        window
            .update(cx, |view, _, cx| {
                view.patch(0, earlier(), cx);
                view.streaming(true, cx);
                view.submit_prompt("Next", &Default::default(), &Default::default(), cx);
                let lines = || {
                    view.rows
                        .iter()
                        .filter(|r| matches!(r.body, Body::WorkLine { turn: 3, .. }))
                        .count()
                };
                assert_eq!(lines(), 1, "{layout:?}");
                assert!(view.work_line_live(3));
            })
            .unwrap();
        render(window, cx);
    }
}

fn attachment() -> Row {
    Row {
        role: RowRole::Attachments,
        text: monocode_core::transcript::attachments::from_paths(&["/tmp/a.png".into()])
            .to_string(),
        first: true,
        sent_at: None,
        action: None,
    }
}

/// A turn that ended with only its prompt is settled: the next turn's start,
/// before its own prompt arrives, must not put the line under the old prompt.
#[gpui::test]
fn a_prompt_only_turn_does_not_get_a_line_when_the_next_turn_starts(cx: &mut TestAppContext) {
    for layout in [Layout::Chat, Layout::Mono] {
        let window = open(cx, layout);
        window
            .update(cx, |view, _, cx| {
                view.patch(0, earlier(), cx);
                view.streaming(true, cx);
                view.patch(2, vec![row("user", "Next")], cx);
                assert!(work_line(view, 3).is_some());
                view.streaming(false, cx);
                view.streaming(true, cx);
                assert_eq!(
                    work_line(view, 3),
                    None,
                    "{layout:?}: the old prompt stays settled"
                );
                assert_eq!(view.awaiting_first_row(), None, "{layout:?}");
                assert_eq!(view.mono_activity(), None, "{layout:?}");
                // The new prompt then gets its own line.
                view.patch(3, vec![row("user", "Again")], cx);
                assert!(work_line(view, 4).is_some(), "{layout:?}");
            })
            .unwrap();
        render(window, cx);
    }
}

/// Attaching to a running turn whose prompt came with an attachment: the Mono's
/// header ticks before and after the first response row; a finished turn's
/// does not.
#[gpui::test]
fn a_running_turn_with_an_attachment_keeps_the_mono_ticker(cx: &mut TestAppContext) {
    let window = open(cx, Layout::Mono);
    window
        .update(cx, |view, _, cx| {
            let mut rows = earlier();
            rows.extend([row("user", "Look at this"), attachment()]);
            view.patch(0, rows, cx);
            view.streaming(true, cx);
            assert!(view.mono_activity().is_some(), "before any response row");
            view.patch(4, vec![row("reasoning", "Looking")], cx);
            assert!(view.mono_activity().is_some(), "after a response row");
            view.streaming(false, cx);
            assert_eq!(view.mono_activity(), None, "a finished turn has none");
            view.streaming(true, cx);
            assert_eq!(view.mono_activity(), None, "nor does the next start");
        })
        .unwrap();
    render(window, cx);
}

/// Attaching to a stored prompt-only turn that stops without any response rows
/// records completion so the next turn's start does not recreate its live line.
#[gpui::test]
fn an_attached_prompt_only_turn_stays_settled_after_stopping(cx: &mut TestAppContext) {
    for layout in [Layout::Chat, Layout::Mono] {
        let window = open(cx, layout);
        window
            .update(cx, |view, _, cx| {
                let mut rows = earlier();
                rows.push(row("user", "Stored prompt"));
                view.patch(0, rows, cx);
                view.streaming(true, cx);
                assert!(work_line(view, 3).is_some(), "{layout:?}");
                view.streaming(false, cx);
                view.streaming(true, cx);
                assert_eq!(
                    work_line(view, 3),
                    None,
                    "{layout:?}: completed attached prompt must not reopen"
                );
                assert_eq!(view.awaiting_first_row(), None, "{layout:?}");
            })
            .unwrap();
        render(window, cx);
    }
}

/// A dated internal mono-system prompt opening a new stretch emits its day
/// separator on the synthetic placeholder start, matching the real response.
#[gpui::test]
fn internal_mono_placeholder_keeps_its_day_separator(cx: &mut TestAppContext) {
    let window = open(cx, Layout::Mono);
    window
        .update(cx, |view, _, cx| {
            let mut old = row("user", "Yesterday");
            old.sent_at = Some(1_700_000_000_000);
            let mut answer = row("assistant", "Done.");
            answer.sent_at = Some(1_700_000_060_000);
            let mut internal = row("mono-system", "Heartbeat");
            internal.sent_at = Some(1_700_200_000_000);
            view.patch(0, vec![old, answer, internal], cx);
            view.streaming(true, cx);
            assert!(view.mono_separator(3).is_some());
            // Ordinary user prompts already render their own separator above the bubble.
            let mut next_user = row("user", "Later");
            next_user.sent_at = Some(1_700_400_000_000);
            view.patch(3, vec![next_user], cx);
            assert!(view.mono_separator(4).is_none());
        })
        .unwrap();
    render(window, cx);
}

#[gpui::test]
fn live_status_row_updates_in_place_and_clears_on_output_or_finish(cx: &mut TestAppContext) {
    let window = open(cx, Layout::Chat);
    window
        .update(cx, |view, _, cx| {
            view.identity("claude", "Claude Sonnet");
            view.patch(0, earlier(), cx);
            view.streaming(true, cx);
            view.patch(2, vec![row("user", "Retry please")], cx);
            view.set_live_status(Some("Connection error · retrying (1/10)…".into()), cx);
            let live_rows: Vec<_> = view
                .rows
                .iter()
                .filter_map(|r| match &r.body {
                    Body::LiveStatus(text) => Some(text.to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(live_rows, vec!["Connection error · retrying (1/10)…"]);

            // Subsequent retry updates the single row in place.
            view.set_live_status(Some("Connection error · retrying (2/10) in 4s…".into()), cx);
            let live_rows: Vec<_> = view
                .rows
                .iter()
                .filter_map(|r| match &r.body {
                    Body::LiveStatus(text) => Some(text.to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(live_rows, vec!["Connection error · retrying (2/10) in 4s…"]);
        })
        .unwrap();
    render(window, cx);
    {
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        assert!(
            visual.debug_bounds("transcript-live-status").is_some(),
            "live retry status row must render while retrying"
        );
    }

    // Clearing the status removes the row; ending the turn also clears it.
    window
        .update(cx, |view, _, cx| {
            view.set_live_status(None, cx);
            assert!(
                view.rows
                    .iter()
                    .all(|r| !matches!(r.body, Body::LiveStatus(_)))
            );
            view.set_live_status(Some("API overloaded · retrying (1/5)…".into()), cx);
            assert!(
                view.rows
                    .iter()
                    .any(|r| matches!(r.body, Body::LiveStatus(_)))
            );
            view.streaming(false, cx);
            assert!(
                view.rows
                    .iter()
                    .all(|r| !matches!(r.body, Body::LiveStatus(_)))
            );
        })
        .unwrap();
    render(window, cx);
}

#[gpui::test]
fn row_updates_while_yielded_leave_the_recorded_elapsed_unchanged(cx: &mut TestAppContext) {
    use std::time::Duration;
    let window = open(cx, Layout::Chat);
    window
        .update(cx, |view, _, cx| {
            view.identity("antigravity", "Gemini 4 Neon Medium");
            view.patch(0, earlier(), cx);
            view.streaming(true, cx);
            view.patch(
                2,
                vec![row("user", "Avvia il watcher"), row("reasoning", "Lancio")],
                cx,
            );
            view.set_background_waiting(true, cx);
            view.patch(4, vec![row("assistant", "Attendo.")], cx);
            assert!(view.yielded_to_background());
            assert!(view.indexed.elapsed.contains_key(&3));

            let frozen = Duration::from_secs(42);
            view.indexed.elapsed.insert(3, frozen);
            view.patch(4, vec![row("assistant", "Attendo tue istruzioni.")], cx);
            view.patch(
                4,
                vec![row("assistant", "Attendo ancora tue istruzioni.")],
                cx,
            );
            assert!(view.yielded_to_background());
            assert_eq!(view.indexed.elapsed.get(&3).copied(), Some(frozen));
        })
        .unwrap();
}

#[gpui::test]
fn background_yielded_reply_freezes_work_line_clock_and_clears_live_status(
    cx: &mut TestAppContext,
) {
    use std::time::Duration;
    let window = open(cx, Layout::Chat);
    window
        .update(cx, |view, _, cx| {
            view.identity("antigravity", "Gemini 4 Neon Medium");
            view.patch(0, earlier(), cx);
            view.streaming(true, cx);
            view.patch(
                2,
                vec![
                    row("user", "Avvia il watcher"),
                    row("reasoning", "Lancio il watcher e controllo #llm"),
                ],
                cx,
            );
            // Background task already started while the agent is still thinking:
            // not yielded yet because no assistant answer exists.
            view.set_background_waiting(true, cx);
            assert!(!view.yielded_to_background());
            assert!(view.work_line_live(3));

            // Once the assistant finishes writing its reply, the turn yields:
            // WorkLine switches out of live mode, clock stops, actions settle,
            // and transient live status is hidden.
            view.set_live_status(Some("Background notice".into()), cx);
            view.patch(4, vec![row("assistant", "Attendo tue istruzioni.")], cx);
            assert!(view.yielded_to_background());
            assert!(!view.work_line_live(3));
            assert!(view.working_clock.is_none());
            assert!(
                view.rows
                    .iter()
                    .all(|r| !matches!(r.body, Body::LiveStatus(_)))
            );
            assert!(
                view.rows
                    .iter()
                    .any(|r| matches!(r.body, Body::Actions { complete: true, .. }))
            );
            assert!(view.indexed.elapsed.contains_key(&3));
        })
        .unwrap();
    let ticks_before = window.read_with(cx, |view, _| view.working_ticks).unwrap();
    cx.executor().advance_clock(Duration::from_secs(5));
    cx.run_until_parked();
    let ticks_after = window.read_with(cx, |view, _| view.working_ticks).unwrap();
    assert_eq!(
        ticks_after, ticks_before,
        "working_clock must not tick while waiting on background tasks"
    );

    // If the background task wakes the agent back up with new reasoning/tools,
    // the turn immediately returns to active working mode.
    window
        .update(cx, |view, _, cx| {
            view.patch(5, vec![row("reasoning", "Nuova menzione ricevuta")], cx);
            assert!(!view.yielded_to_background());
            assert!(view.work_line_live(3));
            assert!(view.working_clock.is_some());

            // Yielding again after the follow-up answer settles the header again,
            // and finishing the turn preserves the frozen elapsed duration.
            view.patch(6, vec![row("assistant", "Gestita la menzione.")], cx);
            assert!(view.yielded_to_background());
            assert!(!view.work_line_live(3));
            let frozen = Duration::from_secs(12);
            view.indexed.elapsed.insert(3, frozen);
            view.streaming(false, cx);
            assert_eq!(view.indexed.elapsed.get(&3).copied(), Some(frozen));
            assert_eq!(view.turns.get(&3).map(|t| t.duration_ms), Some(12_000));
        })
        .unwrap();
    render(window, cx);
}
