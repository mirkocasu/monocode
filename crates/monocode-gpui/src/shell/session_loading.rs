//! Keep the history index independent of the much larger interactive chat state.
use super::Shell;
use crate::conversation::Conversation;
use gpui::{App, Context, Entity, Subscription};
use monocode_core::{provider::Kind, store::Session};
use std::collections::{HashMap, HashSet};

pub(super) struct Metadata<'a> {
    pub summary: &'a Session,
    pub busy: bool,
    pub live: Option<&'a Conversation>,
    draft: bool,
    /// Unsent composer text, saved or live.
    composer_draft: bool,
    open: bool,
    remote_waiting: bool,
    usage_limit: Option<&'a monocode_core::usage::Limit>,
}
impl Metadata<'_> {
    pub(super) fn usage_limit(&self) -> Option<&monocode_core::usage::Limit> {
        self.usage_limit
    }
    pub(super) fn display_title(&self) -> String {
        monocode_core::session_title::display_title(&self.summary.title, &self.summary.provider)
            .replace('\n', " ")
    }
    pub(super) fn needs_approval(&self) -> bool {
        self.live.is_some_and(Conversation::needs_approval) || self.remote_waiting
    }
    pub(super) fn responding(&self) -> bool {
        self.live.is_some_and(Conversation::responding)
    }
    pub(super) fn has_saved_draft(&self) -> bool {
        self.live.map_or(self.draft, Conversation::has_saved_draft)
    }
    pub(super) fn has_composer_draft(&self) -> bool {
        self.composer_draft
    }
    /// The sidebar's Draft mark: a saved draft, or text left in the composer
    /// of a thread other than the open one.
    pub(super) fn shows_draft(&self) -> bool {
        self.has_saved_draft() || (self.composer_draft && !self.open)
    }
    /// The phone's Draft mark. The thread open here isn't open there, so its
    /// composer text counts.
    pub(super) fn has_any_draft(&self) -> bool {
        self.has_saved_draft() || self.composer_draft
    }
}

pub(super) struct SessionMarks {
    pub(super) sidebar: Entity<crate::session_mark::SessionMark>,
    pub(super) tab: Entity<crate::session_mark::SessionMark>,
}

pub(super) struct SessionEntry {
    pub(super) summary: Session,
    pub(super) view: Option<Entity<Conversation>>,
    subscriptions: Vec<Subscription>,
    pub(super) marks: Option<SessionMarks>,
    pub(super) draft: bool,
    pub(super) composer_draft: bool,
    pub(super) usage_limit: Option<monocode_core::usage::Limit>,
    pub(super) busy: bool,
    pub(super) unseen_finished: bool,
    pub(super) remote_mark: Option<(bool, bool)>,
    pub(super) worktree: Option<Option<String>>,
    pub(super) details: Option<monocode_core::store::MobileSessionMetadata>,
    pub(super) sidebar_hidden: bool,
    pub(super) history_recency: u64,
    pub(super) orchestration: Option<super::orchestration::Run>,
    pub(super) orchestration_summary: Option<monocode_core::orchestration::Summary>,
    pub(super) started_by: Option<i64>,
}

impl SessionEntry {
    fn new(summary: Session) -> Self {
        Self {
            summary,
            view: None,
            subscriptions: Vec::new(),
            marks: None,
            draft: false,
            composer_draft: false,
            usage_limit: None,
            busy: false,
            unseen_finished: false,
            remote_mark: None,
            worktree: None,
            details: None,
            sidebar_hidden: false,
            history_recency: 0,
            orchestration: None,
            orchestration_summary: None,
            started_by: None,
        }
    }
}

/// Single registry for per-session state, live conversation handles and their
/// subscriptions. Dropping a session here releases all of them together.
#[derive(Default)]
pub(super) struct SessionRegistry {
    entries: HashMap<i64, SessionEntry>,
    live_ids: HashSet<i64>,
    pending_drafts: HashSet<i64>,
    /// Threads with unsent composer text saved at startup, until they load.
    pending_composer_drafts: HashSet<i64>,
    pending_usage_limits: HashMap<i64, monocode_core::usage::Limit>,
    pending_sidebar_hidden: HashSet<i64>,
    pending_worktrees: HashMap<i64, Option<String>>,
    pending_details: HashMap<i64, monocode_core::store::MobileSessionMetadata>,
    pending_orchestration_summaries: HashMap<i64, monocode_core::orchestration::Summary>,
    pending_started_by: HashMap<i64, i64>,
    pub(super) unechoed: super::remote_sessions::UnechoedEdits,
}

impl SessionRegistry {
    pub(super) fn from_metadata(
        metadata: monocode_core::store::SessionSidebarMetadata,
    ) -> (
        Self,
        HashMap<String, monocode_core::session_groups::Groups>,
        Vec<monocode_core::store::Reminder>,
    ) {
        let registry = Self {
            entries: HashMap::new(),
            live_ids: HashSet::new(),
            pending_drafts: metadata.drafts,
            pending_composer_drafts: metadata.composer_drafts,
            pending_usage_limits: metadata.usage_limits,
            pending_sidebar_hidden: metadata.sidebar_hidden,
            pending_worktrees: metadata.worktrees,
            pending_details: metadata.details,
            pending_orchestration_summaries: metadata.orchestrations,
            pending_started_by: metadata.started_by,
            unechoed: Default::default(),
        };
        (registry, metadata.groups, metadata.reminders)
    }

    pub(super) fn register_summary(&mut self, summary: Session) {
        let id = summary.id;
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.summary = summary;
            return;
        }
        let mut entry = SessionEntry::new(summary);
        if self.pending_drafts.remove(&id) {
            entry.draft = true;
        }
        if self.pending_composer_drafts.remove(&id) {
            entry.composer_draft = true;
        }
        if let Some(limit) = self.pending_usage_limits.remove(&id) {
            entry.usage_limit = Some(limit);
        }
        if self.pending_sidebar_hidden.remove(&id) {
            entry.sidebar_hidden = true;
        }
        if let Some(worktree) = self.pending_worktrees.remove(&id) {
            entry.worktree = Some(worktree);
        }
        if let Some(details) = self.pending_details.remove(&id) {
            entry.details = Some(details);
        }
        if let Some(summary) = self.pending_orchestration_summaries.remove(&id) {
            entry.orchestration_summary = Some(summary);
        }
        if let Some(parent) = self.pending_started_by.remove(&id) {
            entry.started_by = Some(parent);
        }
        self.entries.insert(id, entry);
    }

    pub(super) fn wire_view(
        &mut self,
        id: i64,
        view: Entity<Conversation>,
        marks: SessionMarks,
        subscriptions: Vec<Subscription>,
    ) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        entry.view = Some(view);
        entry.marks = Some(marks);
        entry.subscriptions = subscriptions;
        self.live_ids.insert(id);
    }

    pub(super) fn evict_view(&mut self, id: i64, cx: &App) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        let Some(view) = entry.view.take() else {
            return false;
        };
        {
            let chat = view.read(cx);
            entry.summary = chat.summary().clone();
            entry.draft = chat.has_saved_draft();
            entry.composer_draft = chat.composer_has_draft();
            entry.usage_limit = chat.settings().usage_limit.clone();
            entry.worktree = Some(chat.settings().worktree_cwd.clone());
            // The sidebar row falls back to these once the live view is gone.
            if let Some((_, branch)) = chat.sidebar_details() {
                let details = entry.details.get_or_insert_with(Default::default);
                details.model = chat.mobile_model().map(str::to_owned);
                details.branch = branch;
            }
        }
        entry.subscriptions.clear();
        entry.marks = None;
        self.live_ids.remove(&id);
        true
    }

    pub(super) fn forget(&mut self, id: i64) {
        self.entries.remove(&id);
        self.live_ids.remove(&id);
        self.pending_drafts.remove(&id);
        self.pending_composer_drafts.remove(&id);
        self.pending_usage_limits.remove(&id);
        self.pending_sidebar_hidden.remove(&id);
        self.pending_worktrees.remove(&id);
        self.pending_details.remove(&id);
        self.pending_orchestration_summaries.remove(&id);
        self.pending_started_by.remove(&id);
        self.unechoed.forget(id);
        for entry in self.entries.values_mut() {
            if entry.started_by == Some(id) {
                entry.started_by = None;
            }
        }
        self.pending_started_by.retain(|_, parent| *parent != id);
    }

    pub(super) fn contains(&self, id: i64) -> bool {
        self.entries.contains_key(&id)
    }

    pub(super) fn is_live(&self, id: i64) -> bool {
        self.live_ids.contains(&id)
    }

    #[cfg(test)]
    pub(super) fn live_count(&self) -> usize {
        self.live_ids.len()
    }

    #[cfg(test)]
    pub(super) fn summary_count(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn view(&self, id: i64) -> Option<&Entity<Conversation>> {
        self.entries.get(&id).and_then(|entry| entry.view.as_ref())
    }

    pub(super) fn live_views(&self) -> impl Iterator<Item = (i64, &Entity<Conversation>)> {
        self.live_ids.iter().filter_map(|&id| {
            self.entries
                .get(&id)
                .and_then(|entry| entry.view.as_ref().map(|view| (id, view)))
        })
    }

    pub(super) fn summary(&self, id: i64) -> Option<&Session> {
        self.entries.get(&id).map(|entry| &entry.summary)
    }

    pub(super) fn summary_mut(&mut self, id: i64) -> Option<&mut Session> {
        self.entries.get_mut(&id).map(|entry| &mut entry.summary)
    }

    pub(super) fn summaries(&self) -> impl Iterator<Item = (i64, &Session)> {
        self.entries.iter().map(|(&id, entry)| (id, &entry.summary))
    }

    pub(super) fn summary_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.entries.keys().copied()
    }

    pub(super) fn marks(&self, id: i64) -> Option<&SessionMarks> {
        self.entries.get(&id).and_then(|entry| entry.marks.as_ref())
    }

    pub(super) fn sidebar_mark(
        &self,
        id: i64,
    ) -> Option<&Entity<crate::session_mark::SessionMark>> {
        self.marks(id).map(|marks| &marks.sidebar)
    }

    pub(super) fn tab_mark(&self, id: i64) -> Option<&Entity<crate::session_mark::SessionMark>> {
        self.marks(id).map(|marks| &marks.tab)
    }

    pub(super) fn is_draft(&self, id: i64) -> bool {
        self.entries
            .get(&id)
            .map_or_else(|| self.pending_drafts.contains(&id), |entry| entry.draft)
    }

    pub(super) fn set_draft(&mut self, id: i64, draft: bool) -> bool {
        if let Some(entry) = self.entries.get_mut(&id) {
            let changed = entry.draft != draft;
            entry.draft = draft;
            changed
        } else if draft {
            self.pending_drafts.insert(id)
        } else {
            self.pending_drafts.remove(&id)
        }
    }

    pub(super) fn has_composer_draft(&self, id: i64) -> bool {
        self.entries.get(&id).map_or_else(
            || self.pending_composer_drafts.contains(&id),
            |entry| entry.composer_draft,
        )
    }

    pub(super) fn set_composer_draft(&mut self, id: i64, draft: bool) -> bool {
        if let Some(entry) = self.entries.get_mut(&id) {
            let changed = entry.composer_draft != draft;
            entry.composer_draft = draft;
            changed
        } else if draft {
            self.pending_composer_drafts.insert(id)
        } else {
            self.pending_composer_drafts.remove(&id)
        }
    }

    pub(super) fn usage_limit(&self, id: i64) -> Option<&monocode_core::usage::Limit> {
        self.entries
            .get(&id)
            .and_then(|entry| entry.usage_limit.as_ref())
            .or_else(|| self.pending_usage_limits.get(&id))
    }

    pub(super) fn set_usage_limit(&mut self, id: i64, limit: Option<monocode_core::usage::Limit>) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.usage_limit = limit;
        } else if let Some(limit) = limit {
            self.pending_usage_limits.insert(id, limit);
        } else {
            self.pending_usage_limits.remove(&id);
        }
    }

    pub(super) fn armed_usage_limit_ids(&self) -> Vec<i64> {
        self.entries
            .iter()
            .filter_map(|(&id, entry)| {
                entry
                    .usage_limit
                    .as_ref()
                    .is_some_and(|limit| limit.resume_at_reset)
                    .then_some(id)
            })
            .collect()
    }

    pub(super) fn set_busy(&mut self, id: i64, busy: bool) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        let prev = entry.busy;
        entry.busy = busy;
        prev
    }

    pub(super) fn is_unseen_finished(&self, id: i64) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| entry.unseen_finished)
    }

    pub(super) fn set_unseen_finished(&mut self, id: i64, unseen: bool) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.unseen_finished = unseen;
        }
    }

    pub(super) fn set_remote_mark(&mut self, id: i64, mark: (bool, bool)) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        let changed = entry.remote_mark != Some(mark);
        entry.remote_mark = Some(mark);
        changed
    }

    pub(super) fn clear_remote_mark(&mut self, id: i64) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.remote_mark = None;
        }
    }

    pub(super) fn remote_busy_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.entries
            .iter()
            .filter_map(|(&id, entry)| entry.remote_mark.is_some_and(|state| state.0).then_some(id))
    }

    pub(super) fn worktree(&self, id: i64) -> Option<Option<&str>> {
        self.entries
            .get(&id)
            .and_then(|entry| entry.worktree.as_ref().map(|w| w.as_deref()))
            .or_else(|| self.pending_worktrees.get(&id).map(|w| w.as_deref()))
    }

    pub(super) fn set_worktree(&mut self, id: i64, worktree: Option<String>) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.worktree = Some(worktree);
        } else {
            self.pending_worktrees.insert(id, worktree);
        }
    }

    pub(super) fn details(&self, id: i64) -> Option<&monocode_core::store::MobileSessionMetadata> {
        self.entries
            .get(&id)
            .and_then(|entry| entry.details.as_ref())
            .or_else(|| self.pending_details.get(&id))
    }

    #[cfg(test)]
    pub(super) fn set_details(
        &mut self,
        id: i64,
        details: monocode_core::store::MobileSessionMetadata,
    ) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.details = Some(details);
        } else {
            self.pending_details.insert(id, details);
        }
    }

    pub(super) fn is_sidebar_hidden(&self, id: i64) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| entry.sidebar_hidden)
            || self.pending_sidebar_hidden.contains(&id)
    }

    pub(super) fn set_sidebar_hidden(&mut self, id: i64, hidden: bool) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.sidebar_hidden = hidden;
        } else if hidden {
            self.pending_sidebar_hidden.insert(id);
        } else {
            self.pending_sidebar_hidden.remove(&id);
        }
    }

    pub(super) fn recency(&self, id: i64) -> u64 {
        self.entries
            .get(&id)
            .map_or(0, |entry| entry.history_recency)
    }

    pub(super) fn mark_recency(&mut self, id: i64, tick: u64) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.history_recency = tick;
        }
    }

    pub(super) fn orchestration(&self, id: i64) -> Option<&super::orchestration::Run> {
        self.entries
            .get(&id)
            .and_then(|entry| entry.orchestration.as_ref())
    }

    pub(super) fn orchestration_mut(&mut self, id: i64) -> Option<&mut super::orchestration::Run> {
        self.entries
            .get_mut(&id)
            .and_then(|entry| entry.orchestration.as_mut())
    }

    pub(super) fn insert_orchestration(&mut self, id: i64, run: super::orchestration::Run) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.orchestration = Some(run);
        }
    }

    pub(super) fn remove_orchestration(&mut self, id: i64) -> Option<super::orchestration::Run> {
        self.entries
            .get_mut(&id)
            .and_then(|entry| entry.orchestration.take())
    }

    pub(super) fn orchestration_leads_for(&self, id: i64) -> Vec<i64> {
        self.entries
            .iter()
            .filter_map(|(&lead, entry)| {
                let run = entry.orchestration.as_ref()?;
                (lead == id || run.has_worker(id)).then_some(lead)
            })
            .collect()
    }

    pub(super) fn orchestration_uses_cwd(&self, cwd: &str) -> bool {
        self.entries
            .values()
            .filter_map(|entry| entry.orchestration.as_ref())
            .any(|run| run.uses_cwd(cwd))
    }

    pub(super) fn is_live_orchestration_worker(&self, id: i64) -> bool {
        self.entries
            .values()
            .filter_map(|entry| entry.orchestration.as_ref())
            .any(|run| run.has_worker(id))
    }

    pub(super) fn orchestration_summary(
        &self,
        id: i64,
    ) -> Option<&monocode_core::orchestration::Summary> {
        self.entries
            .get(&id)
            .and_then(|entry| entry.orchestration_summary.as_ref())
            .or_else(|| self.pending_orchestration_summaries.get(&id))
    }

    pub(super) fn set_orchestration_summary(
        &mut self,
        id: i64,
        summary: monocode_core::orchestration::Summary,
    ) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.orchestration_summary = Some(summary);
        } else {
            self.pending_orchestration_summaries.insert(id, summary);
        }
    }

    pub(super) fn orchestration_summaries(
        &self,
    ) -> impl Iterator<Item = (i64, &monocode_core::orchestration::Summary)> {
        self.entries
            .iter()
            .filter_map(|(&id, entry)| entry.orchestration_summary.as_ref().map(|s| (id, s)))
            .chain(
                self.pending_orchestration_summaries
                    .iter()
                    .map(|(&id, s)| (id, s)),
            )
    }

    pub(super) fn is_orchestration_worker(&self, id: i64) -> bool {
        self.orchestration_summaries()
            .any(|(_, s)| s.tasks.iter().any(|t| t.session == Some(id)))
    }

    pub(super) fn started_by(&self, id: i64) -> Option<i64> {
        self.entries
            .get(&id)
            .and_then(|entry| entry.started_by)
            .or_else(|| self.pending_started_by.get(&id).copied())
    }

    pub(super) fn set_started_by(&mut self, id: i64, parent: i64) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.started_by = Some(parent);
        } else {
            self.pending_started_by.insert(id, parent);
        }
    }
}

#[cfg(test)]
impl std::ops::Index<&i64> for SessionRegistry {
    type Output = Entity<Conversation>;
    fn index(&self, id: &i64) -> &Self::Output {
        self.view(*id).expect("missing live session in test")
    }
}

impl Shell {
    pub(super) fn session_metadata<'a>(&'a self, id: i64, cx: &'a App) -> Option<Metadata<'a>> {
        let entry = self.sessions.entries.get(&id)?;
        let live = entry.view.as_ref().map(|view| view.read(cx));
        Some(Metadata {
            summary: live.map_or(&entry.summary, |v| v.summary()),
            busy: live.is_some_and(|v| v.is_busy())
                || entry.remote_mark.is_some_and(|state| state.0),
            usage_limit: live.map_or_else(
                || entry.usage_limit.as_ref(),
                |view| view.settings().usage_limit.as_ref(),
            ),
            live,
            draft: entry.draft,
            composer_draft: live.map_or(entry.composer_draft, Conversation::composer_has_draft),
            open: self.workspace.active == Some(id),
            remote_waiting: entry.remote_mark.is_some_and(|state| state.1),
        })
    }
    pub(super) fn restore_usage_continuations(&mut self, cx: &mut Context<Self>) {
        for id in self.sessions.armed_usage_limit_ids() {
            if let Some(view) = self.ensure_session(id, cx) {
                view.update(cx, |view, cx| {
                    view.defer_history_action(|view, cx| view.tick_usage(cx), cx);
                });
            }
        }
    }
    pub(super) fn is_blank_session(&self, id: i64, cx: &App) -> bool {
        self.session_metadata(id, cx).is_some_and(|s| {
            !s.summary.archived
                && !s.summary.has_messages
                && !s.busy
                && !s.has_any_draft()
                && s.live.is_none_or(|v| v.draft_is_empty(cx))
        }) && self.review_state(id, cx).is_none_or(|r| r.tabs.is_empty())
    }
    /// Opening and explicit previews materialize chats; enumerating or scrolling
    /// history only reads summaries. Restored background tabs stay metadata-only.
    pub(crate) fn ensure_session(
        &mut self,
        id: i64,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Conversation>> {
        if let Some(view) = self.sessions.view(id) {
            let view = view.clone();
            self.arm_mobile_watches_for_session(id, cx);
            return Some(view);
        }
        let summary = self.sessions.summary(id)?.clone();
        self.add_loaded(summary, cx);
        self.sessions.view(id).cloned()
    }
    pub(super) fn trim_session_histories(&mut self, shown: &HashSet<i64>, cx: &mut Context<Self>) {
        use crate::memory_policy::{
            INACTIVE_CONVERSATIONS, INACTIVE_HISTORIES, INACTIVE_HISTORY_BYTES,
        };
        let open: HashSet<i64> = self.workspace.iter_open_sessions().collect();
        let preview = self.session_preview.as_ref().map(|p| p.id);
        let mut evictable: Vec<(i64, u64, Entity<Conversation>)> = self
            .sessions
            .live_views()
            .filter_map(|(id, view)| {
                let chat = view.read(cx);
                let in_mono = self.monos.as_ref().is_some_and(|m| {
                    let m = m.read(cx);
                    m.is_mono_session(id)
                        || m.routed_session() == Some(id)
                        || m.notification_entity(id, cx).is_some()
                });
                let pinned_by_shell = open.contains(&id)
                    || shown.contains(&id)
                    || preview == Some(id)
                    || in_mono
                    || self.sessions.orchestration(id).is_some()
                    || self.sessions.is_live_orchestration_worker(id)
                    || self.deleting.contains(&id)
                    || self.archiving.contains(&id)
                    || self.automation_state.has_active_session(id)
                    || self.pending_review.as_ref().is_some_and(|(p, _)| *p == id)
                    || self.pending_folder.as_ref().is_some_and(|(p, _)| *p == id)
                    || self.folder_picker.as_ref().is_some_and(|p| p.session == id)
                    || self.renaming.as_ref().is_some_and(|r| {
                        r.target == super::session_groups::RenameTarget::Session(id)
                    });
                let idle = !chat.is_busy()
                    && !chat.needs_approval()
                    && !chat.responding()
                    && !chat.external_submission_pending(cx)
                    && chat.available_for_managed_run(cx)
                    && !chat.is_mono_or_orchestrating()
                    && chat.settings().usage_limit.is_none();
                (!pinned_by_shell && idle).then(|| (id, self.sessions.recency(id), view.clone()))
            })
            .collect();
        if evictable.len() > INACTIVE_CONVERSATIONS {
            evictable.sort_unstable_by_key(|&(id, recency, _)| (recency, id));
            let mut remaining = evictable.len();
            for (id, _, view) in evictable {
                if remaining <= INACTIVE_CONVERSATIONS {
                    break;
                }
                let ok = view.update(cx, |chat, cx| {
                    chat.flush_composer_draft(cx);
                    !chat.history_loaded() || chat.unload_history(cx)
                });
                if ok && self.sessions.evict_view(id, cx) {
                    self.invalidate_mobile_watch_saved(id);
                    remaining -= 1;
                }
            }
        }
        let mut inactive: Vec<_> = self
            .sessions
            .live_views()
            .filter_map(|(id, view)| {
                let chat = view.read(cx);
                (!shown.contains(&id)
                    && preview != Some(id)
                    && !chat.is_busy()
                    && chat.history_loaded())
                .then(|| (id, self.sessions.recency(id), chat.history_weight(cx)))
            })
            .collect();
        inactive.sort_unstable_by_key(|&(id, recency, _)| (recency, id));
        let mut count = inactive.len();
        let mut bytes = inactive.iter().map(|(_, _, weight)| *weight).sum::<usize>();
        for (id, _, weight) in inactive {
            if count <= INACTIVE_HISTORIES && bytes <= INACTIVE_HISTORY_BYTES {
                break;
            }
            let view = self.sessions.view(id).cloned();
            if view.is_some_and(|view| view.update(cx, |chat, cx| chat.unload_history(cx))) {
                self.invalidate_mobile_watch_saved(id);
                count -= 1;
                bytes = bytes.saturating_sub(weight);
            }
        }
    }
}

/// Preserve remembered source controls when they refer to the selected model.
/// A deliberate native model override starts with fresh model-specific controls.
pub(super) fn new_session_settings(
    source: Option<monocode_core::agent::Settings>,
    model: Option<String>,
) -> monocode_core::agent::Settings {
    let mut settings = source.unwrap_or_default();
    if let Some(model) = model {
        if settings
            .model
            .as_ref()
            .is_some_and(|source| source != &model)
        {
            settings.effort = None;
            settings.fast = false;
            settings.thinking = None;
            settings.service_tier = None;
            settings.model_settings.clear();
        }
        settings.model = Some(model);
    }
    settings
}

/// The effort picked among a caller's controls under any key. The common
/// `effort` key is taken out, since the session holds it; a provider's own
/// control stays with the other controls.
pub(super) fn chosen_effort(
    controls: &mut std::collections::HashMap<String, String>,
) -> Option<String> {
    let effort = monocode_core::agent::control::stored_effort(controls).map(str::to_owned);
    controls.remove("effort");
    effort
}

/// Starts the session at `effort`, replacing the level the defaults kept
/// under any effort key.
pub(super) fn start_effort(
    kind: Kind,
    settings: &mut monocode_core::agent::Settings,
    effort: Option<String>,
) {
    if let Some(effort) = effort {
        monocode_core::agent::control::replace_effort(kind, &mut settings.model_settings, &effort);
        settings.effort = Some(effort);
    }
}

#[derive(Default)]
pub(super) struct NewSessionOverrides {
    pub title: Option<String>,
    pub work_item: Option<monocode_core::session_groups::WorkItem>,
    pub automation_id: Option<String>,
    pub access: Option<monocode_core::agent::AccessMode>,
    pub account: Option<monocode_core::accounts::Profile>,
    pub effort: Option<Option<String>>,
    pub fast: Option<bool>,
    pub service_tier: Option<Option<String>>,
    pub thinking: Option<Option<bool>>,
    pub model_settings: Option<std::collections::HashMap<String, String>>,
    pub merge_model_settings: bool,
    pub new_worktree: bool,
    pub worktree_base: Option<String>,
    pub worktree_cwd: Option<String>,
    pub base_settings: Option<monocode_core::agent::Settings>,
    pub clear_modes: bool,
}

/// The user's defaults for a new session: provider, model, access, effort and
/// account. Read on the UI thread, applied with the store in the background.
pub(super) struct NewSessionDefaults {
    kind: Kind,
    model: Option<String>,
    account: monocode_core::accounts::Profile,
    access: monocode_core::agent::AccessMode,
    effort: Option<String>,
}

impl NewSessionDefaults {
    pub(super) fn read(choice: super::new_chat_choice::NewChatChoice, cwd: &str, cx: &App) -> Self {
        let super::new_chat_choice::NewChatChoice { kind, model } = choice;
        Self {
            kind,
            model,
            account: crate::accounts::get(cx)
                .map(|center| center.read(cx).selected(kind, cwd))
                .unwrap_or_default(),
            access: crate::pickers::default_access(cx),
            effort: crate::pickers::preferred_effort(kind.id(), cx),
        }
    }

    pub(super) fn create(
        self,
        store: &monocode_core::store::Store,
        cwd: &str,
        worktree_cwd: Option<String>,
    ) -> Result<(Session, monocode_core::agent::Settings), String> {
        self.create_with(
            store,
            cwd,
            NewSessionOverrides {
                worktree_cwd,
                ..Default::default()
            },
        )
    }

    /// Create the session and save its starting settings, applying any
    /// caller-specific overrides over the user's defaults.
    pub(super) fn create_with(
        self,
        store: &monocode_core::store::Store,
        cwd: &str,
        mut overrides: NewSessionOverrides,
    ) -> Result<(Session, monocode_core::agent::Settings), String> {
        let mut summary = store.create(self.kind.id(), cwd)?;
        if let Some(title) = overrides.title.take() {
            store.title(summary.id, &title)?;
            summary.title = title;
        }
        if let Some(automation_id) = overrides.automation_id.take() {
            store.set_automation_id(summary.id, &automation_id)?;
        }
        if let Some(item) = overrides.work_item.take() {
            store.set_work_item(summary.id, Some(&item))?;
            summary.work_item = Some(item);
        }
        let base_given = overrides.base_settings.is_some();
        let source = if base_given {
            None
        } else {
            store
                .desktop_preferences()
                .session_defaults(self.kind.id(), cwd)
        };
        let settings = self.starting_settings(source, overrides);
        if base_given
            || settings.model.is_some()
            || settings.effort.is_some()
            || !settings.model_settings.is_empty()
            || settings.fast
            || settings.service_tier.is_some()
            || settings.thinking.is_some()
            || settings.new_worktree
            || settings.worktree_base.is_some()
            || settings.worktree_cwd.is_some()
            || settings.account.id != monocode_core::accounts::DEFAULT
            || settings.access != Default::default()
            || settings.handoff.is_some()
            || settings.revision != 0
        {
            store.save_agent_settings(summary.id, &settings)?;
        }
        Ok((summary, settings))
    }

    /// The settings a new session starts with: the caller's own base, or the
    /// remembered `source` controls under the user's defaults and overrides.
    fn starting_settings(
        self,
        source: Option<monocode_core::agent::Settings>,
        overrides: NewSessionOverrides,
    ) -> monocode_core::agent::Settings {
        let Self {
            kind,
            model,
            account,
            access,
            effort,
        } = self;
        let mut settings = if let Some(base) = overrides.base_settings {
            base
        } else {
            let mut settings = new_session_settings(source, model);
            settings.access = overrides.access.unwrap_or(access);
            settings.account = overrides.account.unwrap_or(account);
            let mut chosen = None;
            if let Some(mut extra) = overrides.model_settings {
                if overrides.merge_model_settings {
                    chosen = chosen_effort(&mut extra);
                    if let Some(fast) = extra.remove("fast") {
                        settings.fast = fast == "true";
                    }
                    if let Some(thinking) = extra.remove("thinking") {
                        settings.thinking = Some(thinking == "true");
                    }
                    settings.model_settings.extend(extra);
                } else {
                    settings.model_settings = extra;
                }
            }
            match overrides.effort {
                Some(Some(explicit)) => start_effort(kind, &mut settings, Some(explicit)),
                Some(None) => {
                    settings.effort = None;
                    settings
                        .model_settings
                        .retain(|key, _| !monocode_core::agent::control::is_effort(key));
                }
                None => start_effort(kind, &mut settings, chosen.or(effort)),
            }
            if let Some(fast) = overrides.fast {
                settings.fast = fast;
            }
            if let Some(service_tier) = overrides.service_tier {
                settings.service_tier = service_tier;
            }
            if let Some(thinking) = overrides.thinking {
                settings.thinking = thinking;
            }
            settings
        };
        if overrides.clear_modes {
            settings.plan = false;
            settings.operator = false;
            settings.orchestrator = false;
        }
        if overrides.new_worktree {
            settings.new_worktree = true;
        }
        if let Some(base) = overrides.worktree_base {
            settings.worktree_base = Some(base);
        }
        if let Some(worktree) = overrides.worktree_cwd {
            settings.worktree_cwd = Some(worktree);
        }
        settings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pane_layout::SplitDir,
        shell::{Shell, panes::DragSource},
        store::{Database, locked},
        workspace::Workspace,
    };
    use gpui::TestAppContext;
    use gpui::prelude::*;
    use monocode_core::transcript::Role as RowRole;
    use monocode_core::{agent::Settings, store::Store};
    use monocode_core::{provider::Kind, store::Session};
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    #[gpui::test]
    fn continuation_restores_only_armed_background_threads(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let active = store.create("codex", "/fixture").unwrap();
        let mut armed = store.create("claude", "/fixture").unwrap();
        armed.has_messages = true;
        let mut blocked = store.create("claude", "/fixture").unwrap();
        blocked.has_messages = true;
        let idle = store.create("codex", "/fixture").unwrap();
        for (id, resume_at_reset) in [(armed.id, true), (blocked.id, false)] {
            store
                .save_agent_settings(
                    id,
                    &Settings {
                        usage_limit: Some(monocode_core::usage::Limit {
                            resets_at: Some(monocode_core::time::now_ms() as i64 + 3_600_000),
                            resume_at_reset,
                        }),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let (armed_id, blocked_id, idle_id) = (armed.id, blocked.id, idle.id);
        let mut workspace = Workspace::default();
        workspace.project = "/fixture".into();
        workspace.open(active.id);
        let saved = serde_json::to_string(&workspace).unwrap();
        let database = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(
                        database,
                        vec![active, armed, blocked, idle],
                        "/fixture".into(),
                        Some(saved),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.sessions[&armed_id].read(cx).history_loaded());
                assert!(
                    shell
                        .session_metadata(armed_id, cx)
                        .unwrap()
                        .usage_limit()
                        .unwrap()
                        .resume_at_reset
                );
                assert!(!shell.sessions.is_live(blocked_id));
                assert!(!shell.sessions.is_live(idle_id));
                assert!(
                    !shell
                        .session_metadata(blocked_id, cx)
                        .unwrap()
                        .usage_limit()
                        .unwrap()
                        .resume_at_reset
                );
                shell.sessions.set_unseen_finished(armed_id, true);
                shell.refresh_session_mark(armed_id, cx);
                assert!(!shell.sessions.is_unseen_finished(armed_id));
                shell.sessions[&armed_id].update(cx, |view, cx| view.cancel_usage_resume(cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(
                    !shell
                        .session_metadata(armed_id, cx)
                        .unwrap()
                        .usage_limit()
                        .unwrap()
                        .resume_at_reset
                );
                assert!(
                    !shell
                        .sessions
                        .usage_limit(armed_id)
                        .unwrap()
                        .resume_at_reset
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn continuation_status_fits_both_sidebar_layouts_and_themes(cx: &mut TestAppContext) {
        let (window, _, id) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&id].update(cx, |view, cx| {
                    view.summary_mut().has_messages = true;
                    view.settings_mut().usage_limit = Some(monocode_core::usage::Limit {
                        resets_at: Some(monocode_core::time::now_ms() as i64 + 1_800_000),
                        resume_at_reset: true,
                    });
                    view.sync_usage_watch(cx);
                    cx.emit(crate::conversation::SessionChanged::Summary);
                });
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let row_selector: &'static str =
            Box::leak(format!("sidebar-session-{id}").into_boxed_str());
        let status_selector: &'static str =
            Box::leak(format!("session-usage-limit-{id}").into_boxed_str());
        let title_selector: &'static str =
            Box::leak(format!("session-title-{id}").into_boxed_str());
        for classic in [false, true] {
            for theme in ["light", "dark"] {
                for width in [200., 320.] {
                    window
                        .update(visual, |shell, _, cx| {
                            shell.workspace.set_classic_layout(classic);
                            shell.workspace.set_sidebar_width(width);
                            shell.workspace.preferences.theme = theme.into();
                            shell.invalidate_chrome(cx);
                            cx.notify();
                        })
                        .unwrap();
                    visual.refresh().unwrap();
                    let row = visual.debug_bounds(row_selector).unwrap();
                    let status = visual.debug_bounds(status_selector).unwrap();
                    let title = visual.debug_bounds(title_selector).unwrap();
                    assert!(status.left() >= row.left() && status.right() <= row.right());
                    assert!(title.size.width >= gpui::px(20.));
                    assert!(
                        title.right() <= status.left()
                            || title.bottom() <= status.top()
                            || status.bottom() <= title.top()
                    );
                }
            }
        }
        window
            .update(visual, |shell, _, cx| shell.toggle_archive(id, cx))
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                let view = shell.sessions[&id].read(cx);
                assert!(view.summary().archived);
                assert!(
                    !view
                        .settings()
                        .usage_limit
                        .as_ref()
                        .unwrap()
                        .resume_at_reset
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn whole_project_sidebar_keeps_seven_today_sessions_across_worktrees_lazy(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut summaries = Vec::new();
        let mut main = HashSet::new();
        let mut feature = HashSet::new();
        for i in 0..7 {
            let mut summary = store.create("codex", "/work/project").unwrap();
            summary.has_messages = true;
            summary.updated_at = monocode_core::time::now_ms();
            if i < 3 {
                main.insert(summary.id);
            } else {
                feature.insert(summary.id);
                store
                    .save_agent_settings(
                        summary.id,
                        &Settings {
                            worktree_cwd: Some("/work/feature".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
            summaries.push(summary);
        }
        let archived = store.create("codex", "/work/project").unwrap();
        let mut archived = archived;
        archived.has_messages = true;
        archived.archived = true;
        summaries.push(archived);
        let mut other = store
            .create("codex", "/work/unlisted-other-project")
            .unwrap();
        other.has_messages = true;
        summaries.push(other);
        let database = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(
                        database,
                        summaries,
                        "/work/project".into(),
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        window
            .update(cx, |shell, _, cx| {
                let entities = shell.sessions.live_count();
                assert_eq!(shell.sidebar_session_ids(cx).len(), 7);
                shell.worktree_focus.insert(
                    "/work/project".into(),
                    crate::worktree_switcher::WorktreeFocus {
                        path: "/work/feature".into(),
                        branch: Some("feature".into()),
                    },
                );
                assert_eq!(
                    shell
                        .sidebar_session_ids(cx)
                        .into_iter()
                        .collect::<HashSet<_>>(),
                    feature
                );
                shell.worktree_focus.insert(
                    "/work/project".into(),
                    crate::worktree_switcher::WorktreeFocus {
                        path: "/work/project".into(),
                        branch: None,
                    },
                );
                assert_eq!(
                    shell
                        .sidebar_session_ids(cx)
                        .into_iter()
                        .collect::<HashSet<_>>(),
                    main
                );
                shell.worktree_focus.clear();
                assert_eq!(shell.sidebar_session_ids(cx).len(), 7);
                assert_eq!(
                    shell.sessions.live_count(),
                    entities,
                    "counting and narrowing history stays metadata-only"
                );
                assert!(
                    !shell
                        .workspace
                        .projects()
                        .contains(&"/work/unlisted-other-project".into()),
                    "a session cwd must not invent a project rail entry"
                );
            })
            .unwrap();
    }

    #[test]
    fn remembered_controls_survive_the_mapped_native_model_default() {
        let remembered = Settings {
            model: Some("model-a".into()),
            effort: Some("high".into()),
            model_settings: [("reasoningEffort".into(), "high".into())].into(),
            ..Default::default()
        };
        let selected = new_session_settings(Some(remembered.clone()), Some("model-a".into()));
        assert_eq!(selected.effort.as_deref(), Some("high"));
        assert_eq!(
            selected
                .model_settings
                .get("reasoningEffort")
                .map(String::as_str),
            Some("high")
        );
        let changed = new_session_settings(Some(remembered), Some("model-b".into()));
        assert_eq!(changed.model.as_deref(), Some("model-b"));
        assert!(changed.effort.is_none());
        assert!(changed.model_settings.is_empty());
    }

    #[test]
    fn a_chosen_effort_replaces_the_defaults_under_every_key() {
        let defaults = Settings {
            effort: Some("low".into()),
            model_settings: [
                ("reasoning".to_owned(), "low".to_owned()),
                ("variant".to_owned(), "low".to_owned()),
                ("context".to_owned(), "1m".to_owned()),
            ]
            .into(),
            ..Default::default()
        };
        let mut claude = defaults.clone();
        start_effort(Kind::Claude, &mut claude, Some("high".into()));
        assert_eq!(claude.effort.as_deref(), Some("high"));
        assert_eq!(claude.model_settings.len(), 1);
        assert_eq!(claude.model_settings["context"], "1m");
        // OpenCode reads its level only from the variant control.
        let mut opencode = defaults.clone();
        start_effort(Kind::OpenCode, &mut opencode, Some("high".into()));
        assert_eq!(opencode.effort.as_deref(), Some("high"));
        assert_eq!(opencode.model_settings.len(), 2);
        assert_eq!(opencode.model_settings["variant"], "high");
        let mut untouched = defaults;
        start_effort(Kind::OpenCode, &mut untouched, None);
        assert_eq!(untouched.model_settings["variant"], "low");
        assert_eq!(untouched.model_settings["reasoning"], "low");
    }

    #[test]
    fn a_phone_picked_effort_starts_the_session_and_keeps_the_providers_control() {
        let mut chosen: std::collections::HashMap<String, String> =
            [("variant", "max"), ("agent", "plan")]
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .into();
        assert_eq!(chosen_effort(&mut chosen).as_deref(), Some("max"));
        assert_eq!(chosen.len(), 2);
        let mut codex: std::collections::HashMap<String, String> =
            [("effort", "low"), ("reasoningEffort", "low")]
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .into();
        assert_eq!(chosen_effort(&mut codex).as_deref(), Some("low"));
        assert_eq!(codex.keys().collect::<Vec<_>>(), ["reasoningEffort"]);
        assert_eq!(chosen_effort(&mut codex).as_deref(), Some("low"));
    }

    #[gpui::test]
    fn restoring_large_history_materializes_only_visible_chats(cx: &mut TestAppContext) {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut summaries = Vec::new();
        for i in 0..1200 {
            let cwd = if i < 1000 {
                "/work/history"
            } else {
                "/work/other"
            };
            let mut session = store.create("codex", cwd).unwrap();
            session.title = format!("Saved conversation {i}");
            session.has_messages = true;
            summaries.push(session);
        }
        let first = summaries[0].id;
        let oldest = summaries[999].id;
        let mut workspace = Workspace::default();
        workspace.open(oldest);
        workspace.open(first);
        let saved = serde_json::to_string(&workspace).unwrap();
        let database = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(
                        database,
                        summaries,
                        "/work/history".into(),
                        Some(saved),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        window
            .update(cx, |shell, window, cx| {
                assert_eq!(shell.sessions.summary_count(), 1200);
                assert_eq!(shell.sessions.live_count(), 1);
                assert!(shell.sessions.marks(first).is_some());
                assert!(shell.sessions.marks(oldest).is_none());
                assert_eq!(shell.sidebar_session_ids(cx).len(), 1000);
                assert_eq!(shell.visible_tabs(cx).len(), 2);
                assert_eq!(
                    shell.tab_copy(oldest, cx).headline,
                    "Saved conversation 999"
                );
                shell.query = "saved conversation 999".into();
                assert_eq!(shell.sidebar_session_ids(cx), [oldest]);
                assert_eq!(
                    shell.sessions.live_count(),
                    1,
                    "filtering old history must remain metadata-only"
                );
                shell.query.clear();
                shell.run_session_menu(oldest, "pin", window, cx);
                assert!(shell.session_metadata(oldest, cx).unwrap().summary.pinned);
                assert_eq!(
                    shell.sessions.live_count(),
                    1,
                    "metadata actions must not construct chats"
                );
                shell.open(oldest, window, cx);
                assert_eq!(shell.workspace.active, Some(oldest));
                assert_eq!(shell.sessions.live_count(), 2);
            })
            .unwrap();
    }
    #[gpui::test]
    fn inactive_history_cache_has_a_count_bound_and_reopens_evicted_history(
        cx: &mut TestAppContext,
    ) {
        let (window, _, active) = super::super::tests::window(cx);
        let ids = window
            .update(cx, |shell, _, cx| {
                let mut summaries = Vec::new();
                {
                    let store = locked(&shell.store).unwrap();
                    for i in 0..12 {
                        let summary = store.create("codex", "/work/cache").unwrap();
                        store
                            .write_rows(
                                summary.id,
                                0,
                                &[monocode_core::transcript::Row {
                                    role: RowRole::Assistant,
                                    text: format!("Saved answer {i}"),
                                    first: true,
                                    sent_at: None,
                                    action: None,
                                }],
                            )
                            .unwrap();
                        summaries.push(summary);
                    }
                }
                let ids = summaries.iter().map(|s| s.id).collect::<Vec<_>>();
                for summary in summaries {
                    let id = summary.id;
                    shell.add(summary, cx);
                    shell.history_clock += 1;
                    shell.sessions.mark_recency(id, shell.history_clock);
                    shell
                        .sessions
                        .view(id)
                        .unwrap()
                        .update(cx, |view, cx| view.load(cx));
                }
                ids
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                shell.update_chat_visibility(cx);
                assert_eq!(shell.workspace.active, Some(active));
                let retained = ids
                    .iter()
                    .filter(|&&id| {
                        shell
                            .sessions
                            .view(id)
                            .is_some_and(|v| v.read(cx).history_loaded())
                    })
                    .count();
                assert!(
                    retained <= 8,
                    "inactive cache must stay bounded: {retained}"
                );
                assert!(
                    shell
                        .sessions
                        .view(ids[0])
                        .is_none_or(|v| !v.read(cx).history_loaded())
                );
                assert!(shell.sessions.contains(ids[0]));
                shell.open(ids[0], window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let chat = shell.sessions.view(ids[0]).unwrap().read(cx);
                assert!(chat.history_loaded());
                assert_eq!(
                    chat.transcript().read(cx).source_rows()[0].text,
                    "Saved answer 0"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn opening_and_closing_30_idle_chats_evicts_lru_views_while_keeping_summaries(
        cx: &mut TestAppContext,
    ) {
        let (window, _, active) = super::super::tests::window(cx);
        let ids = window
            .update(cx, |shell, window, cx| {
                let project = shell.workspace.project.clone();
                let summaries: Vec<Session> = {
                    let store = locked(&shell.store).unwrap();
                    (0..30)
                        .map(|_| store.create("codex", &project).unwrap())
                        .collect()
                };
                let ids: Vec<i64> = summaries.iter().map(|s| s.id).collect();
                for summary in summaries {
                    let id = summary.id;
                    shell.add(summary, cx);
                    shell.open(id, window, cx);
                    shell.close(id, window, cx);
                    assert!(shell.workspace.tab_of(id).is_none());
                }
                shell.open(active, window, cx);
                ids
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                shell.update_chat_visibility(cx);
            })
            .unwrap();
        window
            .update(cx, |shell, window, cx| {
                assert!(shell.sessions.summary_count() >= 31);
                assert!(
                    shell.sessions.live_count() <= crate::memory_policy::INACTIVE_CONVERSATIONS + 2,
                    "expected idle live views bounded near {}, got {}",
                    crate::memory_policy::INACTIVE_CONVERSATIONS,
                    shell.sessions.live_count()
                );
                assert!(!shell.sessions.is_live(ids[0]));
                assert!(shell.sessions.contains(ids[0]));
                assert!(shell.sessions.is_live(ids[29]));
                shell.open(ids[0], window, cx);
                assert!(shell.sessions.is_live(ids[0]));
            })
            .unwrap();
    }

    #[gpui::test]
    fn session_metadata_and_drag_sentinels_are_safe_for_unknown_and_pane_ids(
        cx: &mut TestAppContext,
    ) {
        let (window, _, active) = super::super::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                let project = shell.workspace.project.clone();
                let pane = shell.workspace.add_terminal_pane(active, project.clone());
                assert!(shell.session_metadata(i64::MIN, cx).is_none());
                assert!(shell.session_metadata(i64::MIN + 1, cx).is_none());
                assert!(shell.session_metadata(999_999, cx).is_none());
                assert!(shell.session_metadata(pane, cx).is_none());

                assert!(DragSource::DockTerminal(0).session().is_none());
                assert_eq!(DragSource::Pane(pane).session(), Some(pane));
                assert_eq!(DragSource::Session(active).session(), Some(active));

                let err = shell
                    .app_placement(
                        &serde_json::json!({"placement": "right", "besideSessionId": pane}),
                        active,
                        &project,
                        cx,
                    )
                    .unwrap_err();
                assert!(err.contains("besideSessionId"));
            })
            .unwrap();
    }

    #[gpui::test]
    fn new_session_defaults_and_mobile_effort_normalization_stay_consistent(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = super::super::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                let store = locked(&shell.store).unwrap();
                let cwd = "/work/defaults";
                let desktop_defaults = NewSessionDefaults::read(
                    crate::shell::new_chat_choice::NewChatChoice {
                        kind: Kind::Codex,
                        model: Some("codex:gpt-5.3-codex".into()),
                    },
                    cwd,
                    cx,
                );
                let (desktop_summary, desktop_settings) = desktop_defaults
                    .create_with(&store, cwd, NewSessionOverrides::default())
                    .unwrap();
                let mut model_settings = HashMap::new();
                model_settings.insert("reasoning_effort".into(), "high".into());
                model_settings.insert("fast".into(), "true".into());
                let mobile_defaults = NewSessionDefaults::read(
                    crate::shell::new_chat_choice::NewChatChoice {
                        kind: Kind::Codex,
                        model: Some("codex:gpt-5.3-codex".into()),
                    },
                    cwd,
                    cx,
                );
                let (mobile_summary, mobile_settings) = mobile_defaults
                    .create_with(
                        &store,
                        cwd,
                        NewSessionOverrides {
                            model_settings: Some(model_settings),
                            merge_model_settings: true,
                            ..Default::default()
                        },
                    )
                    .unwrap();
                assert_eq!(desktop_summary.provider, mobile_summary.provider);
                assert_eq!(desktop_settings.model, mobile_settings.model);
                assert_eq!(desktop_settings.access, mobile_settings.access);
                assert_eq!(mobile_settings.effort.as_deref(), Some("high"));
                assert!(mobile_settings.fast);
                assert!(
                    !mobile_settings
                        .model_settings
                        .contains_key("reasoning_effort")
                );
                assert!(!mobile_settings.model_settings.contains_key("fast"));
            })
            .unwrap();
    }

    #[gpui::test]
    fn session_creation_paths_share_defaults_and_eviction_keeps_details(cx: &mut TestAppContext) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("p58-defaults");
        let cwd = dir.to_string_lossy().to_string();
        let (window, _, _) = super::super::tests::window(cx);
        let project_id = crate::shell::mobile_host::project_id(&cwd);

        let baseline_ids: HashSet<i64> = window
            .update(cx, |shell, _, cx| {
                shell.workspace.add_project(&cwd);
                shell.workspace.project = cwd.clone();
                let mut prefs = shell.workspace.preferences.clone();
                prefs.default_provider = Some("claude".into());
                prefs
                    .default_models
                    .insert("claude".into(), "claude-sonnet-4-6".into());
                prefs.default_access = Some("full-access".into());
                prefs
                    .provider_efforts
                    .insert("claude".into(), "medium".into());
                shell.set_preferences(prefs, cx);
                shell.sessions.summary_ids().collect()
            })
            .unwrap();

        window
            .update(cx, |shell, _, cx| {
                shell.new_chat(cx);
            })
            .unwrap();
        cx.run_until_parked();

        let mobile_override_sid = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let mobile_override_sid_cb = mobile_override_sid.clone();
        window
            .update(cx, |shell, window, cx| {
                shell.split_session(SplitDir::Right, cx);
                shell.note_to_chat(
                    monocode_core::notes::Note {
                        id: "note-1".into(),
                        slug: "note-1".into(),
                        title: "Note chat".into(),
                        body: "body".into(),
                        tags: Vec::new(),
                        source_session_id: None,
                        source_cwd: Some(cwd.clone()),
                        slug_pending: false,
                        created_at: 1,
                        updated_at: 1,
                    },
                    window,
                    cx,
                );
                shell.start_inbox_session(
                    monocode_core::inbox::Item {
                        provider: monocode_core::inbox::Provider::GitHub,
                        kind: "issue".into(),
                        id: "1".into(),
                        identifier: "#1".into(),
                        number: 1,
                        title: "Inbox item".into(),
                        url: "https://github.com/org/repo/issues/1".into(),
                        state: "open".into(),
                        state_type: "open".into(),
                        state_reason: String::new(),
                        created_at: String::new(),
                        updated_at: String::new(),
                        labels: Vec::new(),
                        assignees: Vec::new(),
                        author: Default::default(),
                        draft: false,
                        repo: "org/repo".into(),
                        team_id: String::new(),
                        team_name: String::new(),
                        project_id: String::new(),
                        project_name: String::new(),
                        project_path: cwd.clone(),
                        attention_reason: String::new(),
                    },
                    "fix issue".into(),
                    cx,
                );
                shell.launch_quick_composer(
                    crate::quick_composer::Launch {
                        cwd: cwd.clone(),
                        kind: Kind::Claude,
                        model: Some("claude-sonnet-4-6".into()),
                        effort: Some("medium".into()),
                        fast: false,
                        access: monocode_core::agent::AccessMode::FullAccess,
                        prompt: "from quick composer".into(),
                        attachments: Vec::new(),
                        staged_attachments: Vec::new(),
                        new_worktree: false,
                        worktree_base: None,
                        worktree_cwd: None,
                        foreground: false,
                    },
                    window,
                    cx,
                );
                let (default_req, _rx) = monocode_core::mobile::Request::channel(
                    "mobile-start-default",
                    monocode_core::mobile::AppMethod::SessionStart,
                    serde_json::json!({
                        "projectId": project_id,
                        "text": "from phone default",
                    }),
                );
                shell.mobile_start(default_req, |_, _, _| {}, cx);
                let (override_req, _rx) = monocode_core::mobile::Request::channel(
                    "mobile-start-override",
                    monocode_core::mobile::AppMethod::SessionStart,
                    serde_json::json!({
                        "projectId": project_id,
                        "text": "from phone override",
                        "modelSettings": { "reasoning_effort": "high" }
                    }),
                );
                shell.mobile_start(
                    override_req,
                    move |_, _, res| {
                        let val = res.expect("mobile_start succeeds");
                        *mobile_override_sid_cb.lock().unwrap() =
                            val["sessionId"].as_str().map(str::to_owned);
                    },
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |shell, _, cx| {
                let created: Vec<i64> = shell
                    .sessions
                    .summary_ids()
                    .filter(|id| !baseline_ids.contains(id))
                    .collect();
                assert_eq!(created.len(), 7);
                let mobile_override_sid = mobile_override_sid
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("mobile_start response sessionId");
                let mobile_override_id = created
                    .iter()
                    .copied()
                    .find(|&id| shell.mobile_session_id(id) == mobile_override_sid)
                    .expect("mobile_start created session");
                let store = locked(&shell.store).unwrap();
                for &id in &created {
                    let summary = shell.sessions.summary(id).unwrap();
                    assert_eq!(summary.provider, "claude");
                    let settings = store.agent_settings(id).unwrap().unwrap();
                    assert_eq!(settings.model.as_deref(), Some("claude-sonnet-4-6"));
                    assert_eq!(
                        settings.access,
                        monocode_core::agent::AccessMode::FullAccess
                    );
                    if id == mobile_override_id {
                        assert_eq!(settings.effort.as_deref(), Some("high"));
                        assert!(
                            !settings.model_settings.contains_key("reasoning_effort"),
                            "conflicting mobile effort key must be stripped"
                        );
                    } else {
                        assert_eq!(settings.effort.as_deref(), Some("medium"));
                    }
                }
                assert!(shell.sessions.evict_view(mobile_override_id, cx));
                let details = shell
                    .sessions
                    .details(mobile_override_id)
                    .expect("eviction keeps the sidebar details");
                assert_eq!(details.model.as_deref(), Some("claude-sonnet-4-6"));
            })
            .unwrap();
    }

    #[test]
    fn an_explicit_default_effort_drops_the_remembered_one() {
        let defaults = NewSessionDefaults {
            kind: Kind::Codex,
            model: None,
            account: Default::default(),
            access: Default::default(),
            effort: Some("medium".into()),
        };
        let remembered = Settings {
            effort: Some("xhigh".into()),
            model_settings: HashMap::from([
                ("reasoningEffort".into(), "xhigh".into()),
                ("serviceTier".into(), "default".into()),
            ]),
            ..Default::default()
        };
        let settings = defaults.starting_settings(
            Some(remembered),
            NewSessionOverrides {
                effort: Some(None),
                ..Default::default()
            },
        );
        assert_eq!(settings.effort, None);
        assert_eq!(
            settings.model_settings,
            HashMap::from([("serviceTier".into(), "default".into())])
        );
    }

    #[test]
    fn a_caller_base_is_saved_even_when_it_looks_default() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let defaults = NewSessionDefaults {
            kind: Kind::Codex,
            model: None,
            account: Default::default(),
            access: Default::default(),
            effort: None,
        };
        let (summary, _) = defaults
            .create_with(
                &store,
                "/work/base",
                NewSessionOverrides {
                    base_settings: Some(Settings {
                        plan: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.agent_settings(summary.id).unwrap().unwrap().plan);
    }

    #[gpui::test]
    fn non_live_session_with_saved_composer_draft_is_not_blank(cx: &mut TestAppContext) {
        let (window, other, _) = crate::shell::tests::restored_window(cx);
        window
            .update(cx, |shell, _, cx| {
                assert!(
                    shell.sessions.view(other).is_none(),
                    "test requires a non-live session"
                );
                shell.sessions.summary_mut(other).unwrap().has_messages = false;
                shell.sessions.set_composer_draft(other, true);
                assert!(
                    !shell.is_blank_session(other, cx),
                    "non-live session with a saved composer draft must not be treated as blank"
                );
                shell.sessions.set_composer_draft(other, false);
                assert!(
                    shell.is_blank_session(other, cx),
                    "clearing the saved composer draft makes the empty non-live session blank again"
                );
            })
            .unwrap();
    }
}
