//! Capability-checked app actions used by Mono provider subprocesses.
use super::{Monos, panels::Route};
use crate::{
    app_calls,
    store::{Database, locked},
};
use gpui::{App, Context, Window};
use monocode_core::agent::Settings;
use monocode_core::mono::cards::{Card, LaunchState};
use monocode_core::mono::{
    self, Document, Launch, Mono,
    api::Action,
    bridge::Call,
    files,
    habits::{self, Habit},
    memory,
};
use monocode_core::{
    app_access as app, provider::Kind, session_groups::Groups, store::Session, time::now_ms,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

pub(super) struct State {
    pub(super) bridge: Option<mono::bridge::Server>,
    pub(super) _bridge_task: Option<gpui::Task<()>>,
    pub(super) completion_work: HashSet<(String, mono::Origin)>,
    pub(super) ledger: monocode_core::app_access::ledger::Ledger,
    /// When expired receipts are next deleted from the store.
    pub(super) receipts_due: Option<std::time::Instant>,
    /// Remote launch watch: whether a pass is running, when the last began,
    /// and each unconfirmed launch's latest error.
    pub(super) launch_watching: bool,
    pub(super) launch_watched: Option<std::time::Instant>,
    pub(super) launch_errors: HashMap<i64, String>,
}

impl State {
    pub(super) fn new(
        bridge: Option<mono::bridge::Server>,
        _bridge_task: Option<gpui::Task<()>>,
    ) -> Self {
        Self {
            bridge,
            _bridge_task,
            completion_work: HashSet::new(),
            ledger: monocode_core::app_access::ledger::Ledger::new(
                1024,
                monocode_core::store::keys::app_receipt,
            ),
            receipts_due: None,
            launch_watching: false,
            launch_watched: None,
            launch_errors: HashMap::new(),
        }
    }

    pub(super) fn environment(&self, session: i64) -> HashMap<String, String> {
        self.bridge
            .as_ref()
            .map(|b| b.environment(session))
            .unwrap_or_default()
    }
}
enum Effect {
    Card(Value),
    None,
    Start(
        Session,
        Box<Settings>,
        String,
        bool,
        Option<(i64, crate::pane_layout::Edge)>,
    ),
    Groups(String, Groups),
    Document(Document),
}
/// Why an action failed, and whether it changed anything before it did.
struct Failure {
    error: String,
    committed: bool,
}
impl Failure {
    fn committed(error: String) -> Self {
        Self {
            error,
            committed: true,
        }
    }
    fn uncommitted(error: String) -> Self {
        Self {
            error,
            committed: false,
        }
    }
}
fn text(v: &Value, key: &str, max: usize) -> Result<String, String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.len() <= max)
        .map(str::to_owned)
        .ok_or_else(|| format!("Provide {key} (up to {max} bytes)"))
}
/// Session handles are nonzero; remote sessions' handles are negative.
fn id(v: &Value, key: &str) -> Result<i64, String> {
    v.get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
        .filter(|n| *n != 0)
        .ok_or_else(|| format!("Provide {key}"))
}
fn flag(v: &Value, key: &str, default: bool) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(default)
}
/// A Mono's folder takes the same hue from the session-group palette, the
/// project one. Indigo, the one Mono colour that palette lacks, files under
/// purple.
fn folder_color(color: u32) -> Option<usize> {
    use monocode_core::project_appearance::COLORS;
    const PURPLE: usize = 6;
    COLORS
        .iter()
        .position(|c| *c == color)
        .or(mono::COLORS_MONO.contains(&color).then_some(PURPLE))
}
/// How often expired receipts are deleted from the store.
const RECEIPT_SWEEP: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
impl Monos {
    /// Deletes expired app receipts on the first call and then once a day.
    pub(super) fn sweep_receipts(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if self.host.receipts_due.is_some_and(|due| now < due) {
            return;
        }
        self.host.receipts_due = Some(now + RECEIPT_SWEEP);
        let store = self.store.clone();
        cx.background_executor()
            .spawn(async move {
                let swept =
                    locked(&store).and_then(|db| app::ledger::forget_expired(&db, now_ms()));
                if let Err(error) = swept {
                    eprintln!("Cannot delete expired app receipts: {error}");
                }
            })
            .detach();
    }
    fn app_caller(&self, call: &Call) -> Result<Mono, String> {
        let mono = self
            .roster
            .data
            .of_session(call.session)
            .or_else(|| {
                self.scheduler
                    .running
                    .get(&call.session)
                    .and_then(|r| self.roster.get(&r.mono))
            })
            .cloned()
            .ok_or("This Mono no longer owns an active app capability")?;
        if matches!(
            Action::parse(&call.action),
            Some(
                Action::HabitsAdd | Action::HabitsUpdate | Action::HabitsRun | Action::HabitsRemove
            )
        ) && self.scheduler.running.contains_key(&call.session)
        {
            return Err("A habit run cannot schedule more runs".into());
        }
        Ok(mono)
    }
    fn finish_call(&mut self, call: Call, result: Result<Value, String>, cx: &mut Context<Self>) {
        let Some((key, receipt)) = app_calls::settle(&mut self.host.ledger, &call, &result) else {
            let _ = call.reply.send(result);
            return;
        };
        let store = self.store.clone();
        self.roster.writes.push(cx, async move |_, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move { app_calls::store_receipt(&store, &key, &receipt) })
                .await;
            let _ = call.reply.send(saved.and(result));
        });
    }
    /// Answers a failure that changed nothing without a receipt, so a retry
    /// with the same request ID runs the action again instead of replaying it.
    fn finish_uncommitted(&mut self, call: Call, error: String) {
        self.host.ledger.release(call.session, &call.request_id);
        let _ = call.reply.send(Err(error));
    }
    fn call_work(
        &mut self,
        call: Call,
        mono_id: String,
        work: impl FnOnce(Database) -> Result<(Value, Effect), String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.call_work_retryable(
            call,
            mono_id,
            move |store| work(store).map_err(Failure::committed),
            cx,
        );
    }
    fn call_work_retryable(
        &mut self,
        call: Call,
        mono_id: String,
        work: impl FnOnce(Database) -> Result<(Value, Effect), Failure> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move { work(store) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let result = result.map(|(value, effect)| {
                    match effect {
                        Effect::None => (),
                        Effect::Card(value) => {
                            this.hold_card(call.session, &mono_id, value);
                            this.save(cx);
                        }
                        Effect::Document(document) => {
                            let id = document.id.clone();
                            if let Some(m) = this.roster.get_mut(&mono_id) {
                                match m.documents.iter_mut().find(|d| d.id == id) {
                                    Some(old) => *old = document.clone(),
                                    None => m.documents.push(document.clone()),
                                }
                            }
                            // Reload the written body if open; the reader only
                            // rebuilds when its body or creation time changed.
                            this.surfaces.docs.work.documents.remove(&id);
                            if this.roster.active.as_deref() == Some(mono_id.as_str())
                                && this.surfaces.overview.route == Some(Route::Document(id.clone()))
                            {
                                this.open_document(&id, cx);
                            }
                            this.hold_card(call.session, &mono_id, json!({"id":monocode_core::util::ids::new_id(),"type":"document","documentId":id,"title":document.title,"summary":document.summary}));
                            this.save(cx);
                        }
                        Effect::Groups(project, groups) => {
                            let _ = this.owner.update(cx, |owner, cx| {
                                owner.mono_apply_groups(project, groups, cx)
                            });
                        }
                        Effect::Start(summary, _, _, _, _)
                            if this.roster.get(&mono_id).is_some_and(|mono| {
                                mono.launches.iter().any(|l| l.session_id == summary.id)
                            }) => {}
                        Effect::Start(summary, settings, _prompt, draft, placement) => {
                            let id = summary.id;
                            let caller = call.session;
                            let origin = this
                                .roster
                                .chats
                                .values()
                                .chain(this.scheduler.running.values().map(|r| &r.view))
                                .find(|v| v.read(cx).summary().id == caller)
                                .map(|v| v.read(cx).mono_turn())
                                .unwrap_or(0);
                            if let Some(mono) = this.roster.get_mut(&mono_id) {
                                mono.launches.push(Launch {
                                    session_id: id,
                                    cwd: summary.cwd.clone(),
                                    title: summary.title.clone(),
                                    harness: summary.provider.clone(),
                                    model: settings.model.clone(),
                                    origin: mono::Origin {
                                        session: caller,
                                        turn: origin,
                                    },
                                    notify_on_complete: flag(
                                        &call.input,
                                        "notifyOnComplete",
                                        !draft,
                                    ),
                                    completed: false,
                                    dismissed: false,
                                });
                            }
                            let _ = this.owner.update(cx, |owner, cx| {
                                owner.mono_install_app(summary, *settings, draft, cx)
                            });
                            this.save(cx);
                            this.group_launch(&mono_id, id, cx);
                            // Mono launches stay in the background even if the
                            // agent asks to reveal a tab. Only an explicit
                            // split places a new session in the workspace.
                            if placement.is_some() {
                                let _ = this.owner.update(cx, |owner, cx| {
                                    owner.app_place_launch(id, placement, true, window, cx)
                                });
                            }
                        }
                    }
                    this.reload_files(&mono_id, cx);
                    this.refresh_cards(cx);
                    this.changed(cx);
                    value
                });
                match result {
                    Err(Failure {
                        error,
                        committed: false,
                    }) => this.finish_uncommitted(call, error),
                    result => this.finish_call(call, result.map_err(|f| f.error), cx),
                }
            });
        })
        .detach();
    }
    pub(super) fn app_call(&mut self, call: Call, cx: &mut Context<Self>) {
        if let Err(error) = self
            .app_caller(&call)
            .and_then(|_| mono::api::validate(&call.action, &call.input))
        {
            let _ = call.reply.send(Err(error));
            return;
        }
        let store = self.store.clone();
        app_calls::begin(
            self,
            |this| &mut this.host.ledger,
            call,
            store,
            cx,
            |this, call, window, cx| match this.app_caller(&call) {
                Ok(mono) => this.app_call_ready(call, mono, window, cx),
                Err(error) => {
                    // Capabilities may have been revoked while storage was busy.
                    this.host.ledger.release(call.session, &call.request_id);
                    let _ = call.reply.send(Err(error));
                }
            },
        );
    }
    fn app_call_ready(
        &mut self,
        call: Call,
        mono: Mono,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !call.input.is_object() {
            self.finish_call(call, Err("Input must be a JSON object".into()), cx);
            return;
        }
        let mut input = call.input.clone();
        let name = call.action.clone();
        let Some(action) = Action::parse(&name) else {
            self.finish_call(
                call,
                Err("Unknown action. Run app help to see supported actions".into()),
                cx,
            );
            return;
        };
        // A session it starts without naming a model takes the one set for
        // its sessions, if any; the receipt still keys on what it sent.
        if action == Action::SessionsStart
            && let Some(subsessions) = &mono.subsessions
        {
            subsessions.fill(&mut input);
        }
        let root = self.root.clone();
        let target = mono.id.clone();
        let project = if action.spec().takes_project() {
            match mono.project(input.get("project").and_then(Value::as_str)) {
                Ok(p) => p,
                Err(e) => {
                    self.finish_call(call, Err(e), cx);
                    return;
                }
            }
        } else {
            String::new()
        };
        let hidden = self.roster.data.hidden_sessions.clone();
        let source = self
            .roster
            .chats
            .get(&mono.id)
            .or_else(|| self.scheduler.running.get(&call.session).map(|r| &r.view))
            .cloned();
        let result = match action {
            Action::ModelsList => {
                let asker = source.as_ref().map(|s| {
                    let view = s.read(cx);
                    (
                        view.summary().provider.clone(),
                        view.settings().account.clone(),
                    )
                });
                let profiles = crate::app_calls::catalog_profiles(
                    asker.as_ref().map(|(p, a)| (p.as_str(), a)),
                    &project,
                    cx,
                );
                self.call_work(
                    call,
                    target,
                    move |_| Ok((app::models_catalog(profiles)?, Effect::None)),
                    cx,
                );
                return;
            }
            Action::SessionsStart => {
                let parsed = (|| {
                    let prompt = app::prompt(&input)?;
                    let provider = input["harness"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| {
                            source
                                .as_ref()
                                .map(|v| v.read(cx).summary().provider.clone())
                        })
                        .unwrap_or_else(|| "codex".into());
                    let kind = Kind::parse(&provider).ok_or("Unknown provider")?;
                    let source_provider = source
                        .as_ref()
                        .map(|v| v.read(cx).summary().provider.clone())
                        .unwrap_or_else(|| provider.clone());
                    let mut settings = source
                        .as_ref()
                        .map(|v| v.read(cx).mono_launch_settings())
                        .unwrap_or_default();
                    if source
                        .as_ref()
                        .is_none_or(|v| v.read(cx).summary().cwd != project)
                    {
                        settings.worktree_cwd = None;
                    }
                    if source_provider != provider {
                        settings.account = crate::accounts::get(cx)
                            .map(|center| center.read(cx).selected(kind, &project))
                            .unwrap_or_default();
                    }
                    let placement = self
                        .owner
                        .update(cx, |owner, cx| {
                            owner.app_placement(&input, call.session, &project, cx)
                        })
                        .map_err(|e| e.to_string())??;
                    let remote = self
                        .owner
                        .read_with(cx, |owner, _| owner.remote_connections())
                        .map_err(|e| e.to_string())?;
                    Ok::<_, String>((prompt, kind, source_provider, settings, placement, remote))
                })();
                let (prompt, kind, source_provider, settings, placement, remote) = match parsed {
                    Ok(value) => value,
                    // Nothing exists yet, so a retry runs again.
                    Err(error) => {
                        self.finish_uncommitted(call, error);
                        return;
                    }
                };
                let draft = flag(&input, "draft", false);
                let request = call.request_id.clone();
                let caller = call.session;
                let fingerprint = app::ledger::fingerprint(&name, &input);
                self.call_work_retryable(
                    call,
                    target,
                    move |store| {
                        if project.starts_with("remote://") {
                            crate::runtime::remote::check_launch(&remote, &project, kind.id())
                                .map_err(Failure::uncommitted)?;
                        }
                        let app::Started {
                            summary,
                            settings,
                            fresh,
                        } = store
                            .app_start_session(app::Start {
                                input: &input,
                                prompt: &prompt,
                                project: &project,
                                kind,
                                source_provider: &source_provider,
                                settings,
                                caller,
                                request: &request,
                                fingerprint: &fingerprint,
                                link_caller: false,
                            })
                            .map_err(Failure::uncommitted)?;
                        let reservation = monocode_core::store::keys::app_launch(caller, &request);
                        // Removes a child nothing was sent for, with its
                        // reservation, so the request ID is unused again.
                        let forget = |error: String, id: i64| {
                            let cleanup = locked(&store).and_then(|db| {
                                let recordings = db.delete(id)?;
                                db.delete_settings(std::slice::from_ref(&reservation), None)?;
                                Ok(recordings)
                            });
                            match cleanup {
                                Ok(recordings) => {
                                    recordings.forget();
                                    Failure::uncommitted(error)
                                }
                                Err(cleanup) => Failure::committed(format!(
                                    "{error} Session {id} was left behind and could not be removed: {cleanup}"
                                )),
                            }
                        };
                        let mut value =
                            json!({"sessionId":summary.id,"accepted":true,"project":project});
                        if project.starts_with("remote://") {
                            // Send the first turn now, from here: a Mono's
                            // children are hidden, and no view may ever load.
                            if let Err(error) =
                                crate::runtime::remote::send_app_launch(&remote, &store, summary.id)
                            {
                                let unsent = locked(&store)
                                    .and_then(|db| db.remote_session(summary.id))
                                    .ok()
                                    .flatten()
                                    .and_then(|r| r.launch)
                                    .is_some_and(|launch| !launch.offered);
                                if fresh && unsent {
                                    // Nothing reached the host, as when the
                                    // start check fails.
                                    return Err(forget(
                                        format!("Cannot start a session on its machine: {error}"),
                                        summary.id,
                                    ));
                                }
                                // Offered, so the host may have it.
                                value["started"] = json!(false);
                                value["status"] = json!(format!(
                                    "The machine has not confirmed the first turn yet ({error}). It is offered again for {} minutes; if it never starts, you are told.",
                                    crate::monos::LAUNCH_START_MINUTES
                                ));
                            } else {
                                value["started"] = json!(true);
                            }
                        }
                        Ok((
                            value,
                            Effect::Start(summary, Box::new(settings), prompt, draft, placement),
                        ))
                    },
                    cx,
                );
                return;
            }
            Action::SessionsList | Action::SessionsRead => {
                let (busy, remote) = self
                    .owner
                    .upgrade()
                    .map(|owner| {
                        let owner = owner.read(cx);
                        (
                            owner.mono_busy_sessions(cx),
                            Some(owner.remote_connections()),
                        )
                    })
                    .unwrap_or_default();
                self.call_work(call,target,move|store|{
                    let db=locked(&store)?;let all=db.sessions()?;
                    let sessions:Vec<_>=all.iter().filter(|s|!hidden.contains(&s.id)&&s.cwd==project).collect();
                    if action==Action::SessionsList {
                        let drafts=db.draft_sessions()?;let metadata=db.mobile_session_metadata()?;
                        return Ok((json!({"cwd":project,"sessions":sessions.iter().map(|s|json!({"id":s.id,"sessionId":s.id,"title":s.title,"harness":s.provider,"model":metadata.get(&s.id).and_then(|m|m.model.clone()),"busy":busy.contains(&s.id),"hasDraft":drafts.contains(&s.id),"archived":s.archived})).collect::<Vec<_>>()}),Effect::None));
                    }
                    let session=if let Some(id)=input["sessionId"].as_str(){db.resolve_session_id(id)?}else{id(&input,"sessionId")?};
                    if !sessions.iter().any(|s|s.id==session){return Err("Session is outside the assigned project".into());}
                    let draft=db.draft_sessions()?.contains(&session);
                    let read=db.app_conversation(session)?;
                    // Release the store before a remote session's host is
                    // asked for its blocks.
                    drop(db);
                    let remote=remote.ok_or("The window is closing")?;
                    let value=read.page(&remote,monocode_core::store::REMOTE_READ_TIMEOUT,&input,busy.contains(&session),draft)?;
                    Ok((value,Effect::None))
                },cx);
                return;
            }
            Action::SessionsSend
            | Action::SessionsDraft
            | Action::SessionsStop
            | Action::SessionsArchive
            | Action::SessionsDelete => {
                let session = match id(&input, "sessionId") {
                    Ok(id) => id,
                    Err(e) => {
                        self.finish_call(call, Err(e), cx);
                        return;
                    }
                };
                let owner = self.owner.upgrade();
                let inside = owner.as_ref().is_some_and(|owner| {
                    owner
                        .read(cx)
                        .mono_session_view(session, cx)
                        .is_some_and(|v| {
                            monocode_core::files::path_key(&v.cwd)
                                == monocode_core::files::path_key(&project)
                        })
                });
                let Some(owner) = owner.filter(|_| inside) else {
                    self.finish_call(
                        call,
                        Err("Session is outside the assigned project".into()),
                        cx,
                    );
                    return;
                };
                if matches!(action, Action::SessionsSend | Action::SessionsDraft) {
                    // Only a session it drives needs its conversation loaded.
                    let Some(view) =
                        owner.update(cx, |owner, cx| owner.ensure_session(session, cx))
                    else {
                        self.finish_call(
                            call,
                            Err("Session is outside the assigned project".into()),
                            cx,
                        );
                        return;
                    };
                    if view.read(cx).is_busy()
                        || view.read(cx).mono_external_pending()
                        || !view.read(cx).input().read(cx).text().trim().is_empty()
                    {
                        self.finish_call(
                            call,
                            Err("Session is busy or has an unsent draft".into()),
                            cx,
                        );
                        return;
                    }
                    match text(&input, "prompt", 65536) {
                        Ok(prompt) => {
                            let sent = view.update(cx, |v, cx| {
                                v.mono_external_send(prompt, action == Action::SessionsDraft, cx)
                            });
                            if let Err(e) = sent {
                                self.finish_call(call, Err(e), cx);
                                return;
                            }
                            if flag(&input, "notifyOnComplete", false) {
                                if let Some(m) = self.roster.get_mut(&mono.id) {
                                    let origin =
                                        source.map(|v| v.read(cx).mono_turn()).unwrap_or(0);
                                    if let Some(launch) =
                                        m.launches.iter_mut().find(|l| l.session_id == session)
                                    {
                                        launch.completed = false;
                                        launch.dismissed = false;
                                        launch.notify_on_complete = true;
                                        launch.origin = mono::Origin {
                                            session: call.session,
                                            turn: origin,
                                        };
                                    } else {
                                        let summary = view.read(cx).summary();
                                        m.launches.push(Launch {
                                            session_id: session,
                                            cwd: summary.cwd.clone(),
                                            title: summary.title.clone(),
                                            harness: summary.provider.clone(),
                                            model: view.read(cx).mono_model(),
                                            origin: mono::Origin {
                                                session: call.session,
                                                turn: origin,
                                            },
                                            notify_on_complete: true,
                                            completed: false,
                                            dismissed: false,
                                        });
                                    }
                                }
                                self.save(cx);
                            }
                            Ok(json!({"accepted":true}))
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    for m in &mut self.roster.data.monos {
                        for launch in &mut m.launches {
                            if launch.session_id == session {
                                launch.dismissed = true;
                            }
                        }
                    }
                    self.save(cx);
                    if action == Action::SessionsStop {
                        if let Some(view) = owner.read(cx).mono_session_entity(session) {
                            view.update(cx, |v, cx| v.stop_if_busy(cx));
                        }
                    } else {
                        let delete = action == Action::SessionsDelete;
                        let owner = self.owner.clone();
                        let handle = window.window_handle();
                        let app: &mut App = cx;
                        app.defer(move |cx| {
                            let _ = handle.update(cx, |_, window, cx| {
                                let _ = owner.update(cx, |owner, cx| {
                                    owner.mono_remove(session, delete, window, cx)
                                });
                            });
                        });
                    }
                    Ok(json!({"accepted":true}))
                }
            }
            Action::FoldersList => Ok(json!(
                self.owner
                    .upgrade()
                    .map(|o| o.read(cx).mono_groups(&project))
                    .unwrap_or_default()
                    .folders
            )),
            Action::FoldersMove => {
                let session = match id(&input, "sessionId") {
                    Ok(id) => id,
                    Err(e) => {
                        self.finish_call(call, Err(e), cx);
                        return;
                    }
                };
                let allowed = self.owner.upgrade().is_some_and(|o| {
                    o.read(cx)
                        .mono_session_view(session, cx)
                        .is_some_and(|v| v.cwd == project)
                });
                if !allowed {
                    self.finish_call(call, Err("Session is outside this project".into()), cx);
                    return;
                }
                let mut groups = self
                    .owner
                    .upgrade()
                    .map(|o| o.read(cx).mono_groups(&project))
                    .unwrap_or_default();
                if let Some(name) = input.get("newFolderName").and_then(Value::as_str) {
                    if let Some(folder) =
                        groups.create_folder(&[session], monocode_core::util::ids::new_id())
                    {
                        groups.rename_folder(&folder, name);
                    }
                } else if let Some(folder) = input.get("folderId").and_then(Value::as_str) {
                    if groups.folder(folder).is_none() {
                        self.finish_call(call, Err("Folder not found".into()), cx);
                        return;
                    }
                    groups.add_to_folder(folder, session);
                } else {
                    groups.remove_sessions(&[session]);
                }
                self.call_work(
                    call,
                    target,
                    move |store| {
                        locked(&store)?.save_groups(&project, &groups)?;
                        Ok((json!({"moved":true}), Effect::Groups(project, groups)))
                    },
                    cx,
                );
                return;
            }
            Action::ArtifactsList => Ok(json!(
                mono.documents
                    .iter()
                    .filter(|d| input
                        .get("kind")
                        .and_then(Value::as_str)
                        .is_none_or(|k| k == d.kind))
                    .skip(input.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize)
                    .take(
                        input
                            .get("limit")
                            .and_then(Value::as_u64)
                            .unwrap_or(50)
                            .min(200) as usize
                    )
                    .map(|d| json!({
                        "id": d.id,
                        "kind": d.kind,
                        "title": d.title,
                        "summary": d.summary,
                        "createdAt": d.created_at,
                        "updatedAt": d.updated_at,
                    }))
                    .collect::<Vec<_>>()
            )),
            Action::ArtifactsRead => {
                let Some(id) = input.get("id").and_then(Value::as_str).map(str::to_owned) else {
                    self.finish_call(call, Err("Document not found".into()), cx);
                    return;
                };
                let Some(document) = mono.documents.iter().find(|d| d.id == id).cloned() else {
                    self.finish_call(call, Err("Document not found".into()), cx);
                    return;
                };
                let native = mono.native_document(&id).is_some();
                let visual = document.kind == "visual";
                if visual && !document.body.is_empty() {
                    Ok(json!(document))
                } else {
                    let mono_id = mono.id.clone();
                    let session = mono.session_id;
                    self.call_work(
                        call,
                        target,
                        move |store| {
                            let db = locked(&store)?;
                            let document = if native {
                                Document {
                                    body: db.mono_body(&mono_id, &id)?.unwrap_or_default(),
                                    ..document
                                }
                            } else if visual {
                                session
                                    .map(|session| db.mono_visual(session, &id))
                                    .transpose()?
                                    .flatten()
                                    .ok_or("Document not found")?
                            } else {
                                db.mono_document(&id)?.ok_or("Document not found")?
                            };
                            Ok((json!(document), Effect::None))
                        },
                        cx,
                    );
                    return;
                }
            }
            Action::ChatCard => {
                let mut card = match mono::cards::parse(&input) {
                    Ok(c) => c,
                    Err(e) => {
                        self.finish_call(call, Err(e), cx);
                        return;
                    }
                };
                card.set_id(monocode_core::util::ids::new_id());
                if let Card::Session {
                    session_id,
                    title,
                    state,
                    ..
                } = &mut card
                {
                    let view = self
                        .owner
                        .upgrade()
                        .and_then(|o| o.read(cx).mono_session_view(*session_id, cx))
                        .filter(|v| mono.works_on(&v.cwd));
                    let Some(view) = view else {
                        self.finish_call(
                            call,
                            Err("Session is outside assigned projects".into()),
                            cx,
                        );
                        return;
                    };
                    *title = Some(view.title);
                    *state = Some(LaunchState::of_summary(
                        view.needs_input,
                        view.busy,
                        view.has_messages,
                    ));
                }
                if let Card::Pr { repo, number, .. } = &card {
                    let cwd = mono.projects.first().cloned().unwrap_or_else(|| {
                        monocode_core::util::env::home()
                            .map_or(".".into(), |home| home.display().to_string())
                    });
                    let (repo, number) = (repo.clone(), *number);
                    self.call_work(
                        call,
                        target,
                        move |_| {
                            let details = mono::cards::pull_request(&cwd, repo.as_deref(), number)?;
                            card.set_pull_request(&details);
                            let value = card.to_value();
                            Ok((value.clone(), Effect::Card(value)))
                        },
                        cx,
                    );
                    return;
                }
                let card = card.to_value();
                self.hold_card(call.session, &mono.id, card.clone());
                self.save(cx);
                Ok(card)
            }
            Action::ArtifactsWrite => {
                let kind = input
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("document");
                if kind == "html" {
                    Err("HTML artifacts are no longer supported. Write kind document, and show charts or visuals with visual_show in your reply.".into())
                } else if !["document", "markdown"].contains(&kind) {
                    Err("Use kind document".into())
                } else {
                    match text(&input, "title", 512)
                        .and_then(|title| Ok((title, text(&input, "body", 512 * 1024)?)))
                    {
                        Err(e) => Err(e),
                        Ok((title, body)) => {
                            let id = input
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                .unwrap_or_else(monocode_core::util::ids::new_id);
                            let now = now_ms();
                            let document = Document {
                                id: id.clone(),
                                kind: kind.into(),
                                title,
                                summary: input
                                    .get("summary")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .chars()
                                    .take(4000)
                                    .collect(),
                                body,
                                created_at: mono
                                    .documents
                                    .iter()
                                    .find(|d| d.id == id)
                                    .map(|d| d.created_at)
                                    .unwrap_or(now),
                                updated_at: now,
                            };
                            let mono_id = mono.id.clone();
                            self.call_work(
                                call,
                                target,
                                move |store| {
                                    locked(&store)?.save_mono_body(
                                        &mono_id,
                                        &document.id,
                                        &document.body,
                                    )?;
                                    let reply = json!(document);
                                    Ok((
                                        reply,
                                        Effect::Document(Document {
                                            body: String::new(),
                                            ..document
                                        }),
                                    ))
                                },
                                cx,
                            );
                            return;
                        }
                    }
                }
            }
            Action::SoulRead
            | Action::SoulUpdate
            | Action::MemoryRead
            | Action::MemorySearch
            | Action::MemoryAdd
            | Action::MemoryReplace
            | Action::MemoryRemove
            | Action::HabitsList
            | Action::HabitsAdd
            | Action::HabitsUpdate
            | Action::HabitsRun
            | Action::HabitsRemove
            | Action::NotesList
            | Action::NotesRead
            | Action::NotesWrite
            | Action::WorktreesList
            | Action::WorktreesCreate => {
                let caller = call.session;
                let request = call.request_id.clone();
                let projects = mono.projects.clone();
                let legacy = mono.legacy_project_hint().map(str::to_owned);
                self.call_work(call,target.clone(),move|store|{
                    let value=match action{
                        Action::SoulRead=>json!(files::read(&root,&target,legacy.as_deref(),"SOUL.md")?),
                        Action::SoulUpdate=>{let body=input.get("text").and_then(Value::as_str).filter(|t|t.len()<=128*1024).ok_or("Provide text")?;let expected=text(&input,"expectedHash",128)?;json!({"hash":files::save(&root,&target,legacy.as_deref(),"SOUL.md",body,Some(&expected))?})},
                        Action::MemoryRead=>json!(memory::read_for(&root,&target,legacy.as_deref(),input.get("topic").and_then(Value::as_str))?),
                        Action::MemorySearch=>json!(memory::search_for(&root,&target,legacy.as_deref(),&text(&input,"query",4000)?,input.get("since").and_then(Value::as_str))?),
                        Action::MemoryAdd|Action::MemoryReplace|Action::MemoryRemove=>{let entry=if action==Action::MemoryRemove{None}else{Some(memory::entry(&text(&input,"fact",4000)?,&memory::date(),input.get("until").and_then(Value::as_str))?)};let find=input.get("find").and_then(Value::as_str).unwrap_or_default();let hash=memory::edit_for(&root,&target,legacy.as_deref(),input.get("topic").and_then(Value::as_str),|old|if action==Action::MemoryAdd{Ok(memory::add(old,entry.as_deref().unwrap()))}else{memory::replace(old,find,entry.as_deref(),&memory::date())})?;json!({"hash":hash})},
                        Action::HabitsList=>json!(habits::load_for(&root,&target,legacy.as_deref())?),
                        Action::HabitsAdd=>{let schedule:habits::Schedule=serde_json::from_value(input.get("schedule").cloned().ok_or("Provide schedule")?).map_err(|e|e.to_string())?;let name=input.get("name").and_then(Value::as_str).ok_or("Provide name")?;let h=Habit::new(name.into(),text(&input,"instructions",habits::INSTRUCTIONS_MAX)?,schedule,now_ms())?;habits::update_for(&root,&target,legacy.as_deref(),|all|{all.push(h.clone());Ok(())})?;json!(h)},
                        Action::HabitsUpdate|Action::HabitsRun|Action::HabitsRemove=>{let id=text(&input,"id",128)?;habits::update_for(&root,&target,legacy.as_deref(),|all|{let index=all.iter().position(|h|h.id==id).ok_or("Habit not found")?;if action==Action::HabitsRemove{all.remove(index);return Ok(json!({"removed":true}));}let h=&mut all[index];if action==Action::HabitsRun{h.run_requested=true;}else{if let Some(name)=input.get("name").and_then(Value::as_str){h.name=habits::valid_name(name)?;}
if let Some(instructions)=input.get("instructions").and_then(Value::as_str){h.instructions=habits::valid_instructions(instructions)?.into();}
if let Some(schedule)=input.get("schedule"){h.schedule=serde_json::from_value(schedule.clone()).map_err(|e|e.to_string())?;h.schedule.validate()?;h.next_run_at=h.schedule.next(now_ms())?;}
if let Some(enabled)=input.get("enabled").and_then(Value::as_bool){h.enabled=enabled;if enabled{h.next_run_at=h.schedule.next(now_ms())?;}}}Ok(json!(h))})?},
                        Action::NotesList|Action::NotesRead|Action::NotesWrite=>app::notes_action(&*locked(&store)?,caller,&request,&name,&input,&projects)?,
                        Action::WorktreesList=>json!(monocode_core::git::worktrees(Path::new(&project))?.iter().map(|w|json!({"path":w.path,"branch":w.branch,"head":w.head,"main":w.main})).collect::<Vec<_>>()),
                        Action::WorktreesCreate=>{let branch=text(&input,"branch",240)?;let tree=monocode_core::git::create_project_worktree(Path::new(&project),&branch,input.get("base").and_then(Value::as_str),flag(&input,"existing",false))?;json!({"path":tree.path,"branch":tree.branch})},
                        _=>unreachable!(),
                    };Ok((value,Effect::None))
                },cx);
                return;
            }
        };
        self.finish_call(call, result, cx);
    }
    pub(super) fn group_launch(&mut self, id: &str, session: i64, cx: &mut Context<Self>) {
        let Some(mono) = self
            .roster
            .get(id)
            .filter(|m| m.show_started_sessions_in_sidebar && m.use_sidebar_folders)
            .cloned()
        else {
            return;
        };
        let Some(launch) = mono.launches.iter().find(|l| l.session_id == session) else {
            return;
        };
        let project = launch.cwd.clone();
        let mut groups = self
            .owner
            .upgrade()
            .map(|o| o.read(cx).mono_groups(&project))
            .unwrap_or_default();
        let folder = mono
            .sidebar_folder(&groups, &project)
            .or_else(|| groups.create_folder(&[session], monocode_core::util::ids::new_id()));
        if let Some(folder) = folder {
            groups.rename_folder(&folder, &mono.label());
            groups.set_color(&folder, folder_color(mono.color));
            groups.add_to_folder(&folder, session);
            let key = monocode_core::util::paths::path_key(&project);
            if let Some(m) = self.roster.get_mut(id)
                && m.sidebar_folders.get(&key) != Some(&folder)
            {
                m.sidebar_folders.insert(key, folder);
                self.save(cx);
            }
        }
        let _ = self.owner.update(cx, |o, cx| {
            o.mono_apply_groups(project.clone(), groups.clone(), cx)
        });
        let store = self.store.clone();
        let work = cx
            .background_executor()
            .spawn(async move { locked(&store)?.save_groups(&project, &groups) });
        self.surface(work, cx);
    }
    /// Offers remote launches their machine has not confirmed again, and ends
    /// a Mono's launch after `LAUNCH_START_MINUTES` (or once its machine
    /// refused it), telling the Mono, so a launch never ends in silence. A
    /// started launch's conversation is loaded so its completion can be seen.
    ///
    /// Candidates are the store's unconfirmed launches, not the roster's, so
    /// a launch the app quit before recording in the roster is offered too.
    /// Only a Mono's launches have a deadline; any other (the app CLI's, or a
    /// child no roster records) is offered with its same command IDs until
    /// its machine answers.
    pub(super) fn watch_remote_launches(&mut self, cx: &mut Context<Self>) {
        if self.host.launch_watching
            || self
                .host
                .launch_watched
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(15))
        {
            return;
        }
        let Some(remote) = self
            .owner
            .upgrade()
            .map(|owner| owner.read(cx).remote_connections())
        else {
            return;
        };
        let rostered: HashSet<i64> = self
            .roster
            .data
            .monos
            .iter()
            .flat_map(|mono| &mono.launches)
            .map(|l| l.session_id)
            .collect();
        self.host.launch_watching = true;
        self.host.launch_watched = Some(std::time::Instant::now());
        let store = self.store.clone();
        let errors: HashMap<i64, String> = self.host.launch_errors.clone();
        let work = cx.background_executor().spawn(async move {
            use crate::monos::LAUNCH_START_MINUTES;
            use crate::runtime::remote::{LaunchEnd, end_app_launch, send_app_launch};
            let deadline = LAUNCH_START_MINUTES * 60_000;
            let (mut started, mut ended, mut latest) = (Vec::new(), Vec::new(), Vec::new());
            let pending = locked(&store)
                .and_then(|db| db.pending_remote_app_launches())
                .unwrap_or_default();
            for id in pending {
                let Some(at) = locked(&store)
                    .and_then(|db| db.remote_app_launch(id))
                    .ok()
                    .flatten()
                    .map(|launch| launch.at)
                else {
                    continue;
                };
                let late = rostered.contains(&id) && now_ms().saturating_sub(at) >= deadline;
                let refused = if late {
                    None
                } else {
                    match send_app_launch(&remote, &store, id) {
                        Ok(true) => {
                            started.push(id);
                            continue;
                        }
                        Ok(false) => continue,
                        Err(error) if error.starts_with("Host rejected request:") => Some(error),
                        Err(error) => {
                            latest.push((id, error));
                            continue;
                        }
                    }
                };
                if refused.is_none() && !late {
                    continue;
                }
                // Waits for any sender still holding the launch, and changes
                // nothing if that sender got it confirmed.
                match end_app_launch(&store, id) {
                    Ok(Some(end)) => ended.push((id, end)),
                    Ok(None) => started.push(id),
                    Err(error) => latest.push((id, error)),
                }
            }
            let last = |id: i64| {
                errors
                    .get(&id)
                    .map(|error| format!(" Last error: {error}"))
                    .unwrap_or_default()
            };
            let ended: Vec<_> = ended
                .into_iter()
                .map(|(id, end)| {
                    let (heading, reason) = match end {
                        LaunchEnd::Refused(error) => (
                            "did not start",
                            format!(
                                "never started: its machine refused it: {error} Nothing ran there, and it will not be sent again. Start it again once the cause is fixed."
                            ),
                        ),
                        LaunchEnd::NeverSent => (
                            "did not start",
                            format!(
                                "never started: its machine did not answer within {LAUNCH_START_MINUTES} minutes.{} Nothing reached it, and it will not be sent again. Start it again once its machine answers.",
                                last(id)
                            ),
                        ),
                        LaunchEnd::Unconfirmed => (
                            "may not have started",
                            format!(
                                "was offered to its machine, which did not confirm it within {LAUNCH_START_MINUTES} minutes.{} It may have started there, so it is not offered again. Read the session before starting it again; opening it and choosing Retry reuses the same command, which cannot run twice.",
                                last(id)
                            ),
                        ),
                    };
                    (id, heading, reason)
                })
                .collect();
            (started, ended, latest)
        });
        cx.spawn(async move |this, cx| {
            let (started, ended, latest) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.host.launch_watching = false;
                this.host.launch_errors.extend(latest);
                for id in started {
                    this.host.launch_errors.remove(&id);
                    if let Some(owner) = this.owner.upgrade() {
                        owner.update(cx, |owner, cx| owner.mono_load_session(id, cx));
                    }
                }
                for (id, heading, reason) in ended {
                    this.host.launch_errors.remove(&id);
                    this.report_unstarted(id, heading, &reason, cx);
                }
            });
        })
        .detach();
    }
    /// Ends a launch whose first turn its machine never confirmed, telling
    /// its Mono if it asked to hear when the launch finished.
    fn report_unstarted(
        &mut self,
        session: i64,
        heading: &str,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        let mut report = None;
        for mono in &mut self.roster.data.monos {
            for launch in &mut mono.launches {
                if launch.session_id == session && !launch.completed {
                    launch.completed = true;
                    if launch.notify_on_complete && !launch.dismissed {
                        report = Some((
                            mono.id.clone(),
                            launch.origin.session,
                            format!(
                                "[Delegated session {heading}]\nSession {session}: {} {reason}",
                                launch.title
                            ),
                        ));
                    }
                }
            }
        }
        if let Some((id, source, message)) = report {
            if let Some(run) = self
                .scheduler
                .running
                .get_mut(&source)
                .filter(|r| !r.recorded)
            {
                run.mailbox.push(message);
                self.habit_changed(source, cx);
            } else {
                self.enqueue(&id, message, Vec::new(), true, cx);
                self.ensure_chat(&id, cx);
            }
        }
        self.save(cx);
        self.changed(cx);
    }
    pub(super) fn check_completions(&mut self, cx: &mut Context<Self>) {
        self.watch_remote_launches(cx);
        let owner = self.owner.upgrade();
        let remote = owner.as_ref().map(|o| o.read(cx).remote_connections());
        let mut ready = Vec::new();
        for mono in &self.roster.data.monos {
            let groups: HashSet<_> = mono
                .launches
                .iter()
                .filter(|l| l.notify_on_complete && !l.completed && !l.dismissed)
                .map(|l| l.origin)
                .collect();
            for group in groups {
                let source = group.session;
                if self
                    .roster
                    .chats
                    .values()
                    .chain(self.scheduler.running.values().map(|r| &r.view))
                    .any(|v| v.read(cx).summary().id == source && v.read(cx).is_busy())
                {
                    continue;
                }
                let children: Vec<_> = mono
                    .launches
                    .iter()
                    .filter(|l| {
                        l.origin == group && l.notify_on_complete && !l.completed && !l.dismissed
                    })
                    .collect();
                // A remote child whose first turn its machine has not
                // confirmed has not run yet, so it has not finished either.
                let owed = |id: i64| {
                    id < 0
                        && locked(&self.store)
                            .ok()
                            .and_then(|db| db.remote_session(id).ok().flatten())
                            .is_some_and(|remote| remote.launch.is_some())
                };
                if !children.is_empty()
                    && children.iter().all(|l| {
                        !owed(l.session_id)
                            && owner
                                .as_ref()
                                .and_then(|o| o.read(cx).mono_session_view(l.session_id, cx))
                                .is_none_or(|v| !v.busy && v.has_messages)
                    })
                    && !self
                        .host
                        .completion_work
                        .contains(&(mono.id.clone(), group))
                {
                    ready.push((
                        mono.id.clone(),
                        group,
                        children
                            .iter()
                            .map(|l| (l.session_id, l.title.clone()))
                            .collect::<Vec<_>>(),
                    ));
                }
            }
        }
        for (id, group, children) in ready {
            self.host.completion_work.insert((id.clone(), group));
            let store = self.store.clone();
            let remote = remote.clone();
            let work = cx.background_executor().spawn(async move {
                children
                    .into_iter()
                    .map(|(id, title)| {
                        let remote_session = store.read(|db| db.remote_session(id)).ok().flatten();
                        let transcript = if let Some(remote_session) = remote_session {
                            remote
                                .as_ref()
                                .ok_or_else(|| "The window is closing".to_owned())
                                .and_then(|client| remote_session.host_snapshot(client))
                                .and_then(|snapshot| match snapshot {
                                    Some(snapshot) => {
                                        monocode_core::store::Store::project_remote_history(
                                            &snapshot,
                                        )
                                        .map(|(history, _)| history)
                                    }
                                    None => Ok(Default::default()),
                                })
                        } else {
                            store.read(|db| db.load(id))
                        };
                        let rows = transcript
                            .map(|t| monocode_core::response::prose(&t.rows))
                            .unwrap_or_else(|_| "Session was removed".into());
                        format!(
                            "Session {id}: {title}\n{}",
                            monocode_core::util::text::limit(&rows, 12000)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            });
            cx.spawn(async move |this,cx| {
                let report=work.await;
                let _=this.update(cx,|this,cx|{
                    this.host.completion_work.remove(&(id.clone(),group));
                    let Some(mono)=this.roster.get_mut(&id) else {
                        return;
                    };
                    for launch in &mut mono.launches{if launch.origin==group{launch.completed=true;}}
                    let message=format!("[Delegated work completed]\nAll sessions in this group have stopped. Inspect their results and give an integrated update.\n\n{report}");
                    let source=group.session;
                    if let Some(run)=this.scheduler.running.get_mut(&source).filter(|r|!r.recorded){run.mailbox.push(message);this.save(cx);this.habit_changed(source,cx);}else{this.enqueue(&id,message,Vec::new(),true,cx);this.ensure_chat(&id,cx);}
                });
            }).detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_folders_keep_their_hue_in_the_group_palette() {
        use monocode_core::project_appearance::COLORS;
        for (n, &color) in mono::COLORS_MONO.iter().enumerate() {
            let index = folder_color(color).unwrap();
            assert_eq!(index, if n == 8 { 6 } else { n + 1 });
            if n < 8 {
                assert_eq!(COLORS[index], color);
            }
        }
        assert_eq!(folder_color(0x123456), None);
    }

    #[test]
    fn remote_session_handles_are_ids() {
        for input in [
            json!({"sessionId":-3720842865355117_i64}),
            json!({"sessionId":"-3720842865355117"}),
        ] {
            assert_eq!(id(&input, "sessionId"), Ok(-3720842865355117));
        }
        assert_eq!(id(&json!({"sessionId":7}), "sessionId"), Ok(7));
        assert!(id(&json!({"sessionId":0}), "sessionId").is_err());
        assert!(id(&json!({}), "sessionId").is_err());
    }
}
