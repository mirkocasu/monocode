//! The sidebar's card of working and unseen finished sessions, across every
//! project.
use super::Shell;
use crate::theme::*;
use crate::ui::{icon, provider_icon};
use crate::{schedule, schedule::Next, schedule::Rule};
use gpui::prelude::*;
use gpui::{AnyElement, App, BoxShadow, Context, FontWeight, Role, div, px, rgb};

const LIVE_AGENT_CAP: usize = 4;
// Tailwind amber-400 and emerald-400.

struct LiveAgent {
    id: i64,
    cwd: String,
    provider: String,
    title: String,
    activity: String,
    started_at: Option<u64>,
    duration_ms: Option<u64>,
    needs_approval: bool,
    done: bool,
}

/// Elapsed time as `45s`, `3m 5s` or `2h 10m`.
fn live_elapsed(ms: u64) -> String {
    let seconds = ((ms + 500) / 1000).max(1);
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let (minutes, rest) = (seconds / 60, seconds % 60);
    if minutes < 60 {
        return if rest > 0 {
            format!("{minutes}m {rest}s")
        } else {
            format!("{minutes}m")
        };
    }
    let (hours, rest) = (minutes / 60, minutes % 60);
    if rest > 0 {
        format!("{hours}h {rest}m")
    } else {
        format!("{hours}h")
    }
}

/// Milliseconds until `live_elapsed` shows something else for a run this old:
/// labels count seconds for the first hour and minutes after that.
fn next_label_change(ms: u64) -> u64 {
    // live_elapsed rounds to the nearest second.
    let shown = ms + 500;
    let step = if shown >= 3_600_000 { 60_000 } else { 1_000 };
    step - shown % step
}

/// Keep the card visible whenever any working or unseen-finished agent is not
/// the currently open session (`#490`, `#489`).
fn should_show_live_agents(agents: &[LiveAgent], active_session_id: Option<i64>) -> bool {
    agents.iter().any(|agent| Some(agent.id) != active_session_id)
}

/// Header title, accessible summary label, and whether any listed agent is still working.
fn live_agents_header(agents: &[LiveAgent]) -> (&'static str, String, bool) {
    let finished = agents.iter().filter(|agent| agent.done).count();
    let working = agents.len() - finished;
    let has_working = working > 0;
    let title = if has_working { "Working" } else { "Finished" };
    let plural = |count: usize, noun: &str| {
        if count == 1 {
            format!("{count} {noun}")
        } else {
            format!("{count} {noun}s")
        }
    };
    let aria = match (working, finished) {
        (0, f) => plural(f, "finished agent"),
        (w, 0) => plural(w, "working agent"),
        (w, f) => format!(
            "{}, {}",
            plural(w, "working agent"),
            plural(f, "finished agent")
        ),
    };
    (title, aria, has_working)
}

impl Shell {
    fn live_agents(&self, cx: &App) -> Vec<LiveAgent> {
        let mut agents: Vec<_> = self
            .order
            .iter()
            .filter_map(|id| {
                let view = self.sessions.view(*id)?.read(cx);
                let done = !view.is_busy() && self.sessions.is_unseen_finished(*id);
                if view.summary().archived || !(view.responding() || done) {
                    return None;
                }
                let (tool, started_at, duration_ms) =
                    view.transcript().read(cx).live_turn(&view.summary().cwd);
                let needs_approval = view.needs_approval();
                Some(LiveAgent {
                    id: *id,
                    cwd: view.summary().cwd.clone(),
                    provider: view.summary().provider.clone(),
                    title: view.display_title(),
                    activity: if needs_approval {
                        "Need approval".into()
                    } else if done {
                        "Done".into()
                    } else {
                        tool.unwrap_or_else(|| "Working".into())
                    },
                    started_at,
                    duration_ms: duration_ms.filter(|_| done),
                    needs_approval,
                    done,
                })
            })
            .collect();
        // Approvals first, finished last, then oldest first.
        agents.sort_by_key(|a| (!a.needs_approval, a.done, a.started_at.unwrap_or(u64::MAX)));
        agents
    }

    pub(super) fn live_agents_preview(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let agents = if self.workspace.preferences.working_agents
            && self.workspace.sidebar_activity_visible
        {
            self.live_agents(cx)
        } else {
            Vec::new()
        };
        let active_session_id = (!self.mono_active(cx)
            && !self.app_view_open()
            && self.settings.is_none())
        .then_some(self.workspace.active)
        .flatten();
        let shown = should_show_live_agents(&agents, active_session_id);
        let ticking = shown && agents.iter().any(|a| !a.done && a.started_at.is_some());
        let now = monocode_core::time::now_ms();
        self.live_next_change = agents
            .iter()
            .filter(|a| !a.done)
            .filter_map(|a| a.started_at)
            .map(|at| next_label_change(now.saturating_sub(at)))
            .min()
            .unwrap_or(1000);
        if !ticking {
            if let Some(tick) = self.live_tick.take() {
                schedule::cancel(tick, cx);
            }
        } else if self.live_tick.is_none() {
            // The card only matters while someone is looking at the app.
            self.live_tick = Some(schedule::every(
                cx,
                std::time::Duration::from_millis(self.live_next_change.max(50)),
                Rule::Visible,
                |this: &mut Shell, _, cx| {
                    this.repaint_sidebar(cx);
                    Next::After(std::time::Duration::from_millis(
                        this.live_next_change.max(50),
                    ))
                },
            ));
        }
        if !shown {
            self.live_agents_expanded = false;
            return None;
        }
        let (header_title, aria_label, has_working) = live_agents_header(&agents);
        let count = agents.len();
        let extra = count.saturating_sub(LIVE_AGENT_CAP);
        let expanded = self.live_agents_expanded;
        let now = monocode_core::time::now_ms();
        let cards: Vec<_> = agents
            .into_iter()
            .take(if expanded { count } else { LIVE_AGENT_CAP })
            .map(|agent| self.live_agent_card(agent, now, cx))
            .collect();
        Some(
            div()
                .id("live-agents")
                .debug_selector(|| "sidebar-activity-card".into())
                .role(Role::Group)
                .aria_label(aria_label)
                .flex_shrink_0()
                .px_2()
                .when(self.layout_mode().squared(), |d| d.pb_2())
                .child(
                    div()
                        .overflow_hidden()
                        .rounded_lg()
                        .bg(content(0.05))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px(px(14.))
                                .py_1p5()
                                .child(
                                    div()
                                        .size(px(6.))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .map(|d| {
                                            if has_working {
                                                d.bg(accent_color()).shadow(vec![
                                                    BoxShadow::new(px(0.), px(0.), accent_color())
                                                        .blur_radius(px(8.)),
                                                ])
                                            } else {
                                                d.bg(content(0.35))
                                            }
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(content(0.5))
                                        .child(header_title),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(content(0.4))
                                        .child(count.to_string()),
                                ),
                        )
                        .child(
                            div()
                                .id("live-agents-list")
                                .flex()
                                .flex_col()
                                .gap_px()
                                .px_1()
                                .when(extra == 0, |d| d.pb_1())
                                .when(expanded, |d| d.max_h(px(360.)).overflow_y_scroll())
                                .children(cards),
                        )
                        .when(extra > 0, |d| {
                            d.child(
                                div()
                                    .id("live-agents-more")
                                    .group("live-agents-more")
                                    .role(Role::Button)
                                    .aria_expanded(expanded)
                                    .cursor_pointer()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_1()
                                    .px_2()
                                    .py_1p5()
                                    .text_size(px(11.))
                                    .text_color(content(0.5))
                                    .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
                                    .child(
                                        icon(
                                            if expanded {
                                                "chevron-up"
                                            } else {
                                                "chevron-down"
                                            },
                                            12.,
                                        )
                                        .text_color(content(0.5))
                                        .group_hover("live-agents-more", |s| {
                                            s.text_color(content(1.))
                                        }),
                                    )
                                    .child(if expanded {
                                        "Show less".to_owned()
                                    } else {
                                        format!("{extra} more")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.live_agents_expanded = !this.live_agents_expanded;
                                        this.repaint_sidebar(cx);
                                    })),
                            )
                        }),
                )
                .into_any(),
        )
    }

    fn live_agent_card(
        &mut self,
        agent: LiveAgent,
        now: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = agent.id;
        let project = self.project_label(&agent.cwd, cx);
        let elapsed = if agent.done {
            agent.duration_ms.map(live_elapsed)
        } else {
            agent
                .started_at
                .map(|at| live_elapsed(now.saturating_sub(at)))
        };
        let selected = self.selected_sessions.contains(&id)
            || (self.workspace.active == Some(id) && !self.mono_active(cx));
        let status: AnyElement = if agent.needs_approval {
            icon("alert-circle", 12.)
                .text_color(rgb(crate::ui::WARNING))
                .into_any_element()
        } else if agent.done {
            icon("check", 12.)
                .text_color(rgb(crate::ui::SUCCESS))
                .into_any_element()
        } else {
            div()
                .size(px(12.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(crate::ui::live::spinner(crate::pulse::Rate::Smooth))
                .into_any_element()
        };
        let label = [
            Some(agent.title.clone()),
            Some(project.clone()),
            Some(agent.activity.clone()),
            elapsed.clone(),
        ]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
        div()
            .id(("live-agent", id as usize))
            .debug_selector(move || format!("live-agent-{id}"))
            .role(Role::Button)
            .aria_label(label)
            .cursor_pointer()
            .w_full()
            .flex()
            .flex_col()
            .rounded_md()
            .px_2()
            .py_1p5()
            .when(selected, |d| d.bg(content(0.1)))
            .when(!selected, |d| d.hover(|s| s.bg(content(0.08))))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.project_mark(&agent.cwd, 8., cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(content(1.))
                            .child(agent.title),
                    ),
            )
            .child(
                div()
                    .mt_1()
                    .pl_4()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .line_height(px(14.))
                    .text_color(if agent.needs_approval {
                        rgb(crate::ui::WARNING).into()
                    } else if agent.done {
                        rgb(crate::ui::SUCCESS).into()
                    } else {
                        content(0.5)
                    })
                    .child(status)
                    .child(div().min_w_0().truncate().child(agent.activity)),
            )
            .child(
                div()
                    .mt_1()
                    .pl_4()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .line_height(px(14.))
                    .text_color(content(0.45))
                    .child(provider_icon(&agent.provider, 12.))
                    .child(div().flex_1().min_w_0().truncate().child(project))
                    .children(elapsed.map(|elapsed| div().flex_shrink_0().child(elapsed))),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selected_sessions.clear();
                this.selection_anchor = Some(id);
                this.open(id, window, cx);
                this.invalidate_chrome(cx);
                cx.notify();
            }))
            .into_any()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tests::window;
    use gpui::TestAppContext;

    fn agent(id: i64, done: bool) -> LiveAgent {
        LiveAgent {
            id,
            cwd: "/work/project".into(),
            provider: "claude".into(),
            title: format!("Session {id}"),
            activity: if done { "Done".into() } else { "Working".into() },
            started_at: Some(1_000),
            duration_ms: done.then_some(5_000),
            needs_approval: false,
            done,
        }
    }

    #[test]
    fn should_show_live_agents_hides_only_when_lone_agent_is_open_session() {
        let working = agent(1, false);
        let finished = agent(2, true);
        assert!(!should_show_live_agents(&[], Some(1)));
        assert!(
            !should_show_live_agents(&[working], Some(1)),
            "a single working agent that is already open stays hidden"
        );
        assert!(
            should_show_live_agents(&[agent(1, false)], Some(2)),
            "a single background working agent stays visible"
        );
        assert!(
            should_show_live_agents(&[agent(1, false)], None),
            "a single working agent stays visible while viewing Mono or Settings"
        );
        assert!(
            should_show_live_agents(&[finished], Some(1)),
            "a single unseen-finished background session stays visible"
        );
        assert!(!should_show_live_agents(&[agent(2, true)], Some(2)));
        assert!(should_show_live_agents(
            &[agent(1, false), agent(2, true)],
            Some(1)
        ));
    }

    #[test]
    fn live_agents_header_switches_to_finished_when_only_done_agents_remain() {
        assert_eq!(
            live_agents_header(&[agent(1, false)]),
            ("Working", "1 working agent".into(), true)
        );
        assert_eq!(
            live_agents_header(&[agent(1, false), agent(2, false)]),
            ("Working", "2 working agents".into(), true)
        );
        assert_eq!(
            live_agents_header(&[agent(1, true)]),
            ("Finished", "1 finished agent".into(), false)
        );
        assert_eq!(
            live_agents_header(&[agent(1, true), agent(2, true)]),
            ("Finished", "2 finished agents".into(), false)
        );
        assert_eq!(
            live_agents_header(&[agent(1, false), agent(2, true)]),
            ("Working", "1 working agent, 1 finished agent".into(), true)
        );
    }

    #[gpui::test]
    fn single_background_and_unseen_finished_sessions_stay_visible_in_card(
        cx: &mut TestAppContext,
    ) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                // Only the currently active session working: card stays hidden.
                shell.sessions[&b].update(cx, |s, _| s.set_busy_for_test(true));
                assert!(shell.live_agents_preview(cx).is_none());
                assert!(shell.live_tick.is_none());

                // Only the background session working: card is shown and ticks when timed.
                shell.sessions[&b].update(cx, |s, _| s.set_busy_for_test(false));
                shell.sessions[&a].update(cx, |s, cx| {
                    s.set_busy_for_test(true);
                    s.transcript().update(cx, |t, cx| {
                        t.patch(
                            0,
                            vec![monocode_core::transcript::Row {
                                role: monocode_core::transcript::Role::User,
                                text: "Work in background".into(),
                                first: true,
                                sent_at: Some(monocode_core::time::now_ms()),
                                action: None,
                            }],
                            cx,
                        )
                    });
                });
                assert!(
                    shell.live_agents_preview(cx).is_some(),
                    "a lone unfocused working session stays visible"
                );
                assert!(shell.live_tick.is_some());

                // Once it finishes unseen, the card stays visible with "Finished" and no live timer.
                shell.sessions[&a].update(cx, |s, _| s.set_busy_for_test(false));
                shell.sessions.set_unseen_finished(a, true);
                let agents = shell.live_agents(cx);
                assert_eq!(agents.len(), 1);
                assert_eq!(live_agents_header(&agents).0, "Finished");
                assert!(
                    shell.live_agents_preview(cx).is_some(),
                    "a lone unseen-finished session stays visible until opened"
                );
                assert!(
                    shell.live_tick.is_none(),
                    "finished-only card must not keep a live tick timer"
                );

                // Opening that session clears its unseen-finished state and hides the card.
                shell.sessions.set_unseen_finished(a, false);
                shell.open(a, w, cx);
                assert!(shell.live_agents_preview(cx).is_none());
            })
            .unwrap();
    }
}
