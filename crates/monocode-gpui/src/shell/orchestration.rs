//! Orchestrator's reviewed plans create real native sessions. Dependencies and
//! overlapping file scopes gate dispatch; approvals stay in each worker's chat.
use super::Shell;
use crate::{conversation::Conversation, store::locked};
use gpui::{Context, Entity, Subscription};
use monocode_core::provider::Kind;
use monocode_core::{
    agent::Settings,
    orchestration::{self, Plan, Task},
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const WORKERS_FINISHED_PROMPT: &str = "The orchestration workers have finished. Summarize and verify \
the combined results, identify incomplete work and report the outcome to the user. Preserve their \
changes.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Pending,
    Starting,
    Running,
    Done,
    Failed,
    Blocked,
}

struct Assignment {
    task: Task,
    session: Option<i64>,
    state: State,
    report: String,
}
pub(super) struct Run {
    cwd: String,
    provider: String,
    settings: Settings,
    tasks: Vec<Assignment>,
    stopped: bool,
    token: Arc<()>,
}

impl Run {
    fn accepts_start(&self, token: &Arc<()>, ix: usize) -> bool {
        Arc::ptr_eq(&self.token, token)
            && !self.stopped
            && self
                .tasks
                .get(ix)
                .is_some_and(|task| task.state == State::Starting)
    }

    pub(super) fn uses_cwd(&self, cwd: &str) -> bool {
        self.cwd == cwd
    }

    pub(super) fn has_worker(&self, id: i64) -> bool {
        self.tasks.iter().any(|t| t.session == Some(id))
    }
}
impl Shell {
    pub(super) fn observe_orchestration(
        &mut self,
        view: &Entity<Conversation>,
        id: i64,
        cx: &mut Context<Self>,
        subscriptions: &mut Vec<Subscription>,
    ) {
        use crate::conversation::composer_features::{StartOrchestration, StopOrchestration};
        subscriptions.push(
            cx.subscribe(view, move |this, _, event: &StartOrchestration, cx| {
                this.start_orchestration(id, event.0.clone(), cx)
            }),
        );
        subscriptions.push(
            cx.subscribe(view, move |this, _, _: &StopOrchestration, cx| {
                this.stop_orchestration(id, cx)
            }),
        );
    }
    fn start_orchestration(&mut self, lead: i64, plan: Plan, cx: &mut Context<Self>) {
        if self.sessions.orchestration(lead).is_some() {
            return;
        }
        if let Err(error) = orchestration::validate(&plan) {
            self.error = Some(error);
            cx.notify();
            return;
        }
        let Some(view) = self.sessions.view(lead) else {
            return;
        };
        let conversation = view.read(cx);
        if conversation.is_busy() {
            return;
        }
        let cwd = conversation
            .settings()
            .worktree_cwd
            .clone()
            .unwrap_or_else(|| conversation.summary().cwd.clone());
        if self.sessions.orchestration_uses_cwd(&cwd) {
            self.error = Some("An orchestration is already using this checkout.".into());
            cx.notify();
            return;
        }
        let selection = conversation.settings().orchestration_worker.clone();
        let provider = selection.as_ref().map_or_else(
            || conversation.summary().provider.clone(),
            |worker| worker.provider.clone(),
        );
        let Some(kind) = Kind::parse(&provider) else {
            self.error = Some("Choose an installed worker harness.".into());
            cx.notify();
            return;
        };
        let mut settings = match selection {
            Some(worker) => Settings {
                model: worker.model,
                effort: worker.effort,
                thinking: worker.thinking,
                model_settings: worker.model_settings,
                access: conversation.settings().access,
                account: crate::accounts::get(cx)
                    .map(|center| center.read(cx).selected(kind, &conversation.summary().cwd))
                    .unwrap_or_default(),
                ..Settings::default()
            },
            None => {
                let mut settings = conversation.settings().clone();
                settings.model = conversation
                    .account_model()
                    .map(str::to_owned)
                    .or(settings.model);
                settings
            }
        };
        if kind == Kind::OpenCode
            && !settings.model.as_deref().is_some_and(|model| {
                model
                    .split_once('/')
                    .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty())
            })
        {
            self.error = Some("Choose an OpenCode worker model before starting agents.".into());
            cx.notify();
            return;
        }
        settings.plan = false;
        settings.orchestrator = false;
        settings.orchestration_worker = None;
        settings.operator = false;
        settings.operator_enabled = false;
        settings.handoff = None;
        settings.pending_provider_switch = None;
        settings.new_worktree = false;
        settings.worktree_base = None;
        let tasks = plan
            .tasks
            .into_iter()
            .map(|task| Assignment {
                task,
                session: None,
                state: State::Pending,
                report: String::new(),
            })
            .collect();
        self.sessions.insert_orchestration(
            lead,
            Run {
                cwd,
                provider,
                settings,
                tasks,
                stopped: false,
                token: Arc::new(()),
            },
        );
        self.schedule_orchestration(lead, cx);
    }
    fn stop_orchestration(&mut self, lead: i64, cx: &mut Context<Self>) {
        let running_workers: Vec<_> = if let Some(run) = self.sessions.orchestration_mut(lead) {
            run.stopped = true;
            run.tasks
                .iter_mut()
                .filter_map(|task| {
                    if matches!(task.state, State::Pending | State::Starting) {
                        task.state = State::Blocked;
                    }
                    (task.state == State::Running)
                        .then_some(task.session)
                        .flatten()
                })
                .collect()
        } else {
            Vec::new()
        };
        for worker in running_workers {
            if let Some(view) = self.sessions.view(worker).cloned() {
                view.update(cx, |v, cx| v.stop_if_busy(cx));
            }
        }
        self.schedule_orchestration(lead, cx);
    }
    pub(super) fn stop_orchestration_for_delete(&mut self, lead: i64, cx: &mut Context<Self>) {
        let Some(run) = self.sessions.remove_orchestration(lead) else {
            return;
        };
        for task in run.tasks {
            if task.state == State::Running
                && let Some(view) = task.session.and_then(|id| self.sessions.view(id)).cloned()
            {
                view.update(cx, |v, cx| v.stop_if_busy(cx));
            }
        }
    }
    pub(super) fn orchestration_session_changed(&mut self, id: i64, cx: &mut Context<Self>) {
        let leads = self.sessions.orchestration_leads_for(id);
        for lead in leads {
            let running = self.sessions.orchestration(lead).is_some_and(|run| {
                run.tasks
                    .iter()
                    .any(|t| t.session == Some(id) && t.state == State::Running)
            });
            let outcome = self
                .sessions
                .view(id)
                .map(|view| view.read(cx))
                .filter(|view| running && !view.external_submission_pending(cx))
                .map(|view| view.external_outcome(cx));
            if let Some((success, report)) = outcome
                && let Some(run) = self.sessions.orchestration_mut(lead)
            {
                for task in &mut run.tasks {
                    if task.session == Some(id) && task.state == State::Running {
                        task.report = report.clone();
                        task.state = if success { State::Done } else { State::Failed };
                    }
                }
            }
            self.schedule_orchestration(lead, cx);
        }
    }
    fn schedule_orchestration(&mut self, lead: i64, cx: &mut Context<Self>) {
        let (summary, progress, done, stopped, reports, jobs) = {
            let Some(run) = self.sessions.orchestration_mut(lead) else {
                return;
            };
            // Failed dependencies transitively block their dependants.
            loop {
                let failed: HashSet<_> = run
                    .tasks
                    .iter()
                    .filter(|t| matches!(t.state, State::Failed | State::Blocked))
                    .map(|t| t.task.id.clone())
                    .collect();
                let mut changed = false;
                for task in &mut run.tasks {
                    if task.state == State::Pending
                        && task.task.depends_on.iter().any(|id| failed.contains(id))
                    {
                        task.state = State::Blocked;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
            let mut occupied: Vec<Vec<String>> = run
                .tasks
                .iter()
                .filter(|t| matches!(t.state, State::Starting | State::Running))
                .map(|t| t.task.files.clone())
                .collect();
            let completed: HashSet<_> = run
                .tasks
                .iter()
                .filter(|t| t.state == State::Done)
                .map(|t| t.task.id.clone())
                .collect();
            let reports: HashMap<_, _> = run
                .tasks
                .iter()
                .filter(|t| t.state == State::Done)
                .map(|t| (t.task.id.clone(), format!("{}: {}", t.task.title, t.report)))
                .collect();
            let mut jobs = Vec::new();
            if !run.stopped {
                for (ix, task) in run.tasks.iter_mut().enumerate() {
                    if occupied.len() >= 4 {
                        break;
                    }
                    if task.state != State::Pending
                        || !task.task.depends_on.iter().all(|id| completed.contains(id))
                        || occupied
                            .iter()
                            .any(|files| orchestration::overlaps(files, &task.task.files))
                    {
                        continue;
                    }
                    task.state = State::Starting;
                    occupied.push(task.task.files.clone());
                    jobs.push((
                        ix,
                        task.task.clone(),
                        run.cwd.clone(),
                        run.provider.clone(),
                        run.settings.clone(),
                        task.task
                            .depends_on
                            .iter()
                            .filter_map(|id| reports.get(id))
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                        run.token.clone(),
                    ));
                }
            }
            let done = run
                .tasks
                .iter()
                .all(|t| matches!(t.state, State::Done | State::Failed | State::Blocked));
            let progress = run
                .tasks
                .iter()
                .map(|t| {
                    format!(
                        "{}: {}{}",
                        t.task.title,
                        match t.state {
                            State::Pending => "waiting",
                            State::Starting => "starting",
                            State::Running => "working",
                            State::Done => "done",
                            State::Failed => "failed",
                            State::Blocked => "blocked",
                        },
                        t.session
                            .map(|id| format!(" (session {id})"))
                            .unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let summary = orchestration::Summary {
                live: !done,
                tasks: run
                    .tasks
                    .iter()
                    .map(|t| orchestration::SummaryTask {
                        session: t.session,
                        title: t.task.title.clone(),
                        provider: run.provider.clone(),
                        model: run.settings.model.clone(),
                        status: match t.state {
                            State::Pending | State::Starting => "queued",
                            State::Running => "running",
                            State::Done => "completed",
                            State::Failed => "failed",
                            State::Blocked => "blocked",
                        }
                        .into(),
                    })
                    .collect(),
            };
            let final_reports = if done {
                run.tasks
                    .iter()
                    .map(|t| {
                        format!(
                            "{} [{}]\n{}",
                            t.task.title,
                            if t.state == State::Done {
                                "completed"
                            } else {
                                "incomplete"
                            },
                            t.report
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            } else {
                String::new()
            };
            (summary, progress, done, run.stopped, final_reports, jobs)
        };
        if self.sessions.orchestration_summary(lead) != Some(&summary) {
            let store = self.store.clone();
            let saved = summary.clone();
            cx.background_executor()
                .spawn(async move {
                    let _ = locked(&store).and_then(|s| s.save_orchestration_summary(lead, &saved));
                })
                .detach();
            self.sessions.set_orchestration_summary(lead, summary);
            self.invalidate_chrome(cx);
        }
        if self.sessions.orchestration(lead).is_none() {
            return;
        }
        if let Some(view) = self.sessions.view(lead).cloned() {
            view.update(cx, |v, cx| v.set_orchestration_progress(Some(progress), cx));
        }
        if done {
            let ready = self
                .sessions
                .view(lead)
                .is_some_and(|v| v.read(cx).ready_for_external(cx));
            if stopped || ready {
                self.sessions.remove_orchestration(lead);
                if let Some(view) = self.sessions.view(lead).cloned() {
                    view.update(cx, |v, cx| {
                        v.clear_orchestration_plan();
                        v.set_orchestration_progress(None, cx);
                        if !stopped {
                            v.send_coordinator_report(
                                format!("{WORKERS_FINISHED_PROMPT}\n\n{reports}"),
                                cx,
                            );
                        }
                    });
                }
            }
        }
        for (ix, task, cwd, provider, settings, reports, token) in jobs {
            let Some(project) = self
                .sessions
                .view(lead)
                .map(|v| v.read(cx).summary().cwd.clone())
            else {
                return;
            };
            let store = self.store.clone();
            let kind = Kind::from_id(&provider);
            let defaults = super::session_loading::NewSessionDefaults::read(
                super::new_chat_choice::NewChatChoice {
                    kind,
                    model: settings.model.clone(),
                },
                &project,
                cx,
            );
            let work = cx.background_executor().spawn(async move {
                let root = std::path::Path::new(&cwd)
                    .canonicalize()
                    .map_err(|e| e.to_string())?;
                // Existing symlink parents must not redirect an assignment outside the checkout.
                for file in &task.files {
                    let mut path = root.join(file);
                    while !path.exists() {
                        if !path.pop() {
                            break;
                        }
                    }
                    if !path
                        .canonicalize()
                        .map_err(|e| e.to_string())?
                        .starts_with(&root)
                    {
                        return Err(format!("Assignment scope escapes the checkout: {file}"));
                    }
                }
                let store = locked(&store)?;
                let (summary, settings) = defaults.create_with(
                    &store,
                    &project,
                    super::session_loading::NewSessionOverrides {
                        title: Some(format!("Agent · {}", task.title)),
                        worktree_cwd: Some(cwd),
                        base_settings: Some(settings),
                        ..Default::default()
                    },
                )?;
                Ok::<_, String>((
                    summary,
                    settings,
                    orchestration::worker_prompt(
                        &task,
                        &monocode_core::util::text::limit(&reports, 48_000),
                    ),
                ))
            });
            cx.spawn(async move |this, cx| {
                let result = work.await;
                let _ = this.update(cx, |this, cx| {
                    // Startup may finish after Stop and a new run on the same
                    // lead. It must never mutate or launch that replacement.
                    if !this
                        .sessions
                        .orchestration(lead)
                        .is_some_and(|run| run.accepts_start(&token, ix))
                    {
                        if let Ok((summary, _, _)) = result {
                            let store = this.store.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    let _ =
                                        locked(&store).and_then(|store| store.delete(summary.id));
                                })
                                .detach();
                        }
                        return;
                    }
                    match result {
                        Ok((summary, settings, prompt)) => {
                            let id = summary.id;
                            this.add(summary, cx);
                            if let Some(run) = this.sessions.orchestration_mut(lead) {
                                run.tasks[ix].session = Some(id);
                                run.tasks[ix].state = State::Running;
                            }
                            if let Some(view) = this.sessions.view(id).cloned() {
                                view.update(cx, |v, cx| {
                                    v.managed = true;
                                    v.install_transfer(settings, Some(prompt), cx)
                                });
                            }
                        }
                        Err(error) => {
                            if let Some(run) = this.sessions.orchestration_mut(lead) {
                                run.tasks[ix].state = State::Failed;
                                run.tasks[ix].report = error;
                            }
                        }
                    }
                    this.invalidate_chrome(cx);
                    this.schedule_orchestration(lead, cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::locked;
    use gpui::TestAppContext;
    fn assignment(id: &str, state: State, session: Option<i64>) -> Assignment {
        Assignment {
            task: Task {
                id: id.into(),
                title: id.into(),
                prompt: "Inspect".into(),
                files: vec![id.into()],
                depends_on: vec![],
            },
            session,
            state,
            report: String::new(),
        }
    }
    #[test]
    fn late_startups_cannot_join_a_replacement_run_or_index_past_its_tasks() {
        let old_token = Arc::new(());
        let mut run = Run {
            cwd: "/work".into(),
            provider: "opencode".into(),
            settings: Settings::default(),
            tasks: vec![assignment("new", State::Starting, None)],
            stopped: false,
            token: Arc::new(()),
        };
        assert!(!run.accepts_start(&old_token, 0));
        assert!(!run.accepts_start(&old_token, 10));
        assert!(run.accepts_start(&run.token, 0));
        run.stopped = true;
        assert!(!run.accepts_start(&run.token, 0));
    }
    #[gpui::test]
    fn agy_lead_dispatches_the_selected_worker_harness_and_model(cx: &mut TestAppContext) {
        let (window, _, lead) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&lead].update(cx, |v, cx| {
                    let mut settings = Settings {
                        model: Some("gemini-4-neon".into()),
                        effort: Some("high".into()),
                        orchestration_worker: Some(
                            serde_json::from_value(serde_json::json!({
                                "provider":"antigravity",
                                "model":"gemini-4-hydrogen",
                                "effort":"xhigh",
                                "thinking":true,
                                "model_settings":{"thought_level":"xhigh"}
                            }))
                            .unwrap(),
                        ),
                        ..Default::default()
                    };
                    settings.access = monocode_core::agent::AccessMode::FullAccess;
                    v.install_transfer(settings, None, cx);
                });
                shell.start_orchestration(
                    lead,
                    Plan {
                        title: "Review".into(),
                        summary: String::new(),
                        tasks: vec![Task {
                            id: "review".into(),
                            title: "Review".into(),
                            prompt: "Inspect and report".into(),
                            files: vec!["src".into()],
                            depends_on: vec![],
                        }],
                    },
                    cx,
                );
                let run = shell.sessions.orchestration(lead).unwrap();
                assert_eq!(run.provider, "antigravity");
                assert_eq!(run.settings.model.as_deref(), Some("gemini-4-hydrogen"));
                assert_eq!(run.settings.effort.as_deref(), Some("xhigh"));
                assert_eq!(run.settings.thinking, Some(true));
                assert_eq!(
                    run.settings
                        .model_settings
                        .get("thought_level")
                        .map(String::as_str),
                    Some("xhigh")
                );
                assert!(run.settings.orchestration_worker.is_none());
                assert_eq!(
                    shell.sessions[&lead].read(cx).settings().effort.as_deref(),
                    Some("high")
                );
                shell.stop_orchestration(lead, cx);
            })
            .unwrap();
        cx.run_until_parked();
    }
    #[gpui::test]
    fn reviewed_dispatch_caps_workers_serializes_scopes_and_stops_before_launch(
        cx: &mut TestAppContext,
    ) {
        let (window, _, lead) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&lead].update(cx, |v, cx| {
                    v.install_transfer(Settings::default(), None, cx)
                });
                let tasks = ["src", "src/main.rs", "tests", "docs", "examples", "scripts"]
                    .into_iter()
                    .enumerate()
                    .map(|(ix, file)| Task {
                        id: format!("task-{ix}"),
                        title: format!("Assignment {ix}"),
                        prompt: "Inspect and report".into(),
                        files: vec![file.into()],
                        depends_on: Vec::new(),
                    })
                    .collect();
                shell.start_orchestration(
                    lead,
                    Plan {
                        title: "Review".into(),
                        summary: String::new(),
                        tasks,
                    },
                    cx,
                );
                let run = shell.sessions.orchestration(lead).unwrap();
                assert_eq!(
                    run.tasks
                        .iter()
                        .filter(|t| t.state == State::Starting)
                        .count(),
                    4
                );
                assert!(
                    run.tasks[1].state == State::Pending,
                    "overlapping src/main.rs waits for src"
                );
                shell.stop_orchestration(lead, cx);
                assert!(shell.sessions.orchestration(lead).is_none());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(
                    shell
                        .sessions
                        .live_views()
                        .all(|(_, v)| !v.read(cx).is_busy())
                )
            })
            .unwrap();
    }

    #[gpui::test]
    fn deleting_orchestration_lead_clears_state_and_survives_worker_completion(
        cx: &mut TestAppContext,
    ) {
        let (window, _, lead) = crate::shell::tests::window(cx);
        let worker = window
            .update(cx, |shell, window, cx| {
                let worker = locked(&shell.store)
                    .unwrap()
                    .create("codex", &shell.workspace.project)
                    .unwrap();
                let worker_id = worker.id;
                shell.add(worker, cx);
                shell.open(worker_id, window, cx);
                shell.sessions.set_started_by(worker_id, lead);
                shell
                    .sessions
                    .set_worktree(lead, Some("/work/custom-wt".into()));
                shell.sessions.set_details(
                    lead,
                    monocode_core::store::MobileSessionMetadata {
                        model: Some("codex:test".into()),
                        ..Default::default()
                    },
                );
                shell.sessions.set_unseen_finished(lead, true);
                shell.sessions[&lead].update(cx, |v, cx| {
                    v.install_transfer(Settings::default(), None, cx)
                });
                shell.start_orchestration(
                    lead,
                    Plan {
                        title: "Review".into(),
                        summary: String::new(),
                        tasks: vec![Task {
                            id: "task-0".into(),
                            title: "Task 0".into(),
                            prompt: "Inspect".into(),
                            files: vec!["src".into()],
                            depends_on: Vec::new(),
                        }],
                    },
                    cx,
                );
                assert!(shell.sessions.orchestration(lead).is_some());
                shell.delete_session(lead, window, cx);
                assert!(shell.deleting.contains(&lead));
                worker_id
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.sessions.contains(lead));
                assert!(shell.sessions.orchestration(lead).is_none());
                assert!(shell.sessions.started_by(worker).is_none());
                assert!(shell.sessions.worktree(lead).is_none());
                assert!(shell.sessions.details(lead).is_none());
                assert!(!shell.sessions.is_unseen_finished(lead));
                // Late worker or lead events after lead deletion must not panic.
                shell.orchestration_session_changed(worker, cx);
                shell.orchestration_session_changed(lead, cx);
                shell.schedule_orchestration(lead, cx);
            })
            .unwrap();
    }
}
