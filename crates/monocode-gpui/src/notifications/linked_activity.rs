//! The linked work item update notice: shell-local card on the active session
//! surface.
use super::github_activity::GithubActivity;
use crate::{
    schedule::{self, Next, Rule},
    theme::*,
    ui::icon,
};
use gpui::{
    Context, Entity, EventEmitter, Render, Role, Subscription, Window, div, prelude::*, px,
};
use std::time::Duration;
#[derive(Clone)]
pub(crate) enum LinkedActivityEvent {
    Acknowledge(i64),
    Dismiss(i64),
    OpenUrl(String),
    OpenDiscussion(i64),
    AddToChat(i64, String),
    Archive(i64),
    Delete(i64),
}
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Cleanup {
    Archive,
    Delete,
}
pub(crate) struct LinkedActivity {
    session: i64,
    github: Entity<GithubActivity>,
    cleanup: Option<Cleanup>,
    can_archive: bool,
    can_delete: bool,
    _github: Subscription,
    _clock: schedule::JobId,
}
impl EventEmitter<LinkedActivityEvent> for LinkedActivity {}
impl LinkedActivity {
    pub(crate) fn new(
        session: i64,
        github: Entity<GithubActivity>,
        can_archive: bool,
        can_delete: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let clock = schedule::every(
            cx,
            Duration::from_secs(60),
            Rule::Visible,
            move |this, _, cx| {
                if this
                    .github
                    .read(cx)
                    .card(this.session)
                    .is_some_and(|card| !card.entries.is_empty())
                {
                    cx.notify();
                    Next::Every
                } else {
                    Next::Idle
                }
            },
        );
        let github_sub = cx.observe(&github, move |this, github, cx| {
            if github
                .read(cx)
                .card(this.session)
                .is_some_and(|card| !card.entries.is_empty())
            {
                schedule::wake(clock, cx);
            }
            cx.notify();
        });
        Self {
            session,
            github,
            cleanup: None,
            can_archive,
            can_delete,
            _github: github_sub,
            _clock: clock,
        }
    }
    pub(crate) fn set_cleanup_allowed(
        &mut self,
        can_archive: bool,
        can_delete: bool,
        cx: &mut Context<Self>,
    ) {
        if self.can_archive != can_archive || self.can_delete != can_delete {
            self.can_archive = can_archive;
            self.can_delete = can_delete;
            cx.notify();
        }
    }
    /// Archive/delete callbacks acknowledge only after successful completion.
    pub(crate) fn finish_cleanup(&mut self, succeeded: bool, cx: &mut Context<Self>) {
        self.cleanup = None;
        if succeeded {
            cx.emit(LinkedActivityEvent::Acknowledge(self.session));
        }
        cx.notify();
    }
}
impl Render for LinkedActivity {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(card) = self.github.read(cx).card(self.session) else {
            return div().into_any_element();
        };
        let session = card.session;
        let number = card.item.number;
        let item_kind = card.item_kind();
        let kind = item_kind.label();
        let latest = card.entries.first();
        let discussion = latest.is_some_and(|e| e.kind.is_discussion());
        let commit = latest.is_some_and(|e| e.kind.is_commit());
        let agent_label = if discussion {
            "Address with agent"
        } else if commit {
            "Review with agent"
        } else {
            "Continue with agent"
        };
        let open_label = if commit {
            "Open commit"
        } else {
            item_kind.open_label()
        };
        let item_url = card.item.url.clone();
        let open_url = latest
            .filter(|e| !e.url.is_empty())
            .map(|e| e.url.clone())
            .unwrap_or_else(|| item_url.clone());
        let header = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(12.))
            .py(px(8.))
            .border_b_1()
            .border_color(content(0.1))
            .child(div().size(px(8.)).rounded_full().bg(accent_color()))
            .child(icon(item_kind.icon(), 14.))
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("GitHub activity"),
            )
            .child(
                div()
                    .id("dismiss-linked-activity")
                    .role(Role::Button)
                    .aria_label(format!("Dismiss updates for {kind} {number}"))
                    .cursor_pointer()
                    .size(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(LinkedActivityEvent::Acknowledge(session));
                        cx.emit(LinkedActivityEvent::Dismiss(session));
                    }))
                    .child(icon("x", 12.)),
            );
        let mut body = div().relative().child(header).child(
            div()
                .px(px(12.))
                .py(px(10.))
                .child(
                    div()
                        .id("open-linked-work-item")
                        .role(Role::Button)
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(LinkedActivityEvent::Acknowledge(session));
                            cx.emit(LinkedActivityEvent::OpenUrl(item_url.clone()));
                        }))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(content(0.5))
                                .child(format!("{kind} #{number} · {}", card.item.repo)),
                        )
                        .child(
                            div()
                                .mt(px(2.))
                                .text_size(px(13.))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .child(card.title.clone()),
                        ),
                )
                .child(
                    div()
                        .mt(px(6.))
                        .text_size(px(11.))
                        .text_color(content(0.55))
                        .child(card.summary()),
                ),
        );
        let now = chrono::Utc::now().timestamp();
        for (ix, entry) in card.entries.iter().take(3).enumerate() {
            let url = entry.url.clone();
            let label = entry.kind.label(&entry.id);
            let relative = chrono::DateTime::parse_from_rfc3339(&entry.created_at)
                .ok()
                .map(|at| {
                    let minutes = (now - at.timestamp()).max(0) / 60;
                    if minutes < 1 {
                        "just now".into()
                    } else if minutes < 60 {
                        format!("{minutes}m ago")
                    } else if minutes < 1440 {
                        format!("{}h ago", minutes / 60)
                    } else {
                        format!("{}d ago", minutes / 1440)
                    }
                })
                .unwrap_or_default();
            body = body.child(
                div()
                    .id(("linked-activity-entry", ix))
                    .role(Role::Button)
                    .px(px(12.))
                    .py(px(8.))
                    .border_t_1()
                    .border_color(content(0.1))
                    .when(!url.is_empty(), |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(content(0.05)))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(LinkedActivityEvent::Acknowledge(session));
                                cx.emit(LinkedActivityEvent::OpenUrl(url.clone()));
                            }))
                    })
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .text_size(px(11.))
                            .child(label)
                            .child(div().flex_1().text_color(content(0.45)).child(
                                if entry.author.is_empty() {
                                    String::new()
                                } else {
                                    format!("@{}", entry.author)
                                },
                            ))
                            .child(div().text_color(content(0.35)).child(relative)),
                    )
                    .child(
                        div()
                            .mt(px(2.))
                            .text_size(px(12.))
                            .line_height(px(19.5))
                            .text_color(content(0.65))
                            .child(if entry.text.is_empty() {
                                "No message".to_owned()
                            } else {
                                entry.text.clone()
                            }),
                    ),
            );
        }
        if let Some(terminal) = card.terminal_label() {
            let busy = self.cleanup.is_some();
            body = body.child(
                div()
                    .px(px(12.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(content(0.1))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(content(0.75))
                            .child(format!("{terminal}   Clean up this session")),
                    )
                    .child(
                        div()
                            .mt(px(8.))
                            .flex()
                            .gap(px(6.))
                            .child(
                                div()
                                    .id("archive-linked-session")
                                    .role(Role::Button)
                                    .rounded(px(6.))
                                    .px(px(8.))
                                    .py(px(4.))
                                    .bg(content(0.1))
                                    .text_size(px(11.))
                                    .opacity(if busy || !self.can_archive { 0.4 } else { 1. })
                                    .when(!busy && self.can_archive, |d| {
                                        d.cursor_pointer().on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.cleanup = Some(Cleanup::Archive);
                                                cx.emit(LinkedActivityEvent::Archive(session));
                                                cx.notify();
                                            },
                                        ))
                                    })
                                    .child(if self.cleanup == Some(Cleanup::Archive) {
                                        "Archiving…"
                                    } else {
                                        "Archive session"
                                    }),
                            )
                            .child(
                                div()
                                    .id("delete-linked-session")
                                    .role(Role::Button)
                                    .rounded(px(6.))
                                    .px(px(8.))
                                    .py(px(4.))
                                    .text_size(px(11.))
                                    .text_color(gpui::rgb(crate::ui::DANGER_TEXT))
                                    .opacity(if busy || !self.can_delete { 0.4 } else { 1. })
                                    .when(!busy && self.can_delete, |d| {
                                        d.cursor_pointer().on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.cleanup = Some(Cleanup::Delete);
                                                cx.emit(LinkedActivityEvent::Delete(session));
                                                cx.notify();
                                            },
                                        ))
                                    })
                                    .child(if self.cleanup == Some(Cleanup::Delete) {
                                        "Deleting…"
                                    } else {
                                        "Delete…"
                                    }),
                            ),
                    ),
            );
        }
        // Solid inverse ink: the translucent pane fill washed out on the light button.
        let mut ink = shell_fill();
        ink.a = 1.;
        body = body.child(
            div()
                .px(px(12.))
                .py(px(10.))
                .border_t_1()
                .border_color(content(0.1))
                .flex()
                .gap(px(6.))
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::MEDIUM)
                .child(
                    div()
                        .id("linked-activity-agent")
                        .debug_selector(|| "linked-activity-agent".into())
                        .role(Role::Button)
                        .cursor_pointer()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .px(px(8.))
                        .py(px(4.))
                        .bg(content(1.))
                        .text_color(ink)
                        .hover(move |s| s.bg(content(0.85)).text_color(ink))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(prompt) =
                                this.github.read(cx).card(session).map(|card| card.prompt())
                            {
                                cx.emit(LinkedActivityEvent::Acknowledge(session));
                                cx.emit(LinkedActivityEvent::AddToChat(session, prompt));
                            }
                        }))
                        .child(agent_label),
                )
                .child(
                    div()
                        .id("linked-activity-open")
                        .role(Role::Button)
                        .cursor_pointer()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .px(px(8.))
                        .py(px(4.))
                        .bg(content(0.1))
                        .hover(|s| s.bg(content(0.15)))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(LinkedActivityEvent::Acknowledge(session));
                            if discussion {
                                cx.emit(LinkedActivityEvent::OpenDiscussion(session));
                            } else {
                                cx.emit(LinkedActivityEvent::OpenUrl(open_url.clone()));
                            }
                        }))
                        .child(open_label),
                ),
        );
        super::surface::glass_frame()
            .id("linked-work-item-update-notice")
            .role(Role::Status)
            .aria_label(format!("New activity on {kind} {number}"))
            .w(px(320.))
            .child(body)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::super::github_activity::{Card, Entry, EntryKind};
    use super::*;
    use gpui::{Modifiers, TestAppContext};
    use monocode_core::session_groups::WorkItem;
    use std::collections::HashMap;

    #[gpui::test]
    fn linked_activity_reads_model_directly_and_builds_prompt_on_click(cx: &mut TestAppContext) {
        let github = cx.new(|_| GithubActivity::new(HashMap::new()));
        let card = Card {
            session: 9,
            item: WorkItem {
                kind: "pr".into(),
                repo: "org/repo".into(),
                number: 42,
                url: "https://github.com/org/repo/pull/42".into(),
            },
            title: "Ship feature".into(),
            state: "open".into(),
            updated_at: 200,
            entries: vec![Entry {
                id: "1".into(),
                kind: EntryKind::Comment,
                author: "bob".into(),
                text: "Looks good".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                url: "https://github.com/org/repo/pull/42#issuecomment-1".into(),
            }],
            details_error: false,
            truncated: false,
        };
        let expected_prompt = card.prompt();
        let (view, cx) =
            cx.add_window_view(|_, cx| LinkedActivity::new(9, github.clone(), true, true, cx));
        let got = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = got.clone();
        view.update(cx, |_, cx| {
            cx.subscribe(&view, move |_, _, event: &LinkedActivityEvent, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
        });
        github.update(cx, |feed, cx| feed.insert_card_for_test(card, cx));
        cx.run_until_parked();
        cx.refresh().unwrap();

        let button = cx.debug_bounds("linked-activity-agent").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();

        let events = got.borrow();
        assert!(matches!(
            events.as_slice(),
            [
                LinkedActivityEvent::Acknowledge(9),
                LinkedActivityEvent::AddToChat(9, prompt)
            ] if prompt == &expected_prompt
        ));
    }
}
