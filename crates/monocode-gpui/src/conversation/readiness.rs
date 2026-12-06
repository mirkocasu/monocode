//! Every reason a conversation is not idle. Each action names the reasons
//! that block it, so a new piece of state is described once, here.
use super::Conversation;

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
    /// A remote host snapshot refresh is in flight.
    RemoteRefreshing,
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
            Blocker::Loading => self.turn.loading(),
            Blocker::Busy => self.turn.busy(),
            Blocker::Stopping => self.turn.stopping(),
            Blocker::EditingLastTurn => self.editing_last_turn.pending(),
            Blocker::SideQuestion => self.btw.is_active(cx),
            Blocker::Status => !self.is_ready(),
            Blocker::Mono => self.mono.is_active(),
            Blocker::Remote => self.is_remote(),
            Blocker::RemoteRefreshing => self.remote_state.refreshing(),
            Blocker::AccountSwitch => self.accounts.is_switching(),
            Blocker::PreparingWorktree => self.turn.preparing_worktree(),
            Blocker::WorktreeRemoved => self.settings.worktree_removed,
            Blocker::Orchestrating => {
                self.turn.planning_orchestration() || self.turn.orchestration_progress().is_some()
            }
            Blocker::OrchestrationPlan => self.turn.orchestration_plan().is_some(),
            Blocker::UsageLimit => self.settings.usage_limit.is_some(),
            Blocker::DeferredActions => self.turn.has_history_actions(),
            Blocker::ExternalPrompt => self.mono_external_pending(),
            Blocker::Controls => self.turn.has_controls(),
            Blocker::NeedsInput => self.needs_approval(),
            Blocker::Attaching => self.composer.attachments().reading,
            Blocker::Attachments => !self.composer.attachments().is_empty(),
            Blocker::ComposerText => !self.composer.input().read(cx).text().is_empty(),
            Blocker::Composing => self.composer.input().read(cx).is_composing(),
            Blocker::QueueUnsaved => self.follow_ups.unsaved(),
            Blocker::QueuedMessages => !self.follow_ups.is_empty(),
            Blocker::SavedDraft => self.follow_ups.has_draft(),
            Blocker::QueueEdit => self.follow_ups.has_edit(),
            Blocker::QueueSending => self.follow_ups.has_sending(),
            Blocker::QueueRequested => self.follow_ups.has_requested(),
            Blocker::PendingSearch => self.turn.has_pending_search(),
            Blocker::ResponseMenu => self.response_menu.is_active(),
        }
    }
    pub(super) fn blocked_by(&self, blockers: &[Blocker], cx: &gpui::App) -> bool {
        blockers.iter().any(|blocker| self.holds(*blocker, cx))
    }
}
