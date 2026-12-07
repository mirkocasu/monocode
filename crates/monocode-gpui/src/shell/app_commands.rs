//! Operator's project actions. Monos share the launch/request helpers but keep
//! their own project grants, visibility preference and completion bookkeeping.
use super::Shell;
use crate::app_calls;
use crate::{
    pane_layout::Edge,
    store::{Database, locked},
};
use gpui::{App, Context, Window};
use monocode_core::util::paths::is_remote_path;
use monocode_core::{
    agent::Settings,
    app_access as app,
    mono::{
        api::{self, Action},
        bridge::{Call, Server},
    },
};
use monocode_core::{provider::Kind, store::Session};
use serde_json::{Value, json};

#[cfg(test)]
mod tests;

type Placement = Option<(i64, Edge)>;
enum Effect {
    None,
    Start(Box<(Session, Settings, bool, bool, Placement)>),
    Archive(i64),
}
/// Whether two spellings of a project path name the same project.
pub(super) fn same_project(a: &str, b: &str) -> bool {
    monocode_core::files::path_key(a) == monocode_core::files::path_key(b)
}

impl Shell {
    pub(super) fn init_app_bridge(&mut self, cx: &mut Context<Self>) {
        if !crate::outside::live(cx) {
            return;
        }
        match Server::start() {
            Ok((server, calls)) => {
                self.app_bridge = Some(server);
                cx.spawn(async move |this, cx| {
                    while let Ok(call) = calls.recv().await {
                        if this
                            .update_in(cx, |this, window, cx| {
                                this.handle_app_call(call, window, cx)
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(error) => self.error = Some(format!("Operator app access: {error}")),
        }
    }
    fn finish_app_call(
        &mut self,
        call: Call,
        result: Result<Value, String>,
        cx: &mut Context<Self>,
    ) {
        app_calls::finish(&mut self.app_ledger, call, result, &self.store, cx);
    }
    fn app_background<F>(&mut self, call: Call, work: F, cx: &mut Context<Self>)
    where
        F: FnOnce(Database) -> Result<(Value, Effect), String> + Send + 'static,
    {
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move { work(store) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let result = result.map(|(value, effect)| {
                    match effect {
                        Effect::None => (),
                        Effect::Start(start) => {
                            let (summary, settings, draft, reveal, placement) = *start;
                            let id = summary.id;
                            this.sessions.set_draft(id, true);
                            this.sessions.set_sidebar_hidden(id, false);
                            this.sessions
                                .set_worktree(id, settings.worktree_cwd.clone());
                            this.add(summary, cx);
                            this.sessions.set_started_by(id, call.session);
                            if let Some(view) = this.sessions.view(id).cloned() {
                                view.update(cx, |v, cx| v.install_app_launch(settings, !draft, cx));
                            }
                            this.app_place_launch(id, placement, reveal, window, cx);
                        }
                        Effect::Archive(id) => {
                            if let Some(summary) = this.sessions.summary_mut(id) {
                                summary.archived = true;
                            }
                            if let Some(view) = this.sessions.view(id).cloned() {
                                view.update(cx, |v, _| v.set_archived(true));
                            }
                            this.refresh_session_mark(id, cx);
                            // Dropping the session must drop its badge count now.
                            this.reconcile_dock_badge(cx);
                            if this.workspace.tab_of(id).is_some() {
                                this.close_pane(id, window, cx);
                            }
                        }
                    }
                    this.invalidate_chrome(cx);
                    cx.notify();
                    value
                });
                this.finish_app_call(call, result, cx);
            });
        })
        .detach();
    }
    fn authorize_app_call(&self, call: &Call, cx: &App) -> Result<(), String> {
        app::validate_operator(&call.action, &call.input)?;
        if call.request_id.is_empty()
            || call.request_id.len() > 128
            || !call
                .request_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("request ID must use letters, digits, underscores or hyphens".into());
        }
        let caller = self
            .sessions
            .view(call.session)
            .map(|v| v.read(cx))
            .filter(|v| v.settings().operator_enabled)
            .ok_or("Operator is not enabled for this thread.")?;
        if is_remote_path(&caller.summary().cwd) {
            return Err("Operator is not available on remote projects".into());
        }
        if call
            .input
            .get("project")
            .and_then(Value::as_str)
            .is_some_and(|p| !same_project(p, &caller.summary().cwd))
        {
            return Err("Operator can only access this thread's project.".into());
        }
        if (caller.app_read_only()
            || caller.settings().plan
            || caller.settings().access == monocode_core::agent::AccessMode::ReadOnly)
            && !api::read_only(&call.action)
        {
            return Err("This thread's access policy allows read-only app actions.".into());
        }
        Ok(())
    }
    fn handle_app_call(&mut self, call: Call, _: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.authorize_app_call(&call, cx) {
            let _ = call.reply.send(Err(error));
            return;
        }
        let store = self.store.clone();
        app_calls::begin(
            self,
            |this| &mut this.app_ledger,
            call,
            store,
            cx,
            |this, call, window, cx| this.dispatch_app_call(call, window, cx),
        );
    }
    fn app_target(
        &self,
        input: &Value,
        caller: i64,
        project: &str,
        manage: bool,
        cx: &App,
    ) -> Result<i64, String> {
        let id = session_id(input, "sessionId", &self.store)?;
        let summary = self
            .sessions
            .summary(id)
            .ok_or("Session was not found in this project")?;
        if !same_project(&summary.cwd, project) {
            return Err("Session is outside this project.".into());
        }
        if manage
            && (id == caller
                || self.orchestration_worker(id)
                || self
                    .monos
                    .as_ref()
                    .is_some_and(|m| m.read(cx).is_mono_session(id)))
        {
            return Err("Only other regular project sessions can be managed here".into());
        }
        Ok(id)
    }
    pub(crate) fn app_placement(
        &self,
        input: &Value,
        caller: i64,
        project: &str,
        cx: &App,
    ) -> Result<Placement, String> {
        let edge = match input["placement"].as_str().unwrap_or("tab") {
            "tab" => return Ok(None),
            "right" => Edge::Right,
            "down" => Edge::Bottom,
            _ => return Err("placement must be tab, right or down".into()),
        };
        let id = if input.get("besideSessionId").is_some() {
            session_id(input, "besideSessionId", &self.store)?
        } else {
            caller
        };
        if self.workspace.tab_of(id).is_none()
            || !self
                .session_metadata(id, cx)
                .is_some_and(|m| same_project(&m.summary.cwd, project))
        {
            return Err("besideSessionId must be an open session pane in this project".into());
        }
        Ok(Some((id, edge)))
    }
    pub(crate) fn app_place_launch(
        &mut self,
        id: i64,
        placement: Placement,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((target, edge)) =
            placement.filter(|(target, _)| self.workspace.tab_of(*target).is_some())
        {
            self.open(target, window, cx);
            let before = self.active_leaves();
            self.workspace.place(id, target, edge);
            self.begin_pane_motion(before, cx);
            self.fit_sidebar(cx);
            self.activate_session(id, window, cx);
        } else if reveal {
            self.open(id, window, cx);
        }
        self.reconcile_navigation(cx);
    }
    fn app_sessions_list(&self, project: &str, cx: &App) -> Value {
        let sessions = self
            .order
            .iter()
            .filter_map(|id| {
                let metadata = self.session_metadata(*id, cx)?;
                if !same_project(&metadata.summary.cwd, project)
                    || self
                        .monos
                        .as_ref()
                        .is_some_and(|m| m.read(cx).hidden_session(*id))
                    || self.orchestration_worker(*id)
                {
                    return None;
                }
                let live = self.sessions.view(*id).map(|v| v.read(cx));
                let model = live
                    .and_then(crate::conversation::Conversation::model_for_app_list)
                    .unwrap_or_else(|| self.sessions.details(*id).and_then(|m| m.model.as_deref()));
                let has_draft = live.is_some_and(|v| v.has_saved_draft() || !v.draft_is_empty(cx))
                    || self.sessions.is_draft(*id);
                Some(json!({
                    "id": id,
                    "sessionId": id,
                    "title": metadata.summary.title,
                    "harness": metadata.summary.provider,
                    "model": model,
                    "busy": metadata.busy,
                    "hasDraft": has_draft,
                    "archived": metadata.summary.archived,
                }))
            })
            .collect::<Vec<_>>();
        json!({"cwd": project, "sessions": sessions})
    }
    fn dispatch_app_call(&mut self, call: Call, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.authorize_app_call(&call, cx) {
            self.finish_app_call(call, Err(error), cx);
            return;
        }
        let Some(act) = Action::parse(&call.action) else {
            self.finish_app_call(call, Err("Unknown Operator action".into()), cx);
            return;
        };
        let Some(caller) = self.sessions.view(call.session).map(|v| v.read(cx)) else {
            self.finish_app_call(call, Err("Caller session is no longer active".into()), cx);
            return;
        };
        let project = caller.summary().cwd.clone();
        let provider = caller.summary().provider.clone();
        let inherited = caller.settings().clone();
        let input = call.input.clone();
        let name = call.action.clone();
        let result: Result<Value, String> = match act {
            Action::SessionsList => Ok(self.app_sessions_list(&project, cx)),
            Action::ModelsList => {
                let profiles = app_calls::catalog_profiles(
                    Some((&provider, &inherited.account)),
                    &project,
                    cx,
                );
                self.app_background(
                    call,
                    move |_| Ok((app::models_catalog(profiles)?, Effect::None)),
                    cx,
                );
                return;
            }
            Action::SessionsStart => {
                let parsed = (|| {
                    let prompt = app::prompt(&input)?;
                    let kind = Kind::parse(input["harness"].as_str().unwrap_or(&provider))
                        .ok_or("Unknown harness")?;
                    let placement = self.app_placement(&input, call.session, &project, cx)?;
                    let mut settings = inherited;
                    if kind.id() != provider {
                        settings.account = crate::accounts::get(cx)
                            .map(|center| center.read(cx).selected(kind, &project))
                            .unwrap_or_default();
                    }
                    Ok::<_, String>((prompt, kind, placement, settings))
                })();
                let (prompt, kind, placement, settings) = match parsed {
                    Ok(p) => p,
                    // Nothing exists yet, so a retry with this ID runs again.
                    Err(e) => {
                        self.app_ledger.release(call.session, &call.request_id);
                        let _ = call.reply.send(Err(e));
                        return;
                    }
                };
                let caller = call.session;
                let request = call.request_id.clone();
                let fingerprint = app::ledger::fingerprint(&name, &input);
                self.app_background(
                    call,
                    move |store| {
                        let app::Started {
                            summary,
                            settings,
                            fresh,
                        } = store.app_start_session(app::Start {
                            input: &input,
                            prompt: &prompt,
                            project: &project,
                            kind,
                            source_provider: &provider,
                            settings,
                            caller,
                            request: &request,
                            fingerprint: &fingerprint,
                            link_caller: true,
                        })?;
                        let draft = input["draft"].as_bool().unwrap_or(false);
                        let reveal = input["reveal"].as_bool().unwrap_or(false);
                        let value = json!({
                            "id": summary.id,
                            "sessionId": summary.id,
                            "cwd": project,
                            "harness": kind.id(),
                            "model": settings.model,
                            "submitted": !draft,
                            "draft": draft,
                            "accepted": true,
                        });
                        let effect = if fresh {
                            Effect::Start(Box::new((summary, settings, draft, reveal, placement)))
                        } else {
                            Effect::None
                        };
                        Ok((value, effect))
                    },
                    cx,
                );
                return;
            }
            Action::SessionsRead => {
                match self.app_target(&input, call.session, &project, false, cx) {
                    Ok(id) => {
                        let busy = self.session_metadata(id, cx).is_some_and(|m| m.busy);
                        let draft = self
                            .sessions
                            .view(id)
                            .is_some_and(|v| v.read(cx).has_saved_draft())
                            || self.sessions.is_draft(id);
                        let remote = self.remote.clone();
                        self.app_background(
                            call,
                            move |store| {
                                // Release the store before a remote session's
                                // host is asked for its blocks.
                                let read = locked(&store)?.app_conversation(id)?;
                                let page = read.page(
                                    &remote,
                                    monocode_core::store::REMOTE_READ_TIMEOUT,
                                    &input,
                                    busy,
                                    draft,
                                )?;
                                Ok((page, Effect::None))
                            },
                            cx,
                        );
                        return;
                    }
                    Err(e) => Err(e),
                }
            }
            Action::SessionsSend
            | Action::SessionsDraft
            | Action::SessionsStop
            | Action::SessionsArchive
            | Action::SessionsDelete => {
                match self
                    .app_target(&input, call.session, &project, true, cx)
                    .and_then(|id| {
                        self.ensure_session(id, cx)
                            .map(|view| (id, view))
                            .ok_or("Session not found".into())
                    }) {
                    Err(e) => Err(e),
                    Ok((id, view)) => {
                        if act == Action::SessionsDelete {
                            self.delete_session(id, window, cx);
                            if !self.deleting.contains(&id) {
                                self.finish_app_call(
                                    call,
                                    Err(self
                                        .error
                                        .clone()
                                        .unwrap_or("Could not delete session".into())),
                                    cx,
                                );
                                return;
                            }
                            let store = self.store.clone();
                            cx.spawn(async move |this, cx| {
                                store.flush_writes().await;
                                let result = cx
                                    .background_executor()
                                    .spawn(async move {
                                        if locked(&store)?.session(id)?.is_some() {
                                            Err("Could not delete session; its data was preserved"
                                                .into())
                                        } else {
                                            Ok(json!({"sessionId":id,"deleted":true}))
                                        }
                                    })
                                    .await;
                                let _ = this
                                    .update(cx, |this, cx| this.finish_app_call(call, result, cx));
                            })
                            .detach();
                            return;
                        } else if act == Action::SessionsArchive {
                            view.update(cx, |v, cx| v.stop_app_session(cx));
                            self.app_background(
                                call,
                                move |store| {
                                    store.remote().set_archived(id, true)?;
                                    Ok((
                                        json!({"sessionId":id,"archived":true}),
                                        Effect::Archive(id),
                                    ))
                                },
                                cx,
                            );
                            return;
                        } else if act == Action::SessionsStop {
                            view.update(cx, |v, cx| v.stop_app_session(cx));
                            Ok(json!({"sessionId":id,"stopped":true}))
                        } else {
                            view.update(cx, |v, cx| v.load(cx));
                            if !view.read(cx).ready_for_external(cx)
                                || view.read(cx).has_saved_draft()
                            {
                                Err("Session is busy, loading, or has an unsent draft. Its draft was preserved.".into())
                            } else {
                                match app::prompt(&input) {
                                    Err(e) => Err(e),
                                    Ok(prompt) => {
                                        view.update(cx, |v, cx| {
                                            if act == Action::SessionsDraft {
                                                v.save_app_draft(prompt, cx)
                                            } else {
                                                v.install_transfer(
                                                    v.settings().clone(),
                                                    Some(prompt),
                                                    cx,
                                                )
                                            }
                                        });
                                        Ok(json!({
                                            "sessionId": id,
                                            "submitted": act == Action::SessionsSend,
                                            "saved": act == Action::SessionsDraft,
                                        }))
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Action::NotesList | Action::NotesRead | Action::NotesWrite => {
                let caller = call.session;
                let request = call.request_id.clone();
                self.app_background(
                    call,
                    move |store| {
                        Ok((
                            app::notes_action(
                                &*locked(&store)?,
                                caller,
                                &request,
                                &name,
                                &input,
                                &[project],
                            )?,
                            Effect::None,
                        ))
                    },
                    cx,
                );
                return;
            }
            Action::FoldersList => {
                let folders = self
                    .groups
                    .get(&project)
                    .map(|groups| {
                        groups
                            .folders
                            .iter()
                            .map(|f| json!({"id": f.id, "name": f.name, "sessionIds": f.session_ids}))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok(json!({"cwd": project, "folders": folders}))
            }
            Action::FoldersMove => match self.app_target(&input, call.session, &project, false, cx)
            {
                Err(e) => Err(e),
                Ok(id) => {
                    let folder = app::optional_text(&input, "folderId", 256);
                    let name = app::optional_text(&input, "newFolderName", 100);
                    match folder.and_then(|f| name.map(|n| (f, n))) {
                        Err(e) => Err(e),
                        Ok((folder, name)) => {
                            if folder.is_some() == name.is_some() {
                                Err("Supply exactly one of folderId or newFolderName".into())
                            } else if folder.as_ref().is_some_and(|folder| {
                                self.groups
                                    .get(&project)
                                    .is_none_or(|groups| groups.folder(folder).is_none())
                            }) {
                                Err("Folder not found".into())
                            } else {
                                let mut placed = None;
                                let write = self.change_project_groups(&project, cx, |groups| {
                                    let folder = match name {
                                        Some(name) => {
                                            let folder = groups
                                                .create_folder(
                                                    &[id],
                                                    monocode_core::util::ids::new_id(),
                                                )
                                                .unwrap();
                                            groups.rename_folder(&folder, &name);
                                            folder
                                        }
                                        None => folder.unwrap(),
                                    };
                                    groups.add_to_folder(&folder, id);
                                    let name = groups.folder(&folder).unwrap().name.clone();
                                    placed = Some(json!({
                                        "sessionId": id,
                                        "folderId": folder,
                                        "folderName": name,
                                    }));
                                });
                                self.invalidate_chrome(cx);
                                cx.notify();
                                cx.spawn(async move |this, cx| {
                                    let result = write.await.map(|()| placed.unwrap());
                                    let _ = this.update(cx, |this, cx| {
                                        this.finish_app_call(call, result, cx)
                                    });
                                })
                                .detach();
                                return;
                            }
                        }
                    }
                }
            },
            Action::WorktreesList | Action::WorktreesCreate => {
                self.app_background(
                    call,
                    move |_| {
                        let root = std::path::Path::new(&project);
                        let value = if act == Action::WorktreesList {
                            let snapshot = monocode_core::git::snapshot(root)?;
                            json!({
                                "worktrees": snapshot
                                    .worktrees
                                    .iter()
                                    .map(worktree_json)
                                    .collect::<Vec<_>>(),
                                "branches": snapshot
                                    .branches
                                    .iter()
                                    .map(|b| json!({"name": b.name, "remote": b.remote}))
                                    .collect::<Vec<_>>(),
                            })
                        } else {
                            let branch = app::text(&input, "branch", 400)?;
                            let base = app::optional_text(&input, "base", 400)?;
                            let existing = input["existing"].as_bool().unwrap_or(false);
                            if existing && base.is_some() {
                                return Err("base cannot be set for an existing branch".into());
                            }
                            worktree_json(&monocode_core::git::create_project_worktree(
                                root,
                                &branch,
                                base.as_deref(),
                                existing,
                            )?)
                        };
                        Ok((value, Effect::None))
                    },
                    cx,
                );
                return;
            }
            _ => Err("Unknown Operator action".into()),
        };
        self.finish_app_call(call, result, cx);
    }
}
fn worktree_json(tree: &monocode_core::git::Worktree) -> Value {
    json!({
        "path": tree.path,
        "branch": tree.branch,
        "head": tree.head,
        "main": tree.main,
        "missing": tree.missing,
    })
}
fn session_id(input: &Value, key: &str, store: &Database) -> Result<i64, String> {
    match input.get(key) {
        Some(Value::String(id)) => store.resolve_session_id_cached(id),
        Some(value) => value.as_i64().ok_or_else(|| format!("Provide {key}")),
        None => Err(format!("Provide {key}")),
    }
}
