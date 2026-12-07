//! Composer commands are handled before taking a draft or entering the turn queue.
use super::{
    ComposerMenu, Conversation, SessionChanged,
    readiness::Blocker,
    turn::{Launch, Launched},
};
use crate::composer_completion::Builtin;
use crate::pickers::{ModelPicked, remember_model};
use crate::store::locked;
use gpui::Context;
use monocode_core::provider::{self, Event, Kind, Request};
use monocode_core::tool::{ToolCall, ToolState};
use monocode_core::transcript::{Transcript, set_tool_call, tool_call};
use std::sync::atomic::Ordering;

impl Conversation {
    /// Returns true when this input belongs to a local command, including failures.
    /// A rejected command keeps its draft and attachments intact.
    pub(super) fn handle_local_command(&mut self, cx: &mut Context<Self>) -> bool {
        let text = self.composer.input().read(cx).text().trim().to_owned();
        if Builtin::Mcp.is_typed(&text) {
            if self.composer.input().read(cx).is_composing() {
                return true;
            }
            self.composer
                .completion()
                .update(cx, |completion, cx| completion.open_mcp(cx));
            return true;
        }
        if self.git_action_command(&text, cx) || self.pr_command(&text, cx) {
            return true;
        }
        if let Some(request) = Builtin::Visualize.consume(&text) {
            self.visualize_command(&text, request, cx);
            return true;
        }
        if let Some(question) = Builtin::Btw.consume(&text) {
            let question = question.trim().to_owned();
            self.open_btw(question, false, cx);
            return true;
        }
        if !self
            .composer
            .completion()
            .read(cx)
            .has_user_command(Builtin::Model.name())
            && let Some(arg) = Builtin::Model.consume(&text)
        {
            if self.composer.input().read(cx).is_composing() {
                return true;
            }
            self.model_command(arg, cx);
            return true;
        }
        if Builtin::Compact.is_typed(&text) {
            self.compact_context(cx);
            return true;
        }
        self.reject_unsupported_provider_command(&text, cx)
    }

    fn model_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        self.composer
            .completion()
            .update(cx, |completion, cx| completion.dismiss(cx));
        let query = arg.trim();
        if query.is_empty() {
            self.composer.input().update(cx, |input, cx| input.take(cx));
            self.open_pending_menu(ComposerMenu::Model, cx);
            return;
        }
        let kind = Kind::from_id(&self.summary.provider);
        let matched = self
            .accounts
            .find_model(kind, Some(query))
            .or_else(|| {
                self.accounts.catalog().iter().find(|model| {
                    model.id.eq_ignore_ascii_case(query) || model.name.eq_ignore_ascii_case(query)
                })
            })
            .map(|model| model.id.clone());
        if let Some(id) = matched {
            let picked = ModelPicked(kind, Some(id));
            if self.apply_model_pick(&picked, cx) {
                remember_model(kind, picked.1, cx);
                self.composer.input().update(cx, |input, cx| input.take(cx));
                cx.notify();
            }
            return;
        }
        self.turn.set_status(format!(
            "Model \"{query}\" was not found. Choose one from the model picker."
        ));
        self.open_pending_menu(ComposerMenu::Model, cx);
    }

    fn reject_unsupported_provider_command(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let kind = Kind::from_id(&self.summary.provider);
        let Some(cmd) = kind.unsupported_slash_command(text) else {
            return false;
        };
        let is_composer_builtin = [
            Builtin::Orchestrator,
            Builtin::Operator,
            Builtin::Plan,
            Builtin::AddToFolder,
        ]
        .iter()
        .any(|builtin| builtin.name().eq_ignore_ascii_case(cmd));
        if is_composer_builtin {
            return false;
        }
        let completion = self.composer.completion().read(cx);
        if completion.has_user_command(cmd) {
            return false;
        }
        if !completion.is_loaded() && !kind.is_tui_only_slash_command(cmd) {
            return false;
        }
        if self.composer.input().read(cx).is_composing() {
            return true;
        }
        let message = if kind.is_tui_only_slash_command(cmd) {
            format!("/{cmd} is a TUI-only command and is not supported in MonoCode.")
        } else {
            format!("/{cmd} is not supported in MonoCode.")
        };
        self.turn.set_status(message);
        cx.notify();
        true
    }

    fn visualize_command(&mut self, text: &str, request: &str, cx: &mut Context<Self>) {
        if self.composer.input().read(cx).is_composing() {
            return;
        }
        if self.blocked_by(
            &[Blocker::Busy, Blocker::Stopping, Blocker::QueuedMessages],
            cx,
        ) {
            self.turn
                .set_status("Wait for the current turn and queued messages before /visualize.");
            cx.notify();
            return;
        }
        if self.blocked_by(
            &[
                Blocker::HistoryUnloaded,
                Blocker::Loading,
                Blocker::Attaching,
                Blocker::AccountSwitch,
                Blocker::PreparingWorktree,
                Blocker::Remote,
                Blocker::Mono,
                Blocker::WorktreeRemoved,
            ],
            cx,
        ) {
            self.turn
                .set_status("/visualize is not available in this session.");
            cx.notify();
            return;
        }
        let request = self.composer.completion().read(cx).prepare_prompt(request);
        let attachments = self.composer.take_attachment_paths();
        let had_attachments = !attachments.is_empty();
        let mut message = self.message(text.to_owned(), attachments, None, cx);
        message.prepared_prompt = Some(monocode_core::visual_bridge::requested_prompt(&request));
        self.composer.input().update(cx, |input, cx| {
            input.take(cx);
        });
        if had_attachments {
            self.save_composer_draft(cx);
        }
        self.composer
            .completion()
            .update(cx, |completion, cx| completion.dismiss(cx));
        self.launch_message(message, None, cx);
    }

    pub(super) fn compact_context(&mut self, cx: &mut Context<Self>) {
        let _ = self.compact_context_then(None, cx);
    }

    /// Starts a turn, summarising a large thread first when Claude's prompt
    /// cache has lapsed and would otherwise bill the whole history again.
    pub(super) fn launch_prompt(
        &mut self,
        prompt: String,
        mut launch: Launch,
        cx: &mut Context<Self>,
    ) -> Launched {
        if !self.keep_full_history && self.cache_compaction_due(&prompt, &launch) {
            if launch.mode.is_none() {
                launch.mode = Some(self.turn_mode());
            }
            if !launch.own_attachments {
                let taken = self.composer.take_attachment_paths();
                if !taken.is_empty() {
                    launch.request.attachments.extend(taken);
                    self.save_composer_draft(cx);
                }
                launch.own_attachments = true;
            }
            self.compact_context_then(Some((prompt, launch)), cx)
        } else {
            self.start_prompt(prompt, launch, cx)
        }
    }

    fn cache_compaction_due(&self, prompt: &str, launch: &Launch) -> bool {
        !prompt.trim().is_empty()
            && !prompt.trim_start().starts_with('/')
            && !launch.skip_cache_compaction
            && !launch.request.restart_continuation
            && launch.request.remote_action.is_none()
            && !self.turn.stopping()
            && !self.accounts.is_switching()
            && self.history_ready()
            && self.cache_compaction_pending()
    }

    /// Whether this thread can auto-compact at all, so the switch in the
    /// session meter popover is worth showing. Claude Code's own switch turns it off.
    pub(super) fn cache_compaction_available(&self) -> bool {
        Kind::from_id(&self.summary.provider) == Kind::Claude
            && !self.is_remote()
            && self.summary.provider_id.is_some()
            && monocode_core::util::env::home().is_some_and(|home| {
                monocode_core::context::ClaudeAutoCompact::cached(&home, self.composer.model())
                    .enabled
            })
    }

    /// True when the next message will summarise the thread first. Also drives
    /// the "Compacts next" indicator beside the session meter.
    pub(super) fn cache_compaction_pending(&self) -> bool {
        if self.turn.busy() || !self.cache_compaction_available() {
            return false;
        }
        let (Some(context), Some(home)) =
            (self.composer.context(), monocode_core::util::env::home())
        else {
            return false;
        };
        monocode_core::context::compact_before_send(
            monocode_core::context::ClaudeAutoCompact::cached(&home, self.composer.model()),
            context.used,
            context.cache_ttl_ms,
            self.summary.updated_at,
            monocode_core::time::now_ms(),
        )
    }

    /// `then` is the prompt to send once compaction settles. Whatever happens
    /// to compaction, the message is never dropped.
    fn compact_context_then(
        &mut self,
        then: Option<(String, Launch)>,
        cx: &mut Context<Self>,
    ) -> Launched {
        match self.try_compact(then, cx) {
            Ok(()) => Launched::Started,
            Err(Some(next)) => {
                let (prompt, launch) = *next;
                self.start_prompt(prompt, launch, cx)
            }
            Err(None) => Launched::Refused,
        }
    }

    /// Returns `Err(then)` when compaction did not start.
    fn try_compact(
        &mut self,
        then: Option<(String, Launch)>,
        cx: &mut Context<Self>,
    ) -> Result<(), Option<Box<(String, Launch)>>> {
        if !self.history_ready() {
            self.defer_history_action(
                move |this, cx| {
                    let _ = this.compact_context_then(then, cx);
                },
                cx,
            );
            return Ok(());
        }
        if self.blocked_by(
            &[
                Blocker::EditingLastTurn,
                Blocker::Stopping,
                Blocker::Attaching,
                Blocker::Composing,
                Blocker::AccountSwitch,
                Blocker::Controls,
                Blocker::NeedsInput,
            ],
            cx,
        ) {
            return Err(then.map(Box::new));
        }
        let delivering_follow_up = then.as_ref().is_some_and(|(_, launch)| {
            launch.request.mono_message_id.is_some()
                && self.follow_ups.sending_id() == launch.request.mono_message_id.as_deref()
        });
        if self.blocked_by(&[Blocker::Busy], cx)
            || (!delivering_follow_up && self.blocked_by(&[Blocker::QueuedMessages], cx))
        {
            if then.is_none() {
                self.turn.set_status(
                    "Wait for the current turn and queued messages before compacting context.",
                );
                cx.notify();
            }
            return Err(then.map(Box::new));
        }
        let kind = Kind::from_id(&self.summary.provider);
        if !provider::supports_compact(kind) {
            if then.is_none() {
                self.turn.set_status(format!(
                    "Context compaction is not supported by the native {} transport.",
                    kind.label()
                ));
                cx.notify();
            }
            return Err(then.map(Box::new));
        }
        if self.summary.provider_id.is_none() {
            if then.is_none() {
                self.turn
                    .set_status("Send a message before compacting this chat.");
                cx.notify();
            }
            return Err(then.map(Box::new));
        }
        if self.settings.worktree_removed || self.turn.preparing_worktree() || !self.turn.loaded() {
            return Err(then.map(Box::new));
        }
        if let Some(reason) = self.store.edit_recovery_reason_cached(self.summary.id) {
            if then.is_none() {
                self.turn.set_status(reason);
                cx.notify();
            }
            return Err(then.map(Box::new));
        }
        self.attach_account(cx);
        let settings = self.settings.clone();
        let mut turn = self.bridged_request();
        turn.disable_claude_hooks = cx
            .try_global::<crate::settings::Preferences>()
            .is_some_and(|preferences| !preferences.claude_hooks);
        let cwd = self.execution_cwd().to_owned();
        let provider_id = self.summary.provider_id.clone();
        let model = self.composer.model_cloned();
        let cancel = self.turn.reset_cancel();
        let mut context = self.composer.context().unwrap_or_default();
        self.turn.set_busy(true);
        let generation = self.turn.bump_submission_generation();
        self.turn.set_status("Compacting context…");
        let compact_start = self.transcript.read(cx).source_rows().len();
        let mut compact_tool = ToolCall::new(
            &format!(
                "manual-compaction-{}-{generation}",
                monocode_core::time::now_ms()
            ),
            monocode_core::tool::COMPACTION,
        );
        let mut compact_rows = Transcript::default();
        compact_rows.begin_tool(&compact_tool);
        let mut compact_rows = compact_rows.rows;
        self.transcript.update(cx, |view, cx| {
            view.run_tool_outside_turn(&compact_tool.id);
            view.patch(compact_start, compact_rows.clone(), cx);
        });
        let compact_id = compact_tool.id.clone();
        let compact_draft = self.composer.input().read(cx).text().clone();
        let clear_command = then.is_none() && Builtin::Compact.is_typed(compact_draft.trim());
        let store = self.store.clone();
        let session = self.summary.id;
        let source_provider = self.summary.provider.clone();
        let source_account = self.settings.account.id.clone();
        let persist_provider = source_provider.clone();
        let persist_account = source_account.clone();
        self.composer
            .completion()
            .update(cx, |completion, cx| completion.dismiss(cx));
        let outside = crate::outside::get(cx);
        let work = cx.background_executor().spawn(async move {
            let mut commands = None;
            let cancelled = cancel.clone();
            let mut persisted = false;
            let result = (|| {
                {
                    let db = locked(&store)?;
                    if let Some(reason) = db.edit_recovery_reason(session)? {
                        return Err(reason);
                    }
                    db.write_rows(session, compact_start, &compact_rows)?;
                    persisted = true;
                }
                let binary = outside
                    .and_then(|outside| outside.binary(kind))
                    .ok_or_else(|| kind.unavailable_hint())?;
                let request = Request {
                    owner: None,
                    kind,
                    binary,
                    cwd: cwd.into(),
                    prompt: String::new(),
                    provider_id,
                    model,
                    settings,
                    turn,
                };
                provider::compact(request, cancel, |events| {
                    for event in events {
                        match event {
                            Event::Context { used, window } => context.merge(used, window),
                            Event::CacheTtl(ttl) => context.merge_cache_ttl(ttl),
                            Event::CompactionWindow(window) => {
                                context.set_compaction_window(window)
                            }
                            Event::Commands(discovered) => commands = Some(discovered),
                            _ => {}
                        }
                    }
                    Ok(())
                })?;
                let store = locked(&store)?;
                if store
                    .agent_settings(session)?
                    .is_some_and(|settings| settings.account.id == persist_account)
                    && store
                        .session(session)?
                        .is_some_and(|current| current.provider == persist_provider)
                {
                    store.save_context_usage(session, &context)?;
                }
                Ok(())
            })();
            let result = if persisted {
                compact_tool.state = if cancelled.load(Ordering::Relaxed) {
                    ToolState::Cancelled
                } else if result.is_ok() {
                    ToolState::Completed
                } else {
                    ToolState::Failed
                };
                compact_tool.output = result.as_ref().err().map_or("", String::as_str).into();
                set_tool_call(&mut compact_rows, 0, &compact_tool);
                let saved = locked(&store)
                    .and_then(|store| store.write_rows(session, compact_start, &compact_rows));
                result.and(saved)
            } else {
                result
            };
            (result, persisted, context, commands, compact_rows)
        });
        cx.spawn(async move |this, cx| {
            let (result, persisted, context, commands, compact_rows) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.transcript.update(cx, |view, cx| {
                    if tool_call(view.source_rows(), compact_start)
                        .is_some_and(|row| row.id == compact_id)
                    {
                        if persisted {
                            view.patch(compact_start, compact_rows, cx);
                        } else {
                            let end = compact_start + compact_rows.len();
                            if view.source_rows().len() == end {
                                view.truncate_source(compact_start, cx);
                            } else {
                                let mut rows = view.source_rows().to_vec();
                                rows.drain(compact_start..end.min(rows.len()));
                                view.replace_history(rows, cx);
                            }
                        }
                    }
                });
                if this.turn.submission_generation() != generation {
                    if let Some((_, launch)) = &then
                        && let Some(id) = launch.request.mono_message_id.as_deref()
                    {
                        this.follow_ups.clear_sending_if(id);
                    }
                    return;
                }
                let was_stopping = this.turn.stopping();
                this.turn.set_busy(false);
                this.turn.set_stopping(false);
                let source_selected = this.summary.provider == source_provider
                    && this.settings.account.id == source_account;
                if let Some(commands) = commands.filter(|_| source_selected) {
                    this.composer.completion().update(cx, |completion, cx| {
                        completion.set_native_commands(commands, cx)
                    });
                }
                if persisted && source_selected {
                    this.composer.set_context(Some(context));
                }
                let stopped = was_stopping
                    || matches!(&result, Err(error) if monocode_core::provider::is_stopped(error));
                this.turn.set_status(if stopped {
                    "Ready".into()
                } else {
                    match result {
                        Ok(()) => {
                            if clear_command
                                && *this.composer.input().read(cx).text() == compact_draft
                            {
                                this.composer.input().update(cx, |input, cx| {
                                    input.take(cx);
                                });
                            }
                            "Ready".into()
                        }
                        Err(error) => error,
                    }
                });
                if let Some((prompt, launch)) = then {
                    if stopped {
                        this.turn.set_planning_orchestration(false);
                        if let Some(id) = launch.request.mono_message_id.as_deref() {
                            this.follow_ups.clear_sending_if(id);
                        }
                    } else {
                        let message_id = launch.request.mono_message_id.clone();
                        // A failed summary still sends the message, with full history.
                        if this.start_prompt(prompt, launch, cx) == Launched::Refused
                            && let Some(id) = message_id
                        {
                            this.fail_follow_up(&id, this.turn.status().to_owned(), cx);
                        }
                        cx.emit(SessionChanged::Busy);
                        cx.notify();
                        return;
                    }
                }
                if this.is_ready() {
                    this.run_history_actions(cx);
                    this.pump_follow_ups(cx);
                }
                cx.emit(SessionChanged::Busy);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ComposerMenu, Conversation, Kind};
    use crate::{input, store::Database};
    use gpui::{TestAppContext, prelude::*};
    use monocode_core::store::Store;
    use monocode_core::tool::ToolState;
    use monocode_core::transcript::tool_call;
    use std::path::{Path, PathBuf};

    #[gpui::test]
    fn visualize_command_preserves_rejected_drafts_and_starts_an_explicit_turn(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/missing/visual-command").unwrap();
        summary.provider = "fixture".into();
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |view, _, cx| {
                for text in [
                    "/visualizer",
                    "Explain /visualize",
                    "> /visualize",
                    "/btwx why",
                ] {
                    view.composer
                        .input()
                        .update(cx, |input, cx| input.set_text(text.into(), cx));
                    assert!(!view.handle_local_command(cx));
                }
                view.turn.set_busy(true);
                view.composer.attachments_mut().paths =
                    vec![PathBuf::from("/tmp/visual-context.txt")];
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("/visualize".into(), cx));
                view.send(cx);
                assert!(view.follow_ups.is_empty());
                assert_eq!(view.composer.input().read(cx).text(), "/visualize");
                assert_eq!(view.composer.attachments().paths.len(), 1);
                assert!(view.turn.status().contains("Wait for the current turn"));

                view.turn.set_busy(false);
                view.composer.attachments_mut().paths.clear();
                view.composer.input().update(cx, |input, cx| {
                    input.set_text("/Visualize Compare the two approaches".into(), cx)
                });
                view.send(cx);
                assert!(view.turn.busy());
                assert!(view.composer.input().read(cx).text().is_empty());
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.is_prompt())
                        .map(|row| row.text.as_str())
                        .collect::<String>(),
                    "/Visualize Compare the two approaches"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_superseded_compaction_still_settles_its_row(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/missing/compaction").unwrap();
        summary.provider_id = Some("thread".into());
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let state = |view: &Conversation, cx: &gpui::App| {
            tool_call(view.transcript.read(cx).source_rows(), 0).map(|call| call.state)
        };
        let fake = std::sync::Arc::new(crate::outside::fake::Fake {
            missing: vec![monocode_core::provider::Kind::Codex],
            ..Default::default()
        });
        window
            .update(visual, |_, _, cx| crate::outside::install(fake.clone(), cx))
            .unwrap();
        window
            .update(visual, |view, _, cx| {
                view.compact_context(cx);
                assert_eq!(state(view, cx), Some(ToolState::Running));
                view.turn.begin();
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(fake.asked("binary"), 1);
        window
            .update(visual, |view, _, cx| {
                assert_eq!(state(view, cx), Some(ToolState::Failed));
            })
            .unwrap();
    }

    #[gpui::test]
    fn compact_rejected_by_uncached_edit_recovery_leaves_store_and_transcript_untouched(
        cx: &mut TestAppContext,
    ) {
        use monocode_core::transcript::{Role, Transcript};

        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = TempDir(std::env::temp_dir().join(format!(
            "monocode-compact-recovery-{}",
            monocode_core::util::ids::new_id()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        let db_path = dir.0.join("native.db");

        let store = Store::open(&db_path).unwrap();
        let mut summary = store.create("codex", "/missing/compaction").unwrap();
        summary.provider_id = Some("thread".into());
        store.provider_id(summary.id, "thread").unwrap();
        let mut initial = Transcript::default();
        initial.begin(Role::User);
        initial.append("Hello");
        initial.begin(Role::Assistant);
        initial.append("Hi there");
        store.write_rows(summary.id, 0, &initial.rows).unwrap();
        let initial_rows = initial.rows;

        let db = Database::new(store);
        let session_id = summary.id;
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, db.clone(), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.transcript.update(cx, |t, cx| {
                        t.patch(0, initial_rows.clone(), cx);
                    });
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);

        // Mark edit recovery through a second connection so the UI's ReadCache misses.
        let other = Store::open(&db_path).unwrap();
        other.mark_edit_recovery_required(session_id).unwrap();
        drop(other);
        assert!(db.edit_recovery_reason_cached(session_id).is_none());

        let fake = std::sync::Arc::new(crate::outside::fake::Fake {
            missing: vec![monocode_core::provider::Kind::Codex],
            ..Default::default()
        });
        window
            .update(visual, |_, _, cx| crate::outside::install(fake.clone(), cx))
            .unwrap();

        window
            .update(visual, |view, _, cx| {
                view.compact_context(cx);
            })
            .unwrap();
        visual.run_until_parked();

        assert_eq!(fake.asked("binary"), 0);
        let persisted = crate::store::locked(&db)
            .unwrap()
            .load(session_id)
            .unwrap()
            .rows;
        assert_eq!(
            persisted, initial_rows,
            "rejected compaction must not write a failed compaction row to SQLite"
        );
        window
            .update(visual, |view, _, cx| {
                assert_eq!(
                    view.transcript.read(cx).source_rows(),
                    initial_rows.as_slice(),
                    "rejected compaction must remove the unpersisted compaction row from the view"
                );
                assert!(!view.turn.busy());
                assert!(view.turn.status().contains("edit changed provider context"));
                assert!(view.composer.context().is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn pi_slash_commands_route_model_and_reject_tui_or_unknown_commands(cx: &mut TestAppContext) {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let summary = store.create("pi", "/tmp").unwrap();
        let db = Database::new(store);
        let window = cx.update(|cx| {
            crate::input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, db, cx);
                    view.turn.set_loaded(true);
                    view
                })
            })
            .unwrap()
        });

        // 1) /model opens the model picker instead of sending a prompt to Pi.
        window
            .update(cx, |view, _, cx| {
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("/model".into(), cx));
                assert!(view.handle_local_command(cx));
                assert!(view.composer.input().read(cx).text().is_empty());
                assert!(!view.turn.busy());
            })
            .unwrap();
        cx.refresh().unwrap();
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.menu_is(ComposerMenu::Model) || view.mono.models_open(),
                    "/model must open the model picker"
                );
            })
            .unwrap();

        // 2) /reload is intercepted locally with a TUI-only message, keeping the draft intact.
        window
            .update(cx, |view, _, cx| {
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("/reload".into(), cx));
                assert!(view.handle_local_command(cx));
                assert_eq!(view.composer.input().read(cx).text(), "/reload");
                assert!(view.turn.status().contains("TUI-only"));
                assert!(!view.turn.busy());
            })
            .unwrap();

        // 3) Known Pi skill commands and filesystem paths are not blocked.
        window
            .update(cx, |view, _, cx| {
                view.composer.completion().update(cx, |completion, cx| {
                    completion.set_native_commands(
                        vec![monocode_core::provider::NativeCommand {
                            name: "review".into(),
                            description: "Review skill".into(),
                            invocation: "skill:review".into(),
                            source: Kind::Pi,
                            origin: Some("skill".into()),
                            aliases: Vec::new(),
                            input_hint: None,
                            subcommands: Vec::new(),
                        }],
                        cx,
                    );
                });
                for allowed in [
                    "/skill:review check this",
                    "/review check this",
                    "/tmp/file.rs",
                ] {
                    view.composer
                        .input()
                        .update(cx, |input, cx| input.set_text(allowed.into(), cx));
                    assert!(
                        !view.handle_local_command(cx),
                        "{allowed} must not be rejected as an unsupported Pi command"
                    );
                }
            })
            .unwrap();
    }

    fn claude_cache_lapsed_window(cx: &mut TestAppContext) -> gpui::WindowHandle<Conversation> {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("claude", "/missing/cache-compact").unwrap();
        summary.provider_id = Some("claude-thread".into());
        summary.updated_at = 1;
        store.provider_id(summary.id, "claude-thread").unwrap();
        cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            crate::outside::install(
                std::sync::Arc::new(crate::outside::fake::Fake {
                    missing: vec![Kind::Claude],
                    ..Default::default()
                }),
                cx,
            );
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.composer
                        .set_context(Some(monocode_core::context::Usage {
                            used: 100_000,
                            window: Some(200_000),
                            cache_ttl_ms: Some(1_000),
                            ..Default::default()
                        }));
                    view
                })
            })
            .unwrap()
        })
    }

    #[gpui::test]
    fn cache_auto_compaction_preserves_plan_mode_and_attachments(cx: &mut TestAppContext) {
        let window = claude_cache_lapsed_window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let attachment = PathBuf::from("/tmp/plan-spec.md");
        window
            .update(visual, |view, _, cx| {
                assert!(view.cache_compaction_pending());
                view.toggle_mode(input::Command::Plan, cx);
                assert!(view.settings.plan);
                view.composer.attachments_mut().paths = vec![attachment.clone()];
                view.save_composer_draft(cx);
                view.composer.input().update(cx, |input, cx| {
                    input.set_text("/plan Ship the architecture".into(), cx)
                });
                view.send(cx);
                // While compaction runs, composer mode and attachments are already cleared.
                assert!(view.turn.busy());
                assert!(!view.settings.plan);
                assert!(view.composer.attachments().is_empty());
                assert!(
                    crate::store::locked(&view.store)
                        .unwrap()
                        .composer_draft(view.summary.id)
                        .unwrap()
                        .is_none(),
                    "composer draft must be cleared when compaction captures attachments"
                );
                assert_eq!(
                    tool_call(view.transcript.read(cx).source_rows(), 0).map(|call| call.state),
                    Some(ToolState::Running)
                );
            })
            .unwrap();
        // Compaction settles (missing fake binary -> failed summary) and runs the deferred prompt.
        visual.run_until_parked();
        window
            .update(visual, |view, _, cx| {
                assert!(
                    view.turn.app_read_only(),
                    "Plan mode must survive cache-lapsed auto-compaction"
                );
                let rows = view.transcript.read(cx).source_rows();
                assert!(
                    rows.iter()
                        .any(|row| row.text.contains("Ship the architecture")),
                    "prompt must launch after compaction settles"
                );
                assert!(
                    rows.iter().any(|row| row.text.contains("plan-spec.md")),
                    "attachments captured before compaction must be sent with the prompt"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn stopping_during_follow_up_compaction_does_not_wedge_queue(cx: &mut TestAppContext) {
        let window = claude_cache_lapsed_window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |view, _, cx| {
                assert!(view.cache_compaction_pending());
                view.follow_ups
                    .set_messages_for_test(vec![monocode_core::follow_up::Message {
                        id: "queued-1".into(),
                        text: "Follow-up after lapse".into(),
                        ..Default::default()
                    }]);
                view.follow_ups.set_revision_for_test(1, 1);
                view.pump_follow_ups(cx);
                assert!(view.turn.busy());
                assert!(view.follow_ups.has_sending());
                assert_eq!(
                    tool_call(view.transcript.read(cx).source_rows(), 0).map(|call| call.state),
                    Some(ToolState::Running)
                );
                // User clicks Stop while follow-up-triggered compaction is running.
                view.stop(cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |view, _, cx| {
                assert!(!view.turn.busy());
                assert!(
                    !view.follow_ups.has_sending(),
                    "stopping during follow-up-triggered compaction must clear follow_ups.sending"
                );
                assert_eq!(view.follow_ups.messages_for_test().len(), 1);
                assert!(view.follow_ups.paused_for_test());
                // Resuming the queue launches the follow-up cleanly (not wedged).
                view.keep_full_history = true;
                view.follow_ups.resume_and_clear_errors();
                view.pump_follow_ups(cx);
                assert!(view.turn.busy());
                assert!(
                    view.transcript
                        .read(cx)
                        .source_rows()
                        .iter()
                        .any(|row| row.text.contains("Follow-up after lapse"))
                );
            })
            .unwrap();
    }
}
