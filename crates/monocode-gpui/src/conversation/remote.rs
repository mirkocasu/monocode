//! A remote session's host observation and composer restrictions.
use super::{Conversation, Launch, SessionChanged, locked};
use crate::{input, theme::content};
use gpui::{AnyElement, Context, div, prelude::*, px};
use monocode_core::{store::Session, util::paths::is_remote_path};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct State {
    client: Option<Arc<monocode_core::remote::Connections>>,
    refresh_generation: u64,
    refreshing: bool,
    /// The launch's first turn is with the launch sender.
    launching: bool,
    pending: bool,
    online: bool,
    error: Option<String>,
    /// The status line shows `error`, so the next good refresh may clear it.
    error_status: bool,
    /// The summary the host last gave, to tell its changes from local ones.
    host_summary: Option<Session>,
    rejected: Option<Value>,
    snapshot: Option<Value>,
    capabilities: std::collections::HashSet<String>,
    /// The host has accepted this conversation as one of its sessions.
    bound: bool,
}
impl State {
    pub(super) fn bound(&self) -> bool {
        self.bound
    }
    pub(super) fn client(&self) -> Option<&Arc<monocode_core::remote::Connections>> {
        self.client.as_ref()
    }
    pub(super) fn online(&self) -> bool {
        self.online
    }
    pub(super) fn pending(&self) -> bool {
        self.pending
    }
    pub(super) fn supports(&self, capability: &str) -> bool {
        self.capabilities.contains(capability)
    }
    pub(super) fn refreshing(&self) -> bool {
        self.refreshing
    }
    #[cfg(test)]
    pub(super) fn launching(&self) -> bool {
        self.launching
    }
    fn begin_refresh(&mut self) -> u64 {
        self.refresh_generation = self.refresh_generation.wrapping_add(1);
        self.refreshing = true;
        self.refresh_generation
    }
    fn finish_current_refresh(&mut self, generation: u64) -> bool {
        if !self.refreshing || self.refresh_generation != generation {
            return false;
        }
        self.refreshing = false;
        true
    }
    pub(super) fn finish_refresh(&mut self) {
        self.refresh_generation = self.refresh_generation.wrapping_add(1);
        self.refreshing = false;
    }
    #[cfg(test)]
    pub(super) fn snapshot_for_test(&self) -> Option<&Value> {
        self.snapshot.as_ref()
    }
    #[cfg(test)]
    pub(super) fn set_online_for_test(&mut self, online: bool) {
        self.online = online;
    }
    #[cfg(test)]
    pub(super) fn set_pending_for_test(&mut self, pending: bool) {
        self.pending = pending;
    }
    #[cfg(test)]
    pub(super) fn set_client_for_test(&mut self, client: Arc<monocode_core::remote::Connections>) {
        self.client = Some(client);
    }
    #[cfg(test)]
    pub(super) fn set_capabilities_for_test(&mut self, capabilities: &[&str]) {
        self.capabilities = capabilities.iter().copied().map(str::to_owned).collect();
    }
    #[cfg(test)]
    pub(super) fn clear_capabilities_for_test(&mut self) {
        self.capabilities.clear();
    }
    #[cfg(test)]
    pub(super) fn set_rejected_for_test(&mut self, rejected: Value) {
        self.rejected = Some(rejected);
    }
    fn legacy_recovery_error(&self) -> Option<&str> {
        self.rejected.as_ref().filter(|rejected| rejected["legacyRecovery"] == true)
            .map(|rejected| rejected["error"].as_str().unwrap_or("Older pending requests could not be linked to one conversation. Open the original desktop to recover them."))
    }
}
impl Conversation {
    pub(crate) fn is_remote(&self) -> bool {
        is_remote_path(&self.summary.cwd)
    }
    /// Reach this conversation's machine through its window's connections,
    /// as that window's launch check and launch send do, rather than the
    /// process-wide default, which belongs to whichever window opened last.
    pub(crate) fn use_remote_connections(
        &mut self,
        client: Arc<monocode_core::remote::Connections>,
    ) {
        if self.is_remote() {
            self.remote_state.client = Some(client);
        }
    }
    pub(crate) fn remote_connection_error(&mut self, error: &str, cx: &mut Context<Self>) {
        if self.is_remote()
            && !self.turn.busy()
            && (self.remote_state.online || self.remote_state.error.as_deref() != Some(error))
        {
            self.remote_state.online = false;
            self.remote_state.error = Some(error.into());
            self.remote_state.error_status = true;
            self.turn.set_status(error);
            cx.notify();
        }
    }
    /// The shell's remote clock asks each open conversation for the host's
    /// latest. A live turn has its own 750 ms sync and control loop.
    pub(crate) fn poll_remote(&mut self, cx: &mut Context<Self>) {
        if self.is_remote()
            && self.turn.loaded()
            && !self.turn.busy()
            && !self.turn.stopping()
            && !self.turn.history_unloaded()
        {
            self.refresh_remote_snapshot(cx);
        }
    }
    pub(super) fn load_remote(&mut self, cx: &mut Context<Self>) {
        if !self.turn.loaded() || self.turn.history_unloaded() {
            self.refresh_remote_snapshot(cx);
        }
    }
    pub(super) fn refresh_remote_snapshot(&mut self, cx: &mut Context<Self>) {
        if self.remote_state.refreshing || self.turn.busy() || self.turn.stopping() {
            return;
        }
        let refresh = self.remote_state.begin_refresh();
        let generation = self.turn.submission_generation();
        let initial = !self.turn.loaded() || self.turn.history_unloaded();
        self.turn.set_loading(initial);
        let store = self.store.clone();
        let id = self.summary.id;
        let mut known = self.remote_state.snapshot.take();
        if self.remote_state.client.is_none() {
            self.remote_state.client = monocode_core::remote::default_connections().ok();
        }
        let client = self.remote_state.client.clone();
        let work = cx.background_executor().spawn(async move {
            let fetch = || {
                let (mut remote, mut settings) = {
                    let store = locked(&store)?;
                    (
                        store
                            .remote_session(id)?
                            .ok_or("Remote session no longer exists")?,
                        store.agent_settings(id)?.unwrap_or_default(),
                    )
                };
                let client = client.ok_or("Remote connections are unavailable")?;
                let machine = remote.machine(&client)?;
                let descriptor = if initial {
                    Some(client.request(&machine.id, "environment.describe", json!({}))?)
                } else {
                    None
                };
                let held_revision = known.as_ref().map(|s| s["revision"].clone());
                if let Some(session) = remote.session_id.as_deref() {
                    client.sync_session(&machine.id, session, &mut known)?;
                }
                if let Some(snapshot) = known.as_ref() {
                    let store = locked(&store)?;
                    let summary = store.register_remote_summary(&remote.project, snapshot)?;
                    remote = store
                        .remote_session(summary.id)?
                        .ok_or("Remote session identity is missing")?;
                    settings = store.agent_settings(summary.id)?.unwrap_or_default();
                }
                let changed =
                    initial || held_revision.as_ref() != known.as_ref().map(|s| &s["revision"]);
                let history = if changed {
                    let (history, turns) = known
                        .as_ref()
                        .map(|snapshot| {
                            monocode_core::store::Store::project_remote_snapshot(
                                snapshot,
                                &remote.project.environment_id,
                                remote.session_id.as_deref(),
                            )
                        })
                        .transpose()?
                        .unwrap_or_default();
                    Some((
                        crate::transcript::PreparedHistory::new(history.rows, false),
                        turns,
                    ))
                } else {
                    None
                };
                Ok::<_, String>((remote, settings, history, descriptor))
            };
            let fetched = fetch();
            // A failed refresh hands back what was held, so the next one asks
            // the host for a delta rather than the whole session again.
            (fetched, known)
        });
        cx.spawn(async move |this, cx| {
            let (result, snapshot) = work.await;
            let _ = this.update(cx, |this, cx| {
                if !this.remote_state.finish_current_refresh(refresh) {
                    return;
                }
                if initial {
                    this.turn.set_loading(false);
                }
                if this.turn.busy()
                    || this.turn.stopping()
                    || this.turn.submission_generation() != generation
                {
                    return;
                }
                let mut changed = false;
                match result {
                    Ok((remote, settings, history, descriptor)) => {
                        changed |= initial
                            || history.is_some()
                            || descriptor.is_some()
                            || !this.remote_state.online
                            || this.remote_state.error_status;
                        let error = remote
                            .rejected
                            .as_ref()
                            .and_then(|rejected| rejected["error"].as_str().map(str::to_owned));
                        changed |= error != this.remote_state.error;
                        this.remote_state.online = true;
                        this.remote_state.bound = remote.session_id.is_some();
                        this.remote_state.error = error;
                        this.remote_state.rejected = remote.rejected;
                        let pending = !remote.outbox.is_empty()
                            || this.remote_state.legacy_recovery_error().is_some();
                        changed |= pending != this.remote_state.pending;
                        this.remote_state.pending = pending;
                        let mut host = remote.summary;
                        if let Some(snapshot) = &snapshot {
                            if let Some(title) = snapshot["session"]["title"].as_str() {
                                host.title = title.into();
                            }
                            host.provider_id = snapshot["session"]["providerSessionId"]
                                .as_str()
                                .map(str::to_owned);
                            host.has_messages = snapshot["session"]["blocks"]
                                .as_array()
                                .is_some_and(|b| !b.is_empty());
                        }
                        let displayed = this.summary.clone();
                        match this.remote_state.host_summary.replace(host.clone()) {
                            Some(before) if !initial => {
                                this.summary.take_host_changes(&before, &host)
                            }
                            _ => this.summary = host,
                        }
                        changed |= this.summary != displayed;
                        if let Some(descriptor) = descriptor {
                            this.remote_state.capabilities = descriptor["capabilities"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect();
                        }
                        if settings.revision > this.settings.revision
                            || (initial && settings.revision >= this.settings.revision)
                        {
                            this.set_settings(settings, cx);
                            this.composer.set_model(this.settings.model.clone());
                            changed = true;
                        }
                        if let Some((history, turns)) = history {
                            this.turn.set_receipts(turns.clone());
                            this.transcript.update(cx, |view, cx| {
                                view.set_turns(turns);
                                view.install_prepared_history(history, cx);
                            });
                            this.turn.set_history_unloaded(false);
                        }
                        this.turn.set_loaded(true);
                        // A guard message the user is reading is not the poll's to clear.
                        if initial || this.remote_state.error_status {
                            this.turn.set_status("Ready");
                            this.remote_state.error_status = false;
                        }
                        let running = snapshot.as_ref().is_some_and(|s| s["status"] == "running");
                        if !this.turn.history_unloaded() {
                            if let Some(snapshot) = &snapshot
                                && changed
                            {
                                this.composer.set_context(
                                    snapshot["session"]
                                        .get("context")
                                        .cloned()
                                        .and_then(|context| serde_json::from_value(context).ok()),
                                );
                                this.install_remote_draft(snapshot, cx);
                                this.install_remote_plans(snapshot, cx);
                            }
                            this.remote_state.snapshot = snapshot;
                        }
                        if initial {
                            this.refresh_catalog(cx);
                            this.refresh_git(cx);
                        }
                        if !this.turn.history_unloaded()
                            && let Some((row, query)) = this.turn.take_pending_search()
                        {
                            this.reveal_search(row, query, cx);
                        }
                        if running {
                            this.launch_prompt(
                                String::new(),
                                Launch::remote(json!({"type":"attach"})),
                                cx,
                            );
                        } else {
                            this.run_history_actions(cx);
                            if initial {
                                // A launch from before a restart, or one no
                                // sender has confirmed yet.
                                this.resume_remote_app_launch(cx);
                            }
                            // A Mono's send to an unloaded remote conversation
                            // waits for this load, as a local one does.
                            this.mono_flush_external(cx);
                        }
                    }
                    Err(error) => {
                        if !this.turn.history_unloaded() {
                            this.remote_state.snapshot = snapshot;
                        }
                        this.remote_connection_error(&error, cx);
                        changed = true;
                    }
                }
                if changed {
                    cx.emit(SessionChanged::Summary);
                    cx.notify();
                }
            });
        })
        .detach();
    }
    fn install_remote_draft(&mut self, snapshot: &Value, cx: &mut Context<Self>) {
        let draft = snapshot["session"]["blocks"]
            .as_array()
            .and_then(|blocks| blocks.iter().find(|b| b["draft"] == true))
            .map(|block| monocode_core::follow_up::Message {
                id: block["id"].as_str().unwrap_or("").into(),
                text: block["text"].as_str().unwrap_or("").into(),
                at: self.transcript.read(cx).source_rows().len(),
                ..Default::default()
            });
        self.follow_ups.set_draft(draft.clone());
        self.transcript
            .update(cx, |view, cx| view.set_saved_draft(draft, cx));
    }
    pub(super) fn remote_send_guard(&mut self, cx: &mut Context<Self>) -> bool {
        let error = if !self.turn.loaded() {
            Some("Wait for this remote conversation to load.")
        } else if !self.remote_state.online {
            Some("The machine is offline. Reconnect in Settings → Connections, then Retry.")
        } else if self.remote_state.pending {
            Some(self.remote_state.legacy_recovery_error().unwrap_or(
                "A remote command needs confirmation. Choose Retry before sending another message.",
            ))
        } else if self.turn.busy() || self.turn.stopping() {
            Some("Wait for this remote turn to finish before sending another message.")
        } else {
            None
        };
        if let Some(error) = error {
            self.turn.set_status(error);
            cx.notify();
            return true;
        }
        if self.settings.new_worktree && self.settings.worktree_cwd.is_none() {
            if !self.turn.preparing_worktree() {
                self.prepare_worktree(cx);
            }
            return true;
        }
        if !self.composer.attachments().is_empty()
            && !self
                .remote_state
                .capabilities
                .contains("attachments.upload")
        {
            self.turn
                .set_status("Update MonoCode Host in Connections settings to send attachments.");
            cx.notify();
            return true;
        }
        if self.turn_mode() == Some(input::Command::Plan)
            && !self.remote_state.capabilities.contains("sessions.plan")
        {
            self.turn
                .set_status("Update MonoCode Host in Connections settings to use Plan mode.");
            cx.notify();
            return true;
        }
        if self.draft_active(cx) && !self.remote_state.capabilities.contains("sessions.draft") {
            self.turn
                .set_status("Update MonoCode Host in Connections settings to save drafts.");
            cx.notify();
            return true;
        }
        let text = self.composer.input().read(cx).text().trim();
        if text == "/compact" {
            self.composer
                .input()
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            self.launch_prompt("/compact".into(), Launch::default(), cx);
            return true;
        }
        if text.starts_with('/')
            && !["/plan", "/draft"]
                .iter()
                .any(|command| text == *command || text.starts_with(&format!("{command} ")))
        {
            self.turn.set_status(
                "Only /plan, /compact and saved drafts are supported by this remote host.",
            );
            cx.notify();
            return true;
        }
        if matches!(
            self.turn_mode(),
            Some(input::Command::Operator | input::Command::Orchestrator)
        ) {
            self.turn
                .set_status("Operator and orchestration are not available on remote projects.");
            cx.notify();
            return true;
        }
        false
    }
    pub(super) fn remote_draft_action(&mut self, send: bool, cx: &mut Context<Self>) {
        if self.turn.busy()
            || self.turn.stopping()
            || self.remote_state.pending
            || !self.remote_state.online
        {
            return;
        }
        let Some(draft) = self.follow_ups.draft() else {
            return;
        };
        let prompt = if send {
            draft.text.clone()
        } else {
            String::new()
        };
        let action = if send {
            json!({"type":"send","draftBlockId":draft.id,"intent":"default"})
        } else {
            json!({"type":"removeDraft","draftBlockId":draft.id})
        };
        self.launch_prompt(prompt, Launch::remote(action), cx);
    }
    /// An app launch into a remote project records its first turn on the
    /// session's binding. A remote conversation's drafts live on its host, so
    /// it is handed to the launch sender instead of the composer.
    pub(super) fn install_remote_app_launch(
        &mut self,
        settings: monocode_core::agent::Settings,
        cx: &mut Context<Self>,
    ) {
        self.install_transfer(settings, None, cx);
        self.resume_remote_app_launch(cx);
        cx.emit(SessionChanged::Summary);
    }
    /// Has [`crate::runtime::remote::send_app_launch`], the one sender of a
    /// launch's first turn, send it if the host has not confirmed it: when
    /// the launch is installed, and on the conversation's first load, so a
    /// launch the app quit or crashed before sending still runs.
    ///
    /// The view never takes the prompt itself, so a view that read it before
    /// another sender sent it cannot send it again as a new turn.
    pub(super) fn resume_remote_app_launch(&mut self, cx: &mut Context<Self>) {
        if self.remote_state.launching {
            return;
        }
        if self.remote_state.client.is_none() {
            self.remote_state.client = monocode_core::remote::default_connections().ok();
        }
        let Some(client) = self.remote_state.client.clone() else {
            return;
        };
        self.remote_state.launching = true;
        let store = self.store.clone();
        let id = self.summary.id;
        let work = cx
            .background_executor()
            .spawn(async move { crate::runtime::remote::send_app_launch(&client, &store, id) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.remote_state.launching = false;
                match result {
                    Ok(false) => return,
                    Ok(true) => {}
                    Err(error) => this.turn.set_status(error),
                }
                // Show the turn the host now has, or the pending command.
                this.refresh_remote_snapshot(cx);
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn remote_save_draft(&mut self, cx: &mut Context<Self>) {
        if self.remote_send_guard(cx) {
            return;
        }
        let raw = self.composer.input().read(cx).text().to_string();
        let prompt = monocode_core::composer::consume_command(&raw, "draft")
            .unwrap_or(&raw)
            .to_owned();
        if prompt.trim().is_empty() && self.composer.attachments().is_empty() {
            return;
        }
        self.composer
            .input()
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.follow_ups.set_draft_selected(false);
        self.launch_prompt(prompt, Launch::remote(json!({"type":"draft"})), cx);
    }
    pub(super) fn remote_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.is_remote()
            || self.turn.busy()
            || (self.remote_state.error.is_none() && !self.remote_state.pending)
        {
            return None;
        }
        let legacy = self.remote_state.legacy_recovery_error();
        Some(div().mx_2().my_2().p_3().rounded_lg().bg(content(0.04)).flex().items_center().gap_2()
            .child(div().flex_1().text_size(px(12.)).child(if let Some(error) = legacy {error.to_owned()} else if self.remote_state.pending {"A remote command needs confirmation. Retry uses its original command ID.".to_owned()} else {self.remote_state.error.clone().unwrap_or_default()}))
            .when(legacy.is_none(), |d| d
            .child(crate::ui::secondary_button("remote-retry",if self.remote_state.rejected.is_some() {"Restore message"} else {"Retry"},true,false).debug_selector(|| "remote-retry".into()).child(if self.remote_state.rejected.is_some() {"Restore message"} else {"Retry"}).on_click(cx.listener(|this,_,_,cx| {
                if this.remote_state.rejected.is_some() { this.restore_remote_message(cx); } else {this.retry_remote(cx);}
            })))).into_any_element())
    }
    fn retry_remote(&mut self, cx: &mut Context<Self>) {
        if let Some(error) = self.remote_state.legacy_recovery_error() {
            self.turn.set_status(error);
            cx.notify();
            return;
        }
        if self.turn.busy() || self.turn.stopping() {
            return;
        }
        if self.remote_state.pending {
            self.launch_prompt(String::new(), Launch::remote(json!({"type": "retry"})), cx);
        } else {
            self.refresh_remote_snapshot(cx);
        }
    }
    pub(super) fn release_remote_snapshot(&mut self) {
        self.remote_state.snapshot = None;
    }
    fn restore_remote_message(&mut self, cx: &mut Context<Self>) {
        if let Some(error) = self.remote_state.legacy_recovery_error() {
            self.turn.set_status(error);
            cx.notify();
            return;
        }
        if !self.composer.input().read(cx).text().trim().is_empty()
            || !self.composer.attachments().is_empty()
        {
            self.turn
                .set_status("Clear the composer before restoring the rejected message.");
            cx.notify();
            return;
        }
        if let Some(rejected) = self.remote_state.rejected.as_ref() {
            let message = rejected["commands"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .find(|command| {
                    matches!(command["type"].as_str(), Some("send" | "draft" | "compact"))
                });
            if let Some(message) = message {
                let text = if message["type"] == "compact" {
                    "/compact"
                } else {
                    message["text"].as_str().unwrap_or("")
                };
                self.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(text.to_owned(), cx));
                self.composer.attachments_mut().paths = rejected["uploads"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|upload| upload["path"].as_str().map(std::path::PathBuf::from))
                    .collect();
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
