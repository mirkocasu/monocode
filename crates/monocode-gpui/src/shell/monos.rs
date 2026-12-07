use super::Shell;
use crate::{conversation::Conversation, store::locked};
use gpui::{App, Context, Entity, SharedString, Window};
use monocode_core::agent::Settings;
use monocode_core::store::Session;
use std::collections::HashSet;
use std::sync::Arc;
pub(crate) struct MonoSession {
    pub id: i64,
    pub title: String,
    pub cwd: String,
    pub busy: bool,
    pub has_messages: bool,
    pub archived: bool,
    pub updated_at: u64,
    pub needs_input: bool,
    pub branch: Option<String>,
    pub model: SharedString,
}
impl Shell {
    pub(crate) fn mono_install_app(
        &mut self,
        summary: Session,
        settings: Settings,
        draft: bool,
        cx: &mut Context<Self>,
    ) {
        let id = summary.id;
        self.sessions.set_draft(id, true);
        self.sessions
            .set_worktree(id, settings.worktree_cwd.clone());
        let prev_in_mono_call = self.notification_state.in_mono_call;
        self.notification_state.in_mono_call = true;
        self.add_loaded(summary, cx);
        if let Some(view) = self.sessions.view(id).cloned() {
            view.update(cx, |view, cx| view.install_app_launch(settings, !draft, cx));
        }
        self.notification_state.in_mono_call = prev_in_mono_call;
        self.invalidate_chrome(cx);
    }
    pub(crate) fn close_mono_overview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_right_panel_open(false, window, cx);
    }
    /// As a restart would: the store's session list omits hidden launches.
    #[cfg(test)]
    pub(crate) fn mono_forget_session(&mut self, id: i64) {
        self.order.retain(|s| *s != id);
        self.sessions.forget(id);
    }
    #[cfg(test)]
    pub(crate) fn mono_manager(&self) -> Entity<crate::monos::Monos> {
        self.monos.as_ref().unwrap().clone()
    }
    #[cfg(all(target_os = "macos", not(test)))]
    pub(crate) fn mono_quick_compose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_quick_composer(window, cx);
    }
    pub(crate) fn mono_details_open(&self) -> bool {
        self.workspace.right_panel_open
    }
    pub(super) fn mono_active(&self, cx: &App) -> bool {
        self.monos.as_ref().is_some_and(|m| m.read(cx).has_active())
    }
    /// Sends remote app launches the host does not have yet, such as a
    /// hidden Mono child the app quit before sending, from the background
    /// through this window's connections; no view has to load. Each one's
    /// conversation is then loaded so its progress and completion are seen.
    pub(crate) fn resume_remote_launches(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let remote = self.remote.clone();
        let sent = cx.background_executor().spawn(async move {
            let ids = locked(&store)?.pending_remote_app_launches()?;
            for &id in &ids {
                // A failure stays in the outbox, or the prompt stays local;
                // the Mono's launch watch offers it again.
                let _ = crate::runtime::remote::send_app_launch(&remote, &store, id);
            }
            Ok::<_, String>(ids)
        });
        cx.spawn(async move |this, cx| {
            let Ok(ids) = sent.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                for id in ids {
                    this.mono_load_session(id, cx);
                }
            });
        })
        .detach();
    }
    /// Materializes a (possibly hidden) conversation and loads it.
    pub(crate) fn mono_load_session(&mut self, id: i64, cx: &mut Context<Self>) {
        let view = self.ensure_session(id, cx).or_else(|| {
            let summary = locked(&self.store).ok()?.session(id).ok()??;
            self.add_loaded(summary, cx);
            self.sessions.view(id).cloned()
        });
        if let Some(view) = view {
            view.update(cx, |view, cx| view.load(cx));
        }
    }
    /// This window's machine connections, for a Mono's remote launch check.
    pub(crate) fn remote_connections(&self) -> Arc<monocode_core::remote::Connections> {
        self.remote.clone()
    }
    /// A session as a Mono's panels show it. A Mono's launches are usually
    /// hidden from the sidebar, so most are known by summary only.
    pub(crate) fn mono_session_view(&self, id: i64, cx: &App) -> Option<MonoSession> {
        let metadata = self.session_metadata(id, cx)?;
        let live = self.sessions.view(id).map(|v| v.read(cx));
        Some(MonoSession {
            id,
            title: metadata.summary.title.clone(),
            cwd: metadata.summary.cwd.clone(),
            busy: metadata.busy || live.is_some_and(|v| v.mono_external_pending()),
            has_messages: metadata.summary.has_messages,
            archived: metadata.summary.archived,
            updated_at: metadata.summary.updated_at,
            needs_input: metadata.needs_approval(),
            branch: live.and_then(|v| v.branch_name()).map(str::to_owned),
            model: live.map(|v| v.model_label()).unwrap_or_default(),
        })
    }
    /// The sessions `mono` launched that this window knows, each once, in
    /// launch order.
    pub(crate) fn mono_launch_views(
        &self,
        mono: &monocode_core::mono::Mono,
        cx: &App,
    ) -> Vec<MonoSession> {
        let mut seen = HashSet::new();
        mono.launches
            .iter()
            .filter(|l| seen.insert(l.session_id))
            .filter_map(|l| self.mono_session_view(l.session_id, cx))
            .collect()
    }
    /// The sessions working now, here or on a remote host.
    pub(crate) fn mono_busy_sessions(&self, cx: &App) -> HashSet<i64> {
        self.sessions
            .live_views()
            .filter(|(_, v)| {
                let v = v.read(cx);
                v.is_busy() || v.mono_external_pending()
            })
            .map(|(id, _)| id)
            .chain(self.sessions.remote_busy_ids())
            .collect()
    }
    /// Load the sessions a Mono launched that the sidebar hides, so its panel
    /// can list and open them. They stay out of the sidebar.
    pub(crate) fn mono_track_sessions(&mut self, ids: Vec<i64>, cx: &mut Context<Self>) {
        let missing: Vec<_> = ids
            .into_iter()
            .filter(|id| !self.sessions.contains(*id) && !self.deleting.contains(id))
            .collect();
        if missing.is_empty() {
            return;
        }
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let store = locked(&store)?;
            Ok::<_, String>(
                missing
                    .into_iter()
                    .filter_map(|id| store.mono_session(id).ok().flatten())
                    .collect::<Vec<_>>(),
            )
        });
        cx.spawn(async move |this, cx| {
            let Ok(found) = work.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                for summary in found {
                    let id = summary.id;
                    if this.sessions.contains(id) {
                        continue;
                    }
                    this.sessions.register_summary(summary);
                    this.sessions.set_sidebar_hidden(id, true);
                }
                if let Some(monos) = &this.monos {
                    monos.update(cx, |_, cx| cx.notify());
                }
            });
        })
        .detach();
    }
    pub(crate) fn mono_session_entity(&self, id: i64) -> Option<Entity<Conversation>> {
        self.sessions.view(id).cloned()
    }
    pub(crate) fn mono_groups(&self, project: &str) -> monocode_core::session_groups::Groups {
        self.groups.get(project).cloned().unwrap_or_default()
    }
    pub(crate) fn mono_apply_groups(
        &mut self,
        project: String,
        groups: monocode_core::session_groups::Groups,
        cx: &mut Context<Self>,
    ) {
        self.groups.insert(project, groups);
        self.invalidate_chrome(cx);
    }
    pub(crate) fn mono_remove(
        &mut self,
        id: i64,
        delete: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if delete {
            self.delete_session(id, window, cx);
        } else if self
            .session_metadata(id, cx)
            .is_some_and(|m| !m.summary.archived)
        {
            self.toggle_archive(id, cx);
        }
    }

    /// Open a file link (`path[:line[:column]]`) dispatched in the workspace
    /// window. When a Mono is active, resolves strictly inside that Mono's
    /// allowed roots (`#1141`) instead of falling back to the open workspace
    /// project or `$HOME`.
    pub(crate) fn open_path_link(
        &mut self,
        target: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mono_id) = self
            .monos
            .as_ref()
            .and_then(|monos| monos.read(cx).active_id().map(str::to_owned))
        {
            self.open_mono_path_link(&mono_id, target, false, window, cx);
            return;
        }
        let cwd = self.git.read(cx).project().to_owned();
        let (bases, rows) = self.link_context(&cwd, cx);
        let touched = crate::link_menu::session_touched_paths(&rows);
        let (path, location) = if let Some(matched) = monocode_core::files::resolve_touched_file(
            target,
            Some(std::path::Path::new(&cwd)),
            &touched,
        ) {
            let (_, location) = crate::file_editor::split_location(target);
            (matched.to_string_lossy().into_owned(), location)
        } else {
            crate::file_editor::file_location(target, &cwd)
        };
        let written = std::path::Path::new(&path);
        if monocode_core::files::remote::is_remote(written) || written.exists() {
            self.open_path(cwd, path, location, window, cx);
            return;
        }
        // Agents cite files relative to the folder they moved to, or by name.
        // Look for it among the folders the session mentioned before opening a
        // missing file.
        let work = cx
            .background_executor()
            .spawn(async move { crate::link_menu::existing_or_located(&path, &bases, &rows) });
        cx.spawn_in(window, async move |this, cx| {
            let path = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.open_path(cwd, path, location, window, cx)
            });
        })
        .detach();
    }

    /// Resolve and open a file link from Mono `mono_id` (main workspace view or
    /// floating panel — `#1405`, `#1141`, `#986`). Runs filesystem checks off
    /// the UI thread and refuses targets outside the Mono's allowed roots
    /// without opening a file or dismissing the Mono.
    pub(crate) fn open_mono_path_link(
        &mut self,
        mono_id: &str,
        target: &str,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((projects, allowed_roots, rows)) = self
            .monos
            .as_ref()
            .and_then(|monos| monos.read(cx).mono_link_context(mono_id, cx))
        else {
            return;
        };
        let target = target.to_owned();
        let work = cx.background_executor().spawn(async move {
            crate::link_menu::resolve_mono_link(&target, &projects, &allowed_roots, &rows)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((matched_root, resolved, location)) => {
                    this.open_path(
                        matched_root.to_string_lossy().into_owned(),
                        resolved.to_string_lossy().into_owned(),
                        location,
                        window,
                        cx,
                    );
                    if activate {
                        window.activate_window();
                        cx.activate(true);
                    }
                }
                Err(error) => {
                    if let Some(monos) = &this.monos {
                        monos.update(cx, |monos, cx| monos.set_error(error, cx));
                    }
                }
            });
        })
        .detach();
    }

    /// The file shown in the active file pane, and its caret, for tests.
    #[cfg(test)]
    pub(crate) fn active_file_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(String, std::ops::Range<usize>)> {
        let editor = self.active_review(cx)?.read(cx).active_editor()?;
        let editor = editor.read(cx);
        Some((editor.path.clone(), editor.input.read(cx).selection_range()))
    }
}
