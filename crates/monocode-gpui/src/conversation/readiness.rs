//! Every reason a conversation is not idle. Each action names the reasons
//! that block it, so a new piece of state is described once, here.
use super::*;

macro_rules! blockers {
    ($($(#[$doc:meta])* $name:ident,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum Blocker {
            $($(#[$doc])* $name,)*
        }
        impl Blocker {
            pub(super) const ALL: &[Blocker] = &[$(Blocker::$name,)*];
        }
    };
}
blockers! {
    /// Never loaded, or its transcript payload was released.
    HistoryUnloaded,
    Loading,
    Busy,
    Stopping,
    EditingLastTurn,
    /// A /btw sheet is open or answering.
    SideQuestion,
    /// The status line holds something other than "Ready".
    Status,
    Mono,
    Remote,
    AccountSwitch,
    PreparingWorktree,
    WorktreeRemoved,
    /// An orchestration is being planned or is running.
    Orchestrating,
    OrchestrationPlan,
    UsageLimit,
    /// Actions wait for the history to come back.
    DeferredActions,
    /// A Mono prompt waits for the history to come back.
    ExternalPrompt,
    /// The provider still listens for decisions.
    Controls,
    /// An approval or a question waits for the user.
    NeedsInput,
    Attaching,
    Attachments,
    ComposerText,
    Composing,
    QueueUnsaved,
    QueuedMessages,
    SavedDraft,
    QueueEdit,
    QueueSending,
    QueueRequested,
    PendingSearch,
    ResponseMenu,
}

impl Conversation {
    pub(super) fn holds(&self, blocker: Blocker, cx: &gpui::App) -> bool {
        match blocker {
            Blocker::HistoryUnloaded => !self.history_loaded(),
            Blocker::Loading => self.loading,
            Blocker::Busy => self.busy,
            Blocker::Stopping => self.stopping,
            Blocker::EditingLastTurn => self.editing_last_turn.pending(),
            Blocker::SideQuestion => self
                .btw
                .as_ref()
                .is_some_and(|sheet| sheet.read(cx).is_open() || sheet.read(cx).is_running()),
            Blocker::Status => self.status != "Ready",
            Blocker::Mono => self.settings.mono.is_some(),
            Blocker::Remote => self.is_remote(),
            Blocker::AccountSwitch => self.account_switching,
            Blocker::PreparingWorktree => self.preparing_worktree,
            Blocker::WorktreeRemoved => self.settings.worktree_removed,
            Blocker::Orchestrating => {
                self.planning_orchestration || self.orchestration_progress.is_some()
            }
            Blocker::OrchestrationPlan => self.orchestration_plan.is_some(),
            Blocker::UsageLimit => self.settings.usage_limit.is_some(),
            Blocker::DeferredActions => !self.history_actions.is_empty(),
            Blocker::ExternalPrompt => self.mono_external_pending(),
            Blocker::Controls => self.controls.is_some(),
            Blocker::NeedsInput => self.needs_approval(),
            Blocker::Attaching => self.attachments.reading,
            Blocker::Attachments => !self.attachments.is_empty(),
            Blocker::ComposerText => !self.input.read(cx).text().is_empty(),
            Blocker::Composing => self.input.read(cx).is_composing(),
            Blocker::QueueUnsaved => self.follow_ups.state.revision != self.follow_ups.persisted,
            Blocker::QueuedMessages => !self.follow_ups.state.messages.is_empty(),
            Blocker::SavedDraft => self.follow_ups.state.draft.is_some(),
            Blocker::QueueEdit => self.follow_ups.edit.is_some(),
            Blocker::QueueSending => self.follow_ups.sending.is_some(),
            Blocker::QueueRequested => self.follow_ups.requested.is_some(),
            Blocker::PendingSearch => self.pending_search.is_some(),
            Blocker::ResponseMenu => {
                self.response_request.is_some() || self.response_menu.is_some()
            }
        }
    }
    pub(super) fn blocked_by(&self, blockers: &[Blocker], cx: &gpui::App) -> bool {
        blockers.iter().any(|blocker| self.holds(*blocker, cx))
    }
}
