//! Permission requests use the queued-message shelf and its upward reveal.
use super::{Conversation, composer_shelf};
use crate::{
    theme::{content, shell_fill},
    ui::icon,
};
use gpui::{AnyElement, Context, MouseButton, Role, Window, div, prelude::*, px};
use monocode_core::agent::Decision;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct State {
    current: RefCell<Option<String>>,
    motion: composer_shelf::Motion,
    pub(super) saving: HashSet<String>,
    pub(super) errors: HashMap<String, String>,
}

impl State {
    pub(super) fn clear(&mut self) {
        self.saving.clear();
        self.errors.clear();
    }

    fn sync(&self, id: Option<&str>, animate: bool) {
        let mut current = self.current.borrow_mut();
        if current.as_deref() != id {
            *current = id.map(str::to_owned);
            if let Some(id) = id {
                self.motion.insert(id, true, animate);
            }
        }
        self.motion.retain(id.into_iter(), animate);
    }
}

impl Conversation {
    pub(super) fn approval_shelf(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let width = self.composer.anchor().get().map(|bounds| bounds.size.width);
        self.approval_ui.sync(
            self.turn
                .front_approval()
                .map(|approval| approval.id.as_str()),
            !cx.reduce_motion() && width.is_some(),
        );
        let Some(approval) = self.turn.front_approval() else {
            return div().into_any_element();
        };
        let mut ink = shell_fill();
        ink.a = 1.;
        let deny_id = approval.id.clone();
        let session_id = approval.id.clone();
        let allow_id = approval.id.clone();
        let always_id = approval.id.clone();
        let saving = self.approval_ui.saving.contains(&approval.id);
        let actions = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .when(saving, |d| d.opacity(0.5).cursor_default())
            .gap(px(6.))
            .child(
                approval_button("approval-deny", "Deny")
                    .text_color(content(0.5))
                    .hover(|s| s.bg(content(0.08)).text_color(content(0.9)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.decide_notification_request(&deny_id, Decision::Deny, cx);
                        window.focus(&this.composer_focus(cx), cx);
                    })),
            )
            .when(approval.can_remember, |d| {
                d.child(
                    approval_button("approval-session", "Allow for this session")
                        .bg(content(0.06))
                        .hover(|s| s.bg(content(0.1)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.decide_notification_request(&session_id, Decision::Session, cx);
                            window.focus(&this.composer_focus(cx), cx);
                        })),
                )
            })
            .when(approval.remember_scope.is_some(), |d| {
                d.child(
                    approval_button("approval-always", "Always allow")
                        .bg(content(0.06))
                        .hover(|s| s.bg(content(0.1)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.decide_notification_request(&always_id, Decision::Always, cx);
                            window.focus(&this.composer_focus(cx), cx);
                        })),
                )
            })
            .child(
                approval_button("approval-allow", "Allow once")
                    .bg(content(1.))
                    .text_color(ink)
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .hover(move |s| s.bg(content(0.85)).text_color(ink))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.decide_notification_request(&allow_id, Decision::Allow, cx);
                        window.focus(&this.composer_focus(cx), cx);
                    })),
            );
        // The question and its answers share one row; any detail follows below.
        let card = composer_shelf::card("approval-request", self.composer.classic_layout())
            .role(Role::Group)
            .aria_label(approval.title.clone())
            .child(
                div()
                    .debug_selector(|| "approval-header".into())
                    .min_h(px(32.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(icon("square-lock", 14.).text_color(gpui::rgb(crate::ui::WARNING)))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .py_1()
                            .text_color(content(0.75))
                            .child(approval.title.clone()),
                    )
                    .child(actions),
            )
            .when_some(approval.remember_scope.clone(), |card, scope| {
                card.child(
                    div()
                        .pb_1()
                        .text_size(px(11.))
                        .text_color(content(0.5))
                        .child(scope),
                )
            })
            .when_some(
                self.approval_ui.errors.get(&approval.id).cloned(),
                |card, error| {
                    card.child(
                        div()
                            .id("approval-save-error")
                            .debug_selector(|| "approval-save-error".into())
                            .role(Role::Alert)
                            .pb_1()
                            .text_size(px(12.))
                            .text_color(gpui::rgb(0xf87171))
                            .child(error),
                    )
                },
            )
            .when(!approval.detail.is_empty(), |card| {
                card.child(
                    div()
                        .id("approval-detail")
                        .role(Role::Label)
                        .aria_label(approval.detail.clone())
                        .border_t_1()
                        .border_color(content(0.05))
                        .py_1()
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .font_family(crate::fonts::mono())
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(content(0.75))
                        .child(approval.detail.clone()),
                )
            });
        let card_width = (width.unwrap_or_default() - px(16.)).max(px(0.));
        composer_shelf::shelf("approval-shelf")
            .debug_selector(|| "approval-shelf".into())
            .child(self.approval_ui.motion.card(card, card_width, window))
            .into_any_element()
    }
}

fn approval_button(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .role(Role::Button)
        .aria_label(label)
        .cursor_pointer()
        .flex_shrink_0()
        .h(px(26.))
        .px(px(10.))
        .rounded_md()
        .flex()
        .items_center()
        .text_size(px(12.))
        .child(label)
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
}

#[cfg(test)]
mod tests {
    use super::Conversation;
    use crate::{input, store::Database};
    use gpui::{TestAppContext, VisualTestContext, WindowHandle, prelude::*, px};
    use monocode_core::{
        agent::{Approval, Decision},
        store::Store,
    };
    use std::{path::Path, time::Duration};

    fn conversation(cx: &mut TestAppContext) -> WindowHandle<Conversation> {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/tmp").unwrap();
        cx.update(|cx| {
            input::bind(cx);
            cx.set_global(crate::settings::Preferences::from(
                monocode_core::prefs_schema::Preferences {
                    composer_mascot: false,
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
                    view.follow_ups.set_paused_for_test(true);
                    view
                })
            })
            .unwrap()
        })
    }

    fn request(id: &str, can_remember: bool) -> Approval {
        Approval {
            instance: monocode_core::agent::next_approval_instance(),
            id: id.into(),
            title: "Run a command?".into(),
            detail: "git status --short".into(),
            can_remember,
            remember_scope: None,
        }
    }

    #[gpui::test]
    fn approval_shelf_slides_up_without_moving_the_composer_or_replaying_on_redraw(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        let input = visual.debug_bounds("composer-box").unwrap();
        for queued in [false, true] {
            window
                .update(visual, |view, _, cx| {
                    view.turn.clear_approvals();
                    if queued {
                        view.enqueue_follow_up("A queued follow-up".into(), None, cx);
                        view.follow_ups
                            .advance_motion_for_test(Duration::from_secs(1));
                    }
                    cx.notify();
                })
                .unwrap();
            visual.refresh().unwrap();
            window
                .update(visual, |view, _, cx| {
                    view.turn
                        .push_approval(request(if queued { "second" } else { "first" }, true));
                    cx.notify();
                })
                .unwrap();
            visual.refresh().unwrap();
            let start = visual.debug_bounds("approval-shelf").unwrap();
            assert!((start.top() - input.top()).abs() < px(1.));
            assert_eq!(visual.debug_bounds("composer-box").unwrap(), input);

            window
                .update(visual, |view, _, cx| {
                    view.approval_ui.motion.elapsed(Duration::from_millis(40));
                    cx.notify();
                })
                .unwrap();
            visual.refresh().unwrap();
            let middle = visual.debug_bounds("approval-shelf").unwrap();
            assert!(middle.top() < start.top() - px(5.));
            assert_eq!(visual.debug_bounds("composer-box").unwrap(), input);

            window
                .update(visual, |view, _, cx| {
                    view.approval_ui.motion.elapsed(Duration::from_secs(1));
                    cx.notify();
                })
                .unwrap();
            visual.refresh().unwrap();
            let settled = visual.debug_bounds("approval-shelf").unwrap();
            assert!(settled.top() < middle.top() - px(5.));
            assert_eq!(settled.bottom(), input.top());
            assert_eq!(visual.debug_bounds("composer-box").unwrap(), input);
            window.update(visual, |_, _, cx| cx.notify()).unwrap();
            visual.refresh().unwrap();
            assert_eq!(visual.debug_bounds("approval-shelf").unwrap(), settled);
        }
        visual.update(|_, cx| cx.set_reduce_motion(true));
        window
            .update(visual, |view, _, cx| {
                view.turn.clear_approvals();
                view.turn.push_approval(request("reduced-motion", true));
                cx.notify();
            })
            .unwrap();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("approval-shelf").unwrap().size.height > px(60.));
        assert_eq!(visual.debug_bounds("composer-box").unwrap(), input);
    }

    #[gpui::test]
    fn approval_shelf_buttons_resolve_each_request_with_the_selected_decision(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let (send, receive) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.turn.set_controls(send);
                view.turn.extend_approvals([
                    request("once", true),
                    request("session", true),
                    request("denied", false),
                ]);
                cx.notify();
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        let header = visual.debug_bounds("approval-header").unwrap();
        for button in ["approval-deny", "approval-session", "approval-allow"] {
            let bounds = visual.debug_bounds(button).unwrap();
            assert!(
                bounds.top() >= header.top() && bounds.bottom() <= header.bottom(),
                "{button} shares the title row"
            );
        }
        for (button, id) in [
            ("approval-allow", "once"),
            ("approval-session", "session"),
            ("approval-deny", "denied"),
        ] {
            if id == "denied" {
                assert!(visual.debug_bounds("approval-session").is_none());
            }
            let bounds = visual.debug_bounds(button).unwrap();
            visual.simulate_click(bounds.center(), Default::default());
            visual.refresh().unwrap();
            let control = receive.try_recv().unwrap();
            assert_eq!(control.id, id);
            assert!(control.approval_instance.is_some());
            assert!(matches!(
                (id, control.decision),
                ("once", Decision::Allow)
                    | ("session", Decision::Session)
                    | ("denied", Decision::Deny)
            ));
            assert!(receive.try_recv().is_err());
        }
        assert!(visual.debug_bounds("approval-shelf").is_none());
        window
            .read_with(visual, |view, _| assert!(!view.turn.has_approvals()))
            .unwrap();
    }

    #[gpui::test]
    fn always_allow_keeps_the_request_until_the_provider_confirms_saving(cx: &mut TestAppContext) {
        let window = conversation(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let (send, receive) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.turn.set_controls(send);
                let mut approval = request("remember", false);
                approval.remember_scope =
                    Some("Remember this exact confirmation in this project.".into());
                view.turn.push_approval(approval);
                cx.notify();
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("approval-session").is_none());
        let bounds = visual.debug_bounds("approval-always").unwrap();
        visual.simulate_click(bounds.center(), Default::default());
        visual.refresh().unwrap();
        let control = receive.try_recv().unwrap();
        assert_eq!(control.id, "remember");
        assert!(matches!(control.decision, Decision::Always));
        let deny = visual.debug_bounds("approval-deny").unwrap();
        visual.simulate_click(deny.center(), Default::default());
        visual.refresh().unwrap();
        assert!(receive.try_recv().is_err());
        window
            .read_with(visual, |view, _| {
                assert_eq!(view.turn.front_approval().unwrap().id, "remember");
                assert_eq!(view.turn.status(), "Saving permission…");
            })
            .unwrap();
        window
            .update(visual, |view, _, cx| {
                view.approval_ui.saving.remove("remember");
                view.approval_ui.errors.insert(
                    "remember".into(),
                    "Cannot save permission. Try again or allow once.".into(),
                );
                view.turn.front_approval_mut().unwrap().remember_scope = None;
                assert!(!view.decide_notification_request("remember", Decision::Always, cx));
                cx.notify();
            })
            .unwrap();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("approval-always").is_none());
        assert!(visual.debug_bounds("approval-save-error").is_some());
        assert!(receive.try_recv().is_err());
        let deny = visual.debug_bounds("approval-deny").unwrap();
        visual.simulate_click(deny.center(), Default::default());
        visual.refresh().unwrap();
        assert!(matches!(
            receive.try_recv().unwrap().decision,
            Decision::Deny
        ));
        assert!(visual.debug_bounds("approval-shelf").is_none());
    }

    #[gpui::test]
    fn mobile_approval_delivery_validates_instances_decisions_and_retries(cx: &mut TestAppContext) {
        use serde_json::json;
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.sync_approvals(vec![request("same", true), request("other", false)], vec![]);
                let (send, receive) = std::sync::mpsc::channel();
                view.turn.set_controls(send);
                let old = view.mobile_approvals()[0].clone();
                assert_eq!(old["detail"], "git status --short");
                assert_eq!(old["decisions"].as_array().unwrap().len(), 3);
                let mut params =
                    json!({"requestId":"same", "token":old["token"], "decision":"bogus"});
                assert!(view.mobile_respond_approval(&params, cx).is_err());
                assert!(receive.try_recv().is_err());
                params["decision"] = json!("session");
                // The current instance, rather than just the provider's reusable ID.
                view.sync_approvals(vec![request("same", true)], vec![]);
                assert!(view.mobile_respond_approval(&params, cx).is_err());
                let replacement = view.mobile_approvals()[0].clone();
                assert_ne!(old["token"], replacement["token"]);
                let reviewed_instance = view
                    .turn
                    .approvals()
                    .iter()
                    .find(|a| a.id == "same")
                    .unwrap()
                    .instance;
                params["token"] = replacement["token"].clone();
                assert!(view.mobile_respond_approval(&params, cx).is_ok());
                let control = receive.try_recv().unwrap();
                assert_eq!(control.id, "same");
                assert_eq!(control.approval_instance, Some(reviewed_instance));
                assert!(matches!(control.decision, Decision::Session));
                assert!(view.mobile_respond_approval(&params, cx).is_err());
                assert!(receive.try_recv().is_err());
                let remaining = view.mobile_approvals()[0].clone();
                params =
                    json!({"requestId":"other", "token":remaining["token"], "decision":"session"});
                assert!(view.mobile_respond_approval(&params, cx).is_err());
                params["decision"] = json!("allow");
                drop(receive);
                assert!(view.mobile_respond_approval(&params, cx).is_err());
                assert_eq!(
                    view.turn.approvals().len(),
                    1,
                    "failed delivery retains the request"
                );
                let (send, receive) = std::sync::mpsc::channel();
                view.turn.set_controls(send);
                assert!(view.mobile_respond_approval(&params, cx).is_ok());
                assert!(matches!(
                    receive.try_recv().unwrap().decision,
                    Decision::Allow
                ));
                assert_eq!(view.mobile_approvals(), json!([]));
            })
            .unwrap();
    }

    #[gpui::test]
    fn desktop_resolution_withdraws_mobile_approval_and_remote_delivery_is_disabled(
        cx: &mut TestAppContext,
    ) {
        use serde_json::json;
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                let (send, receive) = std::sync::mpsc::channel();
                view.turn.set_controls(send);
                view.sync_approvals(vec![request("desktop", false)], vec![]);
                let old = view.mobile_approvals()[0].clone();
                assert!(view.decide_notification_request("desktop", Decision::Deny, cx));
                assert!(matches!(
                    receive.try_recv().unwrap().decision,
                    Decision::Deny
                ));
                assert_eq!(view.mobile_approvals(), json!([]));
                assert!(
                    view.mobile_respond_approval(
                        &json!({"requestId":"desktop", "token":old["token"], "decision":"allow"}),
                        cx
                    )
                    .is_err()
                );
                view.sync_approvals(vec![request("remote", false)], vec![]);
                view.summary.cwd = "remote://machine/project".into();
                let remote = view.mobile_approvals()[0].clone();
                assert_eq!(remote["decisions"], json!([]));
                assert!(remote["unsupported"].is_string());
                assert!(
                    view.mobile_respond_approval(
                        &json!({"requestId":"remote", "token":remote["token"], "decision":"allow"}),
                        cx
                    )
                    .is_err()
                );
                assert!(receive.try_recv().is_err());
            })
            .unwrap();
    }

    #[gpui::test]
    fn runtime_batches_reuse_ids_without_reordering_the_desktop_queue(cx: &mut TestAppContext) {
        use crate::runtime::ApprovalUpdates;
        use serde_json::json;
        let window = conversation(cx);
        window
            .update(cx, |v, _, cx| {
                let (send, receive) = std::sync::mpsc::channel();
                v.turn.set_controls(send);
                v.sync_approvals(vec![request("x", true), request("y", false)], vec![]);
                let old = v.mobile_approvals()[0].clone();
                // Repeated requests replace context in place, without moving the
                // active shelf behind another pending request.
                let mut replacement = request("x", false);
                replacement.detail = "new command".into();
                let mut batch = ApprovalUpdates::default();
                batch.request(replacement.clone());
                batch.resolve("x".into());
                batch.request(replacement);
                v.sync_approvals(batch.pending, batch.resolved);
                assert_eq!(v.turn.approvals()[0].id, "x");
                assert_eq!(v.turn.approvals()[0].detail, "new command");
                assert!(
                    v.mobile_respond_approval(
                        &json!({"requestId":"x","token":old["token"],"decision":"allow"}),
                        cx
                    )
                    .is_err()
                );
                let phone = v.mobile_approvals()[0].clone();
                // A provider resolves the instance while a phone command is on
                // the wire. This uses the same batch application as conversation.rs.
                let mut batch = ApprovalUpdates::default();
                batch.resolve("x".into());
                v.sync_approvals(batch.pending, batch.resolved);
                assert_eq!(v.turn.approvals()[0].id, "y");
                assert!(
                    v.mobile_respond_approval(
                        &json!({"requestId":"x","token":phone["token"],"decision":"allow"}),
                        cx
                    )
                    .is_err()
                );
                assert!(receive.try_recv().is_err());
                let mut batch = ApprovalUpdates::default();
                batch.resolve("x".into());
                batch.request(request("x", true));
                v.sync_approvals(batch.pending, batch.resolved);
                assert_eq!(v.turn.approvals()[1].id, "x");
                let current = v.mobile_approvals()[1].clone();
                let params = json!({"requestId":"x","token":current["token"],"decision":"allow"});
                assert!(v.mobile_respond_approval(&params, cx).is_ok());
                assert!(
                    v.mobile_respond_approval(&params, cx).is_err(),
                    "a second phone cannot submit the same instance"
                );
                assert_eq!(receive.try_recv().unwrap().id, "x");
                assert!(receive.try_recv().is_err());
                let mut batch = ApprovalUpdates::default();
                batch.request(request("y", false));
                batch.resolve("y".into());
                v.sync_approvals(batch.pending, batch.resolved);
                assert!(!v.turn.has_approvals());
            })
            .unwrap();
    }

    #[gpui::test]
    fn incomplete_mobile_context_has_no_decisions_and_cannot_be_submitted(cx: &mut TestAppContext) {
        use serde_json::json;
        let window = conversation(cx);
        window
            .update(cx, |v, _, cx| {
                let (send, receive) = std::sync::mpsc::channel();
                v.turn.set_controls(send);
                let mut approval = request("large", true);
                approval.detail = "👋\"\n".repeat(20_000);
                v.sync_approvals(vec![approval], vec![]);
                let prompts = v.mobile_approvals();
                assert!(prompts.to_string().len() < 400_000);
                assert_eq!(prompts[0]["decisions"], json!([]));
                assert!(
                    v.mobile_respond_approval(
                        &json!({"requestId":"large","token":prompts[0]["token"],"decision":"allow"}),
                        cx
                    )
                    .unwrap_err()
                    .contains("too large")
                );
                assert!(receive.try_recv().is_err());
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_replaced_visible_desktop_shelf_updates_its_actions_without_moving_the_queue(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let (send, receive) = std::sync::mpsc::channel();
        window
            .update(cx, |v, _, cx| {
                v.turn.set_controls(send);
                v.sync_approvals(vec![request("x", true), request("y", false)], vec![]);
                cx.notify();
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("approval-session").is_some());
        window
            .update(visual, |v, _, cx| {
                v.sync_approvals(vec![request("x", false)], vec![]);
                cx.notify();
            })
            .unwrap();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("approval-session").is_none());
        let allow = visual.debug_bounds("approval-allow").unwrap();
        visual.simulate_click(allow.center(), Default::default());
        assert_eq!(receive.try_recv().unwrap().id, "x");
    }

    #[gpui::test]
    fn approval_actions_restore_composer_focus(cx: &mut TestAppContext) {
        let window = conversation(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let (send, _receive) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.turn.set_controls(send);
                view.turn.extend_approvals([
                    request("allow", true),
                    request("session", true),
                    request("deny", false),
                ]);
                cx.notify();
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();

        for button in ["approval-allow", "approval-session", "approval-deny"] {
            window
                .update(visual, |view, w, cx| {
                    w.blur(cx);
                    assert!(!view.composer_focus(cx).is_focused(w));
                })
                .unwrap();
            let bounds = visual.debug_bounds(button).unwrap();
            visual.simulate_click(bounds.center(), Default::default());
            visual.refresh().unwrap();
            window
                .update(visual, |view, w, cx| {
                    assert!(
                        view.composer_focus(cx).is_focused(w),
                        "{button} must restore focus to the composer"
                    );
                })
                .unwrap();
        }
    }
}
