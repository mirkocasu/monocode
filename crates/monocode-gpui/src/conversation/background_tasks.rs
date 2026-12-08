//! "Running in background": the commands and subagents the provider reports
//! as running sit on the composer's ledge above the message queue until they
//! finish. Whether the turn is settled is the provider's own yield, not this
//! list.
use super::{Conversation, composer_shelf};
use crate::{
    theme::content,
    ui::{icon, live::ElapsedClock},
};
use gpui::{
    AnyElement, Context, Entity, MouseButton, Role, SharedString, Window, div, prelude::*, px,
};
use monocode_core::provider::{BackgroundTask, Kind};
use std::collections::HashMap;

const ROW_HEIGHT: f32 = 38.;
/// More rows than this scroll inside the card.
const VISIBLE_ROWS: f32 = 4.;
const LIVE: u32 = 0x4ade80;

#[derive(Default)]
pub(super) struct BackgroundTasks {
    tasks: Vec<BackgroundTask>,
    /// The provider has ended its answer and is idle; the turn stays open only
    /// for background work or a possible self-wake. Independent of `tasks`.
    provider_yielded: bool,
    /// The turn's last reply is that answer, so the turn reads as settled.
    yielded: bool,
    collapsed: bool,
    motion: composer_shelf::Motion,
    /// Each task's clock, by task id.
    clocks: HashMap<String, Entity<ElapsedClock>>,
    /// Tasks whose stop was requested and that are still listed.
    stopping: std::collections::HashSet<String>,
}
impl BackgroundTasks {
    pub(super) fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
    pub(super) fn is_yielded(&self) -> bool {
        self.yielded
    }
    /// The provider has yielded; a message typed now goes straight to the live turn.
    pub(super) fn is_waiting(&self) -> bool {
        self.provider_yielded
    }
    #[cfg(test)]
    pub(super) fn is_stopping(&self, id: &str) -> bool {
        self.stopping.contains(id)
    }
}

impl Conversation {
    pub(super) fn sync_background_yielded(&mut self, cx: &gpui::App) -> bool {
        let yielded = self.transcript.read(cx).yielded_to_background();
        if self.background.yielded == yielded {
            return false;
        }
        self.background.yielded = yielded;
        true
    }

    /// Commands or subagents the provider reports as still running.
    pub(crate) fn has_background_work(&self) -> bool {
        !self.background.is_empty()
    }

    /// The answer is finished and the turn stays open only for background work
    /// or a possible self-wake.
    pub(crate) fn background_yielded(&self) -> bool {
        self.background.is_yielded()
    }

    #[cfg(test)]
    pub(crate) fn apply_background_update_for_test(
        &mut self,
        update: crate::runtime::Update,
        cx: &mut Context<Self>,
    ) {
        let mut run = super::Run {
            generation: self.turn.submission_generation(),
            source_provider: self.summary.provider.clone(),
            source_account: self.settings.account.id.clone(),
            model_id: None,
            worktree_message: String::new(),
        };
        self.apply_update(update, &mut run, cx);
    }

    pub(super) fn set_background(&mut self, tasks: Vec<BackgroundTask>, cx: &mut Context<Self>) {
        let animate = !cx.reduce_motion();
        for task in &tasks {
            if !self.background.tasks.iter().any(|old| old.id == task.id) {
                self.background
                    .motion
                    .insert(&task.id, self.background.tasks.is_empty(), animate);
            }
        }
        self.background
            .stopping
            .retain(|id| tasks.iter().any(|task| &task.id == id));
        let clocks = &mut self.background.clocks;
        clocks.retain(|id, _| tasks.iter().any(|task| &task.id == id));
        for task in &tasks {
            let started_at = task.started_at;
            clocks
                .entry(task.id.clone())
                .or_insert_with(|| cx.new(|cx| ElapsedClock::new(started_at, cx)));
        }
        self.background.tasks = tasks;
        self.sync_background_waiting(cx);
    }

    /// Whether the provider has finished its answer and is idle.
    pub(super) fn set_provider_yielded(&mut self, yielded: bool, cx: &mut Context<Self>) {
        self.background.provider_yielded = yielded;
        self.sync_background_waiting(cx);
    }

    fn sync_background_waiting(&mut self, cx: &mut Context<Self>) {
        let waiting = self.background.is_waiting();
        self.transcript
            .update(cx, |v, cx| v.set_background_waiting(waiting, cx));
        if self.sync_background_yielded(cx) {
            cx.emit(super::SessionChanged::Marks);
        }
        cx.notify();
    }

    pub(super) fn clear_background(&mut self) {
        self.background.tasks.clear();
        self.background.provider_yielded = false;
        self.background.yielded = false;
        self.background.clocks.clear();
        self.background.stopping.clear();
    }

    /// Whether a listed task can be stopped on its own: Claude stops it by id,
    /// Antigravity is asked to stop it with its own task tool.
    fn can_stop_task(&self) -> bool {
        matches!(
            Kind::from_id(&self.summary.provider),
            Kind::Claude | Kind::Antigravity
        ) && self.turn.busy()
            && !self.is_remote()
    }

    /// Stops one background task and leaves the rest of the turn running.
    pub(super) fn stop_background_task(&mut self, task: &BackgroundTask, cx: &mut Context<Self>) {
        if self.background.stopping.contains(&task.id) || !self.can_stop_task() {
            return;
        }
        match Kind::from_id(&self.summary.provider) {
            Kind::Claude => {
                let Some(controls) = self.turn.controls() else {
                    return;
                };
                let sent = controls
                    .send(monocode_core::agent::Control {
                        approval_instance: None,
                        id: task.id.clone(),
                        decision: monocode_core::agent::Decision::StopTask,
                    })
                    .is_ok();
                if !sent {
                    return;
                }
            }
            Kind::Antigravity => {
                // ACP has no per-task stop: ask the agent, as one would in its
                // CLI, and deliver the request at once like an alternate send.
                let what = task
                    .command
                    .as_deref()
                    .map(|command| format!("`{}`", first_line(command)))
                    .unwrap_or_else(|| format!("\"{}\"", one_line(&task.description)));
                self.enqueue_follow_up_message(
                    format!(
                        "Stop the background task {what} now with your task tool (kill it), leave any other task running, and confirm in one short sentence."
                    ),
                    Vec::new(),
                    None,
                    true,
                    cx,
                );
            }
            _ => return,
        }
        self.background.stopping.insert(task.id.clone());
        cx.notify();
    }

    /// The square that stops one task, or a quiet "Stopping" once asked.
    fn stop_task_button(
        &self,
        task: &BackgroundTask,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.can_stop_task() {
            return None;
        }
        if self.background.stopping.contains(&task.id) {
            return Some(
                div()
                    .flex_shrink_0()
                    .text_size(px(11.))
                    .text_color(content(0.45))
                    .child("Stopping…")
                    .into_any_element(),
            );
        }
        let label = format!("Stop {}", one_line(&task.description));
        let target = task.clone();
        Some(
            div()
                .id(SharedString::from(format!("stop-background-{}", task.id)))
                .debug_selector({
                    let id = task.id.clone();
                    move || format!("stop-background-{id}")
                })
                .role(Role::Button)
                .aria_label(label)
                .size(px(20.))
                .flex_shrink_0()
                .rounded_md()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(content(0.08)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.stop_background_task(&target, cx);
                }))
                .child(div().size(px(8.)).rounded(px(1.5)).bg(content(0.55)))
                .into_any_element(),
        )
    }

    pub(super) fn background_shelf(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let width = self.composer.anchor().get().map(|bounds| bounds.size.width);
        let tasks = &self.background.tasks;
        self.background.motion.retain(
            tasks.iter().map(|task| task.id.as_str()),
            !cx.reduce_motion() && width.is_some(),
        );
        if tasks.is_empty() {
            return div().into_any_element();
        }
        // Over a queued message the card tucks in behind it, a deck of two.
        let inset = if self.follow_ups.is_empty() {
            px(8.)
        } else {
            px(20.)
        };
        let card_width = (width.unwrap_or_default() - inset * 2.).max(px(0.));
        let row_width = (card_width - px(22.)).max(px(0.));
        let count = tasks.len();
        // A lone task folds into the header: its title takes the subtitle's
        // place and its clock sits at the end, so the card stays one row.
        let single = (count == 1).then(|| &tasks[0]);
        let collapsible = count > 1;
        let collapsed = collapsible && self.background.collapsed;
        let title = if count == 1 {
            "Running in background".to_owned()
        } else {
            format!("{count} tasks running in background")
        };
        let agent = Kind::from_id(&self.summary.provider).label();
        let header = div()
            .id("background-tasks-header")
            .debug_selector(|| "background-tasks-header".into())
            .role(Role::Button)
            .aria_label(title.clone())
            .when(collapsible, |d| d.aria_expanded(!collapsed))
            .h(px(30.))
            .flex()
            .items_center()
            .gap(px(8.))
            .when(collapsible, |d| {
                d.cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                    this.background.collapsed = !this.background.collapsed;
                    cx.notify();
                }))
            })
            .child(
                div()
                    .size(px(16.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(crate::ui::live::spinner(crate::pulse::Rate::Half)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(content(0.8))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(title),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(content(0.35))
                    .child(if let Some(task) = single {
                        one_line(&task.description)
                    } else if collapsed {
                        tasks
                            .iter()
                            .map(|task| one_line(&task.description))
                            .collect::<Vec<_>>()
                            .join(" · ")
                    } else {
                        format!("{agent} continues when they finish")
                    }),
            )
            .when_some(single, |d, task| d.child(self.live_clock(task)))
            .when_some(
                single.and_then(|task| self.stop_task_button(task, cx)),
                |d, stop| d.child(stop),
            )
            .when(collapsible, |d| {
                d.child(
                    div()
                        .size(px(20.))
                        .flex_shrink_0()
                        .rounded_md()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(content(0.45))
                        .hover(|s| s.bg(content(0.08)).text_color(content(0.9)))
                        .child(icon(
                            if collapsed {
                                "chevron-up"
                            } else {
                                "chevron-down-2"
                            },
                            12.,
                        )),
                )
            });
        let rows = div()
            .id("background-tasks-rows")
            .max_h(px(ROW_HEIGHT * VISIBLE_ROWS))
            .overflow_y_scroll()
            .children(tasks.iter().map(|task| {
                let row = background_row(task, self.live_clock(task))
                    .children(self.stop_task_button(task, cx));
                self.background.motion.row(&task.id, row, row_width, window)
            }));
        let card = composer_shelf::card("background-tasks-card", self.composer.classic_layout())
            .role(Role::Group)
            .aria_label("Background tasks")
            .child(header)
            .when(!collapsed && single.is_none(), |d| d.child(rows));
        composer_shelf::shelf("background-tasks")
            .px(inset)
            .child(self.background.motion.card(card, card_width, window))
            .into_any_element()
    }
}

fn background_row(task: &BackgroundTask, clock: AnyElement) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("background-{}", task.id)))
        .debug_selector({
            let id = task.id.clone();
            move || format!("background-task-{id}")
        })
        .role(Role::Group)
        .aria_label(format!("Background task: {}", one_line(&task.description)))
        .min_h(px(ROW_HEIGHT))
        .flex()
        .items_center()
        .gap(px(10.))
        .border_t_1()
        .border_color(content(0.05))
        .child(
            div()
                .size(px(24.))
                .flex_shrink_0()
                .rounded(px(7.))
                .bg(content(0.07))
                .text_color(content(0.6))
                .flex()
                .items_center()
                .justify_center()
                .child(icon(if task.agent { "bot" } else { "terminal" }, 13.)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .truncate()
                        .text_color(content(0.8))
                        .child(one_line(&task.description)),
                )
                .when_some(task.command.clone(), |d, command| {
                    d.child(
                        div()
                            .truncate()
                            .font_family(crate::fonts::mono())
                            .text_size(px(11.))
                            .text_color(content(0.4))
                            .child(format!("$ {}", first_line(&command))),
                    )
                }),
        )
        .child(clock)
}

impl Conversation {
    /// Elapsed time beside a breathing green dot. The dot breathes by live
    /// paint and the time is its own view, so neither renders the
    /// conversation.
    fn live_clock(&self, task: &BackgroundTask) -> AnyElement {
        let live: gpui::Hsla = gpui::rgb(LIVE).into();
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(content(0.45))
                    .children(self.background.clocks.get(&task.id).cloned()),
            )
            .child(
                crate::ui::live::looping(
                    std::time::Duration::from_millis(2_000),
                    crate::pulse::Rate::Low,
                    move |bounds, phase, window, _| {
                        // A slow breath: the dot swells and its halo fades out.
                        let breath = 0.5 - 0.5 * (phase * std::f32::consts::TAU).cos();
                        window.paint_quad(
                            gpui::fill(bounds, live.opacity(0.25 * (1. - breath)))
                                .corner_radii(bounds.size.width / 2.),
                        );
                        let dot =
                            gpui::Bounds::centered_at(bounds.center(), gpui::size(px(6.), px(6.)));
                        window.paint_quad(
                            gpui::fill(dot, live.opacity(0.65 + 0.35 * breath))
                                .corner_radii(px(3.)),
                        );
                    },
                )
                .size(px(12.)),
            )
            .into_any_element()
    }
}

/// A provider's free text on one row: runs of whitespace, newlines included,
/// become one space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_line(command: &str) -> &str {
    command
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(command)
        .trim()
}

#[cfg(test)]
mod tests {
    use super::{BackgroundTask, Conversation, first_line, one_line};
    use crate::{input, store::Database};
    use gpui::{TestAppContext, VisualTestContext, prelude::*};
    use monocode_core::store::Store;
    use std::path::Path;

    fn task(id: &str, agent: bool) -> BackgroundTask {
        BackgroundTask {
            id: id.into(),
            description: format!("Task {id}"),
            agent,
            command: (!agent).then(|| "npm run dev".into()),
            started_at: monocode_core::time::now_ms(),
        }
    }

    #[gpui::test]
    fn background_work_sits_on_the_ledge_steers_new_messages_and_clears_on_stop(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("claude", "/tmp").unwrap();
        let window = cx.update(|cx| {
            input::bind(cx);
            cx.set_reduce_motion(true);
            cx.set_global(crate::settings::Preferences::from(
                monocode_core::prefs_schema::Preferences {
                    follow_up: "queue".into(),
                    ..Default::default()
                },
            ));
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.turn.set_busy(true);
                    view.set_background(vec![task("dev", false), task("review", true)], cx);
                    view.set_provider_yielded(true, cx);
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("background-task-dev").is_some());
        assert!(visual.debug_bounds("background-task-review").is_some());

        let header = visual.debug_bounds("background-tasks-header").unwrap();
        visual.simulate_click(header.center(), Default::default());
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("background-task-dev").is_none());
        assert!(visual.debug_bounds("background-tasks-header").is_some());

        window
            .update(visual, |view, _, cx| {
                view.enqueue_follow_up("Is the server up?".into(), None, cx);
                assert!(
                    view.follow_ups.messages_for_test()[0].steer,
                    "a message must not wait behind a server that never ends"
                );
                view.stop(cx);
                assert!(view.background.is_empty());
            })
            .unwrap();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("background-tasks-header").is_none());
    }

    #[gpui::test]
    fn messages_queued_while_working_send_normally_once_only_background_work_is_left(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("claude", "/tmp").unwrap();
        let (controls, received) = std::sync::mpsc::channel();
        let window = cx.update(|cx| {
            input::bind(cx);
            cx.set_global(crate::settings::Preferences::from(
                monocode_core::prefs_schema::Preferences {
                    follow_up: "queue".into(),
                    ..Default::default()
                },
            ));
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view
                })
            })
            .unwrap()
        });
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.follow_ups.set_ready_for_test(true);
                view.enqueue_follow_up("First queued".into(), None, cx);
                view.enqueue_follow_up("Second queued".into(), None, cx);
                view.enqueue_follow_up("Plan next".into(), Some(input::Command::Plan), cx);
                assert!(!view.follow_ups.messages_for_test()[0].steer);
                assert_eq!(
                    view.follow_up_action(false, cx).map(|a| a.label()),
                    Some("Queue")
                );
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            received.try_recv().is_err(),
            "queued messages wait while the agent is still working"
        );

        // Once the agent answers and only background work remains, the submit
        // button returns to normal Send and queued plain messages deliver in order.
        window
            .update(cx, |view, _, cx| {
                view.set_background(vec![task("dev", false)], cx);
                assert_eq!(
                    view.follow_up_action(false, cx).map(|a| a.label()),
                    Some("Queue"),
                    "tasks running while the agent still works do not change how a message sends"
                );
                view.set_provider_yielded(true, cx);
                assert_eq!(
                    view.follow_up_action(false, cx),
                    None,
                    "replying while only background tasks run shows normal Send, not Steer"
                );
                view.pump_follow_ups(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let control = received
            .try_recv()
            .expect("a queued message must not wait behind a background task");
        let monocode_core::agent::Decision::Steer(first) = control.decision else {
            panic!("expected immediate delivery")
        };
        assert_eq!(first.text, "First queued");

        // The provider reports the reopened turn with the delivery, and yields
        // again once it has answered the first message.
        window
            .update(cx, |view, _, cx| {
                view.set_provider_yielded(false, cx);
                view.follow_up_delivered(&first.id, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            received.try_recv().is_err(),
            "the next message waits for the answer to the previous one"
        );
        window
            .update(cx, |view, _, cx| {
                view.set_provider_yielded(true, cx);
                view.pump_follow_ups(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let control = received.try_recv().expect("second queued message follows");
        let monocode_core::agent::Decision::Steer(second) = control.decision else {
            panic!("expected immediate delivery")
        };
        assert_eq!(second.text, "Second queued");

        window
            .update(cx, |view, _, cx| view.follow_up_delivered(&second.id, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(
            received.try_recv().is_err(),
            "a message with a mode change still waits for the turn to end"
        );
    }

    fn antigravity_conversation(
        cx: &mut TestAppContext,
        follow_up: &str,
    ) -> (
        gpui::WindowHandle<Conversation>,
        std::sync::mpsc::Receiver<monocode_core::agent::Control>,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("antigravity", "/tmp").unwrap();
        let (controls, received) = std::sync::mpsc::channel();
        let window = cx.update(|cx| {
            cx.set_reduce_motion(true);
            cx.set_global(crate::settings::Preferences::from(
                monocode_core::prefs_schema::Preferences {
                    follow_up: follow_up.into(),
                    ..Default::default()
                },
            ));
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.turn.set_busy(true);
                    view.turn.set_controls(controls);
                    view.follow_ups.set_ready_for_test(true);
                    view
                })
            })
            .unwrap()
        });
        (window, received)
    }

    /// Antigravity's own CLI holds a message typed while it works (its default
    /// `Queued Messages: Queue`); only the alternate send (alt+m there) joins
    /// the running turn at once. Monocode's Steer preference never changes it.
    #[gpui::test]
    fn antigravity_holds_a_follow_up_whatever_the_preference_until_sent_with_the_alternate(
        cx: &mut TestAppContext,
    ) {
        for preference in ["steer", "queue"] {
            let (window, received) = antigravity_conversation(cx, preference);
            window
                .update(cx, |view, _, cx| {
                    assert_eq!(
                        view.follow_up_action(false, cx).map(|a| a.label()),
                        Some("Queue")
                    );
                    view.enqueue_follow_up("held".into(), None, cx);
                    assert!(!view.follow_ups.messages_for_test()[0].steer);
                    view.pump_follow_ups(cx);
                })
                .unwrap();
            cx.run_until_parked();
            assert!(received.try_recv().is_err(), "{preference}");
            window
                .update(cx, |view, _, cx| {
                    assert!(view.steers_follow_up(true, cx));
                    assert_eq!(
                        view.follow_up_action(true, cx).map(|a| a.label()),
                        Some("Steer")
                    );
                    view.enqueue_follow_up_inverted("now".into(), None, true, cx);
                    view.pump_follow_ups(cx);
                })
                .unwrap();
            cx.run_until_parked();
            let control = received
                .try_recv()
                .expect("the alternate send is immediate");
            let monocode_core::agent::Decision::Steer(sent) = control.decision else {
                panic!("expected a steer")
            };
            assert_eq!(sent.text, "now", "{preference}");
        }
    }

    /// Capture agy/cap_f.jsonl: a prompt sent while yielded on background work
    /// is harmless to it. Queued messages go into the open turn when it yields,
    /// one per answer and in order, while the background tasks stay listed.
    #[gpui::test]
    fn antigravity_queued_messages_go_into_the_yielded_turn_one_per_answer(
        cx: &mut TestAppContext,
    ) {
        let (window, received) = antigravity_conversation(cx, "steer");
        window
            .update(cx, |view, _, cx| {
                view.enqueue_follow_up("first".into(), None, cx);
                view.enqueue_follow_up("second".into(), None, cx);
                view.set_background(vec![task("dev", false)], cx);
                view.pump_follow_ups(cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(received.try_recv().is_err(), "held while the agent works");
        window
            .update(cx, |view, _, cx| {
                view.set_provider_yielded(true, cx);
                view.pump_follow_ups(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let monocode_core::agent::Decision::Steer(first) = received
            .try_recv()
            .expect("delivered at the yield")
            .decision
        else {
            panic!("expected a steer")
        };
        assert_eq!(first.text, "first");
        window
            .update(cx, |view, _, cx| {
                view.set_provider_yielded(false, cx);
                view.follow_up_delivered(&first.id, cx);
                view.pump_follow_ups(cx);
                assert!(!view.background.is_empty(), "the task stays listed");
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            received.try_recv().is_err(),
            "the second waits for the answer"
        );
        window
            .update(cx, |view, _, cx| {
                view.set_provider_yielded(true, cx);
                view.pump_follow_ups(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let monocode_core::agent::Decision::Steer(second) = received
            .try_recv()
            .expect("the next answer releases it")
            .decision
        else {
            panic!("expected a steer")
        };
        assert_eq!(second.text, "second");
    }

    /// A refused delivery returns the message to the head of the queue, and an
    /// open approval keeps it from being delivered at all.
    #[gpui::test]
    fn a_queued_message_waits_out_an_approval_and_returns_to_the_head_when_refused(
        cx: &mut TestAppContext,
    ) {
        let (window, received) = antigravity_conversation(cx, "steer");
        window
            .update(cx, |view, _, cx| {
                view.enqueue_follow_up("first".into(), None, cx);
                view.enqueue_follow_up("second".into(), None, cx);
                view.set_provider_yielded(true, cx);
                view.push_approval_for_test(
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
                view.pump_follow_ups(cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            received.try_recv().is_err(),
            "never delivered over an approval"
        );
        window
            .update(cx, |view, _, cx| {
                view.turn.clear_approvals();
                view.pump_follow_ups(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let monocode_core::agent::Decision::Steer(first) = received.try_recv().unwrap().decision
        else {
            panic!("expected a steer")
        };
        window
            .update(cx, |view, _, cx| {
                view.follow_up_refused(&first.id, cx);
                let texts: Vec<_> = view
                    .follow_ups
                    .messages_for_test()
                    .iter()
                    .map(|m| m.text.as_str())
                    .collect();
                assert_eq!(texts, ["first", "second"]);
                assert!(view.follow_ups.messages_for_test()[0].deferred);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_message_goes_straight_to_a_yielded_turn_whatever_its_task_list_holds(
        cx: &mut TestAppContext,
    ) {
        let (window, _) = live_conversation(cx, "claude");
        window
            .update(cx, |view, _, cx| {
                cx.set_global(crate::settings::Preferences::from(
                    monocode_core::prefs_schema::Preferences {
                        follow_up: "queue".into(),
                        ..Default::default()
                    },
                ));
                assert!(!view.steers_follow_up(false, cx));
                // Yielded with no task listed: only a wake window is left.
                view.set_provider_yielded(true, cx);
                assert!(view.background.is_empty());
                assert!(view.background.is_waiting());
                assert!(view.steers_follow_up(false, cx));
                view.set_provider_yielded(false, cx);
                assert!(!view.steers_follow_up(false, cx));
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_lone_task_folds_into_the_header(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("claude", "/tmp").unwrap();
        let window = cx.update(|cx| {
            cx.set_reduce_motion(true);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.set_background(vec![task("dev", false)], cx);
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("background-tasks-header").is_some());
        assert!(visual.debug_bounds("background-task-dev").is_none());
    }

    #[test]
    fn a_command_shows_its_first_line() {
        assert_eq!(first_line("\n  npm run dev\nsecond"), "npm run dev");
    }

    #[test]
    fn a_description_collapses_to_one_line_without_changing_the_task() {
        let mut task = task("dev", false);
        task.description = "  Watch the\n\n build\t logs  \r\n".into();
        assert_eq!(one_line(&task.description), "Watch the build logs");
        assert_eq!(task.description, "  Watch the\n\n build\t logs  \r\n");
        assert_eq!(one_line("Task dev"), "Task dev");
        assert_eq!(one_line(" \n "), "");
    }

    #[gpui::test]
    fn yielded_background_reply_clears_responding_and_never_shows_streaming_status(
        cx: &mut TestAppContext,
    ) {
        use crate::conversation::Run;
        use crate::runtime::Update;
        use monocode_core::transcript::{Role as RowRole, Row};

        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("antigravity", "/tmp").unwrap();
        let window = cx.update(|cx| {
            cx.set_reduce_motion(true);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.turn.set_busy(true);
                    view.transcript.update(cx, |t, cx| t.streaming(true, cx));
                    view
                })
            })
            .unwrap()
        });
        let mut run = window
            .read_with(cx, |view, _| Run {
                generation: view.turn.submission_generation(),
                source_provider: "antigravity".into(),
                source_account: String::new(),
                model_id: None,
                worktree_message: String::new(),
            })
            .unwrap();
        let make_row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        window
            .update(cx, |view, _, cx| {
                // Default "Streaming…" status must never render a live status row.
                let mut update = Update::rows(
                    0,
                    &[
                        make_row(RowRole::User, "Bootstrap"),
                        make_row(
                            RowRole::Assistant,
                            "Bootstrap completato. Attendo tue istruzioni.",
                        ),
                    ],
                    "Streaming…",
                );
                update.background = Some(vec![task("watcher", false)]);
                update.yielded = Some(true);
                view.apply_update(update, &mut run, cx);
                assert!(view.is_busy(), "turn stays alive for Stop and follow-ups");
                assert!(
                    !view.responding(),
                    "agent is no longer actively working once reply yielded to background task"
                );
                assert!(view.transcript.read(cx).yielded_to_background());

                // Claude's "Waiting for background tasks…" status also stays out of the transcript.
                let waiting = Update::status("Waiting for background tasks…");
                view.apply_update(waiting, &mut run, cx);
                assert!(!view.responding());
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(
            visual.debug_bounds("transcript-live-status").is_none(),
            "Streaming… / Waiting for background tasks… must not render a live status row"
        );
        assert!(visual.debug_bounds("background-tasks-header").is_some());

        // The list emptying while the provider is still yielded settles nothing
        // new: only the provider's own wake resumes work.
        window
            .update(visual, |view, _, cx| {
                let mut emptied = Update::status("Waiting for background tasks…");
                emptied.background = Some(Vec::new());
                view.apply_update(emptied, &mut run, cx);
                assert!(!view.responding());
                assert!(view.transcript.read(cx).yielded_to_background());
                let mut resumed = Update::status("Streaming…");
                resumed.yielded = Some(false);
                view.apply_update(resumed, &mut run, cx);
                assert!(view.responding());
                assert!(!view.transcript.read(cx).yielded_to_background());
            })
            .unwrap();
    }

    /// Tasks run while the agent works and streams text; only the provider's
    /// own yield settles the turn, and picking the work back up undoes it.
    #[gpui::test]
    fn running_tasks_settle_the_turn_only_while_the_provider_has_yielded(cx: &mut TestAppContext) {
        use crate::conversation::Run;
        use crate::runtime::Update;
        use monocode_core::transcript::{Role as RowRole, Row};

        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("claude", "/tmp").unwrap();
        let window = cx.update(|cx| {
            cx.set_reduce_motion(true);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.turn.set_busy(true);
                    view.transcript.update(cx, |t, cx| t.streaming(true, cx));
                    view
                })
            })
            .unwrap()
        });
        let mut run = window
            .read_with(cx, |view, _| Run {
                generation: view.turn.submission_generation(),
                source_provider: "claude".into(),
                source_account: String::new(),
                model_id: None,
                worktree_message: String::new(),
            })
            .unwrap();
        let make_row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        let settled = |view: &Conversation, cx: &gpui::App| {
            (
                view.responding(),
                view.transcript.read(cx).yielded_to_background(),
            )
        };
        window
            .update(cx, |view, _, cx| {
                // a. The model streams its reply while a task runs.
                let mut update = Update::rows(
                    0,
                    &[
                        make_row(RowRole::User, "Start the watcher"),
                        make_row(RowRole::Assistant, "The watcher is up, now checking"),
                    ],
                    "Streaming…",
                );
                update.background = Some(vec![task("watcher", false)]);
                view.apply_update(update, &mut run, cx);
                assert_eq!(settled(view, cx), (true, false));
                assert!(!view.background.is_empty());

                // b. The provider yields: the reply is the answer.
                let mut update = Update::status("Waiting for background tasks…");
                update.yielded = Some(true);
                view.apply_update(update, &mut run, cx);
                assert_eq!(settled(view, cx), (false, true));

                // c. It picks the work back up with the task still running.
                let mut update = Update::status("Streaming…");
                update.yielded = Some(false);
                view.apply_update(update, &mut run, cx);
                assert_eq!(settled(view, cx), (true, false));
                assert!(!view.background.is_empty());

                // The provider's yield alone settles the turn: an empty list, or
                // one that arrives or empties later, changes nothing.
                let mut update = Update::status("Streaming…");
                update.background = Some(Vec::new());
                view.apply_update(update, &mut run, cx);
                assert_eq!(settled(view, cx), (true, false));
                let mut update = Update::status("Waiting for background tasks…");
                update.yielded = Some(true);
                view.apply_update(update, &mut run, cx);
                assert_eq!(settled(view, cx), (false, true), "a wake window is a yield");
                let mut update = Update::status("Waiting for background tasks…");
                update.background = Some(vec![task("watcher", false)]);
                view.apply_update(update, &mut run, cx);
                assert_eq!(settled(view, cx), (false, true));
                let mut update = Update::status("Waiting for background tasks…");
                update.background = Some(Vec::new());
                view.apply_update(update, &mut run, cx);
                assert_eq!(
                    settled(view, cx),
                    (false, true),
                    "the task ending is not a wake"
                );
                assert!(view.background.is_empty());
                assert!(view.background.is_waiting());
                let mut update = Update::status("Waiting for background tasks…");
                update.background = Some(vec![task("watcher", false)]);
                view.apply_update(update, &mut run, cx);
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("background-tasks-header").is_some());
    }

    fn live_conversation(
        cx: &mut TestAppContext,
        provider: &str,
    ) -> (gpui::WindowHandle<Conversation>, crate::conversation::Run) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create(provider, "/tmp").unwrap();
        let window = cx.update(|cx| {
            cx.set_reduce_motion(true);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.turn.set_busy(true);
                    view.transcript.update(cx, |t, cx| t.streaming(true, cx));
                    view
                })
            })
            .unwrap()
        });
        let run = window
            .read_with(cx, |view, _| crate::conversation::Run {
                generation: view.turn.submission_generation(),
                source_provider: provider.into(),
                source_account: view.settings.account.id.clone(),
                model_id: None,
                worktree_message: String::new(),
            })
            .unwrap();
        (window, run)
    }

    fn row(role: monocode_core::transcript::Role, text: &str) -> monocode_core::transcript::Row {
        monocode_core::transcript::Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        }
    }

    #[gpui::test]
    fn the_list_shown_is_the_latest_one_core_published_for_the_whole_live_turn(
        cx: &mut TestAppContext,
    ) {
        use crate::runtime::Update;
        use monocode_core::transcript::Role;

        let (window, mut run) = live_conversation(cx, "claude");
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let shown = |visual: &mut VisualTestContext| {
            visual.refresh().unwrap();
            visual.debug_bounds("background-tasks-header").is_some()
        };
        let ids = |view: &Conversation| {
            view.background
                .tasks
                .iter()
                .map(|task| task.id.clone())
                .collect::<Vec<_>>()
        };
        window
            .update(visual, |view, _, cx| {
                let mut yielded = Update::rows(
                    0,
                    &[
                        row(Role::User, "start the server"),
                        row(Role::Assistant, "Server is starting."),
                    ],
                    "Streaming…",
                );
                yielded.background = Some(vec![task("dev", false)]);
                view.apply_update(yielded, &mut run, cx);
                assert_eq!(ids(view), ["dev"]);
            })
            .unwrap();
        assert!(shown(visual));

        // A mid-turn follow-up puts the agent back to work, not the list away.
        window
            .update(visual, |view, _, cx| {
                let mut follow_up = Update::rows(
                    0,
                    &[
                        row(Role::User, "start the server"),
                        row(Role::Assistant, "Server is starting."),
                        row(Role::User, "and the watcher too"),
                    ],
                    "Streaming…",
                );
                follow_up.background = Some(vec![task("dev", false), task("watch", false)]);
                view.apply_update(follow_up, &mut run, cx);
                assert!(view.responding(), "the follow-up has the agent working");
                assert_eq!(ids(view), ["dev", "watch"]);
            })
            .unwrap();
        assert!(shown(visual));

        // Updates that carry no list leave the shown one alone.
        window
            .update(visual, |view, _, cx| {
                view.apply_update(Update::status("Streaming…"), &mut run, cx);
                let mut working = Update::rows(
                    0,
                    &[
                        row(Role::User, "start the server"),
                        row(Role::Assistant, "Server is starting."),
                        row(Role::User, "and the watcher too"),
                        row(Role::Assistant, "Both are running."),
                    ],
                    "Streaming…",
                );
                working.model = Some("claude-opus-5-5".into());
                view.apply_update(working, &mut run, cx);
                assert_eq!(ids(view), ["dev", "watch"]);
            })
            .unwrap();
        assert!(shown(visual));

        // Within one burst the last publication wins, and an empty one empties it.
        window
            .update(visual, |view, _, cx| {
                let mut one = Update::status("Streaming…");
                one.background = Some(vec![task("dev", false), task("watch", false)]);
                let mut two = Update::status("Streaming…");
                two.background = Some(vec![task("watch", false)]);
                let mut folded = one;
                assert!(folded.absorb(two).is_none());
                view.apply_update(folded, &mut run, cx);
                assert_eq!(ids(view), ["watch"]);
                let mut none = Update::status("Streaming…");
                none.background = Some(Vec::new());
                view.apply_update(none, &mut run, cx);
                assert!(view.background.is_empty());
            })
            .unwrap();
        assert!(!shown(visual));
    }

    #[gpui::test]
    fn a_failed_turn_keeps_what_the_user_can_continue_from(cx: &mut TestAppContext) {
        use crate::runtime::{End, Update};
        use monocode_core::transcript::Role;

        let (window, mut run) = live_conversation(cx, "claude");
        window
            .update(cx, |view, _, cx| {
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("half-typed".into(), cx));
                let mut update = Update::rows(
                    0,
                    &[
                        row(Role::User, "run the build"),
                        row(Role::Assistant, "Building."),
                    ],
                    "Streaming…",
                );
                update.provider_id = Some("session-1".into());
                update.background = Some(vec![task("dev", false)]);
                view.apply_update(update, &mut run, cx);
                view.follow_ups.set_ready_for_test(true);
                view.enqueue_follow_up("then run the tests".into(), None, cx);
                assert_eq!(view.follow_ups.messages_for_test().len(), 1);

                let failed = Update {
                    provider_id: Some("session-1".into()),
                    end: Some(End::Failed),
                    ..Update::rows(
                        0,
                        &[
                            row(Role::User, "run the build"),
                            row(Role::Assistant, "Building."),
                            row(Role::Error, "Provider exited"),
                        ],
                        "Provider exited",
                    )
                };
                view.apply_update(failed, &mut run, cx);
                assert!(!view.is_busy());
                assert!(
                    view.background.is_empty(),
                    "the turn is over, so is the list"
                );
                assert_eq!(view.summary.provider_id.as_deref(), Some("session-1"));
                let queued = view.follow_ups.messages_for_test();
                assert_eq!(queued.len(), 1, "a queued message is kept");
                assert_eq!(queued[0].text, "then run the tests");
                assert!(view.follow_ups.paused_for_test(), "and waits for the user");
                assert_eq!(
                    view.composer.input().read(cx).text().as_ref(),
                    "half-typed",
                    "the draft survives"
                );
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(rows.len(), 3);
                assert_eq!(rows[1].text, "Building.");
            })
            .unwrap();
    }
}
