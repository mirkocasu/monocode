//! The composer's durable follow-ups and saved user draft.
use super::{
    Conversation, Launch, Launched, SessionChanged, composer_shelf, locked, readiness::Blocker,
};
use crate::{input, theme::content, ui::icon};
use gpui::{
    AnyElement, Context, Entity, Focusable, MouseButton, Role, SharedString, Subscription, Window,
    div, prelude::*, px,
};
use monocode_core::{
    agent::{Control, Decision, TurnRequest},
    follow_up::{Message, State},
    provider::Kind,
    store::ComposerWrite,
};
use std::{path::Path, sync::atomic::Ordering, time::Duration};

/// How long after a keystroke here the phone's text waits, so it never lands
/// under the person's fingers.
const PHONE_HOLD: Duration = Duration::from_secs(2);
/// Pause after typing before persisting the composer draft.
const DRAFT_SAVE_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Default)]
pub(super) struct FollowUps {
    state: State,
    motion: super::composer_shelf::Motion,
    persisted: u64,
    sending: Option<String>,
    requested: Option<String>,
    continuations: std::collections::VecDeque<String>,
    resuming: bool,
    ready: bool,
    edit: Option<QueueEdit>,
}
/// The last composer draft written to the store, the one-shot save waiting on
/// a pause in typing (dropped on re-type/flush/drop with zero idle wakeups),
/// and when the person last changed it here.
#[derive(Default)]
pub(super) struct ComposerDraft {
    pub saved: Option<Message>,
    pub pending: Option<gpui::Task<()>>,
    pub typed: Option<std::time::Instant>,
}
impl FollowUps {
    pub(super) fn is_empty(&self) -> bool {
        self.state.messages.is_empty()
    }
    pub(super) fn has_active_queue(&self) -> bool {
        !self.state.messages.is_empty() && !self.state.paused
    }
    pub(super) fn has_draft(&self) -> bool {
        self.state.draft.is_some()
    }
    pub(super) fn draft(&self) -> Option<&Message> {
        self.state.draft.as_ref()
    }
    pub(super) fn ready(&self) -> bool {
        self.ready
    }
    pub(super) fn sending_id(&self) -> Option<&str> {
        self.sending.as_deref()
    }
    pub(super) fn first_message_id(&self) -> Option<String> {
        self.state.messages.first().map(|m| m.id.clone())
    }
    pub(super) fn unsaved(&self) -> bool {
        self.state.revision != self.persisted
    }
    pub(super) fn has_edit(&self) -> bool {
        self.edit.is_some()
    }
    pub(super) fn has_sending(&self) -> bool {
        self.sending.is_some()
    }
    pub(super) fn has_requested(&self) -> bool {
        self.requested.is_some()
    }
    pub(super) fn clear_sending_if(&mut self, id: &str) {
        if self.sending.as_deref() == Some(id) {
            self.sending = None;
        }
        if self.requested.as_deref() == Some(id) {
            self.requested = None;
        }
    }
    pub(super) fn load(&mut self, state: State) -> Option<Message> {
        self.persisted = state.revision;
        self.state = state;
        self.state.draft.clone()
    }
    pub(super) fn set_ready(&mut self, ready: bool) {
        self.ready = ready;
    }
    pub(super) fn set_draft(&mut self, draft: Option<Message>) {
        self.state.draft = draft;
    }
    pub(super) fn append_rewound_draft_or_queue(&mut self, message: Message) {
        if self.state.draft.is_none() {
            self.state.draft = Some(message);
        } else {
            self.state.paused = true;
            self.state.messages.push(message);
        }
    }
    pub(super) fn pause(&mut self) {
        self.state.paused = true;
    }
    pub(super) fn pause_and_clear_requested(&mut self) {
        self.state.paused = true;
        self.requested = None;
    }
    pub(super) fn pause_on_mono_handoff(&mut self) {
        self.state.paused = true;
        self.ready = false;
        self.requested = None;
    }
    pub(super) fn pause_on_stop(&mut self) -> bool {
        self.resuming = false;
        self.continuations.clear();
        let paused = !self.state.messages.is_empty();
        if paused {
            self.state.paused = true;
            self.requested = None;
        }
        self.ready = false;
        paused
    }
    pub(super) fn resume_and_clear_errors(&mut self) {
        self.state.paused = false;
        for message in &mut self.state.messages {
            message.error = None;
        }
    }
    pub(super) fn finish_turn_resume(&mut self, clear_errors: bool) -> bool {
        self.ready = false;
        if self.resuming {
            self.resuming = false;
            if clear_errors {
                self.resume_and_clear_errors();
                return true;
            }
        }
        false
    }
    pub(super) fn pause_if_non_empty(&mut self) -> bool {
        if !self.state.messages.is_empty() {
            self.state.paused = true;
            true
        } else {
            false
        }
    }
    #[cfg(test)]
    pub(super) fn messages_for_test(&self) -> &[Message] {
        &self.state.messages
    }
    #[cfg(test)]
    pub(super) fn paused_for_test(&self) -> bool {
        self.state.paused
    }
    #[cfg(test)]
    pub(super) fn revision_for_test(&self) -> u64 {
        self.state.revision
    }
    #[cfg(test)]
    pub(super) fn set_ready_for_test(&mut self, ready: bool) {
        self.ready = ready;
    }
    #[cfg(test)]
    pub(super) fn set_paused_for_test(&mut self, paused: bool) {
        self.state.paused = paused;
    }
    #[cfg(test)]
    pub(super) fn set_revision_for_test(&mut self, revision: u64, persisted: u64) {
        self.state.revision = revision;
        self.persisted = persisted;
    }
    #[cfg(test)]
    pub(super) fn set_draft_for_test(&mut self, draft: Option<Message>) {
        self.state.draft = draft;
    }
    #[cfg(test)]
    pub(super) fn set_messages_for_test(&mut self, messages: Vec<Message>) {
        self.state.messages = messages;
    }
    #[cfg(test)]
    pub(super) fn advance_motion_for_test(&mut self, duration: std::time::Duration) {
        self.motion.elapsed(duration);
    }
}
pub(super) struct QueueEdit {
    id: String,
    input: Entity<input::Input>,
    attachments: Vec<std::path::PathBuf>,
    reading_attachments: bool,
    attachment_error: Option<String>,
    attachment_generation: u64,
    _submit: Subscription,
}

impl Conversation {
    pub(super) fn message(
        &mut self,
        text: String,
        attachments: Vec<std::path::PathBuf>,
        mode: Option<input::Command>,
        cx: &gpui::App,
    ) -> Message {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Message {
            prepared_prompt: self.prepared(&text, cx),
            id: format!(
                "composer-{}-{}-{}",
                self.summary.id,
                monocode_core::time::now_ms(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ),
            text,
            attachments,
            mode: mode.map(|mode| mode.name().to_owned()),
            ..Default::default()
        }
    }
    pub(super) fn save_follow_ups(&mut self, cx: &mut Context<Self>) {
        self.follow_ups.state.revision += 1;
        let mut snapshot = self.follow_ups.state.clone();
        let revision = snapshot.revision;
        let store = self.store.clone();
        let id = self.summary.id;
        let work = cx.background_executor().spawn(async move {
            let directory = locked(&store)?.data_dir().map(Path::to_path_buf);
            snapshot.retain_attachments(id, directory.as_deref())?;
            locked(&store)?.save_follow_ups(id, &snapshot)?;
            Ok::<_, String>(snapshot)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(snapshot) => {
                        if this.follow_ups.state.revision == revision {
                            this.follow_ups.state = snapshot;
                            let draft = this.follow_ups.state.draft.clone();
                            this.transcript
                                .update(cx, |view, cx| view.set_saved_draft(draft, cx));
                        }
                        this.follow_ups.persisted = this.follow_ups.persisted.max(revision);
                        this.pump_follow_ups(cx);
                    }
                    Err(error) if this.follow_ups.state.revision == revision => {
                        this.follow_ups.state.paused = true;
                        this.turn
                            .set_status(format!("Could not save messages: {error}"));
                        if let Some(head) = this.follow_ups.state.messages.first_mut() {
                            head.error = Some(this.turn.status().to_owned());
                        }
                    }
                    Err(_) => {}
                }
                cx.emit(SessionChanged::Queue);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    pub(super) fn enqueue_follow_up(
        &mut self,
        prompt: String,
        mode: Option<input::Command>,
        cx: &mut Context<Self>,
    ) {
        self.enqueue_follow_up_inverted(prompt, mode, false, cx);
    }
    /// Whether a plain follow-up sent now steers the turn rather than queuing;
    /// `invert` flips the preference, as Cmd+Enter does.
    pub(super) fn steers_follow_up(&self, invert: bool, cx: &gpui::App) -> bool {
        let prefers_steer = self.prefers_steer(cx);
        // Once the agent has answered and only background work is left, which
        // may never end (a dev server), queuing would park the message behind
        // it, so hand it to the agent now.
        (prefers_steer != invert || self.background.is_waiting())
            && Kind::from_id(&self.summary.provider).can_steer()
    }
    /// Whether the preference sends a plain follow-up into the running turn.
    /// Antigravity's own CLI holds a message typed while it works and delivers
    /// it when the agent finishes, so only an explicit alternate send steers it.
    fn prefers_steer(&self, cx: &gpui::App) -> bool {
        Kind::from_id(&self.summary.provider) != Kind::Antigravity
            && crate::settings::Preferences::follow_up_in(cx)
                == crate::settings::FollowUpMode::Steer
    }
    /// An approval or a blocking question is open: nothing is written into
    /// the running turn until it is answered.
    pub(super) fn delivery_blocked(&self, cx: &gpui::App) -> bool {
        self.turn.has_approvals()
            || self
                .turn
                .questions()
                .iter()
                .any(|(card, _)| card.read(cx).blocks_steering())
    }
    /// `invert` flips the follow-up preference for this message (Cmd+Enter).
    pub(super) fn enqueue_follow_up_inverted(
        &mut self,
        prompt: String,
        mode: Option<input::Command>,
        invert: bool,
        cx: &mut Context<Self>,
    ) {
        let attachments = self.composer.take_attachment_paths();
        if !attachments.is_empty() {
            self.save_composer_draft(cx);
        }
        self.enqueue_follow_up_message(prompt, attachments, mode, invert, cx);
    }
    pub(super) fn enqueue_follow_up_message(
        &mut self,
        prompt: String,
        attachments: Vec<std::path::PathBuf>,
        mode: Option<input::Command>,
        invert: bool,
        cx: &mut Context<Self>,
    ) {
        let mut message = self.message(prompt, attachments, mode, cx);
        message.steer = message.can_steer() && self.steers_follow_up(invert, cx);
        if invert && self.turn.busy() && message.steer {
            self.follow_ups.requested = Some(message.id.clone());
        }
        self.follow_ups.motion.insert(
            &message.id,
            self.follow_ups.state.messages.is_empty(),
            !cx.reduce_motion(),
        );
        self.follow_ups.state.messages.push(message);
        self.save_follow_ups(cx);
    }
    /// The message just queued runs next, ahead of the paused queue.
    pub(super) fn continue_with_last_follow_up(&mut self) {
        if let Some(message) = self.follow_ups.state.messages.last() {
            self.follow_ups.continuations.push_back(message.id.clone());
            if self.follow_ups.requested.is_none() {
                self.follow_ups.requested = self.follow_ups.continuations.front().cloned();
            }
        }
    }
    /// The composer's unsent text and files: the thread's draft once it is left.
    fn composer_draft(&self, cx: &gpui::App) -> Option<Message> {
        let input = self.composer.input().read(cx);
        (input.has_message_text() || !self.composer.attachments().is_empty()).then(|| Message {
            text: input.text().to_string(),
            attachments: self.composer.attachments().paths.clone(),
            ..Default::default()
        })
    }
    pub(crate) fn composer_has_draft(&self) -> bool {
        self.composer.draft_has_value() || !self.composer.attachments().is_empty()
    }
    /// A launch's saved prompt, as an Operator launch that sends right away
    /// leaves it until the turn is accepted.
    #[cfg(test)]
    pub(crate) fn hold_saved_draft(&mut self, draft: Message) {
        self.follow_ups.state.draft = Some(draft);
    }
    /// A saved draft or unsent composer text that an Operator must not overwrite.
    pub(crate) fn has_unsent_draft(&self) -> bool {
        self.has_saved_draft() || self.composer_has_draft()
    }
    /// Saved drafts, from an Operator draft launch, a remote host or from
    /// before drafts lived in the composer, open in the composer so a thread
    /// has one kind of draft. A launch waiting to send its draft keeps it.
    pub(super) fn adopt_saved_draft(&mut self, cx: &mut Context<Self>) {
        let remote = self.is_remote();
        if self.turn.has_history_actions()
            || !self.composer.input().read(cx).text().is_empty()
            || !self.composer.attachments().is_empty()
            || (remote
                && (self.turn.busy()
                    || self.turn.stopping()
                    || self.remote_state.pending()
                    || !self.remote_state.online()))
        {
            return;
        }
        let Some(draft) = self.follow_ups.state.draft.clone() else {
            return;
        };
        self.prompt_history_cursor = Default::default();
        self.prompt_history_revision = None;
        self.composer.attachments_mut().paths = draft.attachments;
        let has_value = self.composer.input().update(cx, |input, cx| {
            input.set_text(draft.text, cx);
            input.has_message_text()
        });
        self.composer.set_draft_has_value(has_value);
        // The composer's copy is written first, so a crash between the two
        // writes cannot lose the draft.
        self.save_composer_draft(cx);
        if remote {
            // Removing the host's copy leaves the composer's as the only one.
            self.remote_draft_action(false, cx);
            self.follow_ups.state.draft = None;
        } else {
            self.follow_ups.state.draft = None;
            self.save_follow_ups(cx);
        }
        self.transcript
            .update(cx, |view, cx| view.set_saved_draft(None, cx));
    }
    /// Reopens the thread with what was left in its composer. Files that are
    /// gone, such as pasted images cleared from the temp folder, are dropped.
    pub(crate) fn restore_composer_draft(&mut self, mut draft: Message, cx: &mut Context<Self>) {
        self.composer_draft.saved = Some(draft.clone());
        if !self.composer.input().read(cx).text().is_empty()
            || !self.composer.attachments().is_empty()
        {
            return;
        }
        draft.attachments.retain(|path| path.exists());
        self.prompt_history_cursor = Default::default();
        self.prompt_history_revision = None;
        self.composer.attachments_mut().paths = draft.attachments;
        let has_value = self.composer.input().update(cx, |input, cx| {
            input.set_text(draft.text, cx);
            input.has_message_text()
        });
        self.composer.set_draft_has_value(has_value);
    }
    /// Typing saves the draft once it pauses. Leaving the composer and quitting
    /// save it at once, so only a crash mid-word can lose the last keystrokes.
    pub(super) fn queue_composer_draft(&mut self, cx: &mut Context<Self>) {
        // The input also notifies for caret and focus changes.
        if self.composer_draft.pending.is_none()
            && self.composer_draft(cx) == self.composer_draft.saved
        {
            return;
        }
        self.composer_draft.typed = Some(cx.background_executor().now());
        self.composer_draft.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAFT_SAVE_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.save_composer_draft(cx));
        }));
    }
    /// Writes a save still waiting on the typing pause.
    pub(crate) fn flush_composer_draft(&mut self, cx: &mut Context<Self>) {
        if self.composer_draft.pending.is_some() {
            self.save_composer_draft(cx);
        }
    }
    /// One small row, written in place so saves can never land out of order.
    pub(super) fn save_composer_draft(&mut self, cx: &mut Context<Self>) {
        self.composer_draft.pending = None;
        let had_draft = self.composer_draft.saved.is_some();
        let draft = self.composer_draft(cx);
        if draft != self.composer_draft.saved
            && locked(&self.store)
                .and_then(|s| s.save_composer_draft(self.summary.id, draft.as_ref()))
                .is_ok()
        {
            self.composer_draft.saved = draft;
            let has_draft = self.composer_draft.saved.is_some();
            if !self.summary.has_messages && had_draft != has_draft {
                cx.emit(SessionChanged::Summary);
            }
        }
    }
    /// The phone's composer text, written against the revision it was based
    /// on (see docs/native/composer-drafts-sync.md). It lands here unless the
    /// person typed here just now; the files here stay.
    pub(crate) fn mobile_composer_write(
        &mut self,
        text: &str,
        base: u64,
        cx: &mut Context<Self>,
    ) -> Result<ComposerWrite, String> {
        // A save still waiting on the typing pause is the newer text.
        self.flush_composer_draft(cx);
        let id = self.summary.id;
        if self.composer_draft.typed.is_some_and(|at| {
            cx.background_executor().now().saturating_duration_since(at) < PHONE_HOLD
        }) {
            return locked(&self.store)?
                .composer_text(id)
                .map(ComposerWrite::Stale);
        }
        let write = locked(&self.store)?.write_composer_text(id, text, base)?;
        if let ComposerWrite::Saved(saved) = &write
            && self.composer.input().read(cx).text().as_ref() != saved.text
        {
            let typed = self.composer_draft.typed;
            let text = saved.text.clone();
            self.prompt_history_cursor = Default::default();
            self.prompt_history_revision = None;
            let has_value = self.composer.input().update(cx, |input, cx| {
                input.set_text(text, cx);
                input.has_message_text()
            });
            self.composer.set_draft_has_value(has_value);
            // Already in the store; this is not typing here.
            self.composer_draft.saved = self.composer_draft(cx);
            self.composer_draft.pending = None;
            self.composer_draft.typed = typed;
        }
        Ok(write)
    }
    /// A message sent from the phone uses up the composer text it was based
    /// on, so it does not wait behind its own copy. Newer text typed here, and
    /// the files, stay.
    pub(crate) fn clear_composer_text_sent_from_phone(
        &mut self,
        sent: &str,
        based_on: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.flush_composer_draft(cx);
        let Ok(current) = locked(&self.store).and_then(|s| s.composer_text(self.summary.id)) else {
            return;
        };
        if !monocode_core::store::composer_sent_from(&current, sent, based_on)
            || self.composer.input().read(cx).text().as_ref() != current.text
        {
            return;
        }
        let typed = self.composer_draft.typed;
        self.prompt_history_cursor = Default::default();
        self.prompt_history_revision = None;
        let has_value = self.composer.input().update(cx, |input, cx| {
            input.set_text(String::new(), cx);
            input.has_message_text()
        });
        self.composer.set_draft_has_value(has_value);
        self.save_composer_draft(cx);
        self.composer_draft.typed = typed;
    }
    pub(super) fn draft_action(&mut self, send: bool, cx: &mut Context<Self>) {
        if self.is_remote() {
            self.remote_draft_action(send, cx);
            return;
        }
        if self.needs_history_restore() {
            self.defer_history_action(move |this, cx| this.draft_action(send, cx), cx);
            return;
        }
        if send && (!self.turn.loaded() || self.turn.preparing_worktree()) {
            return;
        }
        let Some(mut message) = self.follow_ups.state.draft.take() else {
            return;
        };
        if send {
            message.steer =
                self.prefers_steer(cx) && Kind::from_id(&self.summary.provider).can_steer();
            if !self.turn.busy() {
                self.follow_ups.requested = Some(message.id.clone());
            }
            self.follow_ups.motion.insert(
                &message.id,
                self.follow_ups.state.messages.is_empty(),
                !cx.reduce_motion(),
            );
            self.follow_ups.state.messages.push(message);
        }
        self.summary.has_messages = !self.transcript.read(cx).source_rows().is_empty() || send;
        self.transcript
            .update(cx, |view, cx| view.set_saved_draft(None, cx));
        self.save_follow_ups(cx);
        cx.emit(SessionChanged::Summary);
    }
    pub(super) fn follow_up_delivered(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.follow_ups.sending.as_deref() == Some(id) {
            self.follow_ups.sending = None;
        }
        if self.follow_ups.requested.as_deref() == Some(id) {
            self.follow_ups.requested = None;
        }
        self.follow_ups
            .continuations
            .retain(|message| message != id);
        if self.follow_ups.requested.is_none() {
            self.follow_ups.requested = self.follow_ups.continuations.front().cloned();
        }
        let before = self.follow_ups.state.messages.len();
        self.follow_ups
            .state
            .messages
            .retain(|message| message.id != id);
        if before != self.follow_ups.state.messages.len() {
            self.save_follow_ups(cx);
        }
    }
    pub(super) fn finish_pending_follow_up(
        &mut self,
        kind: Kind,
        steers_settled: bool,
        cx: &mut Context<Self>,
    ) {
        let uncertain = "The turn ended without confirming delivery of this message";
        if let Some(id) = self.mono.take_sending() {
            if steers_settled && kind != Kind::OpenCode {
                self.release_mono_steer(&id);
            } else {
                self.mono_message_failed(id, uncertain.into());
            }
        }
        // OpenCode can finish the stream while its steer POST is still pending.
        if kind == Kind::OpenCode {
            if let Some(id) = self.follow_ups.sending.clone() {
                self.fail_follow_up(
                    &id,
                    "The turn ended before this message was accepted".into(),
                    cx,
                );
            }
            return;
        }
        if let Some(id) = self.follow_ups.sending.clone() {
            // On clean completion the runtime has settled every written steer.
            // A control still pending here never reached the provider.
            if steers_settled {
                self.defer_steer(&id, cx);
            } else {
                self.fail_follow_up(&id, uncertain.into(), cx);
            }
        }
        if !steers_settled
            && self
                .follow_ups
                .state
                .messages
                .iter()
                .any(|m| m.deferred && self.follow_ups.requested.as_ref() == Some(&m.id))
        {
            // A failed or interrupted turn cannot release the paused queue.
            self.follow_ups.requested = None;
        }
    }
    pub(super) fn follow_up_refused(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.mono.is_active() {
            if self.mono.sending_id() == Some(id) {
                self.mono.clear_sending();
                self.release_mono_steer(id);
                self.follow_ups.ready = false;
            }
        } else if self.follow_ups.sending.as_deref() == Some(id) {
            self.defer_steer(id, cx);
        }
    }
    pub(super) fn defer_steer(&mut self, id: &str, cx: &mut Context<Self>) {
        self.follow_ups.sending = None;
        // Keep later steers behind this message until the current turn finishes.
        self.follow_ups.ready = false;
        // An active queue resumes in order. A paused queue may release only
        // the message the user explicitly selected.
        if !self.follow_ups.state.paused && self.follow_ups.requested.as_deref() == Some(id) {
            self.follow_ups.requested = None;
        }
        if let Some(message) = self
            .follow_ups
            .state
            .messages
            .iter_mut()
            .find(|m| m.id == id)
        {
            message.steer = false;
            message.deferred = true;
            self.save_follow_ups(cx);
        }
    }
    pub(super) fn fail_follow_up(&mut self, id: &str, error: String, cx: &mut Context<Self>) {
        if let Some(message) = self
            .follow_ups
            .state
            .messages
            .iter_mut()
            .find(|m| m.id == id)
        {
            message.error = Some(error);
            self.follow_ups.state.paused = true;
            if self
                .follow_ups
                .continuations
                .iter()
                .any(|message| message == id)
            {
                self.follow_ups.continuations.clear();
            }
            if self.follow_ups.sending.as_deref() == Some(id) {
                self.follow_ups.sending = None;
            }
            if self.follow_ups.requested.as_deref() == Some(id) {
                self.follow_ups.requested = None;
            }
            self.save_follow_ups(cx);
        }
    }
    pub(super) fn pump_follow_ups(&mut self, cx: &mut Context<Self>) {
        // A quit cancels running turns; the queue must survive it untouched.
        if self.blocked_by(&[Blocker::EditingLastTurn, Blocker::Stopping], cx)
            || monocode_core::process::shutting_down()
        {
            return;
        }
        if !self.history_ready() {
            // Persistence callbacks can arrive while a hidden history reloads.
            // The load completion pumps the durable queue after restoring rows.
            return;
        }
        // Queued messages carry the output of commands queued before them.
        if self.shell_busy() {
            if !self.turn.busy() {
                self.pump_shell(cx);
            }
            return;
        }
        if self.blocked_by(
            &[
                Blocker::UsageLimit,
                Blocker::WorktreeRemoved,
                Blocker::AccountSwitch,
                Blocker::Mono,
                Blocker::PreparingWorktree,
            ],
            cx,
        ) || (self.follow_ups.state.paused && self.follow_ups.requested.is_none())
            || self.follow_ups.sending.is_some()
            || self.follow_ups.resuming
            || self.follow_ups.persisted < self.follow_ups.state.revision
        {
            return;
        }
        let messages = &self.follow_ups.state.messages;
        // Paused queues allow explicit continuations after Stop. During normal
        // delivery a later steer must wait for the deferred turn's receipt.
        let available = if !self.follow_ups.state.paused
            && let Some(index) = messages.iter().position(|m| m.deferred)
        {
            &messages[..=index]
        } else {
            messages.as_slice()
        };
        // Once the agent has answered and only background work is left, which
        // may never end (a dev server), messages queued while the agent was
        // still working would wait behind it forever, so send them in queue order.
        let yielded = self.background.is_waiting();
        let steers = |m: &Message| m.steer || (yielded && m.can_steer() && !m.deferred);
        let message = self
            .follow_ups
            .requested
            .as_ref()
            .and_then(|id| available.iter().find(|m| &m.id == id))
            .or_else(|| {
                self.turn
                    .busy()
                    .then(|| available.iter().find(|m| steers(m)))
                    .flatten()
            })
            .or_else(|| available.first());
        let Some(message) = message.cloned() else {
            return;
        };
        if self
            .follow_ups
            .edit
            .as_ref()
            .is_some_and(|edit| edit.id == message.id)
        {
            return;
        }
        if self.turn.busy() {
            let requested = self.follow_ups.requested.as_deref() == Some(message.id.as_str());
            if self.settings.pending_provider_switch.is_some() {
                if requested {
                    self.stop(cx);
                    self.follow_ups.requested = Some(message.id.clone());
                    self.follow_ups.continuations.push_back(message.id);
                }
                return;
            }
            if !steers(&message)
                || !Kind::from_id(&self.summary.provider).can_steer()
                || !message.can_steer()
                || !self.follow_ups.ready
                || (!requested && self.delivery_blocked(cx))
            {
                return;
            }
            if let Some(controls) = self.turn.controls() {
                if controls
                    .send(Control {
                        approval_instance: None,
                        id: message.id.clone(),
                        decision: Decision::Steer(message.clone()),
                    })
                    .is_ok()
                {
                    self.follow_ups.sending = Some(message.id);
                } else if Kind::from_id(&self.summary.provider) == Kind::OpenCode {
                    self.fail_follow_up(
                        &message.id,
                        "The provider disconnected before accepting this message".into(),
                        cx,
                    );
                } else {
                    self.defer_steer(&message.id, cx);
                }
            }
        } else {
            if self.settings.new_worktree && self.settings.worktree_cwd.is_none() {
                self.prepare_worktree(cx);
                return;
            }
            self.follow_ups.sending = Some(message.id.clone());
            let message_id = message.id.clone();
            if self.launch_message(message, Some(message_id.clone()), cx) == Launched::Refused {
                self.fail_follow_up(&message_id, self.turn.status().to_owned(), cx);
            }
        }
        cx.notify();
    }
    /// Starts `message` with its own one-shot mode, attachments and prompt.
    /// The user's next composer selection must not change a message already
    /// queued, and the message must not take the composer's.
    pub(super) fn launch_message(
        &mut self,
        message: Message,
        delivering: Option<String>,
        cx: &mut Context<Self>,
    ) -> Launched {
        self.launch_action(message, delivering, None, cx)
    }
    /// `launch_message` for a message the app sends for `action`, whose row
    /// records it.
    pub(super) fn launch_action(
        &mut self,
        message: Message,
        delivering: Option<String>,
        action: Option<String>,
        cx: &mut Context<Self>,
    ) -> Launched {
        let launch = Launch {
            request: TurnRequest {
                prepared_prompt: message.prepared_prompt,
                action,
                attachments: message.attachments,
                mono_message_id: delivering,
                ..Default::default()
            },
            mode: Some(message.mode.as_deref().and_then(input::Command::from_name)),
            own_attachments: true,
            ..Default::default()
        };
        self.launch_prompt(message.text, launch, cx)
    }
    fn resume_queue(&mut self, cx: &mut Context<Self>) {
        if self.turn.stopping() {
            self.defer_history_action(|this, cx| this.resume_queue(cx), cx);
            return;
        }
        if self.turn.busy()
            || !self.follow_ups.state.paused
            || self.follow_ups.state.messages.is_empty()
        {
            return;
        }
        // Resume the interrupted provider turn before releasing its outbox.
        self.follow_ups.resuming = true;
        self.launch_prompt(
            "Continue from where you left off.".into(),
            Launch::default(),
            cx,
        );
        if !self.turn.busy() {
            self.follow_ups.resuming = false;
        }
        cx.notify();
    }
    fn edit_queued(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.follow_ups.sending.as_ref() == Some(&id) {
            return;
        }
        let Some(message) = self
            .follow_ups
            .state
            .messages
            .iter()
            .find(|message| message.id == id)
        else {
            return;
        };
        let text = message.text.clone();
        let attachments = message.attachments.clone();
        let input = cx.new(|cx| {
            // Grow smoothly with multi-line drafts up to the composer cap,
            // scrolling beyond that instead of clipping to one line.
            let mut input = input::Input::new(cx)
                .label("Edit queued message")
                .placeholder_alpha(0.35)
                .font_size(12.)
                .line_height(18.)
                .rows(18., input::MAX_HEIGHT);
            input.set_text(text, cx);
            input
        });
        let submit = cx.subscribe_in(
            &input,
            window,
            |this, _, _: &input::Submitted, window, cx| this.finish_queue_edit(true, window, cx),
        );
        window.focus(&input.focus_handle(cx), cx);
        self.follow_ups.edit = Some(QueueEdit {
            id,
            input,
            attachments,
            reading_attachments: false,
            attachment_error: None,
            attachment_generation: 0,
            _submit: submit,
        });
        cx.notify();
    }
    fn choose_queue_edit_attachments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.follow_ups.edit.is_none() {
            return;
        }
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files".into()),
        });
        let before = window.focused(cx);
        cx.spawn_in(window, async move |this, cx| {
            let picked = paths.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Ok(Ok(Some(paths))) = picked {
                    this.add_queue_edit_attachments(paths, cx);
                }
                let now = window.focused(cx);
                if (now.is_none() || now == before)
                    && let Some(edit) = &this.follow_ups.edit
                {
                    window.focus(&edit.input.focus_handle(cx), cx);
                }
            });
        })
        .detach();
    }
    fn add_queue_edit_attachments(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = &mut self.follow_ups.edit else {
            return;
        };
        let incoming: Vec<_> = paths
            .into_iter()
            .filter(|path| !edit.attachments.contains(path))
            .collect();
        if incoming.is_empty() {
            return;
        }
        let mut all = edit.attachments.clone();
        all.extend(incoming.iter().cloned());
        edit.reading_attachments = true;
        edit.attachment_error = None;
        edit.attachment_generation = edit.attachment_generation.wrapping_add(1);
        let edit_id = edit.id.clone();
        let generation = edit.attachment_generation;
        let work = cx.background_executor().spawn(async move {
            monocode_core::composer::validate_attachments(&all).map(|_| incoming)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(edit) = &mut this.follow_ups.edit else {
                    return;
                };
                if edit.id != edit_id || edit.attachment_generation != generation {
                    return;
                }
                edit.reading_attachments = false;
                match result {
                    Ok(valid) => {
                        for path in valid {
                            if !edit.attachments.contains(&path) {
                                edit.attachments.push(path);
                            }
                        }
                        edit.attachment_error = None;
                    }
                    Err(error) => {
                        edit.attachment_error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn remove_queue_edit_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.follow_ups.edit else {
            return;
        };
        if index < edit.attachments.len() {
            edit.attachments.remove(index);
            edit.attachment_generation = edit.attachment_generation.wrapping_add(1);
            edit.reading_attachments = false;
            edit.attachment_error = None;
            cx.notify();
        }
    }
    fn move_queued(&mut self, id: &str, delta: isize, cx: &mut Context<Self>) -> bool {
        if self.follow_ups.sending.as_deref() == Some(id) {
            return false;
        }
        let Some(from) = self
            .follow_ups
            .state
            .messages
            .iter()
            .position(|m| m.id == id)
        else {
            return false;
        };
        let Some(to) = from.checked_add_signed(delta) else {
            return false;
        };
        if self
            .follow_ups
            .state
            .messages
            .get(to)
            .is_some_and(|target| self.follow_ups.sending.as_deref() == Some(target.id.as_str()))
        {
            return false;
        }
        if !self.follow_ups.state.reorder(id, to) {
            return false;
        }
        self.save_follow_ups(cx);
        cx.notify();
        true
    }
    fn move_queued_to_front(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        if self.follow_ups.sending.as_deref() == Some(id)
            || self
                .follow_ups
                .state
                .messages
                .first()
                .is_some_and(|head| self.follow_ups.sending.as_deref() == Some(head.id.as_str()))
        {
            return false;
        }
        if !self.follow_ups.state.move_to_front(id) {
            return false;
        }
        self.save_follow_ups(cx);
        cx.notify();
        true
    }
    fn finish_queue_edit(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = &self.follow_ups.edit else {
            return;
        };
        if edit.input.read(cx).is_composing() || (save && edit.reading_attachments) {
            return;
        }
        if save {
            let text = edit.input.read(cx).text().to_string();
            let attachments = edit.attachments.clone();
            let prepared = self.composer.completion().read(cx).prepare_prompt(&text);
            if let Some(message) = self
                .follow_ups
                .state
                .messages
                .iter_mut()
                .find(|m| m.id == edit.id)
            {
                if text.trim().is_empty() && attachments.is_empty() {
                    return;
                }
                message.replace_text(text, prepared);
                message.attachments = attachments;
                message.error = None;
            }
        }
        self.follow_ups.edit = None;
        window.focus(&self.composer.input().focus_handle(cx), cx);
        if save {
            self.save_follow_ups(cx);
        } else {
            self.pump_follow_ups(cx);
        }
        cx.notify();
    }
    pub(super) fn message_queue(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let width = self.composer.anchor().get().map(|bounds| bounds.size.width);
        self.follow_ups.motion.retain(
            self.follow_ups
                .state
                .messages
                .iter()
                .map(|message| message.id.as_str()),
            !cx.reduce_motion() && width.is_some(),
        );
        if self.follow_ups.state.messages.is_empty() {
            return div().into_any_element();
        }
        let card_width = (width.unwrap_or_default() - px(16.)).max(px(0.));
        let row_width = (card_width - px(22.)).max(px(0.));
        let failed = self
            .follow_ups
            .state
            .messages
            .iter()
            .any(|m| m.error.is_some());
        let card =
            composer_shelf::card("message-queue-card", self.composer.classic_layout())
                .when(
                    self.follow_ups.state.paused && !self.follow_ups.resuming,
                    |d| {
                        d.child(
                            div()
                                .h(px(28.))
                                .flex()
                                .items_center()
                                .gap_2()
                                .border_b_1()
                                .border_color(content(0.1))
                                .child(icon("queue-pause", 14.))
                                .child(div().flex_1().min_w_0().truncate().child(if failed {
                                    "A message couldn't be sent"
                                } else {
                                    "Queue paused because you interrupted"
                                }))
                                .child(
                                    queue_button(
                                        "queue-resume",
                                        if failed {
                                            "Retry queue"
                                        } else {
                                            "Resume queue"
                                        },
                                        "queue-play",
                                    )
                                    .w_auto()
                                    .px(px(6.))
                                    .gap(px(6.))
                                    .child(if failed { "Retry" } else { "Resume" })
                                    .on_click(cx.listener(|this, _, _, cx| this.resume_queue(cx))),
                                ),
                        )
                    },
                )
                .children({
                    let total = self.follow_ups.state.messages.len();
                    let supports_attachments =
                        Kind::from_id(&self.summary.provider).facts().attachments;
                    self.follow_ups.state.messages.iter().enumerate().map(
                        move |(index, message)| {
                            let id = message.id.clone();
                            let editing = self.follow_ups.edit.as_ref().filter(|edit| edit.id == id);
                            let sending = self.follow_ups.sending.as_ref() == Some(&id);
                            let prev_not_sending = index > 0
                                && self.follow_ups.sending.as_deref()
                                    != Some(self.follow_ups.state.messages[index - 1].id.as_str());
                            let next_not_sending = index + 1 < total
                                && self.follow_ups.sending.as_deref()
                                    != Some(self.follow_ups.state.messages[index + 1].id.as_str());
                            let can_move_up = !sending && prev_not_sending;
                            let can_move_down = !sending && next_not_sending;
                            div()
                                .id(SharedString::from(format!("queued-{id}")))
                                .role(Role::Group)
                                .aria_label(format!("Queued message: {}", message.label()))
                                .min_h(px(32.))
                                .flex()
                                .when(editing.is_some(), |d| d.items_start().py_1())
                                .when(editing.is_none(), |d| d.items_center())
                                .gap(px(10.))
                                .when(index > 0, |d| d.border_t_1().border_color(content(0.05)))
                                .child(
                                    div()
                                        .when(editing.is_some(), |d| d.mt(px(5.)))
                                        .child(icon("queue-list", 14.).text_color(content(0.35))),
                                )
                                .map(|row| {
                                    if let Some(edit) = editing {
                                        let edit_attachments = (!edit.attachments.is_empty()).then(|| {
                                            div()
                                                .debug_selector(|| "queue-edit-attachments".into())
                                                .flex()
                                                .flex_wrap()
                                                .gap_1()
                                                .mb_1()
                                                .children(edit.attachments.iter().enumerate().map(
                                                    |(ix, path)| {
                                                        let label = path
                                                            .file_name()
                                                            .unwrap_or_default()
                                                            .to_string_lossy()
                                                            .to_string();
                                                        div()
                                                            .id(("queue-edit-attachment", ix))
                                                            .flex()
                                                            .items_center()
                                                            .gap_1()
                                                            .px(px(6.))
                                                            .py(px(2.))
                                                            .rounded_md()
                                                            .bg(content(0.08))
                                                            .text_size(px(11.))
                                                            .text_color(content(0.8))
                                                            .child(crate::file_icons::file_type_icon(
                                                                &label, false, false, 12.,
                                                            ))
                                                            .child(
                                                                div()
                                                                    .max_w(px(150.))
                                                                    .truncate()
                                                                    .child(label.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .id((
                                                                        "queue-edit-remove-attachment",
                                                                        ix,
                                                                    ))
                                                                    .role(Role::Button)
                                                                    .aria_label(format!(
                                                                        "Remove {label}"
                                                                    ))
                                                                    .cursor_pointer()
                                                                    .flex()
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .size(px(16.))
                                                                    .rounded_sm()
                                                                    .text_color(content(0.5))
                                                                    .hover(|s| {
                                                                        s.bg(content(0.12))
                                                                            .text_color(content(1.))
                                                                    })
                                                                    .on_mouse_down(
                                                                        MouseButton::Left,
                                                                        |_, _, cx| {
                                                                            cx.stop_propagation()
                                                                        },
                                                                    )
                                                                    .child(icon("close", 10.))
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.remove_queue_edit_attachment(
                                                                                ix, cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            )
                                                    },
                                                ))
                                        });
                                        let edit_error = edit.attachment_error.clone();
                                        row.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .px(px(6.))
                                                .py(px(4.))
                                                .rounded_md()
                                                .border_1()
                                                .border_color(content(0.3))
                                                .bg(content(0.05))
                                                .on_action(cx.listener(
                                                    |this, _: &crate::ui::DismissMenu, window, cx| {
                                                        this.finish_queue_edit(false, window, cx);
                                                        cx.stop_propagation();
                                                    },
                                                ))
                                                .children(edit_attachments)
                                                .child(
                                                    div()
                                                        .debug_selector(|| {
                                                            "queue-edit-input".into()
                                                        })
                                                        .child(edit.input.clone()),
                                                )
                                                .when_some(edit_error, |d, error| {
                                                    d.child(
                                                        div()
                                                            .id("queue-edit-error")
                                                            .role(Role::Alert)
                                                            .mt_1()
                                                            .text_size(px(11.))
                                                            .text_color(gpui::rgb(
                                                                crate::ui::DANGER,
                                                            ))
                                                            .child(error),
                                                    )
                                                }),
                                        )
                                        .when(supports_attachments, |d| {
                                            d.child(
                                                queue_button(
                                                    "queue-attach",
                                                    "Attach files to queued message",
                                                    "file-add",
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.choose_queue_edit_attachments(window, cx)
                                                })),
                                            )
                                        })
                                        .child(
                                            queue_button(
                                                "queue-save",
                                                "Save queued message",
                                                "check",
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.finish_queue_edit(true, window, cx)
                                            })),
                                        )
                                        .child(
                                            queue_button(
                                                "queue-cancel",
                                                "Cancel queued message edit",
                                                "close",
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.finish_queue_edit(false, window, cx)
                                            })),
                                        )
                                    } else {
                                        let (steer, edit, remove, move_up, move_down) = (
                                            id.clone(),
                                            id.clone(),
                                            id.clone(),
                                            id.clone(),
                                            id,
                                        );
                                        let attachment_chips = (!message.attachments.is_empty()).then(
                                            || {
                                                div()
                                                    .debug_selector(|| "queued-attachments".into())
                                                    .flex()
                                                    .flex_wrap()
                                                    .gap_1()
                                                    .mt_1()
                                                    .children(message.attachments.iter().enumerate().map(
                                                        |(ix, path)| {
                                                            let label = path
                                                                .file_name()
                                                                .unwrap_or_default()
                                                                .to_string_lossy()
                                                                .to_string();
                                                            div()
                                                                .id(("queued-attachment", ix))
                                                                .flex()
                                                                .items_center()
                                                                .gap_1()
                                                                .px(px(6.))
                                                                .py(px(1.))
                                                                .rounded_md()
                                                                .bg(content(0.06))
                                                                .text_size(px(11.))
                                                                .text_color(content(0.65))
                                                                .child(
                                                                    crate::file_icons::file_type_icon(
                                                                        &label, false, false, 12.,
                                                                    ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .max_w(px(160.))
                                                                        .truncate()
                                                                        .child(label),
                                                                )
                                                        },
                                                    ))
                                            },
                                        );
                                        row.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .py_1()
                                                .child(
                                                    div()
                                                        .id("queued-message-text")
                                                        .role(Role::Label)
                                                        .aria_label(message.label())
                                                        .truncate()
                                                        .text_color(content(0.75))
                                                        .child(message.label()),
                                                )
                                                .children(attachment_chips)
                                                .when_some(message.error.clone(), |d, error| {
                                                    d.child(
                                                        div()
                                                            .id("queue-error")
                                                            .role(Role::Alert)
                                                            .text_color(gpui::rgb(
                                                                crate::ui::DANGER,
                                                            ))
                                                            .child(error),
                                                    )
                                                }),
                                        )
                                        .when(total > 1 && can_move_up, |d| {
                                            d.child(
                                                queue_button(
                                                    "queue-move-up",
                                                    "Move queued message up",
                                                    "chevron-up",
                                                )
                                                .on_click(cx.listener(
                                                    move |this, event: &gpui::ClickEvent, _, cx| {
                                                        if event.modifiers().shift {
                                                            this.move_queued_to_front(&move_up, cx);
                                                        } else {
                                                            this.move_queued(&move_up, -1, cx);
                                                        }
                                                    },
                                                )),
                                            )
                                        })
                                        .when(total > 1 && can_move_down, |d| {
                                            d.child(
                                                queue_button(
                                                    "queue-move-down",
                                                    "Move queued message down",
                                                    "chevron-down",
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.move_queued(&move_down, 1, cx);
                                                })),
                                            )
                                        })
                                        .when(Kind::from_id(&self.summary.provider).can_steer(), |d| {
                                            d.child(
                                                queue_button(
                                                    "queue-steer",
                                                    "Steer queued message",
                                                    "queue-steer",
                                                )
                                                .w_auto()
                                                .px_2()
                                                .gap(px(6.))
                                                .opacity(if sending { 0.4 } else { 1. })
                                                .child("Steer")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if !sending
                                                        && let Some(message) = this
                                                            .follow_ups
                                                            .state
                                                            .messages
                                                            .iter_mut()
                                                            .find(|m| m.id == steer)
                                                    {
                                                        if !message.can_steer() && this.turn.busy()
                                                        {
                                                            return;
                                                        }
                                                        message.steer = true;
                                                        message.error = None;
                                                        this.follow_ups.requested =
                                                            Some(steer.clone());
                                                        this.save_follow_ups(cx);
                                                    }
                                                })),
                                            )
                                        })
                                        .child(
                                            queue_button(
                                                "queue-edit",
                                                "Edit queued message",
                                                "pencil-edit",
                                            )
                                            .opacity(if sending { 0.4 } else { 1. })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if !sending {
                                                    this.edit_queued(edit.clone(), window, cx);
                                                }
                                            })),
                                        )
                                        .child(
                                            queue_button(
                                                "queue-remove",
                                                "Remove queued message",
                                                "trash",
                                            )
                                            .opacity(if sending { 0.4 } else { 1. })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if !sending {
                                                    this.follow_ups
                                                        .state
                                                        .messages
                                                        .retain(|m| m.id != remove);
                                                    this.follow_ups
                                                        .continuations
                                                        .retain(|id| id != &remove);
                                                    if this.follow_ups.requested.as_ref()
                                                        == Some(&remove)
                                                    {
                                                        this.follow_ups.requested = this
                                                            .follow_ups
                                                            .continuations
                                                            .front()
                                                            .cloned();
                                                    }
                                                    this.save_follow_ups(cx);
                                                }
                                            })),
                                        )
                                    }
                                })
                                .map(|row| {
                                    self.follow_ups
                                        .motion
                                        .row(&message.id, row, row_width, window)
                                })
                        },
                    )
                });
        composer_shelf::shelf("message-queue")
            .child(self.follow_ups.motion.card(card, card_width, window))
            .into_any_element()
    }
}

fn queue_button(
    id: &'static str,
    label: &'static str,
    glyph: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .size(px(24.))
        .flex_shrink_0()
        .rounded_md()
        .flex()
        .items_center()
        .justify_center()
        .text_color(content(0.5))
        .hover(|s| s.bg(content(0.08)).text_color(content(0.9)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(icon(glyph, 14.))
}

#[cfg(test)]
mod tests {
    use super::Conversation;
    use crate::{
        input,
        store::{Database, locked},
    };
    use gpui::{Focusable, TestAppContext, WindowHandle, prelude::*};
    use monocode_core::{
        agent::Decision,
        follow_up::{Message, State},
        provider::Kind,
        store::Store,
    };
    use std::path::Path;

    fn conversation(cx: &mut TestAppContext) -> WindowHandle<Conversation> {
        conversation_with_store(cx, Store::open(Path::new(":memory:")).unwrap())
    }
    fn conversation_with_store(
        cx: &mut TestAppContext,
        store: Store,
    ) -> WindowHandle<Conversation> {
        let summary = store.create("codex", "/tmp").unwrap();
        cx.update(|cx| {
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
                    view
                })
            })
            .unwrap()
        })
    }

    #[gpui::test]
    fn the_queue_waits_while_the_conversation_is_blocked(cx: &mut TestAppContext) {
        let window = conversation(cx);
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                view.summary.provider = "fixture".into();
                view.summary.has_messages = true;
                type Block = fn(&mut Conversation, bool, &mut gpui::Context<Conversation>);
                let blocks: [(&str, Block); 6] = [
                    ("usage limit", |view, on, _| {
                        view.settings.usage_limit = on.then(Default::default);
                    }),
                    ("removed worktree", |view, on, _| {
                        view.settings.worktree_removed = on;
                    }),
                    ("account switch", |view, on, _| {
                        view.accounts.set_switching_for_test(on);
                    }),
                    ("Mono", |view, on, cx| {
                        if on {
                            view.configure_mono(
                                monocode_core::mono::Mono::default(),
                                "/tmp".into(),
                                Default::default(),
                                cx,
                            );
                        } else {
                            view.mono.set_context_for_test(None);
                        }
                    }),
                    ("worktree setup", |view, on, _| {
                        view.turn.set_preparing_worktree(on);
                    }),
                    ("stopping", |view, on, _| view.turn.set_stopping(on)),
                ];
                for (name, block) in blocks {
                    view.follow_ups.set_messages_for_test(vec![
                        monocode_core::follow_up::Message {
                            id: "queued".into(),
                            text: "Later".into(),
                            ..Default::default()
                        },
                    ]);
                    block(view, true, cx);
                    view.pump_follow_ups(cx);
                    assert!(!view.turn.busy(), "{name}");
                    assert!(view.follow_ups.sending.is_none(), "{name}");
                    block(view, false, cx);
                }
                view.pump_follow_ups(cx);
                assert!(view.turn.busy());
            })
            .unwrap();
    }

    #[gpui::test]
    fn queue_entrances_slide_above_a_stationary_composer_for_the_first_and_later_messages(
        cx: &mut TestAppContext,
    ) {
        use std::time::Duration;
        let window = conversation(cx);
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                view.summary.has_messages = true;
                view.turn.set_busy(true);
                view.follow_ups.state.paused = true;
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        let bounds = |window: WindowHandle<Conversation>, cx: &mut TestAppContext| {
            window
                .update(cx, |view, window, _| {
                    let composer = window
                        .painted_quads()
                        .into_iter()
                        .filter(|quad| {
                            quad.corner_radii.top_left.0 > 0.
                                && quad.bounds.size.width.0 / window.scale_factor() > 300.
                        })
                        .max_by(|a, b| a.bounds.bottom().0.total_cmp(&b.bounds.bottom().0))
                        .expect("the composer surface must be painted");
                    (
                        f32::from(view.composer.anchor_bounds_for_test().unwrap().top()),
                        composer.bounds.top().0 / window.scale_factor(),
                    )
                })
                .unwrap()
        };
        let (mut queue_top, input_top) = bounds(window, cx);
        for (index, text) in ["First queued message", "A second queued message"]
            .into_iter()
            .enumerate()
        {
            window
                .update(cx, |view, _, cx| {
                    view.enqueue_follow_up(text.into(), None, cx);
                    view.follow_ups.motion.elapsed(Duration::ZERO);
                    cx.notify();
                })
                .unwrap();
            cx.refresh().unwrap();
            let (starting, composer) = bounds(window, cx);
            assert!(
                (composer - input_top).abs() < 1.,
                "the input must stay still"
            );
            assert!(
                (starting - queue_top).abs() < 8.,
                "the entrance starts behind the input"
            );

            window
                .update(cx, |view, _, cx| {
                    view.follow_ups.motion.elapsed(Duration::from_millis(40));
                    cx.notify();
                })
                .unwrap();
            cx.refresh().unwrap();
            let (middle, composer) = bounds(window, cx);
            assert!((composer - input_top).abs() < 1.);
            assert!(middle < starting - 5., "the queue must slide upward");

            window
                .update(cx, |view, _, cx| {
                    view.follow_ups.motion.elapsed(Duration::from_secs(1));
                    cx.notify();
                })
                .unwrap();
            cx.refresh().unwrap();
            let (settled, composer) = bounds(window, cx);
            assert!((composer - input_top).abs() < 1.);
            assert!(
                settled < middle - 5.,
                "the spring must settle into the full row height"
            );
            assert!(queue_top - settled >= if index == 0 { 60. } else { 30. });
            queue_top = settled;
        }
        cx.update(|cx| cx.set_reduce_motion(true));
        window
            .update(cx, |view, _, cx| {
                view.enqueue_follow_up("Reduced motion".into(), None, cx);
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        let (settled, composer) = bounds(window, cx);
        assert!((composer - input_top).abs() < 1.);
        assert!(
            queue_top - settled >= 30.,
            "Reduce Motion must reveal the full row immediately"
        );
    }

    #[gpui::test]
    fn submitted_modes_clear_after_queueing_and_do_not_leak_into_the_next_message(
        cx: &mut TestAppContext,
    ) {
        for mode in [
            input::Command::Operator,
            input::Command::Orchestrator,
            input::Command::Plan,
        ] {
            let name = mode.name();
            let window = conversation(cx);
            cx.run_until_parked();
            window
                .update(cx, |view, _, cx| {
                    view.turn.set_busy(true);
                    view.follow_ups.state.paused = true;
                    view.toggle_mode(mode, cx);
                    let selected = view.composer.input().read(cx).text().clone();
                    view.send(cx);
                    assert_eq!(
                        *view.composer.input().read(cx).text(),
                        selected,
                        "an empty submission keeps its mode"
                    );
                    view.composer
                        .input()
                        .update(cx, |i, cx| i.set_text(format!("/{name} first message"), cx));
                    view.send(cx);
                    assert!(view.composer.input().read(cx).text().is_empty());
                    assert!(
                        !view.settings.plan
                            && !view.settings.operator
                            && !view.settings.orchestrator
                    );
                    view.composer
                        .input()
                        .update(cx, |i, cx| i.set_text("ordinary follow-up".into(), cx));
                    view.send(cx);
                    let messages = &view.follow_ups.state.messages;
                    assert_eq!(messages[0].mode.as_deref(), Some(name));
                    assert_eq!(messages[0].text, "first message");
                    assert_eq!(messages[1].mode, None);
                    assert_eq!(messages[1].text, "ordinary follow-up");
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |view, _, _| {
                    let store = locked(&view.store).unwrap();
                    let saved = store.agent_settings(view.summary.id).unwrap().unwrap();
                    assert!(!saved.plan && !saved.operator && !saved.orchestrator);
                    let queue = store.follow_ups(view.summary.id).unwrap();
                    assert_eq!(queue.messages[0].mode.as_deref(), Some(name));
                    assert_eq!(queue.messages[1].mode, None);
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn busy_sends_keep_their_order_attachments_and_edits_until_accepted(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.composer
                    .input()
                    .update(cx, |i, cx| i.set_text("first".into(), cx));
                view.composer
                    .attachments_mut()
                    .paths
                    .push("/tmp/image.png".into());
                view.send(cx);
                view.composer
                    .input()
                    .update(cx, |i, cx| i.set_text("second".into(), cx));
                view.send(cx);
                assert!(view.composer.input().read(cx).text().is_empty());
                assert_eq!(
                    view.follow_ups
                        .state
                        .messages
                        .iter()
                        .map(|m| m.text.as_str())
                        .collect::<Vec<_>>(),
                    ["first", "second"]
                );
            })
            .unwrap();
        cx.run_until_parked();
        assert!(received.try_recv().is_err());
        window
            .update(cx, |view, w, cx| {
                let id = view.follow_ups.state.messages[0].id.clone();
                view.edit_queued(id, w, cx);
                view.follow_ups
                    .edit
                    .as_ref()
                    .unwrap()
                    .input
                    .update(cx, |i, cx| i.set_text("edited 🙂\nwith detail".into(), cx));
                view.follow_ups.ready = true;
                view.follow_ups.state.messages[0].steer = true;
                view.pump_follow_ups(cx);
                assert!(
                    received.try_recv().is_err(),
                    "editing the head must block delivery"
                );
                view.finish_queue_edit(true, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let control = received.try_recv().unwrap();
        let Decision::Steer(message) = control.decision else {
            panic!("expected steering");
        };
        assert_eq!(message.text, "edited 🙂\nwith detail");
        assert_eq!(
            message.attachments,
            [std::path::PathBuf::from("/tmp/image.png")]
        );
        window
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.follow_ups.state.messages.len(),
                    2,
                    "a write to the control channel is not an acceptance"
                );
                view.follow_up_delivered(&message.id, cx);
                assert_eq!(view.follow_ups.state.messages[0].text, "second");
                assert!(view.follow_ups.sending.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn stop_pauses_the_queue_and_retires_its_controls(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("keep this".into(), cx));
                view.send(cx);
                view.stop(cx);
                assert!(view.turn.stopping());
                assert!(view.follow_ups.state.paused);
                assert!(!view.follow_ups.ready);
                assert!(!view.turn.has_controls());
                assert_eq!(view.follow_ups.state.messages[0].text, "keep this");
            })
            .unwrap();
        cx.run_until_parked();
        assert!(matches!(
            received.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }

    #[gpui::test]
    fn opencode_completion_with_a_pending_steer_pauses_for_retry(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.summary.provider = "opencode".into();
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.follow_ups.ready = true;
                view.enqueue_follow_up_inverted("keep once".into(), None, true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let id = received.try_recv().unwrap().id;
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(false);
                view.finish_pending_follow_up(Kind::OpenCode, true, cx);
                assert!(view.follow_ups.state.paused);
                let pending = &view.follow_ups.state.messages[0];
                assert_eq!(pending.id, id);
                assert!(pending.error.is_some());
                assert!(!pending.deferred);
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_unaccepted_steer_starts_the_next_turn_once(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                // Let the retry write its receipt without launching a provider.
                view.summary.cwd = "/missing/steer-test-project".into();
                view.summary.has_messages = true;
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.follow_ups.ready = true;
                view.enqueue_follow_up_inverted("first".into(), None, true, cx);
                view.enqueue_follow_up("second".into(), None, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let first = received.try_recv().unwrap().id;
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(false);
                view.follow_ups.ready = false;
                view.turn.set_status("Ready");
                view.finish_pending_follow_up(Kind::Codex, true, cx);
                assert!(!view.follow_ups.state.paused);
                assert!(!view.follow_ups.state.messages[0].steer);
                view.summary.provider = "fixture".into();
                view.pump_follow_ups(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|r| r.is_prompt())
                        .map(|r| r.text.as_str())
                        .collect::<Vec<_>>(),
                    ["first"]
                );
                assert!(view.follow_ups.sending.is_none());
                assert!(view.follow_ups.state.messages.iter().all(|m| m.id != first));
                assert_eq!(view.follow_ups.state.messages.len(), 1);
                assert_eq!(view.follow_ups.state.messages[0].text, "second");
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_refusal_before_finish_keeps_later_steers_in_order(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let (controls, received) = std::sync::mpsc::channel();
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|prefs, _| {
                prefs.follow_up = "steer".into();
            })
        });
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(true);
                view.follow_ups.ready = true;
                view.turn.set_controls(controls);
                view.enqueue_follow_up_inverted("ordinary".into(), None, true, cx);
                view.enqueue_follow_up("first".into(), None, cx);
                view.enqueue_follow_up("second".into(), None, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let first = received.try_recv().unwrap().id;
        window
            .update(cx, |view, _, cx| view.defer_steer(&first, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(received.try_recv().is_err());
                assert!(!view.follow_ups.state.paused);
                assert!(view.follow_ups.sending.is_none());
                assert_eq!(view.follow_ups.state.messages[0].text, "ordinary");
                assert_eq!(view.follow_ups.state.messages[1].id, first);
                assert!(view.follow_ups.state.messages[1].error.is_none());
                // The older ordinary turn starts and becomes ready for steers.
                let older = view.follow_ups.state.messages[0].id.clone();
                view.follow_up_delivered(&older, cx);
                view.follow_ups.ready = true;
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(
                    received.try_recv().is_err(),
                    "later steer overtook refused message"
                );
                view.follow_up_delivered(&first, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            matches!(received.try_recv().unwrap().decision, Decision::Steer(m) if m.text == "second")
        );
    }

    #[gpui::test]
    fn restored_refusal_keeps_new_steers_behind_the_next_turn(cx: &mut TestAppContext) {
        let window = conversation_with_store(cx, Store::open(Path::new(":memory:")).unwrap());
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                let store = locked(&view.store).unwrap();
                let mut state = State::default();
                for text in ["ordinary", "refused"] {
                    state.messages.push(Message {
                        id: text.into(),
                        text: text.into(),
                        deferred: text == "refused",
                        ..Default::default()
                    });
                }
                store.save_follow_ups(view.summary.id, &state).unwrap();
                view.follow_ups.state = store.follow_ups(view.summary.id).unwrap();
                drop(store);
                assert!(view.follow_ups.state.paused);
                // Resume: the ordinary turn has started and its receipt arrives.
                view.follow_ups.state.paused = false;
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.follow_ups.ready = true;
                view.follow_up_delivered("ordinary", cx);
                cx.update_global::<crate::settings::Preferences, _>(|prefs, _| {
                    prefs.follow_up = "steer".into()
                });
                view.enqueue_follow_up("later".into(), None, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(
                    received.try_recv().is_err(),
                    "new steer overtook the restored refusal"
                );
                view.follow_up_delivered("refused", cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            matches!(received.try_recv().unwrap().decision, Decision::Steer(m) if m.text == "later")
        );
    }

    #[gpui::test]
    fn paused_queue_refusal_starts_only_the_selected_turn(cx: &mut TestAppContext) {
        for clean_finish in [true, false] {
            let window = conversation(cx);
            let (controls, received) = std::sync::mpsc::channel();
            window
                .update(cx, |view, _, cx| {
                    view.summary.has_messages = true;
                    view.turn.set_busy(true);
                    view.turn.set_controls(controls);
                    view.follow_ups.ready = true;
                    view.follow_ups.state.paused = true;
                    view.enqueue_follow_up("older".into(), None, cx);
                    view.enqueue_follow_up_inverted("selected".into(), None, true, cx);
                })
                .unwrap();
            cx.run_until_parked();
            let id = received.try_recv().unwrap().id;
            window
                .update(cx, |view, _, cx| {
                    view.follow_up_refused(&id, cx);
                    view.summary.provider = "fixture".into();
                    view.turn.set_busy(false);
                    view.finish_pending_follow_up(Kind::Codex, clean_finish, cx);
                    view.pump_follow_ups(cx);
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |view, _, cx| {
                    let rows = view.transcript.read(cx).source_rows();
                    let prompts: Vec<_> = rows
                        .iter()
                        .filter(|r| r.is_prompt())
                        .map(|r| r.text.as_str())
                        .collect();
                    if clean_finish {
                        assert_eq!(prompts, ["selected"]);
                        assert_eq!(view.follow_ups.state.messages.len(), 1);
                    } else {
                        assert!(prompts.is_empty());
                        assert_eq!(view.follow_ups.state.messages.len(), 2);
                    }
                    assert!(view.follow_ups.state.paused);
                    assert_eq!(view.follow_ups.state.messages[0].text, "older");
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn a_steer_with_uncertain_delivery_keeps_its_text_for_retry(cx: &mut TestAppContext) {
        let window = conversation(cx);
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|prefs, _| {
                prefs.follow_up = "steer".into()
            });
        });
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.follow_ups.ready = true;
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("keep this".into(), cx));
                view.send(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let id = received.try_recv().unwrap().id;
        window
            .update(cx, |view, _, cx| {
                view.fail_follow_up(&id, "Acknowledgement timed out".into(), cx);
                assert!(view.follow_ups.state.paused);
                assert_eq!(view.follow_ups.state.messages[0].text, "keep this");
                assert_eq!(
                    view.follow_ups.state.messages[0].error.as_deref(),
                    Some("Acknowledgement timed out")
                );
            })
            .unwrap();
    }

    fn alternate_send(cx: &mut TestAppContext, follow_up: &str, text: &str) -> bool {
        let window = conversation(cx);
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|prefs, _| {
                prefs.follow_up = follow_up.into()
            })
        });
        window
            .update(cx, |view, window, cx| {
                view.turn.set_busy(true);
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(text.into(), cx));
                window.focus(&view.composer.input().focus_handle(cx), cx);
            })
            .unwrap();
        cx.run_until_parked();
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        cx.simulate_keystrokes(window.into(), &format!("{modifier}-enter"));
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.composer.input().read(cx).text().is_empty());
                let messages = &view.follow_ups.state.messages;
                assert_eq!(messages.len(), 1);
                assert!(text.ends_with(messages[0].text.as_str()));
                messages[0].steer
            })
            .unwrap()
    }

    #[gpui::test]
    fn the_submit_icon_shows_whether_enter_steers_or_queues(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let action = |cx: &mut TestAppContext, follow_up: &str, alternate: bool| {
            cx.update(|cx| {
                cx.update_global::<crate::settings::Preferences, _>(|prefs, _| {
                    prefs.follow_up = follow_up.into()
                })
            });
            window
                .update(cx, |view, _, cx| view.follow_up_action(alternate, cx))
                .unwrap()
                .map(|action| action.label())
        };
        assert_eq!(action(cx, "steer", false), None, "idle sends start a turn");
        window
            .update(cx, |view, _, _| view.turn.set_busy(true))
            .unwrap();
        assert_eq!(action(cx, "steer", false), Some("Steer"));
        assert_eq!(action(cx, "steer", true), Some("Queue"));
        assert_eq!(action(cx, "queue", false), Some("Queue"));
        assert_eq!(action(cx, "queue", true), Some("Steer"));
        window
            .update(cx, |view, _, _| view.settings.plan = true)
            .unwrap();
        assert_eq!(
            action(cx, "queue", true),
            Some("Queue"),
            "modes always queue"
        );
    }

    #[gpui::test]
    fn alternate_steer_delivers_past_queued_message(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.follow_ups.ready = true;
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("queued".into(), cx));
                view.send(cx);
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("steering".into(), cx));
                view.send_follow_up(true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let control = received
            .try_recv()
            .expect("steering message must be delivered");
        let Decision::Steer(message) = control.decision else {
            panic!("expected steering")
        };
        assert_eq!(message.text, "steering");
        window
            .update(cx, |view, _, cx| {
                view.follow_up_delivered(&message.id, cx);
                assert_eq!(view.follow_ups.state.messages[0].text, "queued");
            })
            .unwrap();
    }

    /// The meter's values never shrink below their text: a squeezed box let
    /// "34% · cache cold" paint past the composer's right edge.
    #[gpui::test]
    fn session_meter_box_holds_its_text(cx: &mut TestAppContext) {
        use gpui::px;
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.summary.has_messages = true;
                view.composer
                    .set_context(Some(monocode_core::context::Usage {
                        used: 340_000,
                        window: Some(1_000_000),
                        ..Default::default()
                    }));
                cx.notify();
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        let meter = visual.debug_bounds("session-meter").unwrap();
        let text = visual.update(|window, _| {
            let run = gpui::TextRun {
                len: "34%".len(),
                font: gpui::font(".SystemUIFont"),
                color: gpui::black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window
                .text_system()
                .shape_line("34%".into(), px(12.), &[run], None)
                .width
        });
        // Padding, ring and its gap, then the text.
        assert!(text > px(10.), "the test platform measures text: {text:?}");
        assert!(
            meter.size.width >= px(6. + 14. + 6. + 6.) + text,
            "meter {:?} narrower than its text {text:?}",
            meter.size
        );
        let viewport = visual.update(|window, _| window.viewport_size());
        assert!(
            meter.right() <= viewport.width,
            "meter {meter:?} past {viewport:?}"
        );
    }

    #[gpui::test]
    fn plain_steer_delivers_past_queued_message(cx: &mut TestAppContext) {
        let window = conversation(cx);
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|prefs, _| {
                prefs.follow_up = "steer".into()
            })
        });
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(true);
                view.turn.set_controls(controls);
                view.follow_ups.ready = true;
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("queued".into(), cx));
                view.send_follow_up(true, cx);
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("steering".into(), cx));
                view.send(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let control = received
            .try_recv()
            .expect("steering message must be delivered");
        let Decision::Steer(message) = control.decision else {
            panic!("expected steering")
        };
        assert_eq!(message.text, "steering");
        window
            .update(cx, |view, _, cx| {
                view.follow_up_delivered(&message.id, cx);
                assert_eq!(view.follow_ups.state.messages[0].text, "queued");
            })
            .unwrap();
    }

    #[gpui::test]
    fn modifier_click_inverts_both_follow_up_preferences(cx: &mut TestAppContext) {
        for (preference, expected) in [("steer", false), ("queue", true)] {
            let window = conversation(cx);
            cx.update(|cx| {
                cx.update_global::<crate::settings::Preferences, _>(|prefs, _| {
                    prefs.follow_up = preference.into()
                })
            });
            window
                .update(cx, |view, _, cx| {
                    view.summary.has_messages = true;
                    view.turn.set_busy(true);
                    view.composer
                        .input()
                        .update(cx, |input, cx| input.set_text("message".into(), cx));
                    cx.notify();
                })
                .unwrap();
            let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            visual.refresh().unwrap();
            let bounds = visual.debug_bounds("send-or-stop").unwrap();
            let modifiers = gpui::Modifiers {
                platform: cfg!(target_os = "macos"),
                control: !cfg!(target_os = "macos"),
                ..Default::default()
            };
            visual.simulate_click(bounds.center(), modifiers);
            visual.run_until_parked();
            window
                .update(visual, |view, _, _| {
                    assert_eq!(view.follow_ups.state.messages[0].steer, expected)
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn cmd_enter_queues_when_follow_ups_steer(cx: &mut TestAppContext) {
        assert!(!alternate_send(cx, "steer", "after this turn"));
    }

    #[gpui::test]
    fn cmd_enter_steers_when_follow_ups_queue(cx: &mut TestAppContext) {
        assert!(alternate_send(cx, "queue", "change course"));
    }

    #[gpui::test]
    fn cmd_enter_cannot_steer_a_mode_turn(cx: &mut TestAppContext) {
        assert!(!alternate_send(cx, "queue", "/plan sketch it first"));
    }

    #[gpui::test]
    fn text_left_in_the_composer_becomes_the_threads_draft(cx: &mut TestAppContext) {
        use std::time::Duration;
        let window = conversation(cx);
        let saved = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, _| {
                    locked(&view.store)
                        .unwrap()
                        .composer_draft(view.summary.id)
                        .unwrap()
                })
                .unwrap()
        };
        let type_text = |cx: &mut TestAppContext, text: &str| {
            window
                .update(cx, |view, _, cx| {
                    view.composer
                        .input()
                        .update(cx, |input, cx| input.set_text(text.into(), cx))
                })
                .unwrap();
            cx.run_until_parked();
        };
        type_text(cx, "half a thought");
        assert_eq!(saved(cx), None, "it waits for a pause in typing");
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(saved(cx).unwrap().text, "half a thought");

        let (store, summary) = window
            .update(cx, |view, _, _| (view.store.clone(), view.summary.clone()))
            .unwrap();
        let reopened = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Conversation::new(summary, store, cx))
            })
            .unwrap()
        });
        reopened
            .update(cx, |view, _, cx| {
                let draft = locked(&view.store)
                    .unwrap()
                    .composer_draft(view.summary.id)
                    .unwrap()
                    .unwrap();
                view.restore_composer_draft(draft, cx);
            })
            .unwrap();
        cx.run_until_parked();
        reopened
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.composer.input().read(cx).text().as_ref(),
                    "half a thought"
                );
                assert!(view.composer_has_draft());
            })
            .unwrap();

        type_text(cx, "more");
        window
            .update(cx, |view, _, cx| view.flush_composer_draft(cx))
            .unwrap();
        assert_eq!(saved(cx).unwrap().text, "more", "leaving saves at once");
        type_text(cx, "");
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(saved(cx), None, "an emptied composer clears the draft");
    }

    #[gpui::test]
    fn a_saved_draft_opens_in_the_composer_instead_of_the_thread(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.follow_ups.state.draft = Some(Message {
                    id: "app-prompt".into(),
                    text: "Review this project".into(),
                    attachments: vec!["/tmp/note.txt".into()],
                    ..Default::default()
                });
                view.adopt_saved_draft(cx);
                assert_eq!(
                    view.composer.input().read(cx).text().as_ref(),
                    "Review this project"
                );
                assert_eq!(
                    view.composer.attachments().paths,
                    [std::path::PathBuf::from("/tmp/note.txt")]
                );
                assert!(view.follow_ups.state.draft.is_none());
                assert!(view.has_unsent_draft());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                let store = locked(&view.store).unwrap();
                assert!(store.follow_ups(view.summary.id).unwrap().draft.is_none());
                assert_eq!(
                    store.composer_draft(view.summary.id).unwrap().unwrap().text,
                    "Review this project"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn sending_a_saved_draft_preserves_the_new_composer(cx: &mut TestAppContext) {
        let window = conversation(cx);
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|prefs, _| {
                prefs.follow_up = "steer".into()
            })
        });
        let (controls, received) = std::sync::mpsc::channel();
        window
            .update(cx, |view, _, cx| {
                view.follow_ups.state.draft = Some(Message {
                    id: "saved".into(),
                    text: "send later".into(),
                    ..Default::default()
                });
                view.turn.set_busy(true);
                view.follow_ups.ready = true;
                view.turn.set_controls(controls);
                view.composer
                    .input()
                    .update(cx, |i, cx| i.set_text("keep typing".into(), cx));
                view.composer
                    .attachments_mut()
                    .paths
                    .push("/tmp/new-file.txt".into());
                view.draft_action(true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let control = received.try_recv().unwrap();
        let Decision::Steer(message) = control.decision else {
            panic!("expected saved draft");
        };
        assert_eq!(message.text, "send later");
        assert!(message.attachments.is_empty());
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "keep typing");
                assert_eq!(
                    view.composer.attachments().paths,
                    [std::path::PathBuf::from("/tmp/new-file.txt")]
                );
                assert!(view.follow_ups.state.draft.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn pump_follow_ups_leaves_queue_untouched_while_shutting_down(cx: &mut TestAppContext) {
        if !crate::runtime::runs_alone(
            "conversation::follow_up::tests::pump_follow_ups_leaves_queue_untouched_while_shutting_down",
        ) {
            return;
        }
        let window = conversation(cx);
        cx.run_until_parked();
        monocode_core::process::shutdown_all();
        window
            .update(cx, |view, _, cx| {
                view.summary.provider = "fixture".into();
                view.summary.has_messages = true;
                view.follow_ups
                    .set_messages_for_test(vec![monocode_core::follow_up::Message {
                        id: "queued".into(),
                        text: "Keep queued across quit".into(),
                        ..Default::default()
                    }]);
                view.pump_follow_ups(cx);
                assert!(!view.turn.busy());
                assert!(view.follow_ups.sending.is_none());
                assert_eq!(view.follow_ups.state.messages.len(), 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn edit_queued_supports_multiline_and_adding_removing_attachments(cx: &mut TestAppContext) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("queue-edit-attachments");
        let first = dir.join("first.txt");
        let second = dir.join("second.txt");
        std::fs::write(&first, "one").unwrap();
        std::fs::write(&second, "two").unwrap();

        let window = conversation(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |view, _, cx| {
                view.summary.has_messages = true;
                view.turn.set_busy(true);
                view.follow_ups.state.paused = true;
                view.follow_ups
                    .set_messages_for_test(vec![monocode_core::follow_up::Message {
                        id: "m1".into(),
                        text: "line 1\nline 2\nline 3".into(),
                        attachments: vec![first.clone()],
                        ..Default::default()
                    }]);
                cx.notify();
            })
            .unwrap();
        visual.refresh().unwrap();
        assert!(
            visual.debug_bounds("queued-attachments").is_some(),
            "non-editing queued row must show attachment chips even when text is non-empty"
        );
        window
            .update(visual, |view, w, cx| {
                view.edit_queued("m1".into(), w, cx);
                let edit = view.follow_ups.edit.as_ref().expect("editing queued item");
                assert_eq!(edit.attachments, vec![first.clone()]);
                view.add_queue_edit_attachments(vec![second.clone()], cx);
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        assert!(
            visual.debug_bounds("queue-edit-attachments").is_some(),
            "editing queued row must show existing and added attachment chips"
        );
        let edit_height = visual
            .debug_bounds("queue-edit-input")
            .expect("queue-edit-input bounds")
            .size
            .height;
        assert!(
            edit_height > gpui::px(36.),
            "multi-line queued edit input must grow beyond a single 18px line, got {edit_height:?}"
        );

        // Cancel discards edits (attachments and text stay untouched).
        window
            .update(visual, |view, w, cx| {
                let edit = view.follow_ups.edit.as_ref().unwrap();
                assert_eq!(edit.attachments, vec![first.clone(), second.clone()]);
                view.remove_queue_edit_attachment(0, cx);
                assert_eq!(
                    view.follow_ups.edit.as_ref().unwrap().attachments,
                    vec![second.clone()]
                );
                view.finish_queue_edit(false, w, cx);
                assert_eq!(
                    view.follow_ups.state.messages[0].attachments,
                    vec![first.clone()],
                    "cancelling edit must leave queued attachments unchanged"
                );
            })
            .unwrap();

        // Re-open edit, replace attachment, and save.
        window
            .update(visual, |view, w, cx| {
                view.edit_queued("m1".into(), w, cx);
                view.add_queue_edit_attachments(vec![second.clone()], cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |view, w, cx| {
                view.remove_queue_edit_attachment(0, cx);
                view.follow_ups
                    .edit
                    .as_ref()
                    .unwrap()
                    .input
                    .update(cx, |i, cx| {
                        i.set_text("line 1\nline 2\nline 3\nline 4".into(), cx)
                    });
                view.finish_queue_edit(true, w, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |view, _, _| {
                assert_eq!(
                    view.follow_ups.state.messages[0].text,
                    "line 1\nline 2\nline 3\nline 4"
                );
                assert_eq!(
                    view.follow_ups.state.messages[0].attachments,
                    vec![second.clone()]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn reordering_queued_follow_ups_changes_order_and_respects_sending_head(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                view.summary.has_messages = true;
                view.turn.set_busy(true);
                view.follow_ups.state.paused = true;
                view.follow_ups.set_messages_for_test(
                    ["first", "second", "third"]
                        .into_iter()
                        .map(|id| monocode_core::follow_up::Message {
                            id: id.into(),
                            text: id.into(),
                            ..Default::default()
                        })
                        .collect(),
                );
                assert!(view.move_queued("third", -1, cx));
                assert_eq!(
                    view.follow_ups
                        .state
                        .messages
                        .iter()
                        .map(|m| m.id.as_str())
                        .collect::<Vec<_>>(),
                    ["first", "third", "second"]
                );
                assert!(view.move_queued_to_front("second", cx));
                assert_eq!(
                    view.follow_ups
                        .state
                        .messages
                        .iter()
                        .map(|m| m.id.as_str())
                        .collect::<Vec<_>>(),
                    ["second", "first", "third"]
                );

                // While the head is actively sending, neither moving it nor displacing it is allowed.
                view.follow_ups.sending = Some("second".into());
                assert!(!view.move_queued("second", 1, cx));
                assert!(!view.move_queued("first", -1, cx));
                assert!(!view.move_queued_to_front("third", cx));
                assert!(view.move_queued("third", -1, cx));
                assert_eq!(
                    view.follow_ups
                        .state
                        .messages
                        .iter()
                        .map(|m| m.id.as_str())
                        .collect::<Vec<_>>(),
                    ["second", "third", "first"]
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                let saved = locked(&view.store)
                    .unwrap()
                    .follow_ups(view.summary.id)
                    .unwrap();
                assert_eq!(
                    saved
                        .messages
                        .iter()
                        .map(|m| m.id.as_str())
                        .collect::<Vec<_>>(),
                    ["second", "third", "first"]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn attachment_only_send_clears_saved_composer_draft(cx: &mut TestAppContext) {
        let window = conversation(cx);
        cx.run_until_parked();
        let file = std::env::temp_dir().join(format!(
            "monocode-attach-only-draft-{}.txt",
            monocode_core::util::ids::new_id()
        ));
        std::fs::write(&file, "payload").unwrap();

        // 1) Idle attachment-only send clears the SQLite composer draft.
        window
            .update(cx, |view, _, cx| {
                view.summary.has_messages = true;
                view.composer.attachments_mut().paths = vec![file.clone()];
                view.save_composer_draft(cx);
                let saved = locked(&view.store)
                    .unwrap()
                    .composer_draft(view.summary.id)
                    .unwrap();
                assert_eq!(
                    saved.as_ref().map(|d| d.attachments.as_slice()),
                    Some(std::slice::from_ref(&file))
                );
                assert!(view.composer.input().read(cx).text().is_empty());
                view.send(cx);
                assert!(view.composer.attachments().is_empty());
                assert!(
                    locked(&view.store)
                        .unwrap()
                        .composer_draft(view.summary.id)
                        .unwrap()
                        .is_none(),
                    "attachment-only turn send must clear the saved SQLite composer draft"
                );
            })
            .unwrap();

        // 2) Busy attachment-only follow-up enqueue also clears the SQLite composer draft.
        window
            .update(cx, |view, _, cx| {
                view.turn.set_busy(true);
                view.composer.attachments_mut().paths = vec![file.clone()];
                view.save_composer_draft(cx);
                assert!(
                    locked(&view.store)
                        .unwrap()
                        .composer_draft(view.summary.id)
                        .unwrap()
                        .is_some()
                );
                view.send(cx);
                assert!(view.composer.attachments().is_empty());
                assert!(
                    locked(&view.store)
                        .unwrap()
                        .composer_draft(view.summary.id)
                        .unwrap()
                        .is_none(),
                    "attachment-only follow-up send must clear the saved SQLite composer draft"
                );
            })
            .unwrap();
        let _ = std::fs::remove_file(&file);
    }
}
