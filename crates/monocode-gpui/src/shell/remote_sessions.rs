//! Project indexes are fetched on workers; opening a row materializes the chat.
use super::Shell;
use crate::store::locked;
use gpui::Context;
use monocode_core::{store::Session, util::paths::is_remote_path};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::mem::{Discriminant, discriminant};

/// A change to a conversation's pin or title, shown before its host has it.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::shell) enum RemoteEdit {
    Pinned(bool),
    Title(String),
}

impl RemoteEdit {
    /// The same field as `summary` has it.
    fn current(&self, summary: &Session) -> Self {
        match self {
            Self::Pinned(_) => Self::Pinned(summary.pinned),
            Self::Title(_) => Self::Title(summary.title.clone()),
        }
    }
    fn apply(&self, summary: &mut Session) {
        match self {
            Self::Pinned(pinned) => summary.pinned = *pinned,
            Self::Title(title) => summary.title.clone_from(title),
        }
    }
}

struct Unechoed {
    local: RemoteEdit,
    /// What the host last listed, put back if the write fails.
    host: RemoteEdit,
    write: u64,
    /// When the host took the write: a listing asked for later has it.
    accepted: Option<u64>,
}

/// Edits of host conversations that no listing has brought back yet. A
/// listing asked for before the host took an edit still holds the old value.
#[derive(Default)]
pub(super) struct UnechoedEdits {
    clock: u64,
    edits: HashMap<(i64, Discriminant<RemoteEdit>), Unechoed>,
}

impl UnechoedEdits {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    /// Records `edit` of the sessions whose shown value `hosted` gives, and
    /// returns its write.
    fn record(&mut self, edit: &RemoteEdit, hosted: Vec<(i64, RemoteEdit)>) -> u64 {
        let write = self.tick();
        for (id, shown) in hosted {
            let entry = self
                .edits
                .entry((id, discriminant(edit)))
                .or_insert_with(|| Unechoed {
                    local: edit.clone(),
                    host: shown,
                    write,
                    accepted: None,
                });
            if entry.accepted.is_some() {
                entry.host = entry.local.clone();
            }
            entry.local = edit.clone();
            entry.write = write;
            entry.accepted = None;
        }
        write
    }
    fn accepted(&mut self, write: u64) {
        let now = self.tick();
        for edit in self.edits.values_mut().filter(|edit| edit.write == write) {
            edit.accepted = Some(now);
        }
    }
    /// Forgets the edits of a failed write, a later edit of the same field
    /// aside, and returns what the host has instead.
    fn failed(&mut self, write: u64) -> Vec<(i64, RemoteEdit)> {
        let mut host = Vec::new();
        self.edits.retain(|(id, _), edit| {
            if edit.write != write {
                return true;
            }
            host.push((*id, edit.host.clone()));
            false
        });
        host
    }
    fn listing_started(&mut self) -> u64 {
        self.tick()
    }
    /// Forgets the edits of the sessions `listed` that the host had taken
    /// before the listing asked for at `started`.
    fn listed(&mut self, started: u64, listed: &HashSet<i64>) {
        self.edits.retain(|(id, _), edit| {
            !(listed.contains(id) && edit.accepted.is_some_and(|at| at < started))
        });
    }
    /// Shows the edits still on their way over what a host listed.
    fn overlay(&mut self, summary: &mut Session) {
        let id = summary.id;
        for (_, edit) in self
            .edits
            .iter_mut()
            .filter(|((edited, _), _)| *edited == id)
        {
            edit.host = edit.local.current(summary);
            edit.local.apply(summary);
        }
    }
    pub(super) fn forget(&mut self, id: i64) {
        self.edits.retain(|(edited, _), _| *edited != id);
    }
}

impl Shell {
    /// Shows `edit` of the sessions `ids` and writes it wherever each one
    /// lives. Host listings keep showing it until one brings it back; a failed
    /// write puts back what the host had and says so.
    pub(in crate::shell) fn remote_edit(
        &mut self,
        what: &'static str,
        ids: &[i64],
        edit: RemoteEdit,
        cx: &mut Context<Self>,
    ) {
        let hosted = ids
            .iter()
            .filter_map(|&id| {
                let summary = self.session_metadata(id, cx)?.summary;
                is_remote_path(&summary.cwd).then(|| (id, edit.current(summary)))
            })
            .collect();
        let write = self.sessions.unechoed.record(&edit, hosted);
        for &id in ids {
            self.show_edit(id, &edit, cx);
        }
        let connections = self.remote.clone();
        let task = self.store.write_sessions_db(cx, ids, {
            let ids = ids.to_vec();
            move |store| {
                let sessions = store.remote_through(connections);
                match edit {
                    RemoteEdit::Pinned(pinned) => sessions.set_pinned(&ids, pinned),
                    RemoteEdit::Title(title) => ids
                        .iter()
                        .try_for_each(|&id| sessions.set_title(id, &title)),
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => this.sessions.unechoed.accepted(write),
                Err(error) => {
                    let host = this.sessions.unechoed.failed(write);
                    for (id, edit) in &host {
                        this.show_edit(*id, edit, cx);
                    }
                    if matches!(host.first(), Some((_, RemoteEdit::Title(_)))) {
                        this.sync_reminder_notices(cx);
                    }
                    this.invalidate_chrome(cx);
                    this.error = Some(format!("Could not {what}: {error}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }
    fn show_edit(&mut self, id: i64, edit: &RemoteEdit, cx: &mut Context<Self>) {
        if let Some(summary) = self.sessions.summary_mut(id) {
            edit.apply(summary);
        }
        if let Some(view) = self.sessions.view(id).cloned() {
            view.update(cx, |view, cx| match edit {
                RemoteEdit::Pinned(pinned) => view.set_pinned(*pinned),
                RemoteEdit::Title(title) => view.rename(title.clone(), cx),
            });
        }
    }
    pub(super) fn needs_remote_poll(&self, cx: &gpui::App) -> bool {
        is_remote_path(&self.workspace.project)
            || self
                .sessions
                .live_views()
                .any(|(_, view)| view.read(cx).is_remote())
    }
    pub(super) fn ensure_remote_polling(&mut self, cx: &mut Context<Self>) {
        if !self.remote_poll_active && self.needs_remote_poll(cx) {
            self.remote_poll_active = true;
            crate::schedule::wake(self.remote_poll_job, cx);
        }
    }
    /// One beat of the remote clock. Nothing is fetched for a window nobody can
    /// see; the next beat after it comes back catches up.
    pub(super) fn remote_poll(&mut self, visible: bool, cx: &mut Context<Self>) {
        if !visible {
            return;
        }
        self.refresh_remote_projects(cx);
        let views: Vec<_> = self
            .sessions
            .live_views()
            .map(|(_, view)| view.clone())
            .collect();
        for view in views {
            view.update(cx, |view, cx| view.poll_remote(cx));
        }
    }
    pub(super) fn refresh_remote_projects(&mut self, cx: &mut Context<Self>) {
        if self.remote_refreshing || !is_remote_path(&self.workspace.project) {
            return;
        }
        self.remote_refreshing = true;
        let started = self.sessions.unechoed.listing_started();
        let project_key = self.workspace.project.clone();
        let failed_project = project_key.clone();
        let store = self.store.clone();
        let client = self.remote.clone();
        let work = cx.background_executor().spawn(async move {
            let project = locked(&store)?
                .remote_projects()?
                .into_values()
                .find(|p| p.key == project_key)
                .ok_or(
                    "Remote project identity is missing. Open this folder on its machine again.",
                )?;
            let machine = client.machine_for_environment(&project.environment_id)?;
            let response = client.request(
                &machine.id,
                "sessions.list",
                json!({"projectId":project.project_id}),
            )?;
            let values = response.as_array().ok_or("Invalid remote session list")?;
            let store = locked(&store)?;
            let host_ids: HashSet<String> = values
                .iter()
                .filter_map(|value| value["id"].as_str().map(str::to_owned))
                .collect();
            store.prune_remote_sessions(&project, &host_ids)?;
            let summaries: Vec<_> = store
                .register_remote_summaries(&project, values)?
                .into_iter()
                .zip(values)
                .map(|(registered, value)| {
                    (
                        registered.summary,
                        registered.running,
                        registered.needs_input,
                        value["draft"] == true,
                    )
                })
                .collect();
            let retained = store.remote_session_ids(&project.key)?;
            Ok::<_, String>((project.key, summaries, retained))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.remote_refreshing = false;
                match result {
                    Ok((project, summaries, retained)) => {
                        let mut changed = false;
                        let removed: Vec<_> = this
                            .order
                            .iter()
                            .copied()
                            .filter(|id| {
                                this.sessions
                                    .summary(*id)
                                    .is_some_and(|s| s.cwd == project && !retained.contains(id))
                            })
                            .collect();
                        changed |= !removed.is_empty();
                        for id in removed {
                            if let Some(view) = this.sessions.view(id).cloned() {
                                view.update(cx, |view, cx| {
                                    view.remote_connection_error(
                                        "This conversation was deleted on the host.",
                                        cx,
                                    )
                                });
                            }
                            // Open tabs retain an explanatory placeholder. A stale
                            // tab must not be rebound to a new host conversation.
                            if this.workspace.tab_of(id).is_none() {
                                this.forget_session(id, cx);
                            } else {
                                this.sessions.clear_remote_mark(id);
                                this.order.retain(|existing| *existing != id);
                            }
                        }
                        this.sessions.unechoed.listed(started, &retained);
                        let mut has_linked = false;
                        for (mut summary, running, waiting, draft) in summaries {
                            this.sessions.unechoed.overlay(&mut summary);
                            let id = summary.id;
                            has_linked |=
                                crate::notifications::github_activity::has_linked_item(&summary);
                            if !this.sessions.contains(id) {
                                this.order.push(id);
                            }
                            if let Some(view) = this.sessions.view(id).cloned() {
                                view.update(cx, |view, cx| {
                                    view.apply_remote_summary(summary.clone(), cx);
                                });
                            }
                            let prev_summary = this.sessions.summary(id).cloned();
                            this.sessions.register_summary(summary.clone());
                            changed |= prev_summary != Some(summary);
                            changed |= this.sessions.set_remote_mark(id, (running, waiting));
                            changed |= this.sessions.set_draft(id, draft);
                        }
                        if changed {
                            this.sync_reminder_notices(cx);
                            if has_linked {
                                this.ensure_linked_polling(cx);
                            }
                            if this.workspace.project == project {
                                this.refresh_sidebar_structure(cx);
                                this.invalidate_chrome(cx);
                            }
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        // A transient disconnect retains the last host index.
                        // The active conversation exposes the error and Retry, when
                        // it is one of the project that failed.
                        if let Some(id) = this.active_session()
                            && let Some(view) = this.sessions.view(id).cloned()
                            && view.read(cx).summary().cwd == failed_project
                        {
                            view.update(cx, |view, cx| view.remote_connection_error(&error, cx));
                        }
                    }
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests;
