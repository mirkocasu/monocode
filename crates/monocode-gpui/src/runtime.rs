use crate::store::{Database, locked};
use monocode_core::agent::{Approval, Control, Landing, Settings, TurnRequest};
#[cfg(test)]
use monocode_core::store::Store;
use monocode_core::transcript::{
    Role as RowRole, edited_paths, message_text, set_tool_call, tool_call, turn_key,
};
use monocode_core::{
    provider::{self, Event, Kind, Request},
    shell_run,
    store::Session,
    transcript::{Row, Transcript},
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
pub(crate) mod contributions;
#[cfg(all(test, unix))]
mod follow_up_tests;
mod handoff;
#[cfg(all(test, unix))]
mod handoff_tests;
#[cfg(all(test, unix))]
mod in_flight_tests;
#[cfg(all(test, unix))]
mod mock_provider;
mod persistence;
pub(crate) mod remote;
#[cfg(all(test, unix))]
mod shell_tests;
mod update;
mod visual_discovery;
#[cfg(all(test, unix))]
mod visual_tests;
use persistence::PendingSave;
pub(crate) use persistence::{recover_kept, show_kept};
pub(crate) use update::{End, Update, coalesce};

/// Final transition per provider request ID in one emitted update.
#[derive(Default)]
pub(crate) struct ApprovalUpdates {
    pub(crate) pending: Vec<Approval>,
    pub(crate) resolved: Vec<String>,
}
impl ApprovalUpdates {
    pub(crate) fn request(&mut self, approval: Approval) {
        self.resolved.retain(|id| id != &approval.id);
        self.pending.retain(|a| a.id != approval.id);
        self.pending.push(approval);
    }
    pub(crate) fn resolve(&mut self, id: String) {
        self.pending.retain(|a| a.id != id);
        if !self.resolved.contains(&id) {
            self.resolved.push(id);
        }
    }
}

/// Runs a turn's worker, which blocks for the whole turn, on a thread of its
/// own: a fixed-size background pool would otherwise starve behind long turns.
/// Without the live services the test executor runs it deterministically.
pub(crate) fn spawn_worker(cx: &gpui::App, work: impl FnOnce() + Send + 'static) {
    if crate::outside::live(cx) {
        std::thread::Builder::new()
            .name("monocode-turn".into())
            .spawn(work)
            .expect("the turn worker thread starts");
    } else {
        cx.background_executor()
            .spawn(async move { work() })
            .detach();
    }
}
struct TurnInput {
    summary: Session,
    prompt: String,
    settings: Settings,
    launch: TurnRequest,
}
/// What `publish` fails with when the conversation's window is gone.
pub(crate) const WINDOW_CLOSED: &str = "Window closed";
fn publish(
    tx: &async_channel::Sender<Update>,
    cancel: &AtomicBool,
    update: Update,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(provider::STOPPED.into());
    }
    tx.send_blocking(update).map_err(|_| WINDOW_CLOSED.into())
}

/// Quitting is process-wide and one-way, so a test that quits runs alone in a
/// fresh copy of the test binary. True in that copy; the parent checks its result.
#[cfg(test)]
pub(crate) fn runs_alone(test: &str) -> bool {
    const ALONE: &str = "MONOCODE_QUIT_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[allow(
    clippy::too_many_arguments,
    reason = "Mirrors the turn worker inputs: the turn, its channels and its stores"
)]
pub(crate) fn run_turn(
    summary: Session,
    prompt: String,
    settings: Settings,
    launch: TurnRequest,
    controls: std::sync::mpsc::Receiver<Control>,
    store: Database,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<Update>,
    resolve_binary: impl Fn(Kind) -> Option<std::path::PathBuf>,
) {
    run_turn_using(
        TurnInput {
            summary,
            prompt,
            settings,
            launch,
        },
        controls,
        store,
        cancel,
        tx,
        resolve_binary,
    );
}

fn run_turn_using(
    input: TurnInput,
    controls: std::sync::mpsc::Receiver<Control>,
    store: Database,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<Update>,
    resolve_binary: impl Fn(Kind) -> Option<std::path::PathBuf>,
) {
    let TurnInput {
        summary,
        prompt,
        mut settings,
        mut launch,
    } = input;
    let _registration = monocode_core::process::register_turn(cancel.clone());
    if settings.account.root.is_none() && settings.account.id != monocode_core::accounts::DEFAULT {
        settings.account.root = locked(&store)
            .ok()
            .and_then(|s| s.data_dir().map(std::path::Path::to_path_buf));
    }
    let source_account = settings.account.id.clone();
    let user_request = prompt.clone();
    let mut transcript = Transcript::default();
    let mut history_loaded = false;
    let mut pending = PendingSave::new(std::time::Instant::now());
    pending.own_context(&summary.provider, &source_account);
    let mut initial_delivery = None;
    let mut accepted_messages = Vec::new();
    let mut provider_id = summary.provider_id.clone();
    let mut turn_start = 0;
    let mut turn_receipt: Option<(usize, monocode_core::agent::TurnInfo)> = None;
    let mut yielded_completed_at: Option<u64> = None;
    let mut mono_fingerprint = None;
    let mut visual_introduction = None;
    let mut prepared_handoff = None;
    let mut handoff_accepted = false;
    // SessionReview's recorded turn: its project and id, once the baseline is taken.
    let mut checkpoint: Option<(String, String)> = None;
    let mut created_worktree = None;
    let mut context = locked(&store)
        .ok()
        .and_then(|s| s.context_usage(summary.id).ok().flatten())
        .unwrap_or_default();
    // Context usage does not persist the running cost total, so the last
    // recorded turn supplies the baseline for the next turn's delta.
    if context.cost_total_usd.is_none() {
        context.cost_total_usd = locked(&store)
            .ok()
            .and_then(|s| s.turn_receipts(summary.id).ok())
            .and_then(|turns| {
                turns
                    .into_iter()
                    .max_by_key(|(turn, _)| *turn)
                    .and_then(|(_, info)| info.metrics?.total_cost_usd)
            });
    }
    let mut usage_limit = None;
    let result = (|| {
        // Launched just before the quit, this turn would only be cancelled, and
        // saving its prompt would mark the message delivered. Leave it queued.
        if launch.mono_message_id.is_some() && monocode_core::process::shutting_down() {
            return Err(provider::STOPPED.into());
        }
        if let Some(reason) = locked(&store)?.edit_recovery_reason(summary.id)? {
            return Err(reason);
        }
        if settings.worktree_removed {
            return Err("Select a branch or worktree to continue this conversation.".into());
        }
        if !monocode_core::util::paths::is_remote_path(&summary.cwd)
            && let Some(wt) = settings.worktree_cwd.as_deref()
            && !std::path::Path::new(wt).is_dir()
        {
            if std::path::Path::new(&summary.cwd).is_dir() {
                let mut persisted = settings.clone();
                persisted.worktree_removed = true;
                let _ = locked(&store).and_then(|s| s.save_agent_settings(summary.id, &persisted));
            }
            return Err(format!(
                "Worktree directory is missing ({wt}). Select a branch or worktree to continue."
            ));
        }
        if settings.account.id != monocode_core::accounts::DEFAULT
            && !locked(&store)?
                .provider_accounts()?
                .exists(Kind::from_id(&summary.provider), &settings.account.id)
        {
            return Err(
                "This provider account was removed. Choose another account to continue.".into(),
            );
        }
        // A turn that couldn't be saved must land before this one starts from
        // the history without it, and writes over its rows.
        persistence::save_kept(&store, summary.id).map_err(|error| {
            format!(
                "This conversation's last reply isn't saved yet: {error}. Free some disk space, then try again."
            )
        })?;
        transcript = store.remote().load(summary.id)?;
        history_loaded = true;
        turn_start = transcript.rows.len();
        settings.operator_enabled |= settings.operator;
        let mut persisted = settings.clone();
        persisted.handoff = None;
        // These modes belong to this turn, not the next composer draft.
        persisted.plan = false;
        persisted.operator = false;
        persisted.orchestrator = false;
        let start = launch.begin_prompt(&mut transcript, &prompt);
        let started_at = transcript.rows[start].sent_at;
        transcript.attach_files(&launch.attachments);
        // Show the working receipt while connecting, before the first token.
        transcript.begin(RowRole::Assistant);
        // Keep the already painted prompt in the failure replay even if saving
        // the turn's configuration fails before its first transcript write.
        locked(&store)?.configure_agent(summary.id, &summary.provider, &persisted)?;
        {
            let rows = &transcript.rows[start..];
            let store = locked(&store)?;
            match launch.mono_message_id.as_deref() {
                Some(message) => store.deliver_follow_up(summary.id, start, rows, message)?,
                None => store.write_rows(summary.id, start, rows)?,
            }
        }
        if !launch.text_only {
            let marker = monocode_core::store::InFlight {
                cwd: summary.cwd.clone(),
                started_at: monocode_core::time::now_ms(),
                plan: settings.plan,
                orchestrator: settings.orchestrator,
                operator: settings.operator,
                access: settings.access,
                resume: launch.resume_after_restart && launch.mono.is_none(),
            };
            // Resume is best effort; a failed marker must not fail the turn.
            if let Err(error) = locked(&store)?.mark_in_flight(summary.id, &marker) {
                eprintln!("Could not record running turn {}: {error}", summary.id);
            }
        }
        let mut info =
            launch
                .turn_model
                .clone()
                .unwrap_or_else(|| monocode_core::agent::TurnInfo {
                    provider: summary.provider.clone(),
                    model_id: settings.model.clone(),
                    ..Default::default()
                });
        info.started_at = info.started_at.or(started_at);
        // The receipt's key follows all continuation rows of the prompt.
        let turn = turn_key(&transcript.rows);
        persistence::save_turn_receipt(&store, summary.id, turn, info.clone())?;
        turn_receipt = Some((turn, info));
        initial_delivery = launch.mono_message_id.clone();
        let creating_worktree = settings.new_worktree && settings.worktree_cwd.is_none();
        publish(
            &tx,
            &cancel,
            Update {
                delivered: launch.mono_message_id.clone(),
                ..Update::rows(
                    start,
                    &transcript.rows[start..],
                    if creating_worktree {
                        "Creating worktree…"
                    } else if settings.pending_provider_switch.is_some() {
                        "Preparing handoff…"
                    } else {
                        "Connecting…"
                    },
                )
            },
        )?;
        if creating_worktree {
            let path = monocode_core::git::create_worktree(
                std::path::Path::new(&summary.cwd),
                settings.worktree_base.as_deref().unwrap_or("HEAD"),
                summary.id,
            )?;
            let cwd = path.to_string_lossy().into_owned();
            created_worktree = Some(cwd.clone());
            settings.worktree_cwd = Some(cwd.clone());
            settings.new_worktree = false;
            {
                let store = locked(&store)?;
                let mut persisted = store.agent_settings(summary.id)?.unwrap_or_default();
                persisted.worktree_cwd = Some(cwd.clone());
                persisted.new_worktree = false;
                store.save_agent_settings(summary.id, &persisted)?;
            }
            publish(
                &tx,
                &cancel,
                Update {
                    worktree_cwd: Some(cwd),
                    ..Update::rows(transcript.rows.len(), &[], "Connecting…")
                },
            )?;
        }
        if let Some(source) = settings.pending_provider_switch.take() {
            // The turn's first step: the outgoing model's recap can take a while.
            let mut transfer = monocode_core::tool::ToolCall::new(
                "provider-handoff",
                monocode_core::tool::HANDOFF,
            );
            let from = if source.model_label.is_empty() {
                Kind::from_id(&source.from).label()
            } else {
                source.model_label.as_str()
            };
            transfer.input = serde_json::json!({ "from": from }).to_string();
            let transfer_row = transcript.begin_tool(&transfer);
            pending.changed(transfer_row);
            publish(
                &tx,
                &cancel,
                Update::rows(
                    transfer_row,
                    &transcript.rows[transfer_row..],
                    "Preparing handoff…",
                ),
            )?;
            let root = locked(&store)?.data_dir().map(std::path::Path::to_path_buf);
            let prepared = handoff::prepare(
                summary.id,
                &source,
                settings.worktree_cwd.as_deref().unwrap_or(&summary.cwd),
                &user_request,
                &transcript.rows[..turn_start],
                root,
                cancel.clone(),
                &resolve_binary,
            );
            transfer.state = if cancel.load(Ordering::Relaxed) {
                monocode_core::tool::ToolState::Cancelled
            } else {
                monocode_core::tool::ToolState::Completed
            };
            set_tool_call(&mut transcript.rows, transfer_row, &transfer);
            pending.changed(transfer_row);
            settings.handoff = Some(prepared.clone());
            prepared_handoff = Some(prepared.clone());
            provider_id = None;
            {
                let store = locked(&store)?;
                store.reset_provider_id(summary.id)?;
                let mut persisted = store.agent_settings(summary.id)?.unwrap_or_default();
                persisted.pending_provider_switch = None;
                persisted.handoff = Some(prepared.clone());
                store.save_agent_settings(summary.id, &persisted)?;
            }
            publish(
                &tx,
                &cancel,
                Update {
                    handoff: Some(Some(prepared)),
                    ..Update::rows(
                        transfer_row,
                        &transcript.rows[transfer_row..],
                        "Connecting…",
                    )
                },
            )?;
        }
        let kind = Kind::parse(&summary.provider)
            .ok_or_else(|| format!("Unknown provider: {}", summary.provider))?;
        let binary = resolve_binary(kind).ok_or_else(|| {
            format!(
                "{} Set MONOCODE_{}_BINARY to choose a different path.",
                kind.unavailable_hint(),
                kind.id().to_uppercase()
            )
        })?;
        // These providers parse slash arguments themselves. App context before
        // the command would turn it into an ordinary message instead.
        let prompt = launch.prepared_prompt.take().unwrap_or(prompt);
        // Shell runs since the last turn go with this prompt, not its history.
        let shell_start = shell_run::pending_start(&transcript.rows[..turn_start]);
        let raw_native_command = provider::is_raw_command(kind, &prompt);
        let prompt = if raw_native_command {
            prompt
        } else if let Some(mono) = &launch.mono {
            let files = monocode_core::mono::load_files(&mono.root, &mono.mono)?;
            let rotated = provider_id.is_some() && context.ratio().is_some_and(|r| r >= 0.8);
            if rotated {
                provider_id = None;
                locked(&store)?.reset_provider_id(summary.id)?;
            }
            let receipt =
                locked(&store)?.setting(&monocode_core::store::keys::mono_context(summary.id))?;
            let rules = monocode_core::util::ids::content_hash(&monocode_core::mono::instructions(
                &mono.mono,
                &mono.executable,
            ));
            let held_rules = receipt
                .as_deref()
                .and_then(|r| serde_json::from_str::<serde_json::Value>(r).ok())
                .and_then(|r| r["rules"].as_str().map(str::to_owned));
            let added = monocode_core::mono::context(
                &mono.mono,
                &files,
                &mono.executable,
                monocode_core::mono::rules_in_system(
                    kind,
                    provider_id.is_some(),
                    held_rules.as_deref(),
                    &rules,
                ),
            );
            let fingerprint = monocode_core::util::ids::content_hash(&added);
            mono_fingerprint = Some((fingerprint.clone(), rules.clone()));
            let expected =
                serde_json::json!({"provider":provider_id,"hash":fingerprint,"rules":rules})
                    .to_string();
            let intro = if provider_id.is_none() || receipt.as_deref() != Some(&expected) {
                added
            } else {
                String::new()
            };
            let brief = if provider_id.is_none() && turn_start > 0 {
                monocode_core::mono::rotation_brief(&transcript.rows[..turn_start])
            } else {
                String::new()
            };
            let prompt = if let Some(handoff) = &settings.handoff {
                monocode_core::response::wrap_handoff_prompt(&handoff.from, &handoff.brief, &prompt)
            } else {
                prompt
            };
            // Outside the hashed context, so the clock never resends it.
            let now = chrono::Local::now().format("%A %-d %B %Y, %H:%M");
            format!("{intro}\n\n{brief}\n\n<local_time>{now}</local_time>\n{prompt}")
        } else if let Some(handoff) = &settings.handoff {
            monocode_core::response::wrap_handoff_prompt(&handoff.from, &handoff.brief, &prompt)
        } else if provider_id.is_none() && shell_start > 0 {
            let history = conversation_history(&transcript.rows[..shell_start]);
            format!(
                "Continue this conversation, using the prior messages as context.\n\n{history}\nCurrent user message:\n{prompt}"
            )
        } else {
            prompt
        };
        let cwd = settings.worktree_cwd.as_deref().unwrap_or(&summary.cwd);
        if launch.mono.is_none()
            && cwd != "~"
            && let Some(store) = monocode_core::checkpoint::store()
        {
            let id = monocode_core::checkpoint::new_turn_id();
            let session = summary.id.to_string();
            // Capture errors are persisted and shown in the review.
            // An interrupted turn continues with this session's edit evidence.
            let _ = store
                .capture(&session, cwd, &edited_paths(&transcript.rows[..turn_start]))
                .and_then(|()| store.begin_turn(&session, cwd, &id));
            checkpoint = Some((cwd.to_owned(), id));
        }
        let mut prompt = provider::prepare_prompt(
            kind,
            &prompt,
            cwd,
            &launch.attachments,
            &launch.disabled_skill_paths,
        )?;
        if !raw_native_command
            && let Some(shell) = shell_run::context(
                &shell_run::pending(&transcript.rows[..turn_start]),
                !user_request.trim().is_empty(),
            )
        {
            prompt = format!("{shell}\n\n{prompt}");
        }
        if !raw_native_command && prompt.contains("@note:") {
            let notes = locked(&store)?.notes()?;
            for note in notes {
                let token = format!("@note:{}", note.id);
                if monocode_core::composer::live_text(&prompt)
                    .split_whitespace()
                    .any(|word| word.trim_end_matches([',', '.', ';']) == token)
                {
                    prompt = format!(
                        "Referenced note: {}\n<note>\n{}\n</note>\n\n{prompt}",
                        note.title,
                        monocode_core::util::text::limit(&note.body, 64_000)
                    );
                }
            }
        }
        if !raw_native_command && settings.orchestrator {
            let inspection = if kind == Kind::Antigravity {
                "\nFor shell inspection during planning, use simple pwd, ls, find (without actions), cat, head, tail, wc or grep commands. Shell scripts, pipelines, substitutions and other execution are denied; prefer native file/search tools."
            } else {
                ""
            };
            prompt = format!(
                "{}{inspection}\n\nUser request:\n{prompt}",
                monocode_core::orchestration::INSTRUCTIONS
            );
        }
        if !raw_native_command && settings.operator_enabled {
            let cli = std::env::current_exe().map_err(|e| e.to_string())?;
            prompt = format!(
                "{}\n\n{prompt}",
                monocode_core::app_access::operator_instructions(&shlex_quote(
                    &cli.to_string_lossy()
                ))
            );
        }
        // Every foreground session receives an independent visual capability.
        // This happens after configuration was persisted, and the turn's env is
        // transport-only, so credentials never enter saved conversation settings.
        let visual_bridge = if !launch.text_only && !raw_native_command {
            Some(monocode_core::visual_bridge::Server::start(summary.id)?)
        } else {
            None
        };
        if let Some(visual_bridge) = &visual_bridge {
            let executable = std::env::current_exe().map_err(|e| e.to_string())?;
            launch
                .environment
                .extend(visual_bridge.environment(&executable));
            visual_introduction = visual_discovery::Discovery::prepare(
                &*locked(&store)?,
                summary.id,
                kind,
                &settings.account.id,
                provider_id.as_deref(),
                &executable,
            )?;
            if let Some(discovery) = &visual_introduction {
                prompt = discovery.prepend(prompt);
            }
        }
        let mono_session = launch.mono.is_some();
        settings.access = kind.supported_access(settings.access);
        let request = Request {
            owner: Some(summary.id),
            kind,
            binary,
            cwd: settings
                .worktree_cwd
                .as_deref()
                .unwrap_or(&summary.cwd)
                .into(),
            prompt,
            provider_id: provider_id.clone(),
            model: settings.model.clone(),
            settings,
            turn: launch,
        };
        let mut tool_rows = std::collections::HashMap::new();
        let mut provider_done = false;
        // The provider has finished an answer and is idle.
        let mut provider_yielded = false;
        // The running background tasks the provider last published.
        let mut running_tasks: Vec<provider::BackgroundTask> = Vec::new();
        let result = provider::run_with_controls(
            request,
            cancel.clone(),
            Some(controls),
            |events| {
                // Cancellation freezes the transcript, even while the native
                // provider drains its interrupt acknowledgement.
                if cancel.load(Ordering::Relaxed) {
                    return Err(provider::STOPPED.into());
                }
                let publications = visual_bridge
                    .as_ref()
                    .map(|bridge| bridge.drain())
                    .unwrap_or_default();
                if events.is_empty() && publications.is_empty() {
                    return Ok(());
                }
                let mut start = transcript.rows.len();
                let mut status = "Streaming…".to_string();
                let mut changed_id = None;
                let mut model = None;
                let mut config_model = None;
                let mut config_settings = None;
                let mut context_changed = false;
                let mut metrics = None;
                let mut background = None;
                let mut yielded_flag = None;
                let mut approvals = ApprovalUpdates::default();
                let mut approvals_save_failed = Vec::new();
                let mut questions = Vec::new();
                let mut questions_resolved = Vec::new();
                let mut handoff = None;
                let mut turn_ready = false;
                let mut follow_up_delivered = Vec::new();
                let mut follow_up_refused = Vec::new();
                let mut follow_up_errors = Vec::new();
                let mut boundary = false;
                let mut commands = None;
                let mut provider_turn_id = None;
                for event in events {
                    match event {
                        Event::Commands(discovered) => commands = Some(discovered),
                        Event::TurnId(id) => {
                            if let Some((_, info)) = &mut turn_receipt {
                                info.provider_turn_id = Some(id.clone());
                            }
                            provider_turn_id = Some(id);
                        }
                        Event::Ready => {
                            turn_ready = true;
                            boundary = true;
                            if prepared_handoff.is_some() && !handoff_accepted {
                                handoff_accepted = true;
                                handoff = Some(None);
                                let store = locked(&store)?;
                                let mut persisted =
                                    store.agent_settings(summary.id)?.unwrap_or_default();
                                persisted.handoff = None;
                                store.save_agent_settings(summary.id, &persisted)?;
                            }
                        }
                        Event::FollowUp(message) => {
                            yielded_completed_at = None;
                            let at = transcript.begin_prompt(
                                RowRole::User,
                                message.sent_at,
                                &message.text,
                            );
                            start = start.min(at);
                            transcript.attach_files(&message.attachments);
                            // Paint the working receipt with the accepted steer,
                            // even when the provider has no new output yet.
                            transcript.begin(RowRole::Assistant);
                            let turn = turn_key(&transcript.rows);
                            pending.accept(
                                &store,
                                summary.id,
                                at,
                                &transcript,
                                &message.id,
                                std::time::Instant::now(),
                            )?;
                            if let Some((root_turn, root)) = &turn_receipt {
                                // A steer keeps its send time and model identity,
                                // while timing/metrics belong to the original run.
                                let steer = monocode_core::agent::TurnInfo {
                                    joined_turn: Some(*root_turn),
                                    provider: root.provider.clone(),
                                    model: root.model.clone(),
                                    model_id: root.model_id.clone(),
                                    provider_turn_id: root.provider_turn_id.clone(),
                                    ..Default::default()
                                };
                                persistence::save_turn_receipt(&store, summary.id, turn, steer)?;
                            }
                            accepted_messages.push(message.id.clone());
                            follow_up_delivered.push(message.id);
                        }
                        Event::FollowUpRefused { id, .. } => follow_up_refused.push(id),
                        Event::FollowUpFailed { id, error } => follow_up_errors.push((id, error)),
                        Event::BeginAssistant => {
                            if transcript
                                .rows
                                .last()
                                .is_none_or(|r| r.role != RowRole::Assistant || !r.text.is_empty())
                            {
                                let at = transcript.begin(RowRole::Assistant);
                                start = start.min(at);
                                pending.changed(at);
                            }
                        }
                        Event::Text(text) => {
                            if transcript
                                .rows
                                .last()
                                .is_none_or(|r| r.role != RowRole::Assistant)
                            {
                                start = start.min(transcript.begin(RowRole::Assistant));
                            }
                            let at = transcript.append(&text);
                            if provider_yielded && !text.trim().is_empty() {
                                yielded_completed_at = Some(monocode_core::time::now_ms());
                            }
                            start = start.min(at);
                            pending.changed(at);
                        }
                        Event::Reasoning(text) => {
                            if text.is_empty() {
                                continue;
                            }
                            yielded_completed_at = None;
                            if transcript
                                .rows
                                .last()
                                .is_none_or(|r| r.role != RowRole::Reasoning)
                            {
                                start = start.min(transcript.begin(RowRole::Reasoning));
                            }
                            let at = transcript.append(&text);
                            start = start.min(at);
                            pending.changed(at);
                        }
                        Event::Tool(tool) => {
                            yielded_completed_at = None;
                            if tool.is_compaction() {
                                status = if tool.state == monocode_core::tool::ToolState::Running {
                                    "Compacting context…"
                                } else {
                                    "Working…"
                                }
                                .into();
                            }
                            let ix = *tool_rows
                                .entry(tool.id.clone())
                                .or_insert_with(|| transcript.begin(RowRole::Tool));
                            set_tool_call(&mut transcript.rows, ix, &tool);
                            start = start.min(ix);
                            pending.changed(ix);
                            contributions::record(&store, summary.id, &summary.cwd, &tool);
                        }
                        Event::SessionId(id) => {
                            if provider_id.as_ref() != Some(&id) {
                                let store = locked(&store)?;
                                let mut settings =
                                    store.agent_settings(summary.id)?.unwrap_or_default();
                                let current = store
                                    .session(summary.id)?
                                    .map(|session| session.provider)
                                    .unwrap_or_default();
                                match settings.landing(&current, &summary.provider, &source_account)
                                {
                                    Landing::Outgoing(pending) => {
                                        pending.provider_id = Some(id.clone());
                                        store.save_agent_settings(summary.id, &settings)?;
                                    }
                                    Landing::Selected => store.provider_id(summary.id, &id)?,
                                    Landing::Elsewhere => {}
                                }
                                provider_id = Some(id.clone());
                                changed_id = Some(id);
                            }
                        }
                        Event::Model(id) => model = Some(id),
                        Event::ConfigChanged {
                            model: changed_model,
                            model_settings,
                        } => {
                            let store = locked(&store)?;
                            let mut settings =
                                store.agent_settings(summary.id)?.unwrap_or_default();
                            let current = store
                                .session(summary.id)?
                                .map(|session| session.provider)
                                .unwrap_or_default();
                            match settings.landing(&current, &summary.provider, &source_account) {
                                Landing::Outgoing(pending) => {
                                    if let Some(id) = &changed_model {
                                        pending.model = Some(id.clone());
                                    }
                                    pending.model_settings.extend(model_settings.clone());
                                }
                                Landing::Selected => {
                                    if let Some(id) = &changed_model {
                                        settings.model = Some(id.clone());
                                    }
                                    settings.model_settings.extend(model_settings.clone());
                                }
                                Landing::Elsewhere => {}
                            }
                            store.save_agent_settings(summary.id, &settings)?;
                            if changed_model.is_some() {
                                model = changed_model.clone();
                                config_model = changed_model;
                            }
                            config_settings
                                .get_or_insert_with(std::collections::HashMap::new)
                                .extend(model_settings);
                        }
                        Event::Interjection {
                            text,
                            custom_type,
                            severity,
                        } => {
                            let note = monocode_core::transcript::Interjection {
                                text,
                                custom_type,
                                severity,
                            };
                            let at = transcript.begin_interjection(&note);
                            start = start.min(at);
                            pending.changed(at);
                            boundary = true;
                        }
                        Event::Metrics(mut reading) => {
                            let spent = turn_receipt
                                .as_ref()
                                .and_then(|(_, info)| info.metrics?.cost_usd)
                                .unwrap_or(0.);
                            context.apply_cost(&mut reading, spent);
                            if reading.cost_usd.is_some() {
                                context_changed = true;
                                pending.context_changed();
                            }
                            if let Some((_, info)) = &mut turn_receipt {
                                info.metrics = Some(reading);
                            }
                            metrics = Some(reading);
                        }
                        Event::CacheTtl(ttl) => {
                            context.merge_cache_ttl(ttl);
                            context_changed = true;
                            pending.context_changed();
                        }
                        Event::CompactionWindow(window) => {
                            context.set_compaction_window(window);
                            context_changed = true;
                        }
                        Event::Context { used, window } => {
                            context.merge(used, window);
                            context_changed = true;
                            pending.context_changed();
                        }
                        Event::Approval(approval) => {
                            status = "Waiting for approval".into();
                            approvals_save_failed.retain(|(failed, _)| failed != &approval.id);
                            approvals.request(approval);
                            boundary = true;
                        }
                        Event::ApprovalResolved(id) => {
                            approvals_save_failed.retain(|(failed, _)| failed != &id);
                            approvals.resolve(id);
                            boundary = true;
                        }
                        Event::ApprovalSaveFailed { id, error } => {
                            status = error.clone();
                            approvals_save_failed.retain(|(failed, _)| failed != &id);
                            approvals_save_failed.push((id, error));
                            boundary = true;
                        }
                        Event::Question(question) => {
                            status = "Waiting for your answer".into();
                            questions.push(question);
                            boundary = true;
                        }
                        Event::QuestionResolved(id) => {
                            questions_resolved.push(id);
                            boundary = true;
                        }
                        Event::Status(text) => status = text,
                        Event::Yielded(yielded) => {
                            provider_yielded = yielded;
                            if let Some(at) = settle_yield(
                                &mut transcript,
                                provider_yielded,
                                &mut yielded_completed_at,
                            ) {
                                start = start.min(at);
                                pending.changed(at);
                            }
                            if let Some(at) = yielded_background_rows(
                                &mut transcript,
                                &mut tool_rows,
                                &running_tasks,
                                mono_session && provider_yielded,
                            )? {
                                start = start.min(at);
                                pending.changed(at);
                            }
                            yielded_flag = Some(yielded);
                        }
                        Event::Background(tasks) => {
                            if let Some(at) = settle_yield(
                                &mut transcript,
                                provider_yielded,
                                &mut yielded_completed_at,
                            ) {
                                start = start.min(at);
                                pending.changed(at);
                            }
                            if let Some(at) = yielded_background_rows(
                                &mut transcript,
                                &mut tool_rows,
                                &tasks,
                                mono_session && provider_yielded,
                            )? {
                                start = start.min(at);
                                pending.changed(at);
                            }
                            running_tasks.clone_from(&tasks);
                            background = Some(tasks);
                        }
                        Event::UsageLimited(limit) => usage_limit = Some(limit),
                        Event::Done => {
                            if let Some(at) = settle_background(&mut transcript, &tool_rows, &[])? {
                                start = start.min(at);
                                pending.changed(at);
                            }
                            provider_done = true;
                            status = "Ready".into();
                            boundary = true;
                        }
                    }
                }
                for publication in &publications {
                    let at = transcript.begin_visual(&publication.document);
                    start = start.min(at);
                    pending.changed(at);
                    boundary = true;
                }
                let now = std::time::Instant::now();
                // A failed save does not end the turn, which would kill the
                // provider and its background tasks: the rows stay buffered,
                // the next flush retries them and the end of the turn reports
                // what still could not be saved.
                let saved =
                    if pending.due(boundary, now) && !(provider_done && publications.is_empty()) {
                        pending
                            .flush(&store, summary.id, &transcript, &context, now)
                            .inspect_err(|error| {
                                pending.flush_failed(now);
                                status = format!("Saving failed: {error} · Retrying");
                            })
                    } else {
                        Ok(())
                    };
                let published = publish(
                    &tx,
                    &cancel,
                    Update {
                        commands,
                        provider_turn_id,
                        turn_ready,
                        follow_up_delivered,
                        follow_up_refused,
                        follow_up_errors,
                        provider_id: changed_id,
                        model,
                        config_model,
                        config_settings,
                        context: context_changed.then_some(context),
                        metrics,
                        background,
                        yielded: yielded_flag,
                        approvals: approvals.pending,
                        approvals_resolved: approvals.resolved,
                        approvals_save_failed,
                        questions,
                        questions_resolved,
                        handoff,
                        ..Update::rows(start, &transcript.rows[start..], status)
                    },
                );
                // A tool succeeds only after both durable storage and the live
                // transcript update have accepted the visual.
                for publication in publications {
                    let result = saved.as_ref().and(published.as_ref()).map(|_| {
                        serde_json::json!({"id":publication.document.id,"title":publication.document.title,"saved":true})
                    }).map_err(Clone::clone);
                    let _ = publication.reply.send(result);
                }
                published
            },
        );
        if result.is_ok()
            && let Some((fingerprint, rules)) = &mono_fingerprint
        {
            locked(&store)?.save_setting(
                &monocode_core::store::keys::mono_context(summary.id),
                &serde_json::json!({"provider":provider_id,"hash":fingerprint,"rules":rules})
                    .to_string(),
            )?;
        }
        if result.is_ok()
            && !cancel.load(Ordering::Relaxed)
            && let Some(discovery) = &visual_introduction
        {
            discovery.remember(&*locked(&store)?, provider_id.as_deref())?;
        }
        result
    })();
    // A provider killed or cancelled by the quit was interrupted, not failed.
    // Its marker stays so the next launch can settle and continue it; a turn
    // that completed while the app was quitting is simply done.
    let quitting = monocode_core::process::shutting_down() && result.is_err();
    let cancelled = quitting
        || cancel.load(Ordering::Relaxed)
        || result
            .as_ref()
            .is_err_and(|error| provider::is_stopped(error));
    let steers_settled = result.is_ok() && !cancelled;
    let handoff = prepared_handoff.map(|mut ready| {
        if handoff_accepted {
            None
        } else {
            // This accepted user message never reached the incoming provider.
            // Carry it with the ready packet when the user continues later.
            if !user_request.trim().is_empty() {
                ready
                    .brief
                    .push_str("\n\nAfter the switch, before this message, the user also sent:\n\n");
                ready.brief.push_str(&user_request);
            }
            Some(ready)
        }
    });
    let handoff_save = if let Some(ready) = &handoff {
        locked(&store).and_then(|store| {
            let mut persisted = store.agent_settings(summary.id)?.unwrap_or_default();
            persisted.pending_provider_switch = None;
            persisted.handoff = ready.clone();
            store.save_agent_settings(summary.id, &persisted)
        })
    } else {
        Ok(())
    };
    // A storage error or cancelled publish can leave this turn's latest rows
    // unseen by the UI. Replay the turn on failure before sending an error or
    // settled tools; starting after those missing rows would abort in patch().
    let mut final_start = if result.is_err() {
        turn_start
    } else {
        transcript.rows.len()
    };
    for ix in turn_start..transcript.rows.len() {
        if let Some(mut tool) = tool_call(&transcript.rows, ix)
            && tool.state == monocode_core::tool::ToolState::Running
        {
            tool.state = if cancelled {
                monocode_core::tool::ToolState::Cancelled
            } else {
                monocode_core::tool::ToolState::Failed
            };
            if tool.output.is_empty() {
                tool.output = if quitting {
                    monocode_core::process::INTERRUPTED_BY_QUIT.into()
                } else if cancelled {
                    "Cancelled".into()
                } else {
                    result
                        .as_ref()
                        .err()
                        .cloned()
                        .unwrap_or_else(|| {
                            "No completion result was received before the turn ended.".into()
                        })
                        .into()
                };
            }
            set_tool_call(&mut transcript.rows, ix, &tool);
            final_start = final_start.min(ix);
        }
    }
    if let Some((cwd, id)) = &checkpoint
        && let Some(store) = monocode_core::checkpoint::store()
    {
        // The provider has exited, so this snapshot is the turn's settled result.
        let session = summary.id.to_string();
        let _ = store
            .capture(&session, cwd, &edited_paths(&transcript.rows[turn_start..]))
            .and_then(|()| store.finish_turn(&session, cwd, id));
    }
    // Rows the store refused stay in memory and in a journal until a later
    // save succeeds; the UI already shows them.
    let keep_turn = |transcript: &Transcript| {
        let unsaved = persistence::Unsaved {
            session: summary.id,
            start: turn_start,
            rows: transcript.rows[turn_start..].to_vec(),
        };
        if persistence::keep(&store, unsaved) {
            "The reply is kept and saves once there's room"
        } else {
            "The reply is kept until Monocode quits and saves once there's room"
        }
    };
    let mut kept_unsaved = false;
    let (start, rows, mut status, mut end) = if !history_loaded {
        // A rejected preflight has no row baseline. Writing an error at row 0
        // would replace a real conversation's first saved message.
        if cancelled {
            (0, Vec::new(), "Ready".into(), End::Ready)
        } else {
            let error = result
                .err()
                .unwrap_or_else(|| "Conversation was not loaded".into());
            (0, Vec::new(), error, End::Failed)
        }
    } else if let Err(error) = result
        && !cancelled
    {
        let start = final_start.min(transcript.begin(RowRole::Error));
        transcript.append(&error);
        pending.changed(start);
        let error = match pending.flush(
            &store,
            summary.id,
            &transcript,
            &context,
            std::time::Instant::now(),
        ) {
            Ok(()) => error,
            Err(storage) => format!(
                "{error} · Saving failed: {storage} · {}",
                keep_turn(&transcript)
            ),
        };
        (start, transcript.rows[start..].to_vec(), error, End::Failed)
    } else {
        if final_start < transcript.rows.len() {
            pending.changed(final_start);
        }
        let saved = pending.flush(
            &store,
            summary.id,
            &transcript,
            &context,
            std::time::Instant::now(),
        );
        let (start, status, end) = match saved {
            Ok(()) => (final_start, "Ready".into(), End::Ready),
            Err(error) => {
                kept_unsaved = true;
                (
                    final_start.min(turn_start),
                    format!("Saving failed: {error} · {}", keep_turn(&transcript)),
                    End::Failed,
                )
            }
        };
        (start, transcript.rows[start..].to_vec(), status, end)
    };
    // Settle provenance in storage before notifying the view, including when
    // its window has closed or the provider was cancelled.
    if let Some((turn, mut info)) = turn_receipt {
        let completed = yielded_completed_at.unwrap_or_else(monocode_core::time::now_ms);
        info.duration_ms = info.started_at.map_or(0, |at| completed.saturating_sub(at));
        info.duration_known = true;
        info.completed_at = info.started_at.map(|_| completed);
        if let Err(error) = persistence::save_turn_receipt(&store, summary.id, turn, info) {
            status = format!("{status} · Saving turn metadata failed: {error}");
            end = End::Failed;
        }
    }
    if let Err(error) = handoff_save {
        status = format!("{status} · Saving handoff failed: {error}");
        end = End::Failed;
    }
    if !quitting && let Err(error) = locked(&store).and_then(|s| s.clear_in_flight(summary.id)) {
        eprintln!("Could not clear running turn {}: {error}", summary.id);
    }
    // Final status must still arrive after cancellation. Dropping a window closes
    // the receiver, so the worker never keeps a closed viewport alive.
    let _ = tx.send_blocking(Update {
        // A stop can make the UI skip intermediate updates. Keep the created
        // checkout in the final receipt so the next Send cannot create it twice.
        worktree_cwd: created_worktree,
        follow_up_delivered: accepted_messages,
        delivered: initial_delivery,
        provider_id,
        usage_limit: if cancelled { None } else { usage_limit },
        handoff,
        kept_unsaved,
        steers_settled: steers_settled && end == End::Ready,
        end: Some(end),
        ..Update::rows(start, &rows, status)
    });
}

/// What a provider that lost its own thread is told of the earlier messages:
/// the newest that fit whole, oldest first, each under its role.
fn conversation_history(rows: &[Row]) -> String {
    const LIMIT: usize = 32_000;
    let mut messages = Vec::new();
    let mut size = 0;
    for at in (0..rows.len()).rev() {
        if !rows[at].first
            || !matches!(
                rows[at].role,
                RowRole::User | RowRole::Assistant | RowRole::Shell
            )
        {
            continue;
        }
        let body = if rows[at].role == RowRole::Shell {
            match shell_run::ShellRun::parse(&message_text(rows, at)) {
                Some(run) => shell_run::history_line(&run),
                None => continue,
            }
        } else {
            message_text(rows, at).into_owned()
        };
        let message = format!("{}: {body}\n\n", rows[at].role);
        if size + message.len() > LIMIT {
            break;
        }
        size += message.len();
        messages.push(message);
    }
    messages.reverse();
    messages.concat()
}

fn shlex_quote(text: &str) -> String {
    format!(
        "\"{}\"",
        text.replace('\\', "\\\\")
            .replace('\"', "\\\"")
            .replace('$', "\\$")
            .replace('`', "\\`")
    )
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use monocode_core::transcript::Transcript;

    fn message(transcript: &mut Transcript, role: RowRole, text: &str) {
        transcript.begin(role);
        transcript.append(text);
    }

    #[test]
    fn a_long_answer_is_one_message_in_the_history() {
        let mut transcript = Transcript::default();
        message(&mut transcript, RowRole::User, "Explain it");
        let answer: String = (0..40)
            .map(|line| format!("line {line} {}\n", "x".repeat(150)))
            .collect();
        assert!(answer.len() > 5_000);
        message(&mut transcript, RowRole::Assistant, &answer);
        assert!(transcript.rows.len() > 4, "the answer spans several rows");
        message(
            &mut transcript,
            RowRole::Reasoning,
            "not part of the history",
        );

        let history = conversation_history(&transcript.rows);
        assert_eq!(
            history,
            format!("user: Explain it\n\nassistant: {answer}\n\n")
        );
    }

    #[test]
    fn the_cap_drops_whole_old_messages_rather_than_cutting_one() {
        let mut transcript = Transcript::default();
        message(&mut transcript, RowRole::User, &"old ".repeat(5_000));
        message(&mut transcript, RowRole::Assistant, &"mid ".repeat(5_000));
        message(&mut transcript, RowRole::User, "newest");
        let history = conversation_history(&transcript.rows);
        assert!(history.starts_with("assistant: mid mid"));
        assert!(history.ends_with("user: newest\n\n"));
        assert!(!history.contains("old old"));
        assert!(history.len() <= 32_000);
    }
}

#[cfg(test)]
mod publish_tests {
    use super::*;

    fn titled(title: &str) -> Update {
        Update {
            title: Some(title.into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_full_channel_holds_the_update_until_the_window_reads() {
        let (tx, rx) = async_channel::bounded(1);
        let cancel = AtomicBool::new(false);
        publish(&tx, &cancel, titled("first")).unwrap();
        std::thread::scope(|scope| {
            let blocked = scope.spawn(|| publish(&tx, &cancel, titled("second")));
            assert_eq!(rx.recv_blocking().unwrap().title.as_deref(), Some("first"));
            assert!(blocked.join().unwrap().is_ok());
        });
        assert_eq!(rx.try_recv().unwrap().title.as_deref(), Some("second"));
    }

    #[test]
    fn a_window_that_closes_while_the_channel_is_full_fails_the_publish() {
        let (tx, rx) = async_channel::bounded(1);
        let cancel = AtomicBool::new(false);
        publish(&tx, &cancel, titled("first")).unwrap();
        std::thread::scope(|scope| {
            let blocked = scope.spawn(|| publish(&tx, &cancel, titled("second")));
            drop(rx);
            assert_eq!(blocked.join().unwrap(), Err(WINDOW_CLOSED.to_string()));
        });
    }

    #[test]
    fn a_cancelled_turn_publishes_nothing() {
        let (tx, rx) = async_channel::bounded(1);
        let cancel = AtomicBool::new(true);
        assert_eq!(
            publish(&tx, &cancel, titled("late")),
            Err(provider::STOPPED.to_string())
        );
        assert!(rx.try_recv().is_err());
    }
}

/// Whether the latest non-system, non-background-tool message in the transcript
/// is an assistant reply with visible text.
fn transcript_ends_with_assistant(transcript: &Transcript) -> bool {
    let mut end = transcript.rows.len();
    while end > 0 {
        let start = (0..end)
            .rev()
            .find(|&i| transcript.rows[i].first)
            .unwrap_or(0);
        let role = &transcript.rows[start].role;
        if *role == RowRole::Tool
            && tool_call(&transcript.rows, start).is_some_and(|call| call.is_background())
        {
            end = start;
            continue;
        }
        if matches!(*role, RowRole::System | RowRole::Attachments) {
            end = start;
            continue;
        }
        return *role == RowRole::Assistant
            && transcript.rows[start..end]
                .iter()
                .any(|row| !row.text.trim().is_empty());
    }
    false
}

/// Applies a change of whether the provider has yielded: the reply it left
/// off with becomes its answer, and the answer's completion time follows it.
/// Returns the first changed row.
fn settle_yield(
    transcript: &mut Transcript,
    waiting: bool,
    completed_at: &mut Option<u64>,
) -> Option<usize> {
    if !waiting {
        *completed_at = None;
        return None;
    }
    if let Some(at) = mark_yielded_answer(transcript) {
        *completed_at = Some(monocode_core::time::now_ms());
        return Some(at);
    }
    if transcript_ends_with_assistant(transcript) {
        completed_at.get_or_insert_with(monocode_core::time::now_ms);
    }
    None
}

/// The agent yielded, so the message it left off with is its answer. Rows for
/// background work may already sit under it. Marked
/// here because a later yield on the same task gets no new row to show it, as
/// when the user writes in while the turn waits.
fn mark_yielded_answer(transcript: &mut Transcript) -> Option<usize> {
    let mut end = transcript.rows.len();
    while end > 0 {
        let start = (0..end)
            .rev()
            .find(|&i| transcript.rows[i].first)
            .unwrap_or(0);
        let role = &transcript.rows[start].role;
        if *role == RowRole::Tool
            && tool_call(&transcript.rows, start).is_some_and(|call| call.is_background())
        {
            end = start;
            continue;
        }
        if *role == RowRole::System {
            end = start;
            continue;
        }
        if *role != RowRole::Assistant || transcript.rows[start].is_yielded() {
            return None;
        }
        let has_text = transcript.rows[start..end]
            .iter()
            .any(|row| !row.text.trim().is_empty());
        if !has_text {
            return None;
        }
        transcript.rows[start].mark_yielded();
        return Some(start);
    }
    None
}

/// `background_rows` for a Mono, and only once its answer has yielded: the
/// list is published while the model works, when a row would land mid-turn.
fn yielded_background_rows(
    transcript: &mut Transcript,
    tool_rows: &mut std::collections::HashMap<String, usize>,
    tasks: &[provider::BackgroundTask],
    yielded: bool,
) -> Result<Option<usize>, String> {
    if !yielded {
        return Ok(None);
    }
    background_rows(transcript, tool_rows, tasks)
}

/// showBackgroundRows: a command a Mono left running when it yielded gets a
/// row after that reply, as the desktop app saves it, so the transcript keeps
/// the reply in view. Returns the first changed row.
fn background_rows(
    transcript: &mut Transcript,
    tool_rows: &mut std::collections::HashMap<String, usize>,
    tasks: &[provider::BackgroundTask],
) -> Result<Option<usize>, String> {
    // An empty list settles nothing here; Done settles what remains.
    if tasks.is_empty() {
        return Ok(None);
    }
    let listed: Vec<String> = tasks
        .iter()
        .map(|task| format!("{}{}", monocode_core::tool::BACKGROUND, task.id))
        .collect();
    let mut changed = settle_background(transcript, tool_rows, &listed)?;
    for (task, id) in tasks.iter().zip(&listed) {
        // A subagent already has a row of its own.
        if task.agent || tool_rows.contains_key(id) {
            continue;
        }
        let name = if task.command.is_some() {
            "Bash"
        } else {
            "Background task"
        };
        let mut call = monocode_core::tool::ToolCall::new(id, name);
        call.input = match &task.command {
            Some(command) => serde_json::json!({ "command": command }),
            None => serde_json::json!({ "description": task.description }),
        }
        .to_string();
        call.display = Some(serde_json::json!({ "background": true }));
        let at = transcript.begin_tool(&call);
        tool_rows.insert(id.clone(), at);
        changed = Some(changed.map_or(at, |first: usize| first.min(at)));
    }
    Ok(changed)
}

/// Finishes the background rows of commands that are no longer running.
fn settle_background(
    transcript: &mut Transcript,
    tool_rows: &std::collections::HashMap<String, usize>,
    running: &[String],
) -> Result<Option<usize>, String> {
    let mut changed = None;
    for (id, &at) in tool_rows {
        if !id.starts_with(monocode_core::tool::BACKGROUND) || running.contains(id) {
            continue;
        }
        let Some(mut call) = tool_call(&transcript.rows, at) else {
            continue;
        };
        if call.state != monocode_core::tool::ToolState::Running {
            continue;
        }
        call.state = monocode_core::tool::ToolState::Completed;
        set_tool_call(&mut transcript.rows, at, &call);
        changed = Some(changed.map_or(at, |first: usize| first.min(at)));
    }
    Ok(changed)
}

#[cfg(test)]
mod background_row_tests {
    use super::*;
    use monocode_core::tool::{ToolCall, ToolState};

    fn task(id: &str, command: Option<&str>, agent: bool) -> provider::BackgroundTask {
        provider::BackgroundTask {
            id: id.into(),
            description: format!("Task {id}"),
            agent,
            command: command.map(str::to_owned),
            started_at: 0,
        }
    }
    fn call(transcript: &Transcript, at: usize) -> ToolCall {
        tool_call(&transcript.rows, at).unwrap()
    }

    #[test]
    fn a_mono_gets_background_rows_only_once_its_answer_has_yielded() {
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::Assistant);
        transcript.append("Starting the server.");
        let mut rows = std::collections::HashMap::new();
        let tasks = [task("dev", Some("npm run dev"), false)];
        // The task is listed while the model still works: no row mid-turn.
        assert_eq!(
            yielded_background_rows(&mut transcript, &mut rows, &tasks, false).unwrap(),
            None
        );
        assert_eq!(transcript.rows.len(), 1);
        // The yield adds it, with the list the provider last published.
        assert_eq!(
            yielded_background_rows(&mut transcript, &mut rows, &tasks, true).unwrap(),
            Some(1)
        );
        assert_eq!(call(&transcript, 1).id, "background:dev");
    }

    #[test]
    fn a_yield_leaves_rows_after_the_reply_that_settle_once_their_commands_finish() {
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::Assistant);
        transcript.append("Waiting for the worker.");
        let mut rows = std::collections::HashMap::new();
        let tasks = [
            task("wait", Some("sleep 300"), false),
            task("review", None, true),
        ];
        assert_eq!(
            background_rows(&mut transcript, &mut rows, &tasks).unwrap(),
            Some(1)
        );
        assert_eq!(transcript.rows.len(), 2, "a subagent keeps its own row");
        let wait = call(&transcript, 1);
        assert!(wait.is_background());
        assert_eq!(wait.id, "background:wait");
        assert_eq!(wait.state, ToolState::Running);
        assert!(wait.input.contains("sleep 300"));

        // An empty list settles nothing; Done does.
        assert_eq!(
            background_rows(&mut transcript, &mut rows, &[]).unwrap(),
            None
        );
        assert_eq!(transcript.rows.len(), 2);
        assert_eq!(call(&transcript, 1).state, ToolState::Running);

        transcript.begin(RowRole::Assistant);
        transcript.append("The first batch finished.");
        let next = [task("wait-2", Some("sleep 300"), false)];
        assert_eq!(
            background_rows(&mut transcript, &mut rows, &next).unwrap(),
            Some(1),
            "the finished command settles as the next one starts"
        );
        assert_eq!(call(&transcript, 1).state, ToolState::Completed);
        assert_eq!(transcript.rows[3].role, RowRole::Tool);
        assert_eq!(call(&transcript, 3).id, "background:wait-2");

        assert_eq!(
            settle_background(&mut transcript, &rows, &[]).unwrap(),
            Some(3)
        );
        assert_eq!(call(&transcript, 3).state, ToolState::Completed);
        assert_eq!(
            settle_background(&mut transcript, &rows, &[]).unwrap(),
            None
        );
    }

    #[test]
    fn settle_yield_marks_the_answer_only_while_the_provider_has_yielded() {
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::User);
        transcript.append("build it");
        let reply = transcript.begin(RowRole::Assistant);
        transcript.append("Still compiling.");
        let mut completed = None;

        // The model streams: nothing is an answer yet.
        assert_eq!(settle_yield(&mut transcript, false, &mut completed), None);
        assert!(!transcript.rows[reply].is_yielded());
        assert_eq!(completed, None);

        // The provider yields: the reply is marked and its time stamped.
        assert_eq!(
            settle_yield(&mut transcript, true, &mut completed),
            Some(reply)
        );
        assert!(transcript.rows[reply].is_yielded());
        let stamped = completed.expect("the yield stamps the answer's completion");

        // Another list while yielded keeps the first stamp.
        assert_eq!(settle_yield(&mut transcript, true, &mut completed), None);
        assert_eq!(completed, Some(stamped));

        // Picking the work back up forgets the stamp.
        assert_eq!(settle_yield(&mut transcript, false, &mut completed), None);
        assert_eq!(completed, None);
    }

    #[test]
    fn mark_yielded_answer_marks_each_yielded_reply_and_respects_barriers() {
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::User);
        transcript.append("build it");
        let first = transcript.begin(RowRole::Assistant);
        transcript.append("Still compiling.");
        let mut bg = ToolCall::new("background:task", "Bash");
        bg.display = Some(serde_json::json!({"background": true}));
        transcript.begin_tool(&bg);
        transcript.begin(RowRole::System);
        transcript.append("Waiting.");
        assert_eq!(mark_yielded_answer(&mut transcript), Some(first));
        assert!(transcript.rows[first].is_yielded());
        assert_eq!(
            mark_yielded_answer(&mut transcript),
            None,
            "already marked answer is not dirtied again"
        );

        // User writes in while the task is still running; second reply has no new bg row.
        transcript.begin(RowRole::User);
        transcript.append("what next?");
        let second = transcript.begin(RowRole::Assistant);
        transcript.append("Here is the order.");
        assert_eq!(mark_yielded_answer(&mut transcript), Some(second));
        assert!(transcript.rows[second].is_yielded());

        // Barriers (user, error, interjection) prevent marking an earlier assistant message.
        for barrier in [RowRole::User, RowRole::Error, RowRole::Interjection] {
            let mut guarded = Transcript::default();
            guarded.begin(RowRole::Assistant);
            guarded.append("The answer.");
            guarded.begin(barrier);
            guarded.append("Barrier");
            assert_eq!(mark_yielded_answer(&mut guarded), None);
            assert!(!guarded.rows[0].is_yielded());
        }
    }
}

#[cfg(test)]
mod quit_tests {
    use super::*;
    use monocode_core::store::Store;

    #[test]
    fn a_message_launched_as_the_app_quits_stays_queued_and_undelivered() {
        if !runs_alone(
            "runtime::quit_tests::a_message_launched_as_the_app_quits_stays_queued_and_undelivered",
        ) {
            return;
        }
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/tmp").unwrap();
        let id = summary.id;
        let mut initial = Transcript::default();
        initial.begin(RowRole::User);
        initial.append("Earlier");
        store.write_rows(id, 0, &initial.rows).unwrap();
        let db = Database::new(store);
        let (tx, rx) = async_channel::bounded(4);
        let (_control, controls) = std::sync::mpsc::channel();
        monocode_core::process::shutdown_all();
        run_turn(
            summary,
            "Next".into(),
            Settings::default(),
            TurnRequest {
                mono_message_id: Some("queued".into()),
                ..Default::default()
            },
            controls,
            db.clone(),
            Arc::new(AtomicBool::new(false)),
            tx,
            |_| None,
        );
        let store = locked(&db).unwrap();
        assert_eq!(
            store
                .setting(&format!("mono-delivered:{id}:queued"))
                .unwrap(),
            None
        );
        assert_eq!(store.load(id).unwrap().rows, initial.rows);
        let result = rx.try_recv().unwrap();
        assert!(result.finished());
        assert_eq!(result.status, "Ready");
        assert!(result.delivered.is_none());
    }

    #[test]
    fn a_turn_failing_after_quit_is_interrupted_not_failed() {
        if !runs_alone("runtime::quit_tests::a_turn_failing_after_quit_is_interrupted_not_failed") {
            return;
        }
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/tmp").unwrap();
        let id = summary.id;
        let db = Database::new(store);
        let (tx, rx) = async_channel::bounded(8);
        let (_control, controls) = std::sync::mpsc::channel();
        monocode_core::process::shutdown_all();
        let cancel = Arc::new(AtomicBool::new(false));
        run_turn(
            summary,
            "Build it".into(),
            Settings::default(),
            TurnRequest::default(),
            controls,
            db.clone(),
            cancel.clone(),
            tx,
            |_| None,
        );
        assert!(
            cancel.load(Ordering::SeqCst),
            "register_turn must immediately cancel a turn started during shutdown"
        );
        let mut updates = Vec::new();
        while let Ok(update) = rx.try_recv() {
            updates.push(update);
        }
        let final_update = updates.last().expect("final update");
        assert!(final_update.finished());
        assert_eq!(final_update.end, Some(End::Ready));
        let rows = locked(&db).unwrap().load(id).unwrap().rows;
        assert!(
            !rows.iter().any(|row| row.role == RowRole::Error),
            "a turn cut short by quit must not record a failure row"
        );
    }

    #[test]
    fn missing_worktree_preflight_marks_worktree_removed_and_avoids_os_error_2() {
        let project = crate::shell::scratch_dir::ScratchDir::new("missing-worktree-preflight");
        let project_cwd = project.to_string_lossy().into_owned();
        let missing_wt = project
            .join("deleted-worktree")
            .to_string_lossy()
            .into_owned();
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let summary = store.create("claude", &project_cwd).unwrap();
        let id = summary.id;
        let db = Database::new(store);
        let (tx, rx) = async_channel::bounded(4);
        let (_control, controls) = std::sync::mpsc::channel();
        run_turn(
            summary,
            "Continue".into(),
            Settings {
                worktree_cwd: Some(missing_wt.clone()),
                ..Default::default()
            },
            TurnRequest::default(),
            controls,
            db.clone(),
            Arc::new(AtomicBool::new(false)),
            tx,
            |_| Some(std::path::PathBuf::from("/usr/bin/true")),
        );
        let update = rx.try_recv().unwrap();
        assert!(update.finished());
        assert_eq!(update.end, Some(End::Failed));
        assert!(
            update.status.contains("Worktree directory is missing"),
            "unexpected status: {}",
            update.status
        );
        let saved = locked(&db)
            .unwrap()
            .agent_settings(id)
            .unwrap()
            .expect("settings persisted");
        assert!(saved.worktree_removed);
        assert!(locked(&db).unwrap().load(id).unwrap().rows.is_empty());
    }
}
