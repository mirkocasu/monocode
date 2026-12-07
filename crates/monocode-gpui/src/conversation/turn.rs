use super::history::HistoryAction;
use crate::input;
use crate::questions::{Overlay, QuestionCard};
use gpui::{App, Context, Entity, Subscription};
use monocode_core::{
    agent::{Approval, Control, TurnReceipts, TurnRequest},
    orchestration::Plan,
};
use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
};

/// The status line of a conversation with nothing to report.
pub(super) const READY: &str = "Ready";
pub(super) const WAITING_FOR_APPROVAL: &str = "Waiting for approval";
pub(super) const WAITING_FOR_ANSWER: &str = "Waiting for your answer";

/// What the reducer needs to know about the turn an update came from.
pub(super) struct Run {
    pub(super) generation: u64,
    pub(super) source_provider: String,
    pub(super) source_account: String,
    pub(super) worktree_message: String,
    pub(super) model_id: Option<String>,
}

/// How a prompt is sent: the request the turn is built from, and a one-shot
/// mode that holds for this turn only.
#[derive(Default)]
pub(super) struct Launch {
    pub(super) request: TurnRequest,
    pub(super) mode: Option<Option<input::Command>>,
    /// The turn is a queued message's own: files in the composer stay there.
    pub(super) own_attachments: bool,
    /// Skip cache-lapsed auto-compaction (used for automatic continuations).
    pub(super) skip_cache_compaction: bool,
}

impl Launch {
    /// A queued follow-up can stand in for this launch: it carries the text,
    /// mode and files, and nothing else of the request.
    pub(super) fn is_queueable(&self) -> bool {
        let request = &self.request;
        request.remote_action.is_none()
            && request.prepared_prompt.is_none()
            && request.action.is_none()
            && request.mono_message_id.is_none()
            && request.mono_sent_at.is_none()
            && !request.internal_message
            && !request.restart_continuation
    }
    pub(super) fn remote(action: serde_json::Value) -> Self {
        Self {
            request: TurnRequest {
                remote_action: Some(action),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Launched {
    Started,
    /// Held back until the conversation can take it; it will still run.
    Deferred,
    /// Dropped, with the reason in the status.
    Refused,
}

pub(super) struct State {
    /// The running turn's policy, independent of the next composer's mode.
    app_read_only: bool,
    planning_orchestration: bool,
    orchestration_plan: Option<Plan>,
    orchestration_error: Option<String>,
    orchestration_progress: Option<String>,
    /// The status line, and also a state: `READY` lets the history unload, and
    /// `auth_notice` reads the sign-in phrases a provider puts in it. Rewording
    /// a status therefore changes behaviour.
    status: String,
    loaded: bool,
    history_unloaded: bool,
    history_actions: VecDeque<HistoryAction>,
    pending_search: Option<(usize, String)>,
    loading: bool,
    busy: bool,
    /// The last turn succeeded but waits for a later save; see `runtime::Update`.
    reply_kept_unsaved: bool,
    /// The UI is idle; serialize the next launch behind the worker's last save.
    stopping: bool,
    notification_cancelled: bool,
    /// What the saved turns record; kept apart from the settings they once rode in.
    receipts: TurnReceipts,
    /// The mono or queued message the running turn was started for.
    delivering: Option<String>,
    submission_generation: u64,
    approvals: VecDeque<Approval>,
    questions: VecDeque<(Entity<QuestionCard>, Vec<Subscription>)>,
    question_overlay: Overlay,
    controls: Option<Sender<Control>>,
    preparing_worktree: bool,
    cancel: Arc<AtomicBool>,
    title_cancel: Option<Arc<AtomicBool>>,
    worktree_name_cancel: Option<Arc<AtomicBool>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            app_read_only: false,
            planning_orchestration: false,
            orchestration_plan: None,
            orchestration_error: None,
            orchestration_progress: None,
            status: "Loading conversation…".into(),
            loaded: false,
            history_unloaded: false,
            history_actions: VecDeque::new(),
            pending_search: None,
            loading: false,
            busy: false,
            reply_kept_unsaved: false,
            stopping: false,
            notification_cancelled: false,
            receipts: TurnReceipts::default(),
            delivering: None,
            submission_generation: 0,
            approvals: VecDeque::new(),
            questions: VecDeque::new(),
            question_overlay: Overlay::default(),
            controls: None,
            preparing_worktree: false,
            cancel: Arc::new(AtomicBool::new(false)),
            title_cancel: None,
            worktree_name_cancel: None,
        }
    }
}

impl State {
    pub(super) fn busy(&self) -> bool {
        self.busy
    }
    pub(super) fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }
    pub(super) fn reply_kept_unsaved(&self) -> bool {
        self.reply_kept_unsaved
    }
    pub(super) fn set_reply_kept_unsaved(&mut self, kept: bool) {
        self.reply_kept_unsaved = kept;
    }
    pub(super) fn stopping(&self) -> bool {
        self.stopping
    }
    pub(super) fn set_stopping(&mut self, stopping: bool) {
        self.stopping = stopping;
    }
    pub(super) fn responding(&self) -> bool {
        self.busy && !self.stopping
    }
    pub(super) fn status(&self) -> &str {
        &self.status
    }
    pub(super) fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }
    pub(super) fn is_ready(&self) -> bool {
        self.status == READY
    }
    pub(super) fn app_read_only(&self) -> bool {
        self.app_read_only
    }
    pub(super) fn set_app_read_only(&mut self, read_only: bool) {
        self.app_read_only = read_only;
    }
    pub(super) fn loaded(&self) -> bool {
        self.loaded
    }
    pub(super) fn set_loaded(&mut self, loaded: bool) {
        self.loaded = loaded;
    }
    pub(super) fn loading(&self) -> bool {
        self.loading
    }
    pub(super) fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }
    pub(super) fn history_unloaded(&self) -> bool {
        self.history_unloaded
    }
    pub(super) fn set_history_unloaded(&mut self, unloaded: bool) {
        self.history_unloaded = unloaded;
    }
    pub(super) fn history_loaded(&self) -> bool {
        self.loaded && !self.history_unloaded
    }
    pub(super) fn history_ready(&self) -> bool {
        self.loaded && !self.history_unloaded && !self.loading
    }
    pub(super) fn push_history_action(&mut self, action: HistoryAction) {
        self.history_actions.push_back(action);
    }
    pub(super) fn pop_history_action(&mut self) -> Option<HistoryAction> {
        self.history_actions.pop_front()
    }
    pub(super) fn has_history_actions(&self) -> bool {
        !self.history_actions.is_empty()
    }
    pub(super) fn set_pending_search(&mut self, search: (usize, String)) {
        self.pending_search = Some(search);
    }
    pub(super) fn take_pending_search(&mut self) -> Option<(usize, String)> {
        self.pending_search.take()
    }
    pub(super) fn has_pending_search(&self) -> bool {
        self.pending_search.is_some()
    }
    pub(super) fn notification_cancelled(&self) -> bool {
        self.notification_cancelled
    }
    pub(super) fn receipts(&self) -> &TurnReceipts {
        &self.receipts
    }
    pub(super) fn set_receipts(&mut self, receipts: TurnReceipts) {
        self.receipts = receipts;
    }
    pub(super) fn retain_receipts(&mut self, mut keep: impl FnMut(usize) -> bool) {
        self.receipts.retain(|&row, _| keep(row));
    }
    pub(super) fn delivering(&self) -> Option<&str> {
        self.delivering.as_deref()
    }
    pub(super) fn set_delivering(&mut self, id: Option<String>) {
        self.delivering = id;
    }
    pub(super) fn submission_generation(&self) -> u64 {
        self.submission_generation
    }
    pub(super) fn bump_submission_generation(&mut self) -> u64 {
        self.submission_generation = self.submission_generation.wrapping_add(1);
        self.submission_generation
    }
    pub(super) fn preparing_worktree(&self) -> bool {
        self.preparing_worktree
    }
    pub(super) fn set_preparing_worktree(&mut self, preparing: bool) {
        self.preparing_worktree = preparing;
    }
    pub(super) fn planning_orchestration(&self) -> bool {
        self.planning_orchestration
    }
    pub(super) fn set_planning_orchestration(&mut self, planning: bool) {
        self.planning_orchestration = planning;
    }
    pub(super) fn orchestration_plan(&self) -> Option<&Plan> {
        self.orchestration_plan.as_ref()
    }
    pub(super) fn set_orchestration_plan(&mut self, plan: Option<Plan>) {
        self.orchestration_plan = plan;
    }
    pub(super) fn orchestration_error(&self) -> Option<&str> {
        self.orchestration_error.as_deref()
    }
    pub(super) fn set_orchestration_error(&mut self, error: Option<String>) {
        self.orchestration_error = error;
    }
    pub(super) fn orchestration_progress(&self) -> Option<&str> {
        self.orchestration_progress.as_deref()
    }
    pub(super) fn set_orchestration_progress(&mut self, progress: Option<String>) {
        self.orchestration_progress = progress;
    }
    pub(super) fn has_approvals(&self) -> bool {
        !self.approvals.is_empty()
    }
    pub(super) fn approvals(&self) -> &VecDeque<Approval> {
        &self.approvals
    }
    pub(super) fn front_approval(&self) -> Option<&Approval> {
        self.approvals.front()
    }
    #[cfg(test)]
    pub(super) fn front_approval_mut(&mut self) -> Option<&mut Approval> {
        self.approvals.front_mut()
    }
    pub(super) fn upsert_approval(&mut self, approval: Approval) {
        if let Some(current) = self.approvals.iter_mut().find(|a| a.id == approval.id) {
            *current = approval;
        } else {
            self.approvals.push_back(approval);
        }
    }
    #[cfg(test)]
    pub(super) fn extend_approvals(&mut self, approvals: impl IntoIterator<Item = Approval>) {
        self.approvals.extend(approvals);
    }
    #[cfg(test)]
    pub(super) fn push_approval(&mut self, approval: Approval) {
        self.approvals.push_back(approval);
    }
    pub(super) fn retain_approvals(&mut self, mut keep: impl FnMut(&Approval) -> bool) {
        self.approvals.retain(|approval| keep(approval));
    }
    pub(super) fn remove_approval(&mut self, index: usize) -> Option<Approval> {
        self.approvals.remove(index)
    }
    pub(super) fn clear_approvals(&mut self) {
        self.approvals.clear();
    }
    pub(super) fn has_questions(&self) -> bool {
        !self.questions.is_empty()
    }
    pub(super) fn questions(&self) -> &VecDeque<(Entity<QuestionCard>, Vec<Subscription>)> {
        &self.questions
    }
    pub(super) fn front_question(&self) -> Option<&Entity<QuestionCard>> {
        self.questions.front().map(|(card, _)| card)
    }
    pub(super) fn push_question(&mut self, card: Entity<QuestionCard>, subs: Vec<Subscription>) {
        self.questions.push_back((card, subs));
    }
    pub(super) fn pop_question(&mut self) -> Option<Entity<QuestionCard>> {
        self.questions.pop_front().map(|(card, _)| card)
    }
    pub(super) fn clear_questions(&mut self) {
        self.questions.clear();
    }
    pub(super) fn dismiss_questions(
        &mut self,
        gone: impl Fn(&Entity<QuestionCard>, &App) -> bool,
        cx: &mut Context<super::Conversation>,
    ) {
        if let Some((front, _)) = self.questions.front()
            && gone(front, cx)
        {
            self.question_overlay.release(front.clone(), cx);
        }
        self.questions.retain(|(card, _)| !gone(card, cx));
    }
    #[cfg(test)]
    pub(super) fn question_overlay(&self) -> &Overlay {
        &self.question_overlay
    }
    pub(super) fn overlay_front(&mut self) -> (&mut Overlay, Option<&Entity<QuestionCard>>) {
        (
            &mut self.question_overlay,
            self.questions.front().map(|(card, _)| card),
        )
    }
    pub(super) fn release_question_overlay(
        &mut self,
        card: Entity<QuestionCard>,
        cx: &mut Context<super::Conversation>,
    ) {
        self.question_overlay.release(card, cx);
    }
    pub(super) fn has_controls(&self) -> bool {
        self.controls.is_some()
    }
    pub(super) fn controls(&self) -> Option<&Sender<Control>> {
        self.controls.as_ref()
    }
    pub(super) fn set_controls(&mut self, controls: Sender<Control>) {
        self.controls = Some(controls);
    }
    #[cfg(test)]
    pub(super) fn cancel(&self) -> &Arc<AtomicBool> {
        &self.cancel
    }
    pub(super) fn reset_cancel(&mut self) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        cancel
    }
    pub(super) fn cancel_active(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    pub(super) fn set_title_cancel(&mut self, cancel: Arc<AtomicBool>) {
        self.title_cancel = Some(cancel);
    }
    pub(super) fn cancel_title(&mut self) {
        if let Some(cancel) = self.title_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
    pub(super) fn has_worktree_name_cancel(&self) -> bool {
        self.worktree_name_cancel.is_some()
    }
    pub(super) fn set_worktree_name_cancel(&mut self, cancel: Arc<AtomicBool>) {
        self.worktree_name_cancel = Some(cancel);
    }
    pub(super) fn clear_worktree_name_cancel(&mut self) {
        self.worktree_name_cancel = None;
    }
    pub(super) fn cancel_worktree_name(&mut self) {
        if let Some(cancel) = self.worktree_name_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
    pub(super) fn begin(&mut self) {
        self.submission_generation = self.submission_generation.wrapping_add(1);
        self.busy = true;
        self.stopping = false;
        self.notification_cancelled = false;
    }
    pub(super) fn stop_state(&mut self) {
        self.stopping = true;
        self.busy = false;
        self.notification_cancelled = true;
        self.cancel.store(true, Ordering::Relaxed);
        self.approvals.clear();
        self.controls = None;
        self.status = READY.into();
    }
    pub(super) fn finish_turn(&mut self) {
        self.busy = false;
        self.delivering = None;
        self.stopping = false;
        self.preparing_worktree = false;
        self.approvals.clear();
        self.controls = None;
    }
    #[cfg(test)]
    pub(super) fn history_actions_len_for_test(&self) -> usize {
        self.history_actions.len()
    }
    #[cfg(test)]
    pub(super) fn clear_history_actions_for_test(&mut self) {
        self.history_actions.clear();
    }
}
