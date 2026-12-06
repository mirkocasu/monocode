//! The session filters menu: persisted status, time and provider checkboxes.
use crate::{
    popover::{MenuAction, MenuItem},
    shell::Shell,
};
use gpui::{App, Context};
use monocode_core::provider::Kind;
use monocode_core::session_filters::{Status, TimeFilter};

impl Shell {
    pub(in crate::shell) fn filter_menu_items(&self, cx: &App) -> Vec<MenuItem> {
        let filters = &self.workspace.session_filters;
        let mut items = vec![
            MenuAction::new("archived", "Archived")
                .checked(self.workspace.preferences.show_archived)
                .into(),
            MenuItem::Header("Status".into()),
        ];
        for (id, label, checked) in [
            ("working", "Working", filters.status.working),
            ("approval", "Needs approval", filters.status.needs_approval),
            ("done", "Done", filters.status.done),
        ] {
            items.push(
                MenuAction::new(id, label)
                    .checked(checked)
                    .keep_open()
                    .into(),
            );
        }
        items.push(MenuItem::Header("Time".into()));
        for (time, id, label) in TimeFilter::OPTIONS {
            items.push(
                MenuAction::new(format!("time:{id}"), label)
                    .checked(filters.time == time)
                    .keep_open()
                    .into(),
            );
        }
        let providers: Vec<_> = Kind::ALL
            .into_iter()
            .filter(|kind| {
                self.order.iter().any(|id| {
                    let Some(session) = self.session_metadata(*id, cx) else {
                        return false;
                    };
                    session.summary.cwd == self.workspace.project
                        && session.summary.has_messages
                        && session.summary.provider == kind.id()
                        && self.in_sidebar_worktree_scope(*id, cx)
                })
            })
            .collect();
        if !providers.is_empty() {
            items.push(MenuItem::Header("Provider".into()));
            for kind in providers {
                items.push(
                    MenuAction::new(format!("provider:{}", kind.id()), kind.label())
                        .image(kind.id())
                        .checked(!filters.hidden_providers.iter().any(|id| id == kind.id()))
                        .keep_open()
                        .into(),
                );
            }
        }
        if filters.active(self.workspace.preferences.show_archived) {
            items.push(MenuItem::Separator);
            items.push(MenuAction::new("clear", "Clear filters").keep_open().into());
        }
        items
    }

    pub(in crate::shell) fn change_session_filter(&mut self, action: &str, cx: &mut Context<Self>) {
        match action {
            "archived" => {
                self.update_preferences(cx, |p| p.show_archived = !p.show_archived);
            }
            "working" => {
                self.workspace.session_filters.status.working =
                    !self.workspace.session_filters.status.working
            }
            "approval" => {
                self.workspace.session_filters.status.needs_approval =
                    !self.workspace.session_filters.status.needs_approval
            }
            "done" => {
                self.workspace.session_filters.status.done =
                    !self.workspace.session_filters.status.done
            }
            "clear" => {
                self.workspace.session_filters = Default::default();
                self.update_preferences(cx, |p| p.show_archived = false);
            }
            _ => {
                let filters = &mut self.workspace.session_filters;
                if let Some(provider) = action.strip_prefix("provider:") {
                    filters.toggle_provider(provider);
                } else if let Some(time) = action.strip_prefix("time:").and_then(|id| {
                    TimeFilter::OPTIONS
                        .iter()
                        .find(|(_, value, _)| *value == id)
                        .map(|(t, _, _)| *t)
                }) {
                    filters.time = time;
                } else {
                    return;
                }
            }
        }
        self.close_preview(cx);
        let visible = self.sidebar_session_ids(cx);
        self.selected_sessions.retain(|id| visible.contains(id));
        self.selection_anchor = self.selection_anchor.filter(|id| visible.contains(id));
        self.invalidate_chrome(cx);
        self.save(cx);
        cx.notify();
    }

    pub(in crate::shell) fn filter_session(&self, id: i64, start: u64, cx: &App) -> bool {
        let Some(session) = self.session_metadata(id, cx) else {
            return false;
        };
        self.workspace.session_filters.matches(
            session.summary,
            Status {
                working: session.busy,
                needs_approval: session.needs_approval(),
                done: self.sessions.is_unseen_finished(id),
            },
            start,
            self.workspace.preferences.show_archived,
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::{popover::Anchor, shell::MenuTarget, workspace::Workspace};
    use gpui::TestAppContext;
    use gpui::px;

    #[gpui::test]
    fn filters_persist_and_update_without_closing_the_menu_or_active_chat(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::shell::bind_keys(cx);
            crate::popover::bind(cx);
        });
        let (window, a, b) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, w, cx| {
                let project = shell.workspace.project.clone();
                for id in [a, b] {
                    shell.sessions[&id].update(cx, |s, _| {
                        s.summary_mut().cwd = project.clone();
                        s.summary_mut().has_messages = true;
                        s.summary_mut().updated_at = monocode_core::time::now_ms();
                    });
                }
                shell.sessions[&a].update(cx, |s, _| {
                    s.summary_mut().provider = "codex".into();
                    s.set_busy_for_test(true);
                });
                shell.sessions[&b].update(cx, |s, _| s.summary_mut().provider = "claude".into());
                shell.selected_sessions.insert(b);
                shell.open_menu(
                    MenuTarget::SessionFilter,
                    Anchor::Point(gpui::point(px(220.), px(180.))),
                    w,
                    cx,
                );
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let row = visual.debug_bounds("menu-action-working").unwrap();
        visual.simulate_click(row.center(), Default::default());
        visual.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(shell.menu.is_some(), "status checkboxes keep the menu open");
                assert_eq!(shell.sidebar_session_ids(cx), [a]);
                assert_eq!(shell.workspace.active, Some(b));
                assert!(shell.sessions[&a].read(cx).is_busy());
                assert!(!shell.selected_sessions.contains(&b));
                let state: Workspace =
                    serde_json::from_str(&shell.latest_state.lock().unwrap()).unwrap();
                assert!(state.session_filters.status.working);
            })
            .unwrap();
        let row = visual.debug_bounds("menu-action-clear").unwrap();
        visual.simulate_click(row.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.sidebar_session_ids(cx).len(), 2);
                shell.sessions[&a].update(cx, |s, _| s.set_busy_for_test(false));
                shell.sessions.set_unseen_finished(a, true);
                shell.change_session_filter("done", cx);
                assert_eq!(shell.sidebar_session_ids(cx), [a]);
                shell.sessions[&b].update(cx, |s, _| s.set_busy_for_test(true));
                shell.change_session_filter("working", cx);
                assert_eq!(shell.sidebar_session_ids(cx).len(), 2);
                shell.change_session_filter("provider:claude", cx);
                assert_eq!(shell.sidebar_session_ids(cx), [a]);
                shell.change_session_filter("time:today", cx);
                assert_eq!(shell.sidebar_session_ids(cx), [a]);
                shell.sessions[&a].update(cx, |s, _| s.summary_mut().updated_at = 1);
                assert!(shell.sidebar_session_ids(cx).is_empty());
            })
            .unwrap();
    }
}
