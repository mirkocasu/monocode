//! Runs use the same conversation lifecycle as an ordinary native submission.
use super::Shell;
use crate::{store::locked, workspace::TitleTab};
use gpui::Context;
use monocode_core::agent::control;
use monocode_core::automations::{self, DueAutomationRun, RunStatus};
use monocode_core::provider::Kind;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

pub(super) struct Running {
    run_id: String,
    submitting: bool,
    generation_before: u64,
}

pub(super) struct State {
    initialized: bool,
    initializing: bool,
    init_error: Option<String>,
    polling: bool,
    recovered: bool,
    started_before: i64,
    pending: HashSet<String>,
    running: HashMap<i64, Running>,
    reserved: HashSet<i64>,
    writes: Option<gpui::Task<()>>,
    event_retries: HashMap<String, monocode_core::inbox::Item>,
    events_polling: bool,
    retry_revision: Arc<AtomicU64>,
    tracker: monocode_core::inbox::NotificationTracker,
    last_event_poll: Option<std::time::Instant>,
    last_event_scope: Option<String>,
    event_fetch_in_flight: bool,
    event_projects: Vec<String>,
    pub session_automations: HashMap<i64, String>,
}

impl State {
    pub(super) fn has_active_session(&self, id: i64) -> bool {
        self.reserved.contains(&id) || self.running.contains_key(&id)
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            initialized: false,
            initializing: false,
            init_error: None,
            polling: false,
            recovered: false,
            started_before: monocode_core::time::now_ms() as i64,
            pending: HashSet::new(),
            running: HashMap::new(),
            reserved: HashSet::new(),
            writes: None,
            event_retries: HashMap::new(),
            events_polling: false,
            retry_revision: Arc::new(AtomicU64::new(0)),
            tracker: monocode_core::inbox::NotificationTracker::default(),
            last_event_poll: None,
            last_event_scope: None,
            event_fetch_in_flight: false,
            event_projects: Vec::new(),
            session_automations: HashMap::new(),
        }
    }
}

impl State {
    /// Whether this failure to initialize is new. A failure that persists is
    /// retried on every poll but reported once.
    fn is_new_init_failure(&mut self, error: &str) -> bool {
        self.init_error.replace(error.to_owned()).as_deref() != Some(error)
    }
}

fn event_fetch_view_state() -> monocode_core::inbox::ViewState {
    monocode_core::inbox::ViewState::default()
}

/// Scope for the automation event tracker: only the sorted automation project
/// keys, never the Inbox UI's filters or the active workspace project.
fn event_fetch_scope(projects: &[std::path::PathBuf]) -> String {
    let mut keys: Vec<_> = projects
        .iter()
        .map(|path| monocode_core::util::paths::path_key(&path.to_string_lossy()))
        .collect();
    keys.sort();
    keys.dedup();
    keys.join("|")
}

impl Shell {
    pub(super) fn initialize_automations(&mut self, cx: &mut Context<Self>) {
        if self.automation_state.initializing || self.automation_state.initialized {
            return;
        }
        self.automation_state.initializing = true;
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let db = locked(&store)?;
            let retries = db
                .setting("native-automation-inbox-retries")?
                .and_then(|raw| serde_json::from_str::<Vec<monocode_core::inbox::Item>>(&raw).ok())
                .unwrap_or_default();
            let sessions = db.automation_session_ids()?;
            Ok::<_, String>((retries, sessions))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.automation_state.initializing = false;
                match result {
                    Ok((retries, sessions)) => {
                        this.automation_state.init_error = None;
                        this.automation_state.session_automations = sessions;
                        this.automation_state.initialized = true;
                        for item in retries {
                            this.automation_state.event_retries.insert(item.key(), item);
                        }
                        this.poll_automations(cx);
                        if this.navigation_revision == 0
                            && this.active_app_view.is_none()
                            && this.settings.is_none()
                        {
                            let saved = this.workspace.scope_focus(&this.tab_scope()).cloned();
                            if let Some(tab @ TitleTab::App(_)) = saved {
                                this.open_title_tab(&tab, window, cx);
                            }
                        }
                    }
                    Err(error) => {
                        if this.automation_state.is_new_init_failure(&error) {
                            this.error = Some(format!("Could not open automations: {error}"));
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn poll_automations(&mut self, cx: &mut Context<Self>) {
        // A rejected or deferred submission still needs a terminal receipt.
        let sessions: Vec<_> = self.automation_state.running.keys().copied().collect();
        for id in sessions {
            self.automation_session_changed(id, cx);
        }
        if !self.automation_state.initialized {
            self.initialize_automations(cx);
            return;
        }
        if self.automation_state.polling {
            return;
        }
        self.automation_state.polling = true;
        let recover = !self.automation_state.recovered;
        let cutoff = self.automation_state.started_before;
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            locked(&store)?.automations()?.poll(
                recover.then_some(cutoff),
                monocode_core::time::now_ms() as i64,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.automation_state.polling = false;
                match result {
                    Ok(poll) => {
                        this.automation_state.recovered = true;
                        this.automation_state.event_projects = poll.event_projects;
                        for run in poll.runs {
                            this.launch_automation(run, false, cx);
                        }
                        if let Some(error) = poll.failure {
                            this.error = Some(format!("Could not evaluate automations: {error}"));
                            cx.notify();
                        }
                        this.poll_event_automations(cx);
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not evaluate automations: {error}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn poll_event_automations(&mut self, cx: &mut Context<Self>) {
        if !crate::outside::live(cx)
            || self.automation_state.event_projects.is_empty()
            || self.automation_state.event_fetch_in_flight
        {
            return;
        }
        let projects: Vec<std::path::PathBuf> = self
            .automation_state
            .event_projects
            .iter()
            .map(Into::into)
            .collect();
        let scope = event_fetch_scope(&projects);
        if self.automation_state.last_event_scope.as_deref() == Some(scope.as_str())
            && self
                .automation_state
                .last_event_poll
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(300))
        {
            return;
        }
        self.automation_state.event_fetch_in_flight = true;
        self.automation_state.last_event_poll = Some(std::time::Instant::now());
        self.automation_state.last_event_scope = Some(scope.clone());
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let data_dir = locked(&store)
                .ok()
                .and_then(|db| db.data_dir().map(std::path::Path::to_path_buf))?;
            let service = monocode_core::inbox::Service {
                data_dir,
                cwd: projects[0].clone(),
            };
            Some(service.list(&projects, &event_fetch_view_state()))
        });
        cx.spawn(async move |this, cx| {
            let snapshot = work.await;
            let _ = this.update(cx, |this, cx| {
                this.automation_state.event_fetch_in_flight = false;
                if let Some(snapshot) = snapshot {
                    this.observe_automation_snapshot(&snapshot, scope, cx);
                }
            });
        })
        .detach();
    }

    fn observe_automation_snapshot(
        &mut self,
        snapshot: &monocode_core::inbox::Snapshot,
        scope: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(connections) = &self.inbox_connections {
            connections.update(cx, |connections, cx| connections.record(snapshot, cx));
        }
        let appeared = self.automation_state.tracker.observe(snapshot, scope);
        self.inbox_automation_events(appeared, cx);
    }

    pub(super) fn inbox_automation_events(
        &mut self,
        items: Vec<monocode_core::inbox::Item>,
        cx: &mut Context<Self>,
    ) {
        for item in items {
            self.automation_state.event_retries.insert(item.key(), item);
        }
        if self.automation_state.event_retries.len() > 500 {
            let mut items = self
                .automation_state
                .event_retries
                .values()
                .cloned()
                .collect::<Vec<_>>();
            monocode_core::inbox::sort_newest_first(&mut items);
            self.automation_state.event_retries = items
                .into_iter()
                .take(500)
                .map(|item| (item.key(), item))
                .collect();
        }
        if self.automation_state.events_polling || self.automation_state.event_retries.is_empty() {
            return;
        }
        if !self.automation_state.initialized {
            return;
        }
        self.automation_state.events_polling = true;
        let items = self
            .automation_state
            .event_retries
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let store = self.store.clone();
        let attempted = items.clone();
        let revision = self
            .automation_state
            .retry_revision
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        let generation = self.automation_state.retry_revision.clone();
        let work = cx.background_executor().spawn(async move {
            // Persist before claiming so a transient failure can retry after a restart.
            let saved = serde_json::to_string(&items).map_err(|error| error.to_string())?;
            let mut db = locked(&store)?;
            if generation.load(Ordering::SeqCst) == revision {
                db.save_setting("native-automation-inbox-retries", &saved)?;
            }
            let mut service = db.automations()?;
            automations::claim_inbox_events_retry(
                &mut service,
                &items,
                monocode_core::time::now_ms() as i64,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.automation_state.events_polling = false;
                match result {
                    Ok((runs, retry)) => {
                        for item in attempted {
                            this.automation_state.event_retries.remove(&item.key());
                        }
                        for item in retry {
                            this.automation_state.event_retries.insert(item.key(), item);
                        }
                        for run in runs {
                            this.launch_automation(run, false, cx);
                        }
                        let store = this.store.clone();
                        let pending = this
                            .automation_state
                            .event_retries
                            .values()
                            .cloned()
                            .collect::<Vec<_>>();
                        let revision = this
                            .automation_state
                            .retry_revision
                            .fetch_add(1, Ordering::SeqCst)
                            + 1;
                        let generation = this.automation_state.retry_revision.clone();
                        cx.background_executor()
                            .spawn(async move {
                                if let Ok(saved) = serde_json::to_string(&pending) {
                                    let _ = locked(&store).and_then(|store| {
                                        if generation.load(Ordering::SeqCst) == revision {
                                            store.save_setting(
                                                "native-automation-inbox-retries",
                                                &saved,
                                            )
                                        } else {
                                            Ok(())
                                        }
                                    });
                                }
                            })
                            .detach();
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not evaluate Inbox automations: {error}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn launch_automation(
        &mut self,
        due: DueAutomationRun,
        reveal: bool,
        cx: &mut Context<Self>,
    ) {
        if self.automation_state.pending.contains(&due.run.id)
            || self
                .automation_state
                .running
                .values()
                .any(|run| run.run_id == due.run.id)
        {
            return;
        }
        self.automation_state.pending.insert(due.run.id.clone());
        let automation = &due.automation;
        let kind = Kind::from_id(&automation.harness);
        let reuse = automation
            .reuse_session
            .then_some(automation.last_session_id.as_deref())
            .flatten()
            .and_then(|id| self.store.resolve_existing_session_id_cached(id))
            .filter(|id| {
                !self.automation_state.running.contains_key(id)
                    && !self.automation_state.reserved.contains(id)
            })
            .filter(|id| {
                self.sessions.summary(*id).is_some_and(|summary| {
                    summary.provider == automation.harness
                        && !summary.archived
                        && !self.sessions.is_draft(*id)
                        && self
                            .sessions
                            .view(*id)
                            .is_none_or(|view| view.read(cx).available_for_managed_run(cx))
                        && match automation.workspace_mode.as_str() {
                            "current" => {
                                self.sessions.worktree(*id).flatten().is_none()
                                    && monocode_core::files::path_key(&summary.cwd)
                                        == monocode_core::files::path_key(&automation.cwd)
                            }
                            "existing" => {
                                self.sessions.worktree(*id).flatten().is_some_and(|cwd| {
                                    monocode_core::files::path_key(cwd)
                                        == monocode_core::files::path_key(&automation.worktree_cwd)
                                })
                            }
                            _ => false,
                        }
                })
            });
        if let Some(id) = reuse {
            self.ensure_session(id, cx);
        }
        let account = crate::accounts::get(cx)
            .map(|accounts| accounts.read(cx).selected(kind, &automation.cwd))
            .unwrap_or_default();
        if let Some(id) = reuse {
            self.automation_state.reserved.insert(id);
        }
        let model = monocode_core::store::native_model(&automation.model, kind.id());
        let defaults = super::session_loading::NewSessionDefaults::read(
            super::new_chat_choice::NewChatChoice {
                kind,
                model: model.clone(),
            },
            &automation.cwd,
            cx,
        );
        let effort = control::stored_effort(&automation.model_settings).map(str::to_owned);
        let fast = automation
            .model_settings
            .get("fast")
            .is_some_and(|value| value == "true");
        let service_tier =
            control::stored_service_tier(&automation.model_settings).map(str::to_owned);
        let thinking = automation
            .model_settings
            .get("thinking")
            .and_then(|value| value.parse().ok());
        let access = monocode_core::agent::AccessMode::from_id(&automation.runtime_mode);
        let new_worktree = automation.workspace_mode == "worktree";
        let worktree_base = new_worktree.then(|| "HEAD".into());
        let worktree_cwd =
            (automation.workspace_mode == "existing").then(|| automation.worktree_cwd.clone());
        let reuse_settings = reuse.and_then(|id| self.sessions.view(id)).map(|view| {
            let mut settings = view.read(cx).settings().clone();
            settings.account = account.clone();
            settings.model = model;
            settings.model_settings = automation.model_settings.clone();
            settings.effort = effort.clone();
            settings.fast = fast;
            settings.service_tier = service_tier.clone();
            settings.thinking = thinking;
            settings.access = access;
            settings.new_worktree = new_worktree;
            settings.worktree_base = worktree_base.clone();
            settings.worktree_cwd = worktree_cwd.clone();
            settings.plan = false;
            settings.operator = false;
            settings.orchestrator = false;
            settings
        });
        let store = self.store.clone();
        let launch = due.clone();
        let revision = self.navigation_revision;
        let work = cx.background_executor().spawn(async move {
            if Kind::parse(&launch.automation.harness).is_none() {
                return Err("The automation's agent is unavailable".into());
            }
            if !std::path::Path::new(&launch.automation.cwd).is_dir() {
                return Err("The automation's project folder is unavailable".into());
            }
            if launch.automation.workspace_mode == "existing"
                && !std::path::Path::new(&launch.automation.worktree_cwd).is_dir()
            {
                return Err("The automation's worktree is unavailable".into());
            }
            let store = locked(&store)?;
            let item = automation_work_item(&launch.run);
            let ((summary, settings), previous_item) = if let Some(id) = reuse {
                let mut settings = reuse_settings.unwrap_or_default();
                if let Some(previous) = store.agent_settings(id)? {
                    settings.revision = previous.revision;
                }
                let mut summary = store
                    .session(id)?
                    .ok_or("The reusable session no longer exists")?;
                let previous_item = summary.work_item.clone();
                store.set_automation_id(summary.id, &launch.automation.id)?;
                if let Some(item) = item {
                    store.set_work_item(summary.id, Some(&item))?;
                    summary.work_item = Some(item);
                }
                ((summary, settings), previous_item)
            } else {
                let created = defaults.create_with(
                    &store,
                    &launch.automation.cwd,
                    super::session_loading::NewSessionOverrides {
                        title: (launch.run.trigger != "event")
                            .then(|| launch.automation.name.clone()),
                        work_item: item,
                        automation_id: Some(launch.automation.id.clone()),
                        access: Some(access),
                        account: Some(account),
                        effort: Some(effort),
                        fast: Some(fast),
                        service_tier: Some(service_tier),
                        thinking: Some(thinking),
                        model_settings: Some(launch.automation.model_settings.clone()),
                        merge_model_settings: false,
                        new_worktree,
                        worktree_base,
                        worktree_cwd,
                        clear_modes: true,
                        ..Default::default()
                    },
                )?;
                (created, None)
            };
            let persisted = store.persisted_session_id(summary.id)?;
            Ok::<_, String>((summary, settings, persisted, previous_item))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.automation_state.pending.remove(&due.run.id);
                if let Some(id) = reuse {
                    this.automation_state.reserved.remove(&id);
                }
                match result {
                    Ok((summary, settings, persisted, previous_item)) => {
                        let id = summary.id;
                        if reuse.is_some()
                            && this
                                .sessions
                                .view(id)
                                .is_none_or(|view| !view.read(cx).available_for_managed_run(cx))
                        {
                            // The abandoned session keeps the work item it had before.
                            let store = this.store.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    locked(&store)?.set_work_item(id, previous_item.as_ref())
                                })
                                .detach();
                            let mut retry = due.clone();
                            retry.automation.reuse_session = false;
                            this.launch_automation(retry, reveal, cx);
                            return;
                        }
                        let linked = summary.work_item.clone();
                        this.add(summary, cx);
                        let Some(view) = this.sessions.view(id).cloned() else {
                            return;
                        };
                        view.update(cx, |view, _| view.managed = true);
                        if let Some(linked) = linked {
                            view.update(cx, |view, _| view.set_work_item(Some(linked)));
                        }
                        this.automation_state
                            .session_automations
                            .insert(id, due.automation.id.clone());
                        this.automation_state.running.insert(
                            id,
                            Running {
                                run_id: due.run.id.clone(),
                                submitting: true,
                                generation_before: view.read(cx).submission_generation(),
                            },
                        );
                        this.update_automation_run(
                            due.run.id.clone(),
                            RunStatus::Running,
                            Some(persisted),
                            None,
                            cx,
                        );
                        if !due.automation.session_folder_id.is_empty() {
                            this.update_project_groups(&due.automation.cwd, cx, |groups| {
                                groups.add_to_folder(&due.automation.session_folder_id, id)
                            });
                        }
                        // Background runs append a tab without changing the focused project.
                        this.workspace.ensure_tab(id);
                        let prompt = due
                            .run
                            .prompt
                            .clone()
                            .unwrap_or_else(|| due.automation.prompt.clone());
                        view.update(cx, |view, cx| view.quick_submit(prompt, settings, cx));
                        if let Some(run) = this.automation_state.running.get_mut(&id) {
                            run.submitting = false;
                        }
                        this.automation_session_changed(id, cx);
                        if reveal && this.navigation_revision == revision {
                            this.activate_session(id, window, cx);
                        }
                        this.reconcile_navigation(cx);
                    }
                    Err(error) => {
                        this.update_automation_run(
                            due.run.id.clone(),
                            RunStatus::Failed,
                            None,
                            Some(error.clone()),
                            cx,
                        );
                        if reveal {
                            this.error = Some(error);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn automation_session_changed(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(run) = self.automation_state.running.get(&id) else {
            return;
        };
        if run.submitting {
            return;
        }
        let Some(view) = self.sessions.view(id) else {
            return;
        };
        let view = view.read(cx);
        if view.external_submission_pending(cx) {
            return;
        }
        let cancelled = view.notification_was_cancelled();
        let (mut ok, mut message) = view.external_outcome(cx);
        if view.submission_generation() == run.generation_before {
            ok = false;
            message = "The selected agent session could not start this run.".into();
        }
        let status = if cancelled {
            RunStatus::Cancelled
        } else if ok {
            RunStatus::Succeeded
        } else {
            RunStatus::Failed
        };
        let run = self.automation_state.running.remove(&id).unwrap();
        self.update_automation_run(
            run.run_id,
            status,
            None,
            (!ok && !cancelled).then_some(message),
            cx,
        );
    }

    fn update_automation_run(
        &mut self,
        run_id: String,
        status: RunStatus,
        session: Option<String>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let previous = self.automation_state.writes.take();
        self.automation_state.writes = Some(cx.spawn(async move |this, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let work = cx.background_executor().spawn(async move {
                locked(&store)?.automations()?.update_run(
                    &run_id,
                    status,
                    session,
                    error,
                    monocode_core::time::now_ms() as i64,
                )
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.error = Some(format!("Could not save automation result: {error}"));
                }
                if let Some(view) = &this.automations {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
                cx.notify();
            });
        }));
    }
}

fn automation_work_item(
    run: &monocode_core::automations::AutomationRun,
) -> Option<monocode_core::session_groups::WorkItem> {
    if run.trigger != "event" || run.event_kind.as_deref() != Some("github") {
        return None;
    }
    let mut parts = run.event_key.as_deref()?.split(':');
    if parts.next()? != "github" {
        return None;
    }
    let kind = match parts.next()? {
        "pr" => "pull",
        "issue" => "issues",
        _ => return None,
    };
    let repo = parts.next()?;
    let number = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    monocode_core::session_groups::parse_github_work_item(&format!(
        "https://github.com/{repo}/{kind}/{number}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tests::window;
    use crate::store::locked;

    #[test]
    fn a_persistent_init_failure_is_reported_once() {
        let mut state = State::default();
        assert!(state.is_new_init_failure("locked"));
        assert!(!state.is_new_init_failure("locked"));
        assert!(state.is_new_init_failure("disk full"));
        assert!(!state.is_new_init_failure("disk full"));
    }

    #[gpui::test]
    fn initialization_that_fails_reports_once_and_is_retried_by_the_next_poll(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        cx.run_until_parked();
        let attempt = |cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |shell, _, cx| shell.poll_automations(cx))
                .unwrap();
            cx.run_until_parked();
        };
        window
            .update(cx, |shell, _, _| {
                assert!(shell.automation_state.initialized);
                shell.automation_state.initialized = false;
                shell.error = None;
                shell.store.poison();
            })
            .unwrap();

        attempt(cx);
        let banner = window
            .update(cx, |shell, _, _| {
                let banner = shell.error.take();
                assert!(!shell.automation_state.initialized);
                assert!(!shell.automation_state.initializing);
                banner
            })
            .unwrap();
        assert!(
            banner.is_some_and(|banner| banner.starts_with("Could not open automations: ")),
            "the failure is shown"
        );

        attempt(cx);
        window
            .update(cx, |shell, _, _| {
                assert!(shell.error.is_none(), "the same failure is not shown again");
                assert!(!shell.automation_state.initialized);
                shell.store.mend();
            })
            .unwrap();

        attempt(cx);
        window
            .update(cx, |shell, _, _| {
                assert!(shell.automation_state.initialized, "the poll retried");
                assert!(shell.error.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn event_automations_see_items_hidden_by_inbox_filters_and_active_project_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::inbox::{Item, Provider, Snapshot, Status, ViewState};
        use std::path::PathBuf;

        let (window, _, _) = window(cx);
        cx.run_until_parked();
        let project = crate::shell::scratch_dir::ScratchDir::new("automation-event");
        let other = crate::shell::scratch_dir::ScratchDir::new("automation-other");
        let cwd = project.to_string_lossy().into_owned();
        let other_cwd = other.to_string_lossy().into_owned();

        let store = window
            .update(cx, |shell, _, cx| {
                // Save restrictive Inbox UI filters and switch active project away from `project`.
                let mut ui_state = ViewState::default();
                ui_state.filters.assigned_to_me = true;
                ui_state.hidden_linear_teams.push("T1".into());
                ui_state.filters.hidden_projects.push(cwd.clone());
                ui_state.save(&locked(&shell.store).unwrap()).unwrap();
                shell.workspace.project = other_cwd.clone();

                let mut automation =
                    automations::Automation::new(cwd.clone(), "codex".into(), "gpt-5".into());
                automation.name = "PR reviewer".into();
                automation.prompt = "Review new PRs".into();
                automation.triggers = vec![automations::AutomationTrigger::new(
                    "github",
                    "pull_request_opened",
                )];
                automation.sync_triggers(monocode_core::time::now_ms() as i64);
                locked(&shell.store)
                    .unwrap()
                    .automations()
                    .unwrap()
                    .upsert(automation)
                    .unwrap();

                let fetch_state = event_fetch_view_state();
                assert!(!fetch_state.filters.assigned_to_me);
                assert!(fetch_state.hidden_linear_teams.is_empty());
                assert!(fetch_state.filters.hidden_projects.is_empty());

                let scope = event_fetch_scope(&[PathBuf::from(&cwd)]);
                let mut baseline = Snapshot::default();
                baseline.connections.insert(
                    Provider::GitHub,
                    Status {
                        connected: true,
                        ..Default::default()
                    },
                );
                shell.observe_automation_snapshot(&baseline, scope.clone(), cx);

                // Switching the active project again must not alter the automation fetch scope.
                shell.workspace.project = "/unrelated".into();
                let scope_after_switch = event_fetch_scope(&[PathBuf::from(&cwd)]);
                assert_eq!(scope, scope_after_switch);

                // An unassigned PR in `cwd` (hidden by Inbox UI filters and not in active project)
                // still fires the automation on the next poll.
                let mut fresh = baseline;
                fresh.items.push(Item {
                    provider: Provider::GitHub,
                    kind: "pr".into(),
                    repo: "acme/app".into(),
                    project_path: cwd.clone(),
                    number: 42,
                    title: "Fix bug".into(),
                    url: "https://github.com/acme/app/pull/42".into(),
                    created_at: "2026-09-19T10:00:00Z".into(),
                    updated_at: "2026-09-19T10:00:00Z".into(),
                    assignees: vec![],
                    ..Default::default()
                });
                shell.observe_automation_snapshot(&fresh, scope_after_switch, cx);
                shell.store.clone()
            })
            .unwrap();
        cx.run_until_parked();

        let automations = locked(&store)
            .unwrap()
            .automations()
            .unwrap()
            .list()
            .unwrap();
        assert_eq!(automations.len(), 1);
        let runs = locked(&store)
            .unwrap()
            .automations()
            .unwrap()
            .runs(&automations[0].id)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].event_key.as_deref(), Some("github:pr:acme/app:42"));
    }

    #[gpui::test]
    fn event_automations_do_not_fetch_without_live_outside(cx: &mut gpui::TestAppContext) {
        let (window, _, _) = window(cx);
        cx.run_until_parked();
        let project = crate::shell::scratch_dir::ScratchDir::new("automation-no-live");
        let cwd = project.to_string_lossy().into_owned();
        window
            .update(cx, |shell, _, cx| {
                let mut automation =
                    automations::Automation::new(cwd.clone(), "codex".into(), "gpt-5".into());
                automation.name = "PR reviewer".into();
                automation.prompt = "Review new PRs".into();
                automation.triggers = vec![automations::AutomationTrigger::new(
                    "github",
                    "pull_request_opened",
                )];
                automation.sync_triggers(monocode_core::time::now_ms() as i64);
                locked(&shell.store)
                    .unwrap()
                    .automations()
                    .unwrap()
                    .upsert(automation)
                    .unwrap();
                shell.poll_automations(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.automation_state.event_projects, vec![cwd]);
                assert!(
                    shell.automation_state.last_event_poll.is_none(),
                    "event automations must not fetch provider CLIs or network outside live mode"
                );
                assert!(!shell.automation_state.event_fetch_in_flight);
            })
            .unwrap();
    }

    fn due_run(cwd: &str, session: i64) -> DueAutomationRun {
        let parts = serde_json::json!({
            "automation": {
                "id": "auto-1", "name": "Triage", "prompt": "Triage", "harness": "codex",
                "model": "gpt-5", "cwd": cwd, "workspaceMode": "current",
                "reuseSession": true, "runtimeMode": "workspace-write",
                "scheduleKind": "hourly", "minute": 0, "time": "09:00", "dayOfWeek": 1,
                "missedRunGraceMinutes": 5, "enabled": true, "nextRunAt": 0,
                "lastSessionId": session.to_string(), "createdAt": 0, "updatedAt": 0
            },
            "run": {
                "id": "run-1", "automationId": "auto-1", "trigger": "event",
                "scheduledFor": 0, "createdAt": 0, "status": "pending",
                "eventKey": "github:pr:acme/app:7", "eventKind": "github"
            }
        });
        DueAutomationRun {
            automation: serde_json::from_value(parts["automation"].clone()).unwrap(),
            run: serde_json::from_value(parts["run"].clone()).unwrap(),
        }
    }

    #[gpui::test]
    fn a_reused_session_that_turns_unavailable_keeps_its_work_item(cx: &mut gpui::TestAppContext) {
        let (window, _, _) = window(cx);
        cx.run_until_parked();
        let project = crate::shell::scratch_dir::ScratchDir::new("automation-reuse");
        let cwd = project.to_string_lossy().into_owned();
        let previous = monocode_core::session_groups::parse_github_work_item(
            "https://github.com/acme/app/issues/3",
        )
        .unwrap();
        let (id, store) = window
            .update(cx, |shell, _, cx| {
                let store = shell.store.clone();
                let mut summary = locked(&store).unwrap().create("codex", &cwd).unwrap();
                locked(&store)
                    .unwrap()
                    .set_work_item(summary.id, Some(&previous))
                    .unwrap();
                summary.work_item = Some(previous.clone());
                shell.add(summary.clone(), cx);
                shell.launch_automation(due_run(&cwd, summary.id), false, cx);
                // The session is edited before the launch comes back.
                let view = shell.sessions[&summary.id].clone();
                view.update(cx, |view, cx| {
                    view.input()
                        .update(cx, |input, cx| input.set_text("draft".into(), cx))
                });
                (summary.id, store)
            })
            .unwrap();
        cx.run_until_parked();
        let item = locked(&store)
            .unwrap()
            .sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .and_then(|s| s.work_item);
        assert_eq!(item, Some(previous));
    }
}
