//! Last-turn editing recalls first, and rewinds only when the user resubmits.
use super::{Conversation, SessionChanged, readiness::Blocker};
use crate::{composer_completion::Builtin, store::locked};
use gpui::{Context, Focusable, Window};
use monocode_core::{
    agent::Settings,
    provider::{self, Kind},
    store::EditSnapshot,
    transcript::{Role as RowRole, Row},
};
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct State {
    active: bool,
    prepared: Option<EditSnapshot>,
    /// A confirmed provider mutation followed by a storage conflict requires a
    /// history reload, rather than silently appending to inconsistent context.
    blocked: bool,
}
impl State {
    pub(super) fn pending(&self) -> bool {
        self.active || self.prepared.is_some() || self.blocked
    }
}

fn latest_user(rows: &[Row]) -> Option<usize> {
    rows.iter()
        .rposition(|row| row.first && row.role == RowRole::User)
}

fn claude_boundary_usable(provider: &str, session_id: Option<&str>, turn_id: Option<&str>) -> bool {
    if Kind::from_id(provider) != Kind::Claude {
        return true;
    }
    turn_id.is_some_and(|id| provider::is_valid_claude_turn_boundary(session_id, id))
}
impl Conversation {
    pub(super) fn cancel_edit_last_turn(&mut self, cx: &mut Context<Self>) -> bool {
        if self.editing_last_turn.active || self.editing_last_turn.blocked {
            return false;
        }
        if self.editing_last_turn.prepared.take().is_none() {
            return false;
        }
        self.turn.set_status("Ready");
        self.run_history_actions(cx);
        cx.notify();
        true
    }
    pub(super) fn defer_edit_transfer(
        &mut self,
        settings: Settings,
        prompt: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.turn.push_history_action(Box::new(move |this, cx| {
            if let Some(prompt) = prompt {
                if this.preserve_new_composer(cx) {
                    this.install_transfer(settings, None, cx);
                    this.enqueue_restored_prompt(prompt, cx);
                } else {
                    this.install_transfer(settings, Some(prompt), cx);
                }
            } else {
                this.install_transfer(settings, None, cx);
            }
        }));
        self.turn
            .set_status("Finish or cancel the current message edit to continue");
        cx.notify();
    }
    fn can_prepare_edit(&self, cx: &gpui::App) -> bool {
        provider::supports_rewind(Kind::from_id(&self.summary.provider))
            && !self.blocked_by(
                &[
                    Blocker::HistoryUnloaded,
                    Blocker::Loading,
                    Blocker::Busy,
                    Blocker::Stopping,
                    Blocker::EditingLastTurn,
                    Blocker::Mono,
                    Blocker::WorktreeRemoved,
                    Blocker::AccountSwitch,
                    Blocker::PreparingWorktree,
                    Blocker::Attaching,
                    Blocker::Orchestrating,
                    Blocker::NeedsInput,
                    Blocker::Controls,
                    Blocker::QueuedMessages,
                    Blocker::SavedDraft,
                    Blocker::QueueEdit,
                    Blocker::QueueSending,
                    Blocker::QueueRequested,
                    Blocker::QueueUnsaved,
                    Blocker::ComposerText,
                    Blocker::Composing,
                    Blocker::Attachments,
                ],
                cx,
            )
    }
    pub(super) fn begin_edit_last_turn(
        &mut self,
        turn: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_remote() {
            self.turn
                .set_status("Editing the last message is not supported by this remote host.");
            cx.notify();
            return;
        }
        // The action is tied to a painted source row. A history restoration may
        // replace that row, so never replay this intent against an empty cache.
        if !self.can_prepare_edit(cx) {
            return;
        }
        let rows = self.transcript.read(cx).source_rows().to_vec();
        if latest_user(&rows) != Some(turn) {
            return;
        }
        let exact = self
            .turn
            .receipts()
            .iter()
            .filter(|(row, _)| **row > turn)
            .max_by_key(|(row, _)| **row)
            .and_then(|(_, info)| info.provider_turn_id.clone());
        self.editing_last_turn.active = true;
        self.turn.set_status("Preparing edit…");
        self.response_menu.clear_menu();
        let store = self.store.clone();
        let id = self.summary.id;
        let binding = self.summary.provider_id.clone();
        let work = cx.background_executor().spawn(async move {
            let edit = locked(&store)?.prepare_edit_last_turn(id, &rows, exact.as_deref())?;
            if !claude_boundary_usable(
                edit.provider(),
                Some(edit.provider_id.as_str()),
                edit.provider_turn_id.as_deref(),
            ) {
                return Err("Claude Code cannot rewind this message".to_owned());
            }
            Ok(edit)
        });
        window.focus(&self.composer.input().focus_handle(cx), cx);
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.editing_last_turn.active = false;
                match result {
                    Ok(edit)
                        if this.summary.provider_id == binding
                            && edit.matches(this.transcript.read(cx).source_rows())
                            && this.composer.input().read(cx).text().is_empty()
                            && this.composer.attachments().is_empty()
                            && !this.turn.busy()
                            && !this.composer.input().read(cx).is_composing() =>
                    {
                        this.composer
                            .input()
                            .update(cx, |input, cx| input.set_text(edit.prompt.clone(), cx));
                        this.composer.attachments_mut().paths = edit.attachments.clone();
                        this.editing_last_turn.prepared = Some(edit);
                        this.turn
                            .set_status("Editing last message — send to replace its turn");
                    }
                    Ok(_) => this
                        .turn
                        .set_status("Composer or conversation changed; edit cancelled"),
                    Err(error) => this
                        .turn
                        .set_status(format!("Could not edit last message: {error}")),
                }
                if !this.editing_last_turn.pending() {
                    this.run_history_actions(cx);
                }
                cx.emit(SessionChanged::Busy);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Called before ordinary send consumes composer text or attachments.
    /// Returns true while this edit owns the submission (including rejection).
    pub(super) fn submit_edited(&mut self, cx: &mut Context<Self>) -> bool {
        if self.editing_last_turn.active || self.editing_last_turn.blocked {
            return true;
        }
        if let Some(reason) = self.store.edit_recovery_reason_cached(self.summary.id) {
            self.editing_last_turn.blocked = true;
            self.turn.set_status(reason);
            cx.notify();
            return true;
        }
        let Some(edit) = self.editing_last_turn.prepared.clone() else {
            return false;
        };
        if self.composer.input().read(cx).text().is_empty()
            && self.composer.attachments().is_empty()
        {
            // Clearing the recalled prompt cancels the edit without touching
            // either provider or history. The next new prompt sends normally.
            self.editing_last_turn.prepared = None;
            self.turn.set_status("Ready");
            self.run_history_actions(cx);
            cx.notify();
            return true;
        }
        let text = self.composer.input().read(cx).text().trim();
        if Builtin::Compact.is_typed(text)
            || Builtin::Mcp.is_typed(text)
            || [Builtin::Btw, Builtin::Draft, Builtin::AddToFolder]
                .iter()
                .any(|command| command.consume(text).is_some())
            || self.draft_active(cx)
        {
            self.turn
                .set_status("Cancel message editing before running a local command");
            cx.notify();
            return true;
        }
        if !self.composer.input().read(cx).has_message_text()
            && self.composer.attachments().is_empty()
        {
            return true;
        }
        if self.blocked_by(
            &[
                Blocker::Busy,
                Blocker::Stopping,
                Blocker::Attaching,
                Blocker::AccountSwitch,
                Blocker::PreparingWorktree,
                Blocker::WorktreeRemoved,
                Blocker::Composing,
                Blocker::QueuedMessages,
                Blocker::SavedDraft,
                Blocker::QueueEdit,
                Blocker::QueueSending,
                Blocker::QueueUnsaved,
            ],
            cx,
        ) || !edit.matches(self.transcript.read(cx).source_rows())
            || self.summary.provider_id.as_deref() != Some(edit.provider_id.as_str())
            || self.summary.provider != edit.provider()
            || self.settings.account.id != edit.account_id
            || self.execution_cwd() != edit.cwd
        {
            self.turn
                .set_status("Conversation changed; cancel the edit before sending");
            cx.notify();
            return true;
        }
        let kind = Kind::from_id(&self.summary.provider);
        let Some(binary) = crate::outside::get(cx).and_then(|outside| outside.binary(kind)) else {
            self.turn.set_status(format!(
                "{} executable was not found; edited prompt preserved",
                kind.label()
            ));
            cx.notify();
            return true;
        };
        self.attach_account(cx);
        let settings = self.settings.clone();
        let turn = self.bridged_request();
        let request = provider::Request {
            owner: None,
            kind,
            binary,
            cwd: PathBuf::from(self.execution_cwd()),
            prompt: String::new(),
            provider_id: Some(edit.provider_id.clone()),
            model: self.composer.model_cloned(),
            settings,
            turn,
        };
        let prompt = self.composer.input().read(cx).text().to_string();
        let attachments = self.composer.attachments().paths.clone();
        let checked_attachments = attachments.clone();
        self.editing_last_turn.active = true;
        // Keep the visible draft in place until confirmation, including on a
        // rejected RPC. IME composition was checked before making it read-only.
        self.composer
            .input()
            .update(cx, |input, _| input.set_read_only(true));
        self.turn.set_status("Rewinding last turn…");
        let store = self.store.clone();
        let id = self.summary.id;
        let work = cx.background_executor().spawn(async move {
            monocode_core::composer::validate_attachments(&checked_attachments)?;
            locked(&store)?.validate_edit_last_turn(id, &edit)?;
            let binding = match provider::rewind_last_turn(request, edit.provider_turn_id.as_deref()) {
                Ok(binding)=>binding,
                Err(error)=> {
                    if error.provider_may_have_changed {
                        locked(&store)?.mark_edit_recovery_required(id)?;
                        return Err(format!("Provider recovery required: {error}"));
                    }
                    return Err(error.to_string());
                }
            };
            // Provider confirmation is the only path to the destructive write.
            match locked(&store)?.finish_edit_last_turn(id, &edit, &binding) {
                Ok(()) => {
                    if binding.is_empty() {
                        locked(&store)?.reset_provider_id(id).map_err(|error| {
                            format!(
                                "Provider recovery required: Provider rewound, but local history changed: {error}"
                            )
                        })?;
                    }
                    Ok((edit, binding))
                }
                Err(error) => Err(format!(
                    "Provider recovery required: Provider rewound, but local history changed: {error}"
                )),
            }
        });
        cx.spawn(async move |this,cx| {
            let result: Result<(EditSnapshot,String),String> = work.await;
            let _ = this.update(cx,|this,cx| {
                this.editing_last_turn.active = false;
                this.composer.input().update(cx,|input,_| input.set_read_only(false));
                match result {
                    Ok((edit,binding)) => {
                        this.editing_last_turn.prepared = None;
                        this.summary.provider_id = (!binding.is_empty()).then_some(binding);
                        this.turn.retain_receipts(|row| row < edit.start);
                        this.transcript.update(cx,|view,cx| view.replace_history(edit.rows[..edit.start].to_vec(),cx));
                        this.summary.has_messages = edit.start > 0;
                        this.composer.set_context(None);
                        if this.composer.input().read(cx).text().as_str() == prompt && this.composer.attachments().paths == attachments {
                            // Normal submit still owns mode commands, attachments,
                            // account checks, durable acceptance and failure recovery.
                            this.send(cx);
                        } else {
                            // Programmatic composer updates can bypass read-only.
                            // Preserve both the new composer and the accepted edit.
                            this.preserve_interrupted_edit(prompt,attachments,edit.start,cx);
                        }
                        this.run_history_actions(cx);
                    }
                    Err(error) => {
                        if error.starts_with("Provider recovery required:") {
                            this.editing_last_turn.blocked = true;
                            this.editing_last_turn.prepared = None;
                            this.turn.set_status(format!("{error}. Start a new conversation; your edited draft is preserved here."));
                        } else {
                            this.turn.set_status(format!("Could not rewind last turn: {error}. Your edited prompt is preserved."));
                        }
                    }
                }
                cx.emit(SessionChanged::Busy); cx.notify();
            });
        }).detach();
        cx.notify();
        true
    }
    fn preserve_interrupted_edit(
        &mut self,
        text: String,
        attachments: Vec<PathBuf>,
        at: usize,
        cx: &mut Context<Self>,
    ) {
        let message = monocode_core::follow_up::Message {
            id: format!(
                "edited-{}-{}",
                self.summary.id,
                monocode_core::time::now_ms()
            ),
            text,
            attachments,
            at,
            ..Default::default()
        };
        self.follow_ups.append_rewound_draft_or_queue(message);
        self.save_follow_ups(cx);
        self.turn.set_status("Last turn rewound; the edited prompt was saved as a draft because the composer changed");
    }
}

#[cfg(test)]
mod tests {
    use super::Conversation;
    use crate::store::{Database, locked};
    use gpui::{TestAppContext, prelude::*};
    use monocode_core::{
        store::Store,
        transcript::{Role as RowRole, Transcript},
    };
    use std::path::{Path, PathBuf};
    #[gpui::test]
    fn cancelled_recall_preserves_history_and_native_provider_binding(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut session = store.create("codex", "/project").unwrap();
        store.provider_id(session.id, "thread").unwrap();
        session.provider_id = Some("thread".into());
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::User);
        transcript.append("Original");
        transcript.begin(RowRole::Assistant);
        transcript.append("Answer");
        store.write_rows(session.id, 0, &transcript.rows).unwrap();
        let edit = store
            .prepare_edit_last_turn(session.id, &transcript.rows, Some("turn"))
            .unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        chat.update(cx, |chat, cx| {
            chat.turn.set_loaded(true);
            chat.transcript
                .update(cx, |view, cx| view.patch(0, transcript.rows.clone(), cx));
            chat.editing_last_turn.prepared = Some(edit);
            assert!(chat.submit_edited(cx));
            assert!(!chat.editing_last_turn.pending());
            assert_eq!(chat.transcript.read(cx).source_rows(), transcript.rows);
            assert_eq!(chat.summary.provider_id.as_deref(), Some("thread"));
            assert_eq!(
                locked(&chat.store)
                    .unwrap()
                    .load(chat.summary.id)
                    .unwrap()
                    .rows,
                transcript.rows
            );
        });
    }
    #[gpui::test]
    fn an_edited_prompt_is_preserved_when_the_seam_has_no_provider(cx: &mut TestAppContext) {
        let fake = std::sync::Arc::new(crate::outside::fake::Fake {
            missing: vec![monocode_core::provider::Kind::Codex],
            ..Default::default()
        });
        cx.update(|cx| crate::outside::install(fake.clone(), cx));
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut session = store.create("codex", "/project").unwrap();
        store.provider_id(session.id, "thread").unwrap();
        session.provider_id = Some("thread".into());
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::User);
        transcript.append("Original");
        transcript.begin(RowRole::Assistant);
        transcript.append("Answer");
        store.write_rows(session.id, 0, &transcript.rows).unwrap();
        let edit = store
            .prepare_edit_last_turn(session.id, &transcript.rows, Some("turn"))
            .unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        chat.update(cx, |chat, cx| {
            chat.turn.set_loaded(true);
            chat.transcript
                .update(cx, |view, cx| view.patch(0, transcript.rows.clone(), cx));
            chat.composer
                .input()
                .update(cx, |input, cx| input.set_text("Edited".into(), cx));
            chat.editing_last_turn.prepared = Some(edit);
            assert!(chat.submit_edited(cx));
            assert_eq!(
                chat.turn.status(),
                "Codex executable was not found; edited prompt preserved"
            );
        });
        assert_eq!(fake.asked("binary"), 1);
    }
    #[gpui::test]
    fn newer_composer_and_saved_draft_survive_interrupted_edit_recovery(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        chat.update(cx, |chat, cx| {
            chat.turn.set_loaded(true);
            chat.composer
                .input()
                .update(cx, |input, cx| input.set_text("New draft".into(), cx));
            chat.composer
                .attachments_mut()
                .paths
                .push("/tmp/new.png".into());
            chat.follow_ups
                .set_draft_for_test(Some(monocode_core::follow_up::Message {
                    id: "saved".into(),
                    text: "Existing draft".into(),
                    ..Default::default()
                }));
            chat.preserve_interrupted_edit("Edited prompt".into(), Vec::new(), 0, cx);
            assert_eq!(chat.composer.input().read(cx).text(), "New draft");
            assert_eq!(
                chat.composer.attachments().paths,
                vec![PathBuf::from("/tmp/new.png")]
            );
            assert_eq!(chat.follow_ups.draft().unwrap().text, "Existing draft");
            assert_eq!(chat.follow_ups.messages_for_test()[0].text, "Edited prompt");
            assert!(chat.follow_ups.paused_for_test());
        });
    }
    #[gpui::test]
    fn local_commands_and_cancel_never_remove_recalled_history(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut session = store.create("codex", "/project").unwrap();
        store.provider_id(session.id, "thread").unwrap();
        session.provider_id = Some("thread".into());
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::User);
        transcript.append("Original");
        transcript.begin(RowRole::Assistant);
        transcript.append("Answer");
        store.write_rows(session.id, 0, &transcript.rows).unwrap();
        let edit = store
            .prepare_edit_last_turn(session.id, &transcript.rows, Some("turn"))
            .unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        chat.update(cx, |chat, cx| {
            chat.turn.set_loaded(true);
            chat.transcript
                .update(cx, |view, cx| view.patch(0, transcript.rows.clone(), cx));
            chat.editing_last_turn.prepared = Some(edit);
            chat.composer
                .input()
                .update(cx, |input, cx| input.set_text("/compact".into(), cx));
            assert!(chat.submit_edited(cx));
            assert!(chat.editing_last_turn.pending());
            assert_eq!(chat.composer.input().read(cx).text(), "/compact");
            assert!(chat.cancel_edit_last_turn(cx));
            assert!(!chat.editing_last_turn.pending());
            assert_eq!(chat.composer.input().read(cx).text(), "/compact");
            assert_eq!(
                locked(&chat.store)
                    .unwrap()
                    .load(chat.summary.id)
                    .unwrap()
                    .rows,
                transcript.rows
            );
        });
    }
    #[gpui::test]
    fn persisted_recovery_guard_preserves_a_new_composer_before_normal_send(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut session = store.create("pi", "/project").unwrap();
        store.provider_id(session.id, "original").unwrap();
        session.provider_id = Some("original".into());
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::User);
        transcript.append("Original");
        store.write_rows(session.id, 0, &transcript.rows).unwrap();
        let edit = store
            .prepare_edit_last_turn(session.id, &transcript.rows, None)
            .unwrap();
        store.provider_id(session.id, "changed").unwrap();
        assert!(
            store
                .finish_edit_last_turn(session.id, &edit, "fork")
                .is_err()
        );
        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        chat.update(cx, |chat, cx| {
            chat.turn.set_loaded(true);
            chat.composer.input().update(cx, |input, cx| {
                input.set_text("Unsent edited prompt".into(), cx)
            });
            assert!(chat.submit_edited(cx));
            assert!(chat.editing_last_turn.blocked);
            assert_eq!(
                chat.composer.input().read(cx).text(),
                "Unsent edited prompt"
            );
            assert!(!chat.cancel_edit_last_turn(cx));
        });
    }

    #[gpui::test]
    fn claude_edit_requires_valid_turn_boundary_and_supports_rewind(cx: &mut TestAppContext) {
        assert!(monocode_core::provider::supports_rewind(
            monocode_core::provider::Kind::Claude
        ));
        assert!(!super::claude_boundary_usable("claude", Some("s"), None));
        assert!(!super::claude_boundary_usable(
            "claude",
            Some("s"),
            Some("turn-1")
        ));
        assert!(super::claude_boundary_usable(
            "claude",
            Some("s"),
            Some("_p1")
        ));
        assert!(super::claude_boundary_usable(
            "claude",
            Some("s"),
            Some("a1_p2")
        ));
        assert!(super::claude_boundary_usable(
            "codex",
            Some("s"),
            Some("turn-1")
        ));

        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut session = store.create("claude", "/project").unwrap();
        store.provider_id(session.id, "claude-sess").unwrap();
        session.provider_id = Some("claude-sess".into());
        let mut transcript = Transcript::default();
        transcript.begin(RowRole::User);
        transcript.append("Original");
        transcript.begin(RowRole::Assistant);
        transcript.append("Answer");
        store.write_rows(session.id, 0, &transcript.rows).unwrap();

        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        let window = cx.add_window(|_, _| gpui::Empty);
        window
            .update(cx, |_, window, cx| {
                chat.update(cx, |chat, cx| {
                    chat.turn.set_loaded(true);
                    chat.transcript
                        .update(cx, |view, cx| view.patch(0, transcript.rows.clone(), cx));
                    chat.begin_edit_last_turn(0, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        chat.read_with(cx, |chat, _| {
            assert!(!chat.editing_last_turn.pending());
            assert!(
                chat.turn
                    .status()
                    .contains("Claude Code cannot rewind this message"),
                "unexpected status: {}",
                chat.turn.status()
            );
        });
    }
}
