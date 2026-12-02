//! Project indexes are fetched on workers; opening a row materializes the chat.
use super::*;
use monocode_core::util::paths::is_remote_path;
use serde_json::json;

impl Shell {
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
                        let mut has_linked = false;
                        for (summary, running, waiting, draft) in summaries {
                            let id = summary.id;
                            has_linked |=
                                crate::notifications::github_activity::has_linked_item(&summary);
                            if !this.sessions.contains(id) {
                                this.order.push(id);
                            }
                            if let Some(view) = this.sessions.view(id).cloned() {
                                view.update(cx, |view, cx| {
                                    if !view.busy {
                                        if view.summary != summary {
                                            view.summary = summary.clone();
                                            cx.notify();
                                        }
                                    } else if view.summary.title != summary.title {
                                        // A running turn owns the rest; a host title is metadata.
                                        view.summary.title = summary.title.clone();
                                        cx.emit(crate::conversation::SessionChanged);
                                        cx.notify();
                                    }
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
                            && view.read(cx).summary.cwd == failed_project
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
