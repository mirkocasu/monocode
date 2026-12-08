use super::{
    COMPOSER_COLUMN, COMPOSER_RADIUS, ComposerMenu, Conversation, Launch, SessionChanged,
    composer_surface, locked, model_control_toggle, readiness::Blocker,
};
use crate::{
    input,
    pickers::{ModelList, ModelPicked},
    popover::{Align, Anchor, MenuAction, MenuItem, MenuStyle, Side, menu_popover, popover},
    theme::{accent_color, composer_border, composer_shadow, content},
    ui::{AnchorSlot, icon, icon_button},
};
use gpui::{
    AnyElement, App, Context, Entity, EntityInputHandler, EventEmitter, Focusable, MouseButton,
    Role, SharedString, StyleRefinement, Subscription, Window, div, prelude::*, px,
};
use monocode_core::{
    agent::{AccessMode, Control, Decision, Settings, TurnRequest},
    mono::{Message, Mono},
    provider::Kind,
    transcript::Role as RowRole,
};
use std::path::PathBuf;
#[derive(Default)]
pub(super) struct State {
    /// The mono this chat belongs to, and the credentials it calls back with.
    context: Option<monocode_core::agent::MonoContext>,
    environment: std::collections::HashMap<String, String>,
    turn: u64,
    pending: Vec<Message>,
    emoji: bool,
    delivered: std::collections::HashSet<String>,
    sending: Option<String>,
    failed: Vec<(String, String)>,
    external: Option<(String, bool)>,
    /// The model picker without the setting pills: the model list opens on its
    /// own.
    models: Option<(Entity<ModelList>, Vec<Subscription>)>,
    /// The setting pills' anchors, by `ComposerMenu::Setting` index.
    setting_anchors: Vec<AnchorSlot>,
}
impl State {
    pub(super) fn is_active(&self) -> bool {
        self.context.is_some()
    }
    pub(super) fn context(&self) -> Option<&monocode_core::agent::MonoContext> {
        self.context.as_ref()
    }
    pub(super) fn turn(&self) -> u64 {
        self.turn
    }
    pub(super) fn advance_turn(&mut self) {
        self.turn = self
            .turn
            .wrapping_add(1)
            .max(monocode_core::time::now_ms() & 0xffff_ffff);
    }
    pub(super) fn environment(&self) -> &std::collections::HashMap<String, String> {
        &self.environment
    }
    pub(super) fn models_open(&self) -> bool {
        self.models.is_some()
    }
    pub(super) fn close_models(&mut self) {
        self.models = None;
    }
    pub(super) fn setting_anchor(&self, ix: usize) -> Option<&AnchorSlot> {
        self.setting_anchors.get(ix)
    }
    pub(super) fn clear_setting_anchors(&mut self) {
        self.setting_anchors.clear();
    }
    pub(super) fn sending_id(&self) -> Option<&str> {
        self.sending.as_deref()
    }
    pub(super) fn take_sending(&mut self) -> Option<String> {
        self.sending.take()
    }
    pub(super) fn clear_sending(&mut self) {
        self.sending = None;
    }
    #[cfg(test)]
    pub(super) fn set_context_for_test(&mut self, mono: Option<monocode_core::agent::MonoContext>) {
        self.context = mono;
    }
    #[cfg(test)]
    pub(super) fn insert_environment_for_test(&mut self, key: String, value: String) {
        self.environment.insert(key, value);
    }
    #[cfg(test)]
    pub(super) fn has_sending_for_test(&self) -> bool {
        self.sending.is_some()
    }
    #[cfg(test)]
    pub(super) fn setting_anchor_set_for_test(&self, ix: usize) -> bool {
        self.setting_anchors[ix].get().is_some()
    }
}
pub(crate) struct Submitted {
    pub text: String,
    pub attachments: Vec<PathBuf>,
}
pub(crate) struct QueueChanged {
    pub id: String,
    pub remove: bool,
}
impl EventEmitter<QueueChanged> for Conversation {}
impl EventEmitter<Submitted> for Conversation {}
/// The most of a queued message's error the Mono keeps and shows: its first
/// line, cut to fit. A failure report must never carry a whole reply, nor
/// grow the queue card past its Retry and Discard buttons.
pub(crate) const QUEUE_ERROR_LIMIT: usize = 240;
pub(crate) fn short_error(error: &str) -> String {
    let line = error
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Failed");
    if line.chars().count() <= QUEUE_ERROR_LIMIT {
        line.into()
    } else {
        let cut: String = line.chars().take(QUEUE_ERROR_LIMIT - 1).collect();
        format!("{}…", cut.trim_end())
    }
}
impl Conversation {
    pub(crate) fn reply_kept_unsaved(&self) -> bool {
        self.turn.reply_kept_unsaved()
    }
    #[cfg(test)]
    pub(crate) fn set_test_status(&mut self, status: &str) {
        self.turn.set_status(status);
    }
    #[cfg(test)]
    pub(crate) fn set_test_provider(&mut self, provider: &str) {
        self.summary.provider = provider.into();
    }
    #[cfg(test)]
    pub(crate) fn set_test_busy(&mut self, busy: bool) {
        self.turn.set_busy(busy);
    }
    #[cfg(test)]
    pub(crate) fn set_test_reply_kept_unsaved(&mut self, kept: bool) {
        self.turn.set_reply_kept_unsaved(kept);
    }
    /// A running turn that takes steered messages on `controls`.
    #[cfg(test)]
    pub(crate) fn set_test_steerable(&mut self, controls: std::sync::mpsc::Sender<Control>) {
        self.summary.provider = "codex".into();
        self.turn.set_busy(true);
        self.turn.set_controls(controls);
        self.follow_ups.set_ready(true);
    }
    /// App launches are saved before installing a view. Reuse the normal durable
    /// draft/queue path instead of submitting an unrecorded seed prompt.
    pub(crate) fn install_app_launch(
        &mut self,
        settings: Settings,
        send: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.history_ready() {
            self.defer_history_action(
                move |this, cx| this.install_app_launch(settings, send, cx),
                cx,
            );
            return;
        }
        if self.is_remote() {
            // The launch recorded whether to send or save its prompt.
            self.install_remote_app_launch(settings, cx);
            return;
        }
        self.install_transfer(settings, None, cx);
        if send {
            self.draft_action(true, cx);
        } else {
            self.adopt_saved_draft(cx);
        }
        cx.emit(SessionChanged::Summary);
    }
    pub(crate) fn save_app_draft(&mut self, prompt: String, cx: &mut Context<Self>) {
        self.composer
            .input()
            .update(cx, |input, cx| input.set_text(prompt, cx));
        self.save_composer_draft(cx);
    }
    pub(crate) fn stop_app_session(&mut self, cx: &mut Context<Self>) {
        if self.needs_history_restore() {
            self.stop_if_busy(cx);
            self.defer_history_action(|this, cx| this.stop_app_session(cx), cx);
            return;
        }
        self.stop_if_busy(cx);
        self.follow_ups.pause_on_mono_handoff();
        self.save_follow_ups(cx);
    }
    pub(crate) fn mono_quote(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.input().read(cx).is_composing() {
            return;
        }
        self.composer.input().update(cx, |i, cx| {
            i.set_text(
                monocode_core::composer::append_selection_quote(i.text(), text),
                cx,
            );
        });
        window.focus(&self.composer.input().focus_handle(cx), cx);
    }
    pub(crate) fn mono_external_pending(&self) -> bool {
        self.mono.external.is_some()
    }
    #[cfg(test)]
    pub(crate) fn set_has_messages_for_test(&mut self, has_messages: bool) {
        self.summary.has_messages = has_messages;
    }
    pub(crate) fn mono_external_send(
        &mut self,
        prompt: String,
        draft: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.turn.busy()
            || self.turn.stopping()
            || self.mono.external.is_some()
            || !self.composer.input().read(cx).text().trim().is_empty()
        {
            return Err("Session is busy or has an unsent draft".into());
        }
        self.mono.external = Some((prompt, draft));
        if self.history_ready() {
            self.mono_flush_external(cx);
        } else {
            self.load(cx);
        }
        cx.emit(SessionChanged::Summary);
        Ok(())
    }
    pub(super) fn mono_flush_external(&mut self, cx: &mut Context<Self>) {
        if !self.history_ready() || self.turn.stopping() {
            return;
        }
        if let Some((prompt, draft)) = self.mono.external.take() {
            if draft {
                self.composer
                    .input()
                    .update(cx, |i, cx| i.set_text(prompt, cx));
            } else {
                self.install_transfer(self.settings.clone(), Some(prompt), cx);
            }
        }
    }
    pub(crate) fn mono_attention(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        div()
            .child(self.approval_shelf(window, cx))
            .when_some(self.turn.front_question(), |d, card| {
                d.child(div().mb_2().child(card.clone()))
            })
            .into_any_element()
    }
    pub(crate) fn configure_mono(
        &mut self,
        mono: Mono,
        root: PathBuf,
        environment: std::collections::HashMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        self.composer.input().update(cx, |input, cx| {
            let label = format!("Message {}", mono.label());
            input.set_label(label.clone());
            input.set_placeholder(label, cx);
            input.set_font_size(13.);
            input.set_rows(input::LINE_HEIGHT, 144., cx);
        });
        let name = mono.label();
        let link_scope = crate::link_menu::MonoLinkScope {
            projects: mono
                .projects
                .iter()
                .filter(|p| !p.trim().is_empty())
                .map(|p| monocode_core::util::env::expand_home(std::path::Path::new(p.trim())))
                .collect(),
            allowed_roots: mono.allowed_link_roots(&root),
        };
        self.transcript.update(cx, |t, _| {
            t.mono_mode(&mono.mascot, mono.color, &name, crate::monos::cards::CARDS);
            t.set_mono_link_scope(link_scope);
        });
        self.mono.environment = environment;
        self.mono.pending = mono.outbox.clone();
        self.mono
            .delivered
            .retain(|id| mono.outbox.iter().any(|m| &m.id == id));
        self.sync_mono_pending(cx);
        self.mono.context = Some(monocode_core::agent::MonoContext {
            mono,
            root,
            executable: std::env::current_exe().unwrap_or_default(),
        });
        cx.notify();
    }
    /// The user's queued messages show in the transcript as bubbles; the one
    /// just delivered is already a transcript row.
    pub(super) fn sync_mono_pending(&mut self, cx: &mut Context<Self>) {
        let pending = self
            .mono
            .pending
            .iter()
            .filter(|m| !m.internal && !self.mono.delivered.contains(&m.id))
            .map(|m| crate::transcript::PendingMessage {
                id: m.id.clone(),
                text: m.text.clone().into(),
                error: m.error.as_deref().map(short_error),
                sent_at: m.sent_at,
                attachments: m.attachments.iter().map(PathBuf::from).collect(),
            })
            .collect();
        self.transcript
            .update(cx, |t, cx| t.set_pending(pending, cx));
    }
    fn prepare_mono_dispatch(&mut self, id: &str, steer: bool, cx: &mut Context<Self>) -> bool {
        let prepared =
            locked(&self.store).and_then(|db| db.prepare_mono_dispatch(self.summary.id, id, steer));
        match prepared {
            Ok(true) => return true,
            Ok(false) => self.mono_message_delivered(id.into(), cx),
            Err(error) => self.mono_message_failed(id.into(), error),
        }
        cx.notify();
        false
    }

    pub(super) fn release_mono_steer(&mut self, id: &str) {
        let result = locked(&self.store).and_then(|db| db.release_mono_steer(self.summary.id, id));
        if let Err(error) = result {
            self.mono_message_failed(id.into(), error);
        }
    }

    pub(crate) fn mono_dispatch(&mut self, message: &Message, cx: &mut Context<Self>) -> bool {
        // A quit cancels running turns; the outbox must survive it untouched.
        if monocode_core::process::shutting_down() {
            return false;
        }
        if self.mono.delivered.contains(&message.id) || (self.turn.busy() && message.internal) {
            return false;
        }
        // Its own turn is already running and hasn't reported it delivered.
        // Taken for a new send, it would steer into itself, or after a
        // provider switch, which stays armed until the turn takes it up, stop
        // the turn it just started before the new provider says a word.
        if self.turn.busy() && self.turn.delivering() == Some(message.id.as_str()) {
            return false;
        }
        if !self.history_ready() {
            self.load(cx);
            return false;
        }
        if self.settings.pending_provider_switch.is_some() && self.turn.busy() {
            self.stop(cx);
        }
        if self.mono.sending.is_some()
            || self.blocked_by(
                &[
                    Blocker::Stopping,
                    Blocker::UsageLimit,
                    Blocker::AccountSwitch,
                ],
                cx,
            )
        {
            return false;
        }
        if self.turn.busy() {
            if !self.follow_ups.ready()
                || !Kind::from_id(&self.summary.provider).can_steer()
                || self.delivery_blocked(cx)
                // Antigravity holds a message typed while it works until it
                // yields or the turn ends, as its own CLI does.
                || (Kind::from_id(&self.summary.provider) == Kind::Antigravity
                    && !self.steers_follow_up(false, cx))
            {
                return false;
            }
            let steer = monocode_core::follow_up::Message {
                id: message.id.clone(),
                text: message.text.clone(),
                sent_at: message.sent_at,
                prepared_prompt: self.prepared(&message.text, cx),
                attachments: message.attachments.iter().map(PathBuf::from).collect(),
                steer: true,
                ..Default::default()
            };
            let Some(controls) = self.turn.controls().cloned() else {
                return false;
            };
            if !self.prepare_mono_dispatch(&message.id, true, cx) {
                return false;
            }
            if controls
                .send(Control {
                    approval_instance: None,
                    id: message.id.clone(),
                    decision: Decision::Steer(steer),
                })
                .is_ok()
            {
                self.mono.sending = Some(message.id.clone());
                return true;
            }
            self.release_mono_steer(&message.id);
            return false;
        }
        if !self.prepare_mono_dispatch(&message.id, false, cx) {
            return false;
        }
        let launch = Launch {
            request: TurnRequest {
                mono_message_id: Some(message.id.clone()),
                mono_sent_at: message.sent_at,
                internal_message: message.internal,
                attachments: message.attachments.iter().map(PathBuf::from).collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        self.launch_prompt(message.text.clone(), launch, cx);
        true
    }
    pub(crate) fn mono_rows<'a>(&self, cx: &'a App) -> &'a [monocode_core::transcript::Row] {
        self.transcript.read(cx).source_rows()
    }
    pub(crate) fn mono_patch_card(
        &mut self,
        index: usize,
        id: &str,
        value: serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if !self.history_ready() || self.turn.stopping() {
            self.load(cx);
            return Err("Conversation history is loading; retry the update when ready".into());
        }
        let current = self
            .transcript
            .read(cx)
            .source_rows()
            .get(index)
            .filter(|r| r.role == RowRole::MonoCard)
            .and_then(|r| serde_json::from_str::<serde_json::Value>(&r.text).ok());
        if current.as_ref().and_then(|v| v["id"].as_str()) != Some(id) {
            return Ok(());
        }
        let row = monocode_core::transcript::Row {
            role: RowRole::MonoCard,
            text: value.to_string(),
            first: true,
            sent_at: self.transcript.read(cx).source_rows()[index].sent_at,
            action: None,
        };
        let id = self.summary.id;
        let saved = row.clone();
        self.transcript
            .update(cx, |t, cx| t.patch(index, vec![row], cx));
        cx.notify();
        let task = self.store.write_session(cx, id, move |store| {
            store.write_rows(id, index, std::slice::from_ref(&saved))
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.turn.set_status(error);
                    cx.notify();
                });
            }
        })
        .detach();
        Ok(())
    }
    pub(crate) fn mono_status(&self) -> &str {
        if self.needs_approval() || self.settings.usage_limit.is_some() {
            "needs-you"
        } else if self.responding() {
            "working"
        } else {
            "idle"
        }
    }
    pub(crate) fn mono_launch_settings(&self) -> Settings {
        let mut settings = self.settings.clone();
        settings.model = self.composer.model_cloned();
        settings
    }
    pub(crate) fn mono_model(&self) -> Option<String> {
        self.composer.model_cloned()
    }
    pub(crate) fn branch_name(&self) -> Option<&str> {
        self.git.branch()
    }
    pub(crate) fn mono_post(
        &mut self,
        role: RowRole,
        text: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if !self.history_ready() {
            self.load(cx);
            return Err("Conversation history is loading; retry the report when ready".into());
        }
        if self.turn.busy() || self.turn.stopping() {
            return Err("Wait for the current turn before posting a report".into());
        }
        let mut posted = monocode_core::transcript::Transcript::default();
        if role == RowRole::Assistant {
            // A posted report is its own completed run. Its boundary keeps a
            // later report from hiding the previous notification's final reply.
            posted.begin(RowRole::MonoSystem);
            posted.append("[Scheduled Mono report]");
        }
        let card = role == RowRole::MonoCard;
        posted.begin(role);
        if card {
            // Card JSON is one metadata row, including large summaries.
            posted.rows[0].text = text;
        } else {
            // Match the store's row boundaries so the next post starts after
            // the complete report, even when it spans multiple display rows.
            posted.append(&text);
        }
        let at = self.transcript.read(cx).source_rows().len();
        let id = self.summary.id;
        let rows = posted.rows;
        let saved = rows.clone();
        self.transcript.update(cx, |t, cx| t.patch(at, rows, cx));
        self.summary.has_messages = true;
        cx.emit(SessionChanged::Summary);
        cx.notify();
        let task = self
            .store
            .write_session(cx, id, move |store| store.write_rows(id, at, &saved));
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.turn.set_status(error);
                    cx.notify();
                });
            }
        })
        .detach();
        Ok(())
    }
    /// The access mode a turn runs with. The saved mode stays the user's
    /// choice; when the current provider does not offer it, show (and run with)
    /// the closest preceding mode it supports.
    pub(crate) fn supported_access(&self) -> AccessMode {
        Kind::from_id(&self.summary.provider).supported_access(self.settings.access)
    }
    pub(crate) fn mono_access_options(&self) -> Vec<MenuItem> {
        let provider = Kind::from_id(&self.summary.provider);
        let access = self.supported_access();
        let offered = provider.access_modes();
        let mut items: Vec<MenuItem> = AccessMode::ALL
            .into_iter()
            .filter(|mode| {
                *mode == AccessMode::ReadOnly
                    || offered.contains(mode)
                    || (offered.is_empty() && *mode == AccessMode::Supervised)
            })
            .map(|mode| {
                let action = MenuAction::new(format!("access:{}", mode.id()), mode.label())
                    .icon(mode.icon())
                    .description(provider.access_hint(mode))
                    .checked(access == mode);
                MenuItem::from(if mode == AccessMode::FullAccess {
                    action.icon_color(crate::ui::tinted(crate::ui::WARNING, 0.9))
                } else {
                    action
                })
            })
            .collect();
        if self.turn.busy() {
            items.push(MenuItem::Note("Changes apply to the next turn.".into()));
        }
        items
    }
    pub(crate) fn mono_access(
        &mut self,
        mode: monocode_core::agent::AccessMode,
        cx: &mut Context<Self>,
    ) {
        let mode = Kind::from_id(&self.summary.provider).supported_access(mode);
        self.settings.access = mode;
        crate::pickers::remember_access(mode, cx);
        self.save_settings(cx);
        cx.notify();
    }
    pub(crate) fn mono_delivered(&self) -> &std::collections::HashSet<String> {
        &self.mono.delivered
    }
    pub(super) fn mono_message_delivered(&mut self, id: String, cx: &mut Context<Self>) {
        if self.mono.sending.as_ref() == Some(&id) {
            self.mono.sending = None;
            self.release_mono_steer(&id);
        }
        self.mono.delivered.insert(id);
        self.sync_mono_pending(cx);
    }
    pub(crate) fn mono_message_failed(&mut self, id: String, error: String) {
        if self.mono.sending.as_ref() == Some(&id) {
            self.mono.sending = None;
        }
        self.mono.failed.push((id, short_error(&error)));
    }
    pub(crate) fn mono_take_failures(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.mono.failed)
    }
    fn hides_control(&self, id: &str) -> bool {
        Kind::from_id(&self.summary.provider)
            .facts()
            .hidden_controls
            .contains(&id)
    }
    pub(crate) fn mono_model_options(&self) -> Vec<MenuItem> {
        let mut items: Vec<MenuAction> = Vec::new();
        if self.model_info().is_some_and(|m| !m.efforts.is_empty()) {
            items.push(
                MenuAction::new("reasoning", self.effort_setting_label())
                    .value(self.effort_label())
                    .submenu(self.effort_items()),
            );
        }
        if self.model_info().is_some_and(|m| m.fast) {
            items.push(MenuAction::new("fast", "Fast").toggle(self.settings.fast));
        }
        if let Some(model) = self.model_info().filter(|m| !m.tiers.is_empty()) {
            let mut tiers =
                vec![MenuAction::new("tier:", "Standard").checked(self.selected_tier().is_none())];
            tiers.extend(model.tiers.iter().map(|(id, name)| {
                MenuAction::new(format!("tier:{id}"), name.clone())
                    .checked(self.selected_tier() == Some(id.as_str()))
            }));
            items.push(
                MenuAction::new("service-tier", "Service Tier")
                    .value(
                        self.selected_tier()
                            .and_then(|id| model.tiers.iter().find(|(key, _)| key == id))
                            .map(|(_, label)| label.as_str())
                            .unwrap_or_else(|| self.selected_tier().unwrap_or("Standard"))
                            .to_owned(),
                    )
                    .submenu(tiers),
            );
        }
        if self.model_info().is_some_and(|m| m.thinking) {
            items.push(
                MenuAction::new("thinking", "Thinking")
                    .toggle(self.settings.thinking.unwrap_or(false)),
            );
        }
        if let Some(model) = self.model_info() {
            for control in &model.controls {
                if self.hides_control(&control.id) {
                    continue;
                }
                let selected = self
                    .settings
                    .model_settings
                    .get(&control.id)
                    .unwrap_or(&control.current);
                let label = match control.id.as_str() {
                    "effort" | "reasoning" => "Effort",
                    _ => &control.name,
                };
                if model_control_toggle(control) {
                    items.push(
                        MenuAction::new(format!("model-toggle:{}", control.id), label.to_owned())
                            .toggle(selected == "true"),
                    );
                    continue;
                }
                let choices = control
                    .choices
                    .iter()
                    .map(|(value, name)| {
                        let key =
                            serde_json::to_string(&(control.id.clone(), value.clone())).unwrap();
                        MenuAction::new(format!("model-setting:{key}"), name.clone())
                            .checked(selected == value)
                    })
                    .collect();
                items.push(
                    MenuAction::new(format!("model-control:{}", control.id), label.to_owned())
                        .value(
                            control
                                .choices
                                .iter()
                                .find(|(value, _)| value == selected)
                                .map(|(_, name)| name)
                                .unwrap_or(selected)
                                .clone(),
                        )
                        .submenu(choices),
                );
            }
        }
        let effort_key = Kind::from_id(&self.summary.provider).facts().effort_key;
        items.sort_by_key(|action| {
            let key = action
                .id
                .strip_prefix("model-control:")
                .or_else(|| action.id.strip_prefix("model-toggle:"))
                .unwrap_or(&action.id);
            model_option_rank(key, effort_key)
        });
        items.into_iter().map(MenuItem::from).collect()
    }
    pub(crate) fn mono_pick_model_option(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.turn.busy() || self.turn.stopping() {
            return Err("Wait for the current reply before changing model settings".into());
        }
        self.menu_choice(id, cx);
        cx.emit(SessionChanged::Summary);
        Ok(())
    }
    pub(crate) fn mono_config(
        &mut self,
        provider: Kind,
        model: Option<String>,
        values: std::collections::HashMap<String, String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.turn.busy() || self.turn.stopping() {
            return Err("Wait for the current reply before changing models".into());
        }
        if self.summary.provider != provider.id() {
            self.summary.provider = provider.id().into();
            self.summary.provider_id = None;
            self.accounts.clear_catalog();
        }
        self.composer.set_model(model);
        self.settings.effort = crate::pickers::preferred_effort(provider.id(), cx);
        self.settings.fast = false;
        self.settings.thinking = None;
        self.settings.service_tier = None;
        self.composer.clear_context_window();
        self.settings.model_settings = values;
        self.composer.set_resolved_model(None);
        self.refresh_catalog(cx);
        self.save_settings(cx);
        cx.emit(SessionChanged::Summary);
        cx.notify();
        Ok(())
    }
    pub(super) fn render_mono(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = self.mono.context.as_ref().unwrap().mono.clone();
        let status = self.mono_status();
        let name = mono.label();
        // The greeting shows only before the first message.
        let body = if !self.summary.has_messages {
            let greeting = div().flex().flex_col().items_center().justify_center().px_6().py_12()
                .child(crate::monos::avatar::avatar(&mono.mascot, mono.color, status, 56., false))
                .child(div().mt(px(-8.)).h(px(32.)).px(px(14.)).flex().items_center().rounded_full().border_1().border_color(content(0.14)).bg(content(0.06)).text_size(px(13.)).font_weight(gpui::FontWeight::SEMIBOLD).child(name))
                .child(div().mt_3().max_w(px(384.)).text_center().text_size(px(13.)).line_height(px(21.)).text_color(content(0.5)).child(if mono.projects.is_empty(){"Add the projects I should work on in my settings, or just ask me something.".into()}else{format!("I can see every session, note and folder in {}. Ask what’s going on, or hand me work.",mono.projects.iter().map(|p|std::path::Path::new(p).file_name().unwrap_or_default().to_string_lossy()).collect::<Vec<_>>().join(", "))}));
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(greeting)
                .into_any_element()
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    self.transcript
                        .clone()
                        .cached(StyleRefinement::default().size_full()),
                )
                .into_any_element()
        };
        self.attachment_drop_target("mono-chat", cx)
            .capture_action(cx.listener(|this, _: &input::Paste, _, cx| {
                if this.paste_attachments(cx) {
                    cx.stop_propagation();
                }
            }))
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .when_some(self.composer.menu(), |d, menu| {
                d.child(
                    menu_popover(
                        menu.menu(),
                        Anchor::Slot(self.anchor(menu.kind()).clone()),
                        cx,
                    )
                    .side(Side::Top)
                    .when(menu.kind() == ComposerMenu::Account, |p| {
                        p.width(250.).max_height(260.)
                    }),
                )
            })
            .children(self.model_list_popover(cx))
            .child(body)
            .child(
                div()
                    .w_full()
                    .max_w(px(COMPOSER_COLUMN))
                    .mx_auto()
                    .px(px(10.))
                    .pb_1p5()
                    .flex()
                    .flex_col()
                    .children(
                        self.mono
                            .pending
                            .iter()
                            .filter(|m| m.internal && m.error.is_some())
                            .map(|message| {
                                let retry = message.id.clone();
                                let remove = retry.clone();
                                let retry_selector = format!("mono-queue-retry-{}", message.id);
                                let discard_selector = format!("mono-queue-discard-{}", message.id);
                                div()
                                    .id(SharedString::from(format!("mono-queued-{}", message.id)))
                                    .debug_selector(|| "mono-internal-queue".into())
                                    .mb_1()
                                    .flex()
                                    .justify_end()
                                    .child(
                                        div()
                                            .max_w(px(440.))
                                            .px_3()
                                            .py_2()
                                            .rounded_xl()
                                            .border_1()
                                            .border_color(content(0.15))
                                            .bg(content(0.04))
                                            .text_size(px(13.))
                                            .text_color(content(0.6))
                                            // Title and buttons share the first row, so no
                                            // length of error can push the buttons away.
                                            .child(
                                                div()
                                                    .debug_selector(|| {
                                                        "mono-internal-queue-header".into()
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div().flex_1().min_w_0().truncate().child(
                                                            if message.internal {
                                                                SharedString::from(
                                                                    "Completion update",
                                                                )
                                                            } else {
                                                                message.text.clone().into()
                                                            },
                                                        ),
                                                    )
                                                    .when(message.error.is_some(), |d| {
                                                        d.child(
                                                            div()
                                                                .flex_none()
                                                                .flex()
                                                                .gap_2()
                                                                .child(
                                                                    icon_button(
                                                                        "mono-queue-retry",
                                                                        "Retry queued message",
                                                                        "refresh-cw",
                                                                    )
                                                                    .debug_selector(move || {
                                                                        retry_selector.clone()
                                                                    })
                                                                    .on_click(cx.listener(
                                                                        move |_, _, _, cx| {
                                                                            cx.emit(QueueChanged {
                                                                                id: retry.clone(),
                                                                                remove: false,
                                                                            })
                                                                        },
                                                                    )),
                                                                )
                                                                .child(
                                                                    icon_button(
                                                                        "mono-queue-discard",
                                                                        "Discard queued message",
                                                                        "close",
                                                                    )
                                                                    .debug_selector(move || {
                                                                        discard_selector.clone()
                                                                    })
                                                                    .on_click(cx.listener(
                                                                        move |_, _, _, cx| {
                                                                            cx.emit(QueueChanged {
                                                                                id: remove.clone(),
                                                                                remove: true,
                                                                            })
                                                                        },
                                                                    )),
                                                                ),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .debug_selector(|| {
                                                        "mono-internal-queue-error".into()
                                                    })
                                                    .text_size(px(11.))
                                                    .line_height(px(16.))
                                                    .max_h(px(48.))
                                                    .overflow_hidden()
                                                    .text_color(content(0.4))
                                                    .child(
                                                        message
                                                            .error
                                                            .as_deref()
                                                            .map(short_error)
                                                            .unwrap_or_else(|| "Pending".into()),
                                                    ),
                                            ),
                                    )
                            }),
                    )
                    .children(self.usage_notice(true, cx))
                    .children(self.auth_notice(cx))
                    .child(self.approval_shelf(window, cx))
                    .child({
                        let composer = div()
                            .child(self.mono_composer_box(window, cx))
                            .child(self.mono_composer_tools(cx))
                            .into_any_element();
                        let focus = self.composer.input().focus_handle(cx);
                        let (overlay, card) = self.turn.overlay_front();
                        overlay.wrap(composer, card, &focus, window, cx)
                    }),
            )
            .into_any_element()
    }

    /// Selects a catalog model, as discovery would.
    #[cfg(test)]
    pub(crate) fn use_catalog_model(&mut self, model: monocode_core::catalog::Model) {
        self.composer.set_model(Some(model.id.clone()));
        self.accounts.set_catalog_for_test(vec![model]);
    }
    /// Whether the model list and a composer menu are open.
    #[cfg(test)]
    pub(crate) fn mono_menus_open(&self) -> (bool, bool) {
        (self.mono.models.is_some(), self.composer.menu_open())
    }
    /// Its trigger opens the model list.
    pub(super) fn toggle_mono_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mono.models.is_some() {
            self.close_mono_models(window, cx);
            return;
        }
        self.composer.close_menu();
        self.composer
            .completion()
            .update(cx, |completion, cx| completion.dismiss(cx));
        self.git.close_picker();
        let provider = Kind::from_id(&self.summary.provider);
        let list = cx.new(|cx| {
            let hidden = crate::settings::Preferences::hidden_for_cwd_in(&self.summary.cwd, cx);
            ModelList::new_for(
                provider,
                self.composer.model_cloned(),
                &self.summary.cwd,
                self.settings.account.clone(),
                cx,
            )
            .hide_providers(hidden)
            .allow_provider_switch(true)
        });
        let events = vec![cx.subscribe_in(
            &list,
            window,
            |this, _, picked: &ModelPicked, window, cx| {
                if this.apply_model_pick(picked, cx) {
                    this.close_mono_models(window, cx);
                }
            },
        )];
        window.focus(&list.read(cx).search_focus(cx), cx);
        self.mono.models = Some((list, events));
        cx.notify();
    }
    pub(super) fn model_list_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (list, _) = self.mono.models.as_ref()?;
        let this = cx.entity().downgrade();
        Some(
            popover(
                "composer-models",
                Anchor::Slot(self.composer.model_anchor().clone()),
            )
            .side(Side::Top)
            .align(Align::End)
            .width(310.)
            .height(442.)
            .on_dismiss(move |window, cx| {
                let _ = this.update(cx, |this, cx| this.close_mono_models(window, cx));
            })
            .child(list.clone())
            .into_any_element(),
        )
    }
    fn close_mono_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mono.models = None;
        window.focus(&self.composer.input().focus_handle(cx), cx);
        cx.notify();
    }
    /// The setting pills' select menus: effort (with fast and service tier
    /// grouped under it), then each provider control.
    pub(super) fn mono_setting_menu(
        &self,
        ix: usize,
    ) -> (&'static str, Vec<MenuItem>, f32, MenuStyle) {
        let Some(model) = self.model_info() else {
            return ("Model setting", Vec::new(), 210., MenuStyle::Explorer);
        };
        let mut items = Vec::new();
        if ix == 0 {
            let group = |items: &mut Vec<MenuItem>, label: &str, rows: Vec<MenuAction>| {
                if !items.is_empty() {
                    items.push(MenuItem::Separator);
                }
                items.push(MenuItem::Header(label.to_owned().into()));
                items.extend(rows.into_iter().map(MenuItem::from));
            };
            if !model.efforts.is_empty() {
                group(&mut items, self.effort_setting_label(), self.effort_items());
            }
            if model.fast {
                group(
                    &mut items,
                    "Fast",
                    vec![
                        MenuAction::new("fast:on", "On").checked(self.settings.fast),
                        MenuAction::new("fast:off", "Off").checked(!self.settings.fast),
                    ],
                );
            }
            if !model.tiers.is_empty() {
                let mut tiers = vec![
                    MenuAction::new("tier:", "Standard").checked(self.selected_tier().is_none()),
                ];
                tiers.extend(model.tiers.iter().map(|(id, name)| {
                    MenuAction::new(format!("tier:{id}"), name.clone())
                        .checked(self.selected_tier() == Some(id.as_str()))
                }));
                group(&mut items, "Service Tier", tiers);
            }
            if items
                .iter()
                .filter(|i| matches!(i, MenuItem::Header(_)))
                .count()
                == 1
            {
                items.retain(|i| !matches!(i, MenuItem::Header(_)));
            }
            return ("Effort", items, 210., MenuStyle::Explorer);
        }
        if let Some(control) = model.controls.get(ix - 1) {
            let selected = self
                .settings
                .model_settings
                .get(&control.id)
                .unwrap_or(&control.current);
            items.extend(control.choices.iter().map(|(value, name)| {
                let key = serde_json::to_string(&(control.id.clone(), value.clone())).unwrap();
                MenuItem::from(
                    MenuAction::new(format!("model-setting:{key}"), name.clone())
                        .checked(selected == value),
                )
            }));
        }
        ("Model setting", items, 210., MenuStyle::Explorer)
    }
    /// The session composer's box: the field, then a toolbar with the model
    /// picker, its settings, access and send.
    fn mono_composer_box(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let radius = COMPOSER_RADIUS;
        let has_value = self.composer.input().read(cx).has_message_text()
            || !self.composer.attachments().is_empty();
        let pills = self.model_and_access_pills("mono-model", "mono-access", cx);
        div()
            .id("mono-composer")
            .debug_selector(|| "mono-composer".into())
            .relative()
            .rounded(px(radius))
            .border_1()
            .border_color(composer_border(
                self.composer.input().focus_handle(cx).is_focused(window),
            ))
            .shadow(composer_shadow())
            .when(self.composer.file_drag(), |d| {
                d.border_color(accent_color().opacity(0.6))
            })
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                // Keep a focus-tracking ancestor from taking focus back.
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.composer.input().focus_handle(cx), cx);
                    window.prevent_default();
                }),
            )
            .child(self.composer.anchor().probe())
            .child(composer_surface(radius))
            .children(self.attachment_chips(cx))
            .child(
                div()
                    .px_3()
                    .pt(px(10.))
                    .pb(px(14.))
                    .child(self.composer.input().clone()),
            )
            .child(
                div()
                    .debug_selector(|| "mono-composer-toolbar".into())
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pb(px(10.))
                    .child(pills)
                    .child(
                        div()
                            .debug_selector(|| "mono-send".into())
                            .flex_shrink_0()
                            .child(self.action(has_value, window, cx)),
                    ),
            )
            .children(self.attachment_drop_overlay(12.))
            .into_any_element()
    }
    pub(super) fn model_controls(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let text_control = |id: SharedString, open: bool| {
            div()
                .id(id)
                .role(Role::Button)
                .flex_shrink_0()
                .h(px(26.))
                .min_w_0()
                .px(px(10.))
                .gap_1p5()
                .rounded_full()
                .flex()
                .items_center()
                .text_size(px(12.))
                .text_color(content(if open { 1. } else { 0.55 }))
                .when(open, |d| d.bg(content(0.08)))
                .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        };
        let model = self.model_info().cloned();
        let mut pills: Vec<AnyElement> = Vec::new();
        if let Some(model) = &model {
            let anchors = 1 + model.controls.len();
            if self.mono.setting_anchors.len() < anchors {
                self.mono
                    .setting_anchors
                    .resize_with(anchors, AnchorSlot::default);
            }
            let grouped = !model.efforts.is_empty() || !model.tiers.is_empty();
            if grouped {
                let open = self.menu_is(ComposerMenu::Setting(0));
                let (glyph, label, value) = if model.efforts.is_empty() {
                    (
                        "zap",
                        "Service Tier",
                        self.selected_tier()
                            .and_then(|id| model.tiers.iter().find(|(t, _)| t == id))
                            .map_or("Standard".into(), |(_, name)| name.clone()),
                    )
                } else {
                    (
                        "gauge",
                        self.effort_setting_label(),
                        self.effort_label().to_string(),
                    )
                };
                pills.push(
                    text_control("mono-effort".into(), open)
                        .max_w(px(112.))
                        .aria_label(format!("{label}: {value}"))
                        .aria_expanded(open)
                        .child(self.mono.setting_anchors[0].probe())
                        .child(icon(glyph, 14.).text_color(content(if open { 1. } else { 0.55 })))
                        .child(div().min_w_0().truncate().child(value))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_menu(ComposerMenu::Setting(0), window, cx)
                        }))
                        .into_any_element(),
                );
            }
            if model.fast && !grouped {
                let on = self.settings.fast;
                pills.push(
                    text_control("mono-fast".into(), false)
                        .aria_label(format!("Fast mode: {}", if on { "On" } else { "Off" }))
                        .child(div().when(!on, |d| d.opacity(0.5)).child("Fast"))
                        .on_click(cx.listener(|this, _, _, cx| this.menu_choice("fast", cx)))
                        .into_any_element(),
                );
            }
            if model.thinking {
                let on = self.settings.thinking.unwrap_or(false);
                pills.push(
                    text_control("mono-thinking".into(), false)
                        .aria_label(format!("Thinking: {}", if on { "On" } else { "Off" }))
                        .child(div().when(!on, |d| d.opacity(0.5)).child("Thinking"))
                        .on_click(cx.listener(|this, _, _, cx| this.menu_choice("thinking", cx)))
                        .into_any_element(),
                );
            }
            for (ix, control) in model.controls.iter().enumerate() {
                if self.hides_control(&control.id) {
                    continue;
                }
                let kind = ComposerMenu::Setting(ix + 1);
                let toggle = model_control_toggle(control);
                let open = !toggle && self.menu_is(kind);
                let selected = self
                    .settings
                    .model_settings
                    .get(&control.id)
                    .unwrap_or(&control.current);
                let value = control
                    .choices
                    .iter()
                    .find(|(value, _)| value == selected)
                    .map_or(selected.clone(), |(_, name)| name.clone());
                let toggle_id = format!("model-toggle:{}", control.id);
                let on = selected == "true";
                let title = if toggle {
                    format!("{}: {}", control.name, if on { "On" } else { "Off" })
                } else {
                    format!("{}: {value}", control.name)
                };
                pills.push(
                    text_control(format!("mono-control-{ix}").into(), open)
                        .max_w(px(112.))
                        .aria_label(title)
                        .when(!toggle, |d| {
                            d.aria_expanded(open)
                                .child(self.mono.setting_anchors[ix + 1].probe())
                        })
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .when(toggle && !on, |d| d.opacity(0.5))
                                .child(if toggle { control.name.clone() } else { value }),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if toggle {
                                this.menu_choice(&toggle_id, cx);
                            } else {
                                this.toggle_menu(kind, window, cx);
                            }
                        }))
                        .into_any_element(),
                );
            }
        }
        pills
    }
    /// Under the box: attach and emoji on the left, the context meter on the
    /// right.
    fn mono_composer_tools(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tool = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .group(id)
                .flex_shrink_0()
                .size(px(26.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(content(0.08)))
        };
        div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(2.))
            .pt_1()
            .pl_1()
            // The box's 1px border plus its toolbar's 8px: the meter sits
            // straight under send.
            .pr(px(9.))
            .child(
                tool("mono-attach", "Attach files")
                    .debug_selector(|| "mono-attach".into())
                    .child(
                        icon("mono-attach", 17.)
                            .text_color(content(0.55))
                            .group_hover("mono-attach", |s| s.text_color(content(1.))),
                    )
                    .on_click(
                        cx.listener(|this, _, window, cx| this.choose_attachments(window, cx)),
                    ),
            )
            .child(
                tool("mono-emoji", "Add emoji")
                    .when(self.mono.emoji, |d| d.bg(content(0.08)))
                    .child(
                        icon("smile", 13.)
                            .text_color(content(if self.mono.emoji { 1. } else { 0.55 }))
                            .group_hover("mono-emoji", |s| s.text_color(content(1.))),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        if cfg!(target_os = "macos") {
                            window.focus(&this.composer.input().focus_handle(cx), cx);
                            window.show_character_palette();
                            return;
                        }
                        this.mono.emoji = !this.mono.emoji;
                        cx.notify();
                    })),
            )
            .when(self.mono.emoji, |d| {
                d.child(
                    div().flex().gap_1().children(
                        ["👍", "❤️", "🙂", "🎉", "👀", "✨", "🙏", "🚀"]
                            .into_iter()
                            .enumerate()
                            .map(|(ix, emoji)| {
                                div()
                                    .id(("mono-emoji", ix))
                                    .text_size(px(18.))
                                    .rounded_md()
                                    .hover(|s| s.bg(content(0.1)))
                                    .child(emoji)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.composer.input().update(cx, |i, cx| {
                                            i.replace_text_in_range(None, emoji, window, cx)
                                        });
                                        this.mono.emoji = false;
                                        cx.notify();
                                    }))
                            }),
                    ),
                )
            })
            .child(
                div()
                    .ml_auto()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        // A Mono is one long conversation; this is how full its
                        // current thread is. It rotates threads itself.
                        self.context_meter("mono-context-meter", "mono-context-tooltip", cx)
                            .debug_selector(|| "mono-context-meter".into())
                            .flex_shrink_0()
                            .size(px(26.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(content(0.08))),
                    ),
            )
            .into_any_element()
    }
}

/// Where a model option sits in the Mono menu. The generic reasoning entry
/// goes with the provider's own effort control when that is a reasoning-effort
/// key.
fn model_option_rank(key: &str, effort_key: &str) -> u8 {
    let reasoning_effort = |key| matches!(key, "reasoningEffort" | "reasoning_effort");
    match key {
        "fast" => 0,
        "lead" => 1,
        "effort" => 2,
        "sidekick" => 3,
        "reasoning" if reasoning_effort(effort_key) => 5,
        "reasoning" => 4,
        key if reasoning_effort(key) => 5,
        "service-tier" | "serviceTier" => 6,
        "thinking" => 7,
        "variant" => 8,
        "agent" => 9,
        "context" => 10,
        _ => 99,
    }
}

#[cfg(test)]
mod tests {
    use super::{Conversation, model_option_rank};
    use crate::store::{Database, locked};
    use gpui::{TestAppContext, prelude::*};
    use monocode_core::{
        provider::Kind,
        store::Store,
        transcript::{Role as RowRole, Transcript},
    };
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn the_reasoning_entry_sorts_with_the_providers_own_effort_control() {
        let mut keys = ["thinking", "reasoningEffort", "reasoning", "effort", "fast"];
        keys.sort_by_key(|key| model_option_rank(key, Kind::Claude.facts().effort_key));
        assert_eq!(
            keys,
            ["fast", "effort", "reasoning", "reasoningEffort", "thinking"]
        );
        assert_eq!(
            model_option_rank("reasoning", Kind::Codex.facts().effort_key),
            5
        );
        assert_eq!(
            model_option_rank("reasoning", Kind::Claude.facts().effort_key),
            4
        );
        assert_eq!(
            model_option_rank("reasoning_effort", Kind::Cursor.facts().effort_key),
            5
        );
        assert_eq!(
            model_option_rank("other", Kind::Codex.facts().effort_key),
            99
        );
    }

    #[gpui::test]
    fn a_mono_message_waits_while_the_chat_stops_switches_account_or_hits_a_limit(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/missing/mono-dispatch").unwrap();
        summary.provider = "fixture".into();
        let chat = cx.new(|cx| {
            let mut chat = Conversation::new(summary, Database::new(store), cx);
            chat.turn.set_loaded(true);
            chat
        });
        cx.run_until_parked();
        let message = monocode_core::mono::Message {
            id: "mono-message".into(),
            text: "Hello".into(),
            sent_at: None,
            internal: false,
            error: None,
            attachments: Vec::new(),
        };
        chat.update(cx, |chat, cx| {
            chat.turn.set_stopping(true);
            assert!(!chat.mono_dispatch(&message, cx));
            chat.turn.set_stopping(false);
            chat.accounts.set_switching_for_test(true);
            assert!(!chat.mono_dispatch(&message, cx));
            chat.accounts.set_switching_for_test(false);
            chat.settings.usage_limit = Some(Default::default());
            assert!(!chat.mono_dispatch(&message, cx));
            chat.settings.usage_limit = None;
            assert!(!chat.turn.busy());
            assert!(chat.mono_dispatch(&message, cx));
            assert!(chat.turn.busy());
        });
    }

    #[gpui::test]
    fn long_reports_preserve_card_and_follow_up_positions(cx: &mut TestAppContext) {
        for report in [
            "x".repeat(monocode_core::transcript::ROW_BYTES + 1),
            "A finding\n".repeat(26),
            "**Habit report**\n\n🙂 café 漢字\n\n".repeat(100),
        ] {
            let store = Store::open(Path::new(":memory:")).unwrap();
            let session = store.create("codex", "/project").unwrap();
            let mut history = Transcript::default();
            history.begin(RowRole::User);
            history.append("Earlier question");
            history.begin(RowRole::Assistant);
            history.append("Earlier reply");
            store.write_rows(session.id, 0, &history.rows).unwrap();
            let chat = cx.new(|cx| Conversation::new(session, Database::new(store), cx));
            let rows = chat.update(cx, |chat, cx| {
                chat.turn.set_loaded(true);
                chat.transcript
                    .update(cx, |view, cx| view.patch(0, history.rows.clone(), cx));
                chat.mono_post(RowRole::Assistant, report.clone(), cx)
                    .unwrap();
                let card_index = chat.mono_rows(cx).len();
                let mut card = json!({
                    "id":"report-card", "type":"document", "documentId":"report-document",
                    "title":"Bug triage", "summary":"Detailed findings 🙂. ".repeat(200),
                });
                chat.mono_post(RowRole::MonoCard, card.to_string(), cx)
                    .unwrap();
                card["title"] = json!("Updated bug triage");
                chat.mono_patch_card(card_index, "report-card", card.clone(), cx)
                    .unwrap();
                chat.mono_post(RowRole::Assistant, "Another report".into(), cx)
                    .unwrap();

                let rows = chat.mono_rows(cx).to_vec();
                assert_eq!(&rows[..history.rows.len()], history.rows.as_slice());
                assert_eq!(rows[history.rows.len()].role, RowRole::MonoSystem);
                assert_eq!(
                    rows[history.rows.len()..card_index]
                        .iter()
                        .filter(|row| row.role == RowRole::Assistant)
                        .map(|row| row.text.as_str())
                        .collect::<String>(),
                    report,
                );
                assert!(
                    rows.iter()
                        .filter(|row| row.role == RowRole::Assistant)
                        .all(|row| {
                            row.text.len() <= monocode_core::transcript::ROW_BYTES
                                && row.text.matches('\n').count() <= 12
                        })
                );
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.role == RowRole::MonoCard)
                        .count(),
                    1
                );
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&rows[card_index].text).unwrap(),
                    card,
                );
                assert_eq!(rows.last().unwrap().text, "Another report");
                (card_index, card, rows)
            });
            cx.run_until_parked();
            chat.read_with(cx, |chat, _| {
                let (card_index, card, rows) = &rows;
                let mut reloaded = locked(&chat.store)
                    .unwrap()
                    .load(chat.summary.id)
                    .unwrap()
                    .rows;
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&reloaded[*card_index].text).unwrap(),
                    *card,
                );
                // Restoring the card id can change JSON object field order.
                reloaded[*card_index].text = rows[*card_index].text.clone();
                assert_eq!(
                    reloaded, *rows,
                    "reloading keeps the displayed rows and their message boundaries",
                );
            });
        }
    }

    #[gpui::test]
    fn ui_mutations_queue_off_the_store_mutex(cx: &mut TestAppContext) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("conv-nonblocking");
        let store = Store::open(&dir.join("native.db")).unwrap();
        let session = store.create("claude", "/work/app").unwrap();
        let id = session.id;
        let db = Database::new(store);
        let chat = cx.new(|cx| Conversation::new(session, db.clone(), cx));

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let db = db.clone();
            move || {
                let _guard = db.lock().unwrap();
                held_tx.send(()).unwrap();
                let _ = done_rx.recv();
            }
        });
        held_rx.recv().unwrap();

        crate::store::forbid_store_locks(|| {
            chat.update(cx, |chat, cx| {
                chat.turn.set_loaded(true);
                chat.mono_post(RowRole::Assistant, "Queued status".into(), cx)
                    .unwrap();
                assert!(chat.apply_model_pick(&crate::pickers::ModelPicked(Kind::Codex, None), cx));
                assert!(!chat.submit_edited(cx));
            });
        });

        let _ = done_tx.send(());
        holder.join().unwrap();
        cx.run_until_parked();

        let loaded = db.read(|s| Ok((s.session(id)?, s.load(id)?))).unwrap();
        assert_eq!(loaded.0.unwrap().provider, "codex");
        assert_eq!(loaded.1.rows.last().unwrap().text, "Queued status");
    }

    #[gpui::test]
    fn mono_dispatch_leaves_outbox_untouched_while_shutting_down(cx: &mut TestAppContext) {
        if !crate::runtime::runs_alone(
            "conversation::mono::tests::mono_dispatch_leaves_outbox_untouched_while_shutting_down",
        ) {
            return;
        }
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/tmp").unwrap();
        let db = Database::new(store);
        let chat = cx.new(|cx| {
            let mut view = Conversation::new(session, db, cx);
            view.turn.set_loaded(true);
            view
        });
        monocode_core::process::shutdown_all();
        let message = monocode_core::mono::Message {
            id: "outbox-1".into(),
            text: "Stay queued".into(),
            sent_at: None,
            attachments: Vec::new(),
            internal: false,
            error: None,
        };
        chat.update(cx, |chat, cx| {
            assert!(!chat.mono_dispatch(&message, cx));
            assert!(!chat.turn.busy());
        });
    }

    /// A Mono message follows the composer's rules: nothing is written over an
    /// open approval, and an Antigravity session that is still working takes
    /// it only once the agent yields.
    #[gpui::test]
    fn mono_dispatch_waits_for_approvals_and_for_a_working_antigravity_to_yield(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let session = store.create("antigravity", "/tmp").unwrap();
        let db = Database::new(store);
        let (controls, received) = std::sync::mpsc::channel();
        let chat = cx.new(|cx| {
            let mut view = Conversation::new(session, db, cx);
            view.turn.set_loaded(true);
            view.turn.set_busy(true);
            view.turn.set_controls(controls);
            view.follow_ups.set_ready(true);
            view
        });
        let message = monocode_core::mono::Message {
            id: "outbox-1".into(),
            text: "Status?".into(),
            sent_at: None,
            attachments: Vec::new(),
            internal: false,
            error: None,
        };
        chat.update(cx, |chat, cx| {
            assert!(!chat.mono_dispatch(&message, cx));
            assert!(!chat.steers_follow_up(false, cx));
            chat.set_provider_yielded(true, cx);
            assert!(chat.steers_follow_up(false, cx) && !chat.delivery_blocked(cx));
            chat.push_approval_for_test(
                monocode_core::agent::Approval {
                    instance: monocode_core::agent::next_approval_instance(),
                    id: "approve-1".into(),
                    title: "Run tests".into(),
                    detail: "cargo test".into(),
                    can_remember: false,
                    remember_scope: None,
                },
                cx,
            );
            assert!(chat.delivery_blocked(cx));
            assert!(!chat.mono_dispatch(&message, cx));
        });
        assert!(received.try_recv().is_err());
    }
}
