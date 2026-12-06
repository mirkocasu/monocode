//! Pending approval/question cards and request-level announcement bookkeeping.
use crate::theme::*;
use crate::ui::{icon, provider_icon};
use gpui::{Context, EventEmitter, Role, div, prelude::*, px};
use monocode_core::agent::Decision;
use std::{
    collections::{HashMap, HashSet},
    time::SystemTime,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum InputKind {
    Approval,
    Question,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingInput {
    pub request_id: String,
    pub kind: InputKind,
    pub label: String,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SessionInputs {
    pub session_id: i64,
    pub title: String,
    /// Provider key accepted by `crate::ui::provider_icon`.
    pub provider: String,
    pub harness: String,
    pub cwd: String,
    /// Approvals in transcript order, followed by the pending question(s).
    pub pending: Vec<PendingInput>,
    pub inbox_ask: bool,
    pub orchestration_worker: bool,
    /// Active tab, focused pane, and focused composer must all match.
    pub conversation_focused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct InputKey {
    pub session_id: i64,
    pub kind: InputKind,
    pub request_id: String,
}
impl SessionInputs {
    fn key(&self, input: &PendingInput) -> InputKey {
        InputKey {
            session_id: self.session_id,
            kind: input.kind,
            request_id: input.request_id.clone(),
        }
    }
    fn notice(&self) -> Option<&PendingInput> {
        self.pending
            .iter()
            .find(|p| p.kind == InputKind::Question)
            .or_else(|| {
                self.pending
                    .iter()
                    .rev()
                    .find(|p| p.kind == InputKind::Approval)
            })
    }
}

pub(crate) fn notice_body(input: &PendingInput) -> String {
    match input.kind {
        InputKind::Approval => format!("Approve: {}", input.label),
        InputKind::Question => input.label.clone(),
    }
}

pub(crate) enum Action {
    OpenSession {
        session_id: i64,
    },
    Decide {
        session_id: i64,
        request_id: String,
        decision: Decision,
    },
}

/// Coalesces each update per session, retains unannounced requests and
/// forgets resolved keys. Mark before policy checks.
#[derive(Default)]
pub(crate) struct InputAnnouncements {
    notified: HashSet<InputKey>,
}
impl InputAnnouncements {
    pub(crate) fn remove_session(&mut self, session_id: i64) {
        self.notified.retain(|key| key.session_id != session_id);
    }

    pub(crate) fn reconcile_session(&mut self, session: &SessionInputs) -> Option<PendingInput> {
        let session_id = session.session_id;
        if session.inbox_ask {
            self.remove_session(session_id);
            return None;
        }
        let pending: HashSet<_> = session.pending.iter().map(|p| session.key(p)).collect();
        self.notified
            .retain(|key| key.session_id != session_id || pending.contains(key));
        let input = session
            .pending
            .iter()
            .find(|p| !self.notified.contains(&session.key(p)))?;
        self.notified.insert(session.key(input));
        Some(input.clone())
    }
}

#[derive(Default)]
pub(crate) struct ApprovalNotices {
    notices: Vec<(SessionInputs, PendingInput)>,
    occurred: HashMap<InputKey, SystemTime>,
}
impl EventEmitter<Action> for ApprovalNotices {}
impl ApprovalNotices {
    pub(crate) fn remove_session(&mut self, session_id: i64) {
        self.occurred.retain(|key, _| key.session_id != session_id);
    }

    /// Observe pending requests from session events even while the window is
    /// occluded. Policy must retain this first observation until resolution.
    pub(crate) fn track_session(&mut self, session: &SessionInputs) {
        let now = SystemTime::now();
        let session_id = session.session_id;
        let pending: HashSet<_> = session.pending.iter().map(|p| session.key(p)).collect();
        self.occurred
            .retain(|key, _| key.session_id != session_id || pending.contains(key));
        for key in pending {
            self.occurred.entry(key).or_insert(now);
        }
    }

    /// `allows` must apply known-project + agentInput project policy using the
    /// original occurrence timestamp, so resuming cannot revive muted requests.
    pub(crate) fn sync_sessions<'a>(
        &mut self,
        sessions: impl Iterator<Item = &'a SessionInputs>,
        mut allows: impl FnMut(&SessionInputs, SystemTime) -> bool,
        cx: &mut Context<Self>,
    ) {
        let previous = std::mem::take(&mut self.notices);
        for session in sessions {
            if session.inbox_ask || session.orchestration_worker || session.conversation_focused {
                continue;
            }
            let Some(input) = session.notice() else {
                continue;
            };
            let key = session.key(input);
            let occurred = *self.occurred.entry(key).or_insert_with(SystemTime::now);
            if allows(session, occurred) {
                self.notices.push((session.clone(), input.clone()));
            }
        }
        if self.notices != previous {
            cx.notify();
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.notices.is_empty()
    }
}
impl Render for ApprovalNotices {
    fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .w_full()
            .children(
                self.notices
                    .iter()
                    .enumerate()
                    .map(|(ix, (session, input))| {
                        let open_id = session.session_id;
                        let allow_session = session.session_id;
                        let deny_session = session.session_id;
                        let allow_request = input.request_id.clone();
                        let deny_request = input.request_id.clone();
                        super::surface::toast_frame()
                            .id(("approval-toast", ix))
                            .role(Role::Status)
                            .child(
                                div()
                                    .id(("approval-toast-open", ix))
                                    .role(Role::Button)
                                    .cursor_pointer()
                                    .px(px(14.))
                                    .py_3()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .hover(|s| s.bg(content(0.05)))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(Action::OpenSession {
                                            session_id: open_id,
                                        })
                                    }))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(provider_icon(&session.provider, 16.))
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_size(px(13.))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .child(session.title.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .text_size(px(11.))
                                                    .text_color(gpui::rgb(crate::ui::WARNING))
                                                    .child(
                                                        icon("circle-alert", 14.).text_color(
                                                            gpui::rgb(crate::ui::WARNING),
                                                        ),
                                                    )
                                                    .child(if input.kind == InputKind::Question {
                                                        "Question"
                                                    } else {
                                                        "Approval"
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .line_height(px(19.5))
                                            .line_clamp(3)
                                            .text_color(content(0.7))
                                            .child(input.label.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(content(0.4))
                                            .child(session.harness.clone()),
                                    ),
                            )
                            .when(input.kind == InputKind::Approval, |card| {
                                card.child(
                                    div()
                                        .flex()
                                        .gap_2()
                                        .border_t_1()
                                        .border_color(content(0.1))
                                        .px(px(14.))
                                        .py(px(10.))
                                        .child(
                                            div()
                                                .id(("approval-toast-allow", ix))
                                                .role(Role::Button)
                                                .aria_label("Allow")
                                                .cursor_pointer()
                                                .flex_1()
                                                .rounded_md()
                                                .px(px(10.))
                                                .py_1()
                                                .text_center()
                                                .text_size(px(11.))
                                                .bg(content(1.))
                                                .text_color({
                                                    let mut color = pane_fill();
                                                    color.a = 1.;
                                                    color
                                                })
                                                .hover(|s| s.bg(content(0.8)))
                                                .child("Allow")
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(Action::Decide {
                                                        session_id: allow_session,
                                                        request_id: allow_request.clone(),
                                                        decision: Decision::Allow,
                                                    })
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id(("approval-toast-deny", ix))
                                                .role(Role::Button)
                                                .aria_label("Deny")
                                                .cursor_pointer()
                                                .flex_1()
                                                .rounded_md()
                                                .px(px(10.))
                                                .py_1()
                                                .text_center()
                                                .text_size(px(11.))
                                                .bg(content(0.1))
                                                .text_color(content(0.7))
                                                .hover(|s| s.bg(content(0.2)))
                                                .child("Deny")
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(Action::Decide {
                                                        session_id: deny_session,
                                                        request_id: deny_request.clone(),
                                                        decision: Decision::Deny,
                                                    })
                                                })),
                                        ),
                                )
                            })
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_body_formats_approvals_and_questions_consistently() {
        let approval = PendingInput {
            request_id: "r1".into(),
            kind: InputKind::Approval,
            label: "Run tests".into(),
        };
        let question = PendingInput {
            request_id: "q1".into(),
            kind: InputKind::Question,
            label: "Pick target".into(),
        };
        assert_eq!(notice_body(&approval), "Approve: Run tests");
        assert_eq!(notice_body(&question), "Pick target");
    }

    #[test]
    fn incremental_announcements_reconcile_per_typed_session_id() {
        let mut announcements = InputAnnouncements::default();
        let mut session = SessionInputs {
            session_id: 42,
            title: "Chat".into(),
            provider: "claude".into(),
            harness: "Claude".into(),
            cwd: "/work/repo".into(),
            pending: vec![PendingInput {
                request_id: "a1".into(),
                kind: InputKind::Approval,
                label: "Run tests".into(),
            }],
            inbox_ask: false,
            orchestration_worker: false,
            conversation_focused: false,
        };
        let first = announcements.reconcile_session(&session).unwrap();
        assert_eq!(notice_body(&first), "Approve: Run tests");
        assert!(announcements.reconcile_session(&session).is_none());

        session.pending.clear();
        assert!(announcements.reconcile_session(&session).is_none());
        session.pending.push(first);
        assert!(announcements.reconcile_session(&session).is_some());
    }

    fn session(id: i64, request: &str) -> SessionInputs {
        SessionInputs {
            session_id: id,
            title: "Chat".into(),
            provider: "claude".into(),
            harness: "Claude".into(),
            cwd: "/work/repo".into(),
            pending: vec![PendingInput {
                request_id: request.into(),
                kind: InputKind::Approval,
                label: "Run tests".into(),
            }],
            inbox_ask: false,
            orchestration_worker: false,
            conversation_focused: false,
        }
    }

    #[gpui::test]
    fn toasts_skip_sessions_the_user_is_already_looking_at_or_that_policy_mutes(
        cx: &mut gpui::TestAppContext,
    ) {
        let notices = cx.new(|_| ApprovalNotices::default());
        let mut focused = session(1, "a");
        focused.conversation_focused = true;
        let mut worker = session(2, "b");
        worker.orchestration_worker = true;
        let mut ask = session(3, "c");
        ask.inbox_ask = true;
        let muted = session(4, "d");
        let shown = session(5, "e");
        let all = [focused, worker, ask, muted, shown];
        let mut asked = Vec::new();
        notices.update(cx, |notices, cx| {
            notices.sync_sessions(
                all.iter(),
                |session, _| {
                    asked.push(session.session_id);
                    session.session_id != 4
                },
                cx,
            );
            assert_eq!(notices.notices.len(), 1);
            assert_eq!(notices.notices[0].0.session_id, 5);
        });
        assert_eq!(asked, [4, 5], "skipped sessions never reach the policy");

        notices.update(cx, |notices, cx| {
            notices.sync_sessions(std::iter::empty(), |_, _| true, cx);
            assert!(notices.is_empty(), "a resolved request's toast goes away");
        });
    }

    #[gpui::test]
    fn a_request_keeps_the_time_it_was_first_seen(cx: &mut gpui::TestAppContext) {
        let notices = cx.new(|_| ApprovalNotices::default());
        let pending = session(9, "r1");
        let mut seen = Vec::new();
        notices.update(cx, |notices, cx| {
            notices.track_session(&pending);
            for _ in 0..2 {
                notices.sync_sessions(
                    std::iter::once(&pending),
                    |_, occurred| {
                        seen.push(occurred);
                        true
                    },
                    cx,
                );
            }
        });
        assert_eq!(seen[0], seen[1], "resuming cannot revive a muted request");
    }
}
