//! Read-only notification snapshots and request-specific approval actions.

use super::{Conversation, SessionChanged};
use crate::notifications::approvals::{InputKind, PendingInput};
use gpui::{Context, Focusable, Window};
use monocode_core::agent::{Control, Decision};

impl Conversation {
    pub(crate) fn notification_was_cancelled(&self) -> bool {
        self.turn.notification_cancelled()
    }
    /// Cheap badge check: the badge only needs emptiness, not the labels.
    pub(crate) fn has_pending_notification_inputs(&self) -> bool {
        !self.turn.approvals().is_empty() || !self.turn.questions().is_empty()
    }
    pub(crate) fn pending_notification_inputs(&self, cx: &gpui::App) -> Vec<PendingInput> {
        self.turn
            .approvals()
            .iter()
            .map(|approval| PendingInput {
                request_id: approval.id.clone(),
                kind: InputKind::Approval,
                label: approval.title.clone(),
            })
            .chain(self.turn.questions().iter().map(|(card, _)| {
                let question = card.read(cx);
                PendingInput {
                    request_id: question.id().to_owned(),
                    kind: InputKind::Question,
                    label: question.notification_label().to_owned(),
                }
            }))
            .collect()
    }

    /// The host also checks the active tab and pane before suppressing a notice.
    pub(crate) fn composer_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.composer.input().focus_handle(cx).is_focused(window)
    }

    pub(crate) fn notification_answer_key(&self, cx: &gpui::App) -> Option<(usize, usize, usize)> {
        self.transcript.read(cx).notification_answer_key()
    }

    pub(crate) fn notification_reply_body(&self, cx: &gpui::App) -> String {
        self.transcript.read(cx).notification_reply_body()
    }

    /// Resolve the exact approval represented by the card, even if a newer
    /// request arrived or an older one was resolved while the card was visible.
    /// Questions must open their answer form; they cannot be approved generically.
    pub(crate) fn decide_notification_request(
        &mut self,
        request_id: &str,
        decision: Decision,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self
            .turn
            .approvals()
            .iter()
            .position(|approval| approval.id == request_id)
        else {
            return false;
        };
        if !matches!(
            decision,
            Decision::Allow | Decision::Session | Decision::Always | Decision::Deny
        ) || (matches!(decision, Decision::Session)
            && !self.turn.approvals()[index].can_remember)
            || (matches!(decision, Decision::Always)
                && self.turn.approvals()[index].remember_scope.is_none())
            || self.approval_ui.saving.contains(request_id)
        {
            return false;
        }
        let Some(controls) = self.turn.controls() else {
            self.turn
                .set_status("The provider is no longer waiting for this approval");
            cx.notify();
            return false;
        };
        let remembering = matches!(decision, Decision::Always);
        if controls
            .send(Control {
                approval_instance: Some(self.turn.approvals()[index].instance),
                id: request_id.to_owned(),
                decision,
            })
            .is_err()
        {
            self.turn
                .set_status("The provider is no longer waiting for this approval");
            cx.notify();
            return false;
        }
        if remembering {
            self.approval_ui.saving.insert(request_id.to_owned());
        } else {
            self.turn.remove_approval(index);
            self.mobile_approval_tokens.remove(request_id);
        }
        self.approval_ui.errors.remove(request_id);
        self.turn.set_status(if remembering {
            "Saving permission…"
        } else {
            self.turn_status()
        });
        // Request-level observers need an update even if another request remains.
        cx.emit(SessionChanged::Marks);
        cx.notify();
        true
    }

    #[cfg(test)]
    pub(crate) fn push_approval_for_test(
        &mut self,
        approval: monocode_core::agent::Approval,
        cx: &mut Context<Self>,
    ) {
        self.turn.push_approval(approval);
        cx.emit(SessionChanged::Marks);
        cx.notify();
    }
}
