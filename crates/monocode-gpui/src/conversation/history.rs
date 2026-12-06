//! Release inactive transcript payloads while the composer and provider live on.
use super::{Conversation, SessionChanged, locked, readiness::Blocker};
use gpui::Context;

pub(super) type HistoryAction = Box<dyn FnOnce(&mut Conversation, &mut Context<Conversation>)>;

impl Conversation {
    pub(super) fn history_ready(&self) -> bool {
        self.turn.history_ready()
    }
    pub(crate) fn needs_history_restore(&self) -> bool {
        self.turn.history_unloaded()
            || self.turn.loading()
            || (!self.turn.loaded() && self.summary.has_messages)
    }
    pub(crate) fn defer_history_action(
        &mut self,
        action: impl FnOnce(&mut Conversation, &mut Context<Conversation>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.turn.push_history_action(Box::new(action));
        self.load(cx);
    }
    pub(super) fn run_history_actions(&mut self, cx: &mut Context<Self>) {
        while self.history_ready() && !self.turn.stopping() && !self.editing_last_turn.pending() {
            let Some(action) = self.turn.pop_history_action() else {
                break;
            };
            action(self, cx);
        }
    }

    pub(super) fn preserve_new_composer(&self, cx: &gpui::App) -> bool {
        !self.mono.is_active()
            && (!self.composer.input().read(cx).text().is_empty()
                || !self.composer.attachments().is_empty())
    }
    pub(super) fn enqueue_restored_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        // The accepted prompt predates this composer draft. Queue it without
        // taking any files or warning the user left in the composer while
        // history was restoring.
        let (attachments, attachment_error) = self.composer.stash_attachments();
        self.enqueue_follow_up(prompt, self.turn_mode(), cx);
        self.composer
            .restore_attachments(attachments, attachment_error);
    }
    pub(crate) fn history_loaded(&self) -> bool {
        self.turn.history_loaded()
    }
    pub(crate) fn history_weight(&self, cx: &gpui::App) -> usize {
        self.transcript.read(cx).history_weight()
    }
    /// Only a settled, saved conversation can lose its reconstructible payload.
    /// Keep drafts, queued messages and their edits in the live entity, and pin
    /// their history so row positions remain valid during background saves.
    pub(crate) fn unload_history(&mut self, cx: &mut Context<Self>) -> bool {
        // A remote session and one whose worktree is gone are as settled as
        // any other; everything else keeps the payload.
        if Blocker::ALL.iter().any(|blocker| {
            !matches!(blocker, Blocker::Remote | Blocker::WorktreeRemoved)
                && self.holds(*blocker, cx)
        }) {
            return false;
        }
        let suspended = self
            .transcript
            .update(cx, |view, cx| view.suspend_history(cx));
        self.turn.set_history_unloaded(suspended);
        if suspended {
            // The sheet reads its saved threads again when next opened, and
            // the empty session's canvas comes back with its first frame.
            self.btw.release();
            self.composer.release_empty_canvases();
            if self.is_remote() {
                self.release_remote_snapshot();
            }
        }
        suspended
    }
    /// Restore only the payload. A history cache miss must not replace live
    /// settings, queued state, composer text, attachments or provider controls.
    pub(super) fn reload_history(&mut self, cx: &mut Context<Self>) {
        if self.is_remote() {
            self.refresh_remote_snapshot(cx);
            return;
        }
        if self.turn.loading() || !self.turn.history_unloaded() {
            return;
        }
        self.turn.set_loading(true);
        let id = self.summary.id;
        let store = self.store.clone();
        let mono = self.mono.is_active();
        let work = cx.background_executor().spawn(async move {
            let (mut history, turns, before) = {
                let store = locked(&store)?;
                (
                    store.load(id)?,
                    store.turn_receipts(id)?,
                    store.history_before(id)?,
                )
            };
            crate::runtime::show_kept(&store, id, &mut history.rows);
            Ok::<_, String>((
                crate::transcript::PreparedHistory::new(history.rows, mono),
                turns,
                before,
            ))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.turn.set_loading(false);
                match result {
                    Ok((history, turns, before)) => {
                        this.turn.set_receipts(turns.clone());
                        let pager = this.history_pager();
                        this.transcript.update(cx, |view, cx| {
                            view.set_turns(turns);
                            view.restore_prepared_history(history, cx);
                            view.set_history_pager(before, Some(pager));
                        });
                        this.turn.set_history_unloaded(false);
                        this.sync_review(cx);
                        this.turn.set_status("Ready");
                        if let Some((row, query)) = this.turn.take_pending_search() {
                            this.reveal_search(row, query, cx);
                        }
                        this.run_history_actions(cx);
                        this.pump_follow_ups(cx);
                        this.mono_flush_external(cx);
                    }
                    Err(error) => this.turn.set_status(error),
                }
                cx.emit(SessionChanged::Summary);
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::Conversation;
    use crate::store::Database;
    use gpui::{TestAppContext, prelude::*};
    use monocode_core::{
        agent::Settings,
        store::Store,
        transcript::{Role as RowRole, Row},
    };
    use std::path::Path;

    #[gpui::test]
    fn history_eviction_keeps_live_state_and_pins_drafts_running_and_failed_saves(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        chat.update(cx, |chat, cx| {
            chat.turn.set_loaded(true);
            chat.turn.set_status("Ready");
            chat.settings.revision = 7;
            chat.settings.model = Some("chosen-model".into());
            chat.transcript.update(cx, |view, cx| {
                view.visible(false, cx);
                view.patch(
                    0,
                    vec![Row {
                        role: RowRole::Assistant,
                        text: "Saved answer".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    }],
                    cx,
                );
            });
            chat.turn.set_busy(true);
            assert!(!chat.unload_history(cx));
            chat.turn.set_busy(false);
            chat.turn.set_status("Could not save history");
            assert!(!chat.unload_history(cx));
            chat.turn.set_status("Ready");
            chat.composer
                .attachments_mut()
                .paths
                .push("/tmp/unsent-image.png".into());
            assert!(!chat.unload_history(cx));
            chat.composer.attachments_mut().paths.clear();
            chat.composer
                .input()
                .update(cx, |input, cx| input.set_text("Unsent draft".into(), cx));
            assert!(!chat.unload_history(cx));
            assert_eq!(chat.composer.input().read(cx).text(), "Unsent draft");
            chat.composer
                .input()
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            chat.follow_ups.set_revision_for_test(2, 1);
            assert!(!chat.unload_history(cx));
            chat.follow_ups.set_revision_for_test(2, 2);
            assert!(chat.unload_history(cx));
            assert!(!chat.history_loaded());
            assert!(
                chat.turn.loaded(),
                "composer/settings lifecycle remains loaded"
            );
            assert_eq!(chat.settings.revision, 7);
            assert_eq!(chat.settings.model.as_deref(), Some("chosen-model"));
            assert_eq!(chat.follow_ups.revision_for_test(), 2);
            assert_eq!(chat.history_weight(cx), 0);
        });
    }

    #[gpui::test]
    fn hidden_mutations_wait_for_history_without_changing_settings_or_receipts(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        chat.update(cx, |chat, cx| {
            chat.turn.set_loaded(true);
            chat.turn.set_history_unloaded(true);
            // Keep the test's restore under its own control; no provider runs.
            chat.turn.set_loading(true);
            chat.settings.revision = 17;
            chat.turn.set_delivering(Some("delivery-receipt".into()));
            chat.composer.set_model(Some("original-model".into()));
            chat.composer
                .input()
                .update(cx, |input, cx| input.set_text("Unsent draft".into(), cx));
            let transfer = Settings {
                revision: 99,
                model: Some("new-model".into()),
                ..Default::default()
            };
            chat.quick_submit("Queued API prompt".into(), transfer, cx);
            assert!(!chat.turn.busy());
            assert_eq!(chat.settings.revision, 17);
            assert_eq!(chat.composer.model(), Some("original-model"));
            assert_eq!(chat.turn.delivering(), Some("delivery-receipt"));
            assert_eq!(chat.composer.input().read(cx).text(), "Unsent draft");
            assert_eq!(chat.turn.history_actions_len_for_test(), 1);
            assert!(!chat.ready_for_external(cx));
            assert!(
                chat.mono_post(RowRole::Assistant, "Report".into(), cx)
                    .is_err()
            );
            assert!(chat.transcript.read(cx).source_rows().is_empty());
            // Replace the launch intent with observable, provider-free work to
            // verify FIFO actions cannot run against the empty suspended view.
            chat.turn.clear_history_actions_for_test();
            chat.defer_history_action(
                |chat, cx| {
                    assert_eq!(
                        chat.transcript.read(cx).source_rows()[0].text,
                        "Restored history"
                    );
                    chat.settings.revision += 1;
                },
                cx,
            );
            chat.defer_history_action(
                |chat, _| {
                    assert_eq!(chat.settings.revision, 18);
                    chat.settings.revision += 1;
                },
                cx,
            );
            chat.run_history_actions(cx);
            assert_eq!(chat.settings.revision, 17);
            assert_eq!(chat.turn.history_actions_len_for_test(), 2);
            chat.transcript.update(cx, |view, cx| {
                view.restore_history(
                    vec![Row {
                        role: RowRole::User,
                        text: "Restored history".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    }],
                    cx,
                )
            });
            chat.turn.set_history_unloaded(false);
            chat.turn.set_loading(false);
            chat.run_history_actions(cx);
            assert_eq!(chat.settings.revision, 19);
            assert!(!chat.turn.has_history_actions());
            assert_eq!(chat.turn.delivering(), Some("delivery-receipt"));
            chat.follow_ups.set_paused_for_test(true);
            chat.composer
                .attachments_mut()
                .paths
                .push("/tmp/new-composer-image.png".into());
            assert!(chat.preserve_new_composer(cx));
            chat.enqueue_restored_prompt("Accepted before restore".into(), cx);
            assert_eq!(chat.composer.input().read(cx).text(), "Unsent draft");
            assert_eq!(
                chat.composer.attachments().paths,
                vec![std::path::PathBuf::from("/tmp/new-composer-image.png")]
            );
            assert_eq!(
                chat.follow_ups.messages_for_test()[0].text,
                "Accepted before restore"
            );
            assert!(
                chat.follow_ups.messages_for_test()[0]
                    .attachments
                    .is_empty()
            );
        });
    }

    #[gpui::test]
    fn restored_external_prompt_leaves_new_composer_files_in_the_composer(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
        chat.update(cx, |chat, cx| {
            chat.turn.set_loaded(true);
            chat.follow_ups.set_paused_for_test(true);
            chat.composer
                .input()
                .update(cx, |input, cx| input.set_text("New draft".into(), cx));
            chat.composer
                .attachments_mut()
                .paths
                .push("/tmp/new-draft.png".into());
            chat.composer.attachments_mut().error = Some("Draft warning".into());
            chat.enqueue_restored_prompt("Accepted prompt".into(), cx);
            assert_eq!(
                chat.composer.attachments().error.as_deref(),
                Some("Draft warning")
            );
            assert_eq!(chat.composer.input().read(cx).text(), "New draft");
            assert_eq!(
                chat.composer.attachments().paths,
                vec![std::path::PathBuf::from("/tmp/new-draft.png")]
            );
            let queued = &chat.follow_ups.messages_for_test()[0];
            assert_eq!(queued.text, "Accepted prompt");
            assert!(queued.attachments.is_empty());
            assert!(!chat.turn.busy());
        });
    }
}
