//! Continue the chats a quit, crash or update restart cut short. Each chat is
//! materialized on its own, even when its tab is in the background.
use super::*;
use crate::schedule::{self, Next, Rule};
use std::collections::VecDeque;

/// Several providers starting at once would stall the first frames.
const STAGGER: std::time::Duration = std::time::Duration::from_millis(400);
/// Upper bound on waiting for the startup orphan reaper before continuing.
const REAP_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

impl Shell {
    pub(super) fn resume_interrupted_turns(&mut self, cx: &mut Context<Self>) {
        let mut pending = crate::restart_resume::take();
        if pending.is_empty() {
            return;
        }
        let active = self
            .workspace
            .active
            .map(|pane| self.workspace.session_for_pane(pane));
        // The chat on screen first, then the order the turns started in.
        pending.sort_by_key(|turn| Some(turn.id) != active);
        let queue = VecDeque::from(pending);
        cx.spawn(async move |this, cx| {
            // An orphan from the previous run could still drive the same
            // provider session or edit the same checkout.
            let timeout = cx.background_executor().timer(REAP_WAIT);
            let _ = schedule::within(crate::restart_resume::wait_reaped(), timeout).await;
            let _ = this.update(cx, |this, cx| this.start_interrupted_resumes(queue, cx));
        })
        .detach();
    }

    fn start_interrupted_resumes(
        &mut self,
        mut queue: VecDeque<crate::restart_resume::Pending>,
        cx: &mut Context<Self>,
    ) {
        if queue.is_empty() {
            return;
        }
        let job = schedule::every(cx, STAGGER, Rule::Always, move |this: &mut Self, _, cx| {
            let Some(turn) = queue.pop_front() else {
                return Next::Done;
            };
            if let Some(view) = this.ensure_session(turn.id, cx) {
                view.update(cx, |view, cx| {
                    view.resume_after_restart(turn.turn, turn.interrupted, cx)
                });
            }
            if queue.is_empty() {
                Next::Done
            } else {
                Next::After(STAGGER)
            }
        });
        schedule::wake(job, cx);
    }
}
