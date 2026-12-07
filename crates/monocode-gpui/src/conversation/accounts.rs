use super::{ComposerMenu, Conversation, Launch, SessionChanged};
use crate::{
    store::locked,
    theme::content,
    ui::{icon, provider_icon},
};
use gpui::{AnyElement, App, Context, EventEmitter, Role, Subscription, div, prelude::*, px};
use monocode_core::{
    accounts::Profile,
    agent::Settings,
    catalog::Model,
    provider::Kind,
    transcript::Role as RowRole,
    usage::{self, Limit},
};
use std::{path::Path, sync::Arc};
pub(crate) struct UsageResumed;
impl EventEmitter<UsageResumed> for Conversation {}

/// A handoff brief read once from the rows it was armed with, by whichever
/// thread asks first. It shares the transcript's rows rather than copying
/// them; `window` is where the saved window of rows starts.
#[derive(Clone)]
pub(super) struct HandoffBrief(
    Arc<(
        Arc<Vec<monocode_core::transcript::Row>>,
        usize,
        std::sync::OnceLock<String>,
    )>,
);
impl HandoffBrief {
    pub(super) fn new(rows: Arc<Vec<monocode_core::transcript::Row>>, window: usize) -> Self {
        Self(Arc::new((rows, window, std::sync::OnceLock::new())))
    }
    pub(super) fn text(&self) -> &str {
        let (rows, window, text) = &*self.0;
        text.get_or_init(|| monocode_core::response::handoff(&rows[*window..]))
    }
    pub(super) fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Default)]
pub(super) struct State {
    catalog: Vec<Model>,
    catalog_epoch: u64,
    switching: bool,
    _usage: Option<Subscription>,
    _tick: Option<Subscription>,
    _limited_watch: Option<crate::accounts::LimitedWatch>,
    last_usage_reset_label: Option<String>,
    pending_usage_resume_cancel: bool,
    /// The armed handoff's brief, while it is still being read.
    handoff_brief: Option<HandoffBrief>,
}
impl State {
    pub(super) fn new(usage: Option<Subscription>, tick: Option<Subscription>) -> Self {
        Self {
            _usage: usage,
            _tick: tick,
            ..Default::default()
        }
    }
    pub(super) fn is_switching(&self) -> bool {
        self.switching
    }
    pub(super) fn catalog(&self) -> &[Model] {
        &self.catalog
    }
    pub(super) fn bump_catalog_epoch(&mut self) -> u64 {
        self.catalog_epoch += 1;
        self.catalog_epoch
    }
    pub(super) fn apply_catalog(&mut self, epoch: u64, models: Vec<Model>) -> bool {
        if self.catalog_epoch == epoch {
            self.catalog = models;
            true
        } else {
            false
        }
    }
    pub(super) fn default_model_id(&self) -> Option<String> {
        self.catalog
            .iter()
            .find(|m| m.default)
            .or_else(|| self.catalog.first())
            .map(|m| m.id.clone())
    }
    pub(super) fn find_model(&self, kind: Kind, id: Option<&str>) -> Option<&Model> {
        monocode_core::catalog::find_model(&self.catalog, kind, id)
    }
    pub(super) fn clear_catalog(&mut self) {
        self.catalog.clear();
    }
    pub(super) fn take_handoff_brief(&mut self) -> Option<HandoffBrief> {
        self.handoff_brief.take()
    }
    pub(super) fn arm_handoff_brief(&mut self, brief: HandoffBrief) {
        self.handoff_brief = Some(brief);
    }
    pub(super) fn finish_handoff_brief(&mut self, brief: &HandoffBrief) -> bool {
        if self
            .handoff_brief
            .as_ref()
            .is_some_and(|pending| pending.is(brief))
        {
            self.handoff_brief = None;
            true
        } else {
            false
        }
    }
    pub(super) fn clear_handoff_brief(&mut self) {
        self.handoff_brief = None;
    }
    #[cfg(test)]
    pub(super) fn set_switching_for_test(&mut self, switching: bool) {
        self.switching = switching;
    }
    #[cfg(test)]
    pub(super) fn set_catalog_for_test(&mut self, catalog: Vec<Model>) {
        self.catalog = catalog;
    }
    #[cfg(test)]
    pub(super) fn push_catalog_for_test(&mut self, model: Model) {
        self.catalog.push(model);
    }
    #[cfg(test)]
    pub(super) fn has_handoff_brief_for_test(&self) -> bool {
        self.handoff_brief.is_some()
    }
}
impl Conversation {
    /// Update notifications refresh the account-specific picker after a CLI update.
    pub(crate) fn refresh_models_after_harness_update(&mut self, cx: &mut Context<Self>) {
        monocode_core::catalog::invalidate(
            Kind::from_id(&self.summary.provider),
            &self.settings.account,
        );
        self.refresh_catalog(cx);
        cx.notify();
    }

    pub(super) fn auth_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let kind = Kind::from_id(&self.summary.provider);
        let action = monocode_core::accounts::AuthAction::SignIn;
        if self.turn.busy() || monocode_core::accounts::login_arguments(kind, action).is_none() {
            return None;
        }
        if !is_auth_error_status(self.turn.status()) {
            return None;
        }
        let id = self.settings.account.id.clone();
        Some(
            div()
                .mx_2()
                .mb_2()
                .p_3()
                .rounded_lg()
                .bg(content(0.04))
                .flex()
                .items_center()
                .gap_2()
                .child(provider_icon(kind.id(), 20.))
                .child(
                    div()
                        .flex_1()
                        .child(format!("Sign in to {} to continue", kind.label())),
                )
                .child(
                    crate::ui::secondary_button("conversation-sign-in", "Sign in", true, false)
                        .child("Sign in")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if let Some(center) = crate::accounts::ui(cx) {
                                center.update(cx, |center, cx| {
                                    center.begin_auth(kind, &id, None, cx)
                                });
                            }
                        })),
                )
                .into_any_element(),
        )
    }
    pub(crate) fn attach_account(&mut self, cx: &App) {
        if self.is_remote() {
            self.settings.account = Default::default();
            return;
        }
        if let Some(center) = crate::accounts::get(cx) {
            center.read(cx).attach_root(&mut self.settings.account);
        } else {
            self.settings.account.attach_root(None);
        }
    }
    pub(super) fn set_settings(&mut self, mut settings: Settings, cx: &mut App) {
        if self.accounts.pending_usage_resume_cancel
            && let Some(limit) = &mut settings.usage_limit
        {
            limit.resume_at_reset = false;
        }
        self.settings = settings;
        self.sync_usage_watch(cx);
    }
    pub(crate) fn sync_usage_watch(&mut self, cx: &mut App) {
        if let Some(center) = crate::accounts::get(cx) {
            let limit = self.settings.usage_limit.clone();
            center.update(cx, |center, cx| {
                center.sync_limited_watch(&mut self.accounts._limited_watch, limit.as_ref(), cx)
            });
        } else if self.settings.usage_limit.is_none() {
            self.accounts._limited_watch = None;
        }
        let now = monocode_core::time::now_ms() as i64;
        self.accounts.last_usage_reset_label = self
            .settings
            .usage_limit
            .as_ref()
            .map(|l| usage_label_key(l, now));
    }
    pub(crate) fn account_model(&self) -> Option<&str> {
        self.composer.active_model()
    }
    pub(crate) fn set_blank_account(&mut self, profile: Profile, cx: &mut Context<Self>) {
        if self.turn.busy() || self.summary.has_messages {
            return;
        }
        self.settings.account = profile;
        self.accounts.catalog.clear();
        self.composer.set_resolved_model(None);
        self.refresh_catalog(cx);
        self.save_settings(cx);
        cx.emit(SessionChanged::Summary);
        cx.notify();
    }
    pub(super) fn detect_usage_limit(&mut self, cx: &mut Context<Self>) {
        if let Some(limit) = self
            .settings
            .usage_limit
            .clone()
            .or_else(|| Limit::from_error(self.turn.status()))
        {
            if let Some(pending) = &mut self.settings.pending_provider_switch {
                pending.skip_outgoing_recap = true;
            }
            self.accounts.pending_usage_resume_cancel = false;
            self.settings.usage_limit = Some(limit);
            self.save_settings(cx);
            self.follow_ups.pause();
            self.save_follow_ups(cx);
            let kind = Kind::from_id(&self.summary.provider);
            if let Some(center) = crate::accounts::get(cx) {
                let key = crate::accounts::Key::new(
                    kind,
                    self.settings.account.clone(),
                    self.account_model(),
                );
                center.update(cx, |center, cx| center.refresh(key, true, cx));
            }
            cx.emit(SessionChanged::Summary);
            self.tick_usage(cx);
        }
    }
    /// Account recovery also works for saved conversations from before native
    /// limit metadata was recorded, and after dismissing the banner. Inspect
    /// only the final error/notice: an older limit must not affect a later turn.
    pub(crate) fn account_recovery_limit(&self, cx: &App) -> Option<Limit> {
        self.settings
            .usage_limit
            .clone()
            .or_else(|| Limit::from_error(self.turn.status()))
            .or_else(|| {
                let rows = self.transcript.read(cx).source_rows();
                let last = rows.last()?;
                if !matches!(last.role, RowRole::Error | RowRole::System) {
                    return None;
                }
                let start = rows.iter().rposition(|row| row.first).unwrap_or(0);
                let text: String = rows[start..].iter().map(|row| row.text.as_str()).collect();
                Limit::from_error(&text)
            })
    }
    pub(crate) fn cancel_usage_resume(&mut self, cx: &mut Context<Self>) {
        let Some(limit) = &mut self.settings.usage_limit else {
            return;
        };
        if !limit.resume_at_reset {
            return;
        }
        limit.resume_at_reset = false;
        if self.needs_history_restore() {
            // Apply before any deferred automatic retry waiting on this load.
            self.accounts.pending_usage_resume_cancel = true;
            self.sync_usage_watch(cx);
            self.defer_history_action(|this, cx| this.finish_cancelled_usage_resume(cx), cx);
        } else {
            self.accounts.pending_usage_resume_cancel = false;
            self.save_settings(cx);
        }
        cx.emit(SessionChanged::Summary);
        cx.notify();
    }
    fn finish_cancelled_usage_resume(&mut self, cx: &mut Context<Self>) {
        self.accounts.pending_usage_resume_cancel = false;
        if let Some(limit) = &mut self.settings.usage_limit {
            limit.resume_at_reset = false;
        }
        self.save_settings(cx);
        cx.emit(SessionChanged::Summary);
        cx.notify();
    }
    fn toggle_usage_resume(&mut self, cx: &mut Context<Self>) {
        let Some(limit) = &mut self.settings.usage_limit else {
            return;
        };
        if limit.resume_at_reset {
            self.cancel_usage_resume(cx);
        } else if limit
            .resets_at
            .is_some_and(|at| at > monocode_core::time::now_ms() as i64)
        {
            self.accounts.pending_usage_resume_cancel = false;
            limit.resume_at_reset = true;
            self.save_settings(cx);
            cx.emit(SessionChanged::Summary);
            cx.notify();
        } else {
            self.resume_usage(cx);
        }
    }
    pub(crate) fn tick_usage(&mut self, cx: &mut Context<Self>) {
        let Some(limit) = self.settings.usage_limit.clone() else {
            self.sync_usage_watch(cx);
            return;
        };
        if self.needs_history_restore() {
            if !self.turn.loading() {
                self.defer_history_action(|this, cx| this.tick_usage(cx), cx);
            }
            return;
        }
        if self.summary.archived {
            if limit.resume_at_reset {
                self.cancel_usage_resume(cx);
            }
            return;
        }
        let mut changed = false;
        if limit.resets_at.is_none() {
            let kind = Kind::from_id(&self.summary.provider);
            let key = crate::accounts::Key::new(
                kind,
                self.settings.account.clone(),
                self.account_model(),
            );
            if let Some(center) = crate::accounts::get(cx) {
                center.update(cx, |center, cx| center.refresh(key.clone(), false, cx));
            }
            let reset = crate::accounts::get(cx).and_then(|center| {
                center
                    .read(cx)
                    .cached(&key)
                    .and_then(|state| state.snapshot.as_ref())
                    .and_then(|s| s.exhausted_reset())
            });
            if let Some(at) = reset {
                self.settings.usage_limit.as_mut().unwrap().resets_at = Some(at);
                self.save_settings(cx);
                cx.emit(SessionChanged::Summary);
                changed = true;
            }
        }
        let now = monocode_core::time::now_ms() as i64;
        if self
            .settings
            .usage_limit
            .as_ref()
            .is_some_and(|l| l.resume_due(now, self.turn.busy()))
        {
            self.resume_usage(cx);
            return;
        }
        let label = self
            .settings
            .usage_limit
            .as_ref()
            .map(|l| usage_label_key(l, now));
        if changed || label != self.accounts.last_usage_reset_label {
            self.accounts.last_usage_reset_label = label;
            cx.notify();
        }
    }
    pub(crate) fn resume_usage(&mut self, cx: &mut Context<Self>) {
        if self.needs_history_restore() {
            self.defer_history_action(|this, cx| this.resume_usage(cx), cx);
            return;
        }
        if self.turn.busy()
            || self.turn.stopping()
            || self.accounts.switching
            || self.settings.usage_limit.take().is_none()
        {
            return;
        }
        self.sync_usage_watch(cx);
        self.turn.set_status("Ready");
        self.save_settings(cx);
        if self.mono.is_active() {
            cx.emit(UsageResumed);
            cx.emit(SessionChanged::Summary);
            cx.notify();
            return;
        }
        self.launch_prompt(
            "Continue from where you left off.".into(),
            Launch {
                mode: Some(None),
                own_attachments: true,
                skip_cache_compaction: true,
                ..Launch::default()
            },
            cx,
        );
        cx.emit(SessionChanged::Busy);
        cx.notify();
    }
    pub(super) fn recover_usage_after_model_change(&mut self, cx: &mut Context<Self>) {
        if self.turn.busy() || self.turn.stopping() || self.settings.usage_limit.take().is_none() {
            return;
        }
        self.sync_usage_watch(cx);
        self.turn.set_status("Ready");
        self.follow_ups.resume_and_clear_errors();
        self.save_settings(cx);
        self.save_follow_ups(cx);
        if self.mono.is_active() {
            cx.emit(UsageResumed);
        }
        cx.emit(SessionChanged::Summary);
        cx.notify();
    }
    /// Moves this conversation to another account in place. A limited
    /// session resumes on the new account; an idle one just waits for the
    /// next message there.
    pub(crate) fn switch_account(&mut self, profile: Profile, cx: &mut Context<Self>) {
        if self.editing_last_turn.pending() {
            return;
        }
        if self.needs_history_restore() {
            self.defer_history_action(move |this, cx| this.switch_account(profile, cx), cx);
            return;
        }
        if self.turn.busy()
            || self.turn.stopping()
            || self.accounts.switching
            || self.settings.account.id == profile.id
        {
            return;
        }
        let limit = self.account_recovery_limit(cx);
        let limited = limit.is_some();
        if limited {
            self.settings.usage_limit = limit;
            self.sync_usage_watch(cx);
        }
        self.attach_account(cx);
        let from = self.settings.account.clone();
        let thread = self.summary.provider_id.clone();
        let expected = thread.clone();
        let kind = Kind::from_id(&self.summary.provider);
        let can_transfer = !(kind == Kind::Codex && self.mono.is_active());
        let to = profile.clone();
        self.accounts.switching = true;
        let work = cx.background_executor().spawn(async move {
            thread
                .as_ref()
                .is_some_and(|id| can_transfer && from.transfer(&to, kind, id).is_ok())
        });
        let old = self.settings.account.id.clone();
        cx.spawn(async move |this, cx| {
            let carried = work.await;
            let _ = this.update(cx, |this, cx| {
                this.accounts.switching = false;
                if this.turn.busy()
                    || (limited && this.settings.usage_limit.is_none())
                    || this.settings.account.id != old
                    || this.summary.provider_id != expected
                    || crate::accounts::get(cx)
                        .is_some_and(|center| !center.read(cx).exists(kind, &profile.id))
                {
                    return;
                }
                if !carried {
                    if this.settings.pending_provider_switch.is_none() {
                        this.settings.pending_provider_switch = Some(this.provider_switch(limited));
                    }
                    this.summary.provider_id = None;
                    let store = this.store.clone();
                    let id = this.summary.id;
                    let expected = expected.clone();
                    cx.background_executor()
                        .spawn(async move {
                            let _ = locked(&store)
                                .and_then(|s| s.reset_provider_id_if(id, expected.as_deref()));
                        })
                        .detach();
                    this.arm_handoff(this.summary.provider.clone(), cx);
                } else if let Some(id) = &this.summary.provider_id {
                    monocode_core::provider::forget_session(
                        kind,
                        id,
                        &old,
                        Path::new(this.execution_cwd()),
                    );
                }
                this.settings.account = profile;
                this.accounts.catalog.clear();
                this.refresh_catalog(cx);
                this.save_settings(cx);
                if limited {
                    this.resume_usage(cx);
                } else {
                    cx.emit(SessionChanged::Summary);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
    pub(crate) fn account_unavailable(&mut self, cx: &mut Context<Self>) {
        self.stop_if_busy(cx);
        self.follow_ups.pause_and_clear_requested();
        self.save_follow_ups(cx);
        self.accounts.catalog_epoch += 1;
        self.accounts.catalog.clear();
        self.turn.set_status(
            "This provider account is no longer signed in. Choose another account to continue.",
        );
        cx.notify();
    }
    pub(crate) fn account_authenticated(&mut self, cx: &mut Context<Self>) {
        self.attach_account(cx);
        if !self.turn.busy() && is_auth_error_status(self.turn.status()) {
            self.turn.set_status("Ready");
        }
        self.refresh_catalog(cx);
        cx.notify();
    }
    pub(super) fn usage_notice(&self, mono: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let limit = self.settings.usage_limit.as_ref()?;
        let now = monocode_core::time::now_ms() as i64;
        let waiting = limit.waiting(now);
        let armed = limit.resume_at_reset;
        let switching = self.accounts.switching;
        let kind = Kind::from_id(&self.summary.provider);
        let description = crate::usage_limit::description(limit, now);
        let heading_label = if armed {
            crate::usage_limit::label(limit, now)
        } else {
            "Usage limit reached".into()
        };
        let mut controls = div()
            .flex()
            .min_w_0()
            .flex_wrap()
            .items_center()
            .gap(px(if mono { 12. } else { 8. }))
            .when(mono, |d| d.flex_wrap().gap_y(px(6.)))
            .when(mono, |d| {
                d.child(
                    usage_button(
                        "usage-model-picker",
                        "Choose another model",
                        false,
                        switching,
                        true,
                    )
                    .h(px(26.))
                    .gap(px(4.))
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(content(1.))
                    .bg(content(0.1))
                    .child("Choose another model")
                    .child(icon("chevron-down", 11.).text_color(content(0.5)))
                    .when(!switching, |d| {
                        d.on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_menu(ComposerMenu::Model, window, cx)
                        }))
                    }),
                )
            });
        if monocode_core::accounts::supports_profiles(kind)
            && crate::accounts::get(cx).is_some_and(|center| {
                center
                    .read(cx)
                    .accounts(kind)
                    .iter()
                    .any(|a| a.id != self.settings.account.id)
            })
        {
            controls = controls.child(
                usage_button(
                    "usage-account-picker",
                    "Choose another account",
                    false,
                    switching,
                    mono,
                )
                .relative()
                .gap(px(4.))
                .when(mono, |d| {
                    d.h(px(26.))
                        .text_size(px(11.))
                        .text_color(content(1.))
                        .bg(content(0.1))
                })
                .child(self.composer.account_anchor().probe())
                .child(if switching {
                    "Switching…"
                } else if mono {
                    "Choose another account"
                } else {
                    "Switch account"
                })
                .child(icon("chevron-down", 12.).text_color(content(0.5)))
                .when(!switching, |d| {
                    d.on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_menu(ComposerMenu::Account, window, cx)
                    }))
                }),
            );
        }
        let resume = if armed {
            "Cancel auto-resume"
        } else if waiting {
            "Resume at reset"
        } else {
            "Resume"
        };
        controls = controls.child(
            usage_button("resume-usage-limit", resume, armed, switching, false)
                .focusable()
                .tab_stop(true)
                .child(
                    gpui::svg()
                        .path(if armed {
                            "close"
                        } else if waiting {
                            "clock"
                        } else {
                            "play"
                        })
                        .size(px(14.))
                        .flex_shrink_0(),
                )
                .child(resume)
                .when(!switching, |d| {
                    d.on_click(cx.listener(|this, _, _, cx| this.toggle_usage_resume(cx)))
                        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                this.toggle_usage_resume(cx);
                                cx.stop_propagation();
                            }
                        }))
                }),
        );
        let heading = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.))
            .whitespace_nowrap()
            .child(
                icon(if armed { "clock" } else { "gauge" }, 14.)
                    .text_color(gpui::rgb(crate::ui::WARNING)),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(content(0.85))
                    .child(heading_label.clone()),
            );
        let notice = div()
            .id("usage-limit-notice")
            .debug_selector(|| "usage-limit-notice".into())
            .role(Role::Status)
            .aria_label(format!("{heading_label}. {description}"))
            .text_size(px(12.))
            .line_height(px(16.))
            .text_color(content(if mono { 0.6 } else { 0.55 }));
        Some(if mono {
            notice
                .mx(px(6.))
                .mb(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(crate::ui::tinted(crate::ui::WARNING, 0.2))
                .bg(crate::ui::tinted(crate::ui::WARNING, 0.06))
                .px(px(12.))
                .py(px(10.))
                .child(heading)
                .child(
                    div()
                        .pl(px(22.))
                        .child(
                            div()
                                .mt(px(4.))
                                .text_size(px(12.))
                                .line_height(px(19.5))
                                .text_color(content(0.6))
                                .child(description),
                        )
                        .child(controls.mt(px(8.))),
                )
                .into_any_element()
        } else {
            notice
                .px(px(8.))
                .child(
                    div()
                        .id("usage-limit-banner")
                        .debug_selector(|| "usage-limit-banner".into())
                        .min_h(px(32.))
                        .py(px(6.))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .rounded_t(px(10.))
                        .border_1()
                        .border_b_0()
                        .border_color(crate::ui::tinted(crate::ui::WARNING, 0.25))
                        .bg(crate::ui::tinted(crate::ui::WARNING, 0.1))
                        .px(px(8.))
                        .child(heading)
                        .child(div().min_w(px(180.)).flex_1().child(description))
                        .child(controls),
                )
                .into_any_element()
        })
    }
}

fn usage_button(
    id: &'static str,
    label: &'static str,
    primary: bool,
    disabled: bool,
    raised: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .group(id)
        .role(Role::Button)
        .aria_label(label)
        .h(px(24.))
        .px(px(6.))
        .rounded_md()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .text_size(px(12.))
        .line_height(px(16.))
        .whitespace_nowrap()
        .text_color(if primary {
            gpui::rgb(crate::ui::WARNING).into()
        } else {
            content(0.55)
        })
        .when(disabled, |d| d.opacity(0.45))
        .when(!disabled, |d| {
            d.cursor_pointer().hover(move |s| {
                s.bg(content(if raised { 0.15 } else { 0.1 }))
                    .text_color(content(1.))
            })
        })
}

fn usage_label_key(limit: &Limit, now: i64) -> String {
    format!(
        "{}|{}|{}",
        crate::usage_limit::label(limit, now),
        crate::usage_limit::description(limit, now),
        usage_reset_label(limit, now).unwrap_or_default(),
    )
}

/// Shared reset wording for desktop and its paired phone.
pub(super) fn usage_reset_label(limit: &Limit, now: i64) -> Option<String> {
    limit.resets_at.map(|at| {
        if at <= now {
            return "Limit has reset".to_owned();
        }
        let when = chrono::DateTime::from_timestamp_millis(at)
            .map(|d| {
                let local = d.with_timezone(&chrono::Local);
                let today = chrono::Local::now().date_naive() == local.date_naive();
                local
                    .format(if today {
                        "%-I:%M %p"
                    } else {
                        "%b %-d, %-I:%M %p"
                    })
                    .to_string()
            })
            .unwrap_or_default();
        format!(
            "Resets {when} · in {}",
            usage::Window {
                used_percent: 100.,
                minutes: 300,
                resets_at: Some(at)
            }
            .countdown(now)
        )
    })
}

fn is_auth_error_status(status: &str) -> bool {
    let status = status.to_ascii_lowercase();
    [
        "not signed in",
        "not authenticated",
        "authentication required",
        "please log in",
        "please login",
        "no longer signed in",
    ]
    .iter()
    .any(|s| status.contains(s))
}

#[cfg(test)]
mod tests {
    use super::{Conversation, UsageResumed};
    use crate::store::{Database, locked};
    use gpui::{prelude::*, px};
    use monocode_core::{provider::Kind, usage::Limit};
    use std::{path::Path, sync::Arc};

    fn model(id: &str, default: bool) -> monocode_core::catalog::Model {
        monocode_core::catalog::Model {
            id: id.into(),
            name: id.into(),
            alias_target: None,
            efforts: vec![],
            default_effort: None,
            fast: false,
            thinking: false,
            default,
            tiers: vec![],
            controls: vec![],
        }
    }

    #[gpui::test]
    fn the_model_catalog_comes_from_the_outside_services_and_only_when_they_exist(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store).unwrap().create("codex", "/tmp").unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        view.update(cx, |v, cx| v.refresh_catalog(cx));
        cx.run_until_parked();
        view.update(cx, |v, _| assert!(v.accounts.catalog().is_empty()));
        cx.update(|cx| {
            crate::outside::install(
                Arc::new(crate::outside::fake::Fake {
                    models: vec![model("fast", false), model("deep", true)],
                    ..Default::default()
                }),
                cx,
            )
        });
        view.update(cx, |v, cx| v.refresh_catalog(cx));
        cx.run_until_parked();
        view.update(cx, |v, _| {
            let ids: Vec<_> = v.accounts.catalog().iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, ["fast", "deep"]);
            assert_eq!(v.accounts.default_model_id().as_deref(), Some("deep"));
        });
    }

    #[gpui::test]
    fn account_recovery_uses_the_terminal_limit_without_reviving_an_older_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::transcript::Row;
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store, cx));
        view.update(cx, |view, cx| {
            let row = |role: &str, text: &str| Row {
                role: role.into(),
                text: text.into(),
                first: true,
                sent_at: None,
                action: None,
            };
            for role in ["error", "system"] {
                view.transcript.update(cx, |v, cx| {
                    v.patch(
                        0,
                        vec![row("user", "Keep going"), row(role, "rate_limit")],
                        cx,
                    );
                });
                assert!(view.account_recovery_limit(cx).is_some());
            }
            view.transcript.update(cx, |v, cx| {
                v.patch(
                    2,
                    vec![row("user", "Try again"), row("assistant", "Completed")],
                    cx,
                );
            });
            assert!(view.account_recovery_limit(cx).is_none());
            view.transcript.update(cx, |v, cx| {
                v.patch(4, vec![row("system", "Network timeout")], cx);
            });
            assert!(view.account_recovery_limit(cx).is_none());
        });
    }

    #[gpui::test]
    fn claude_limit_code_opens_recovery_and_preserves_the_reported_reset(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store, cx));
        view.update(cx, |view, cx| {
            view.turn.set_status("rate_limit");
            view.detect_usage_limit(cx);
            assert!(view.settings.usage_limit.is_some());
            assert!(view.follow_ups.paused_for_test());
            let reported = Limit {
                resets_at: Some(monocode_core::time::now_ms() as i64 + 3_600_000),
                resume_at_reset: false,
            };
            view.settings.usage_limit = Some(reported.clone());
            view.detect_usage_limit(cx);
            assert_eq!(view.settings.usage_limit, Some(reported));
        });
    }

    #[gpui::test]
    fn provider_round_trip_restores_the_usage_limit(cx: &mut gpui::TestAppContext) {
        use crate::pickers::ModelPicked;
        use monocode_core::transcript::Row;
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store, cx));
        view.update(cx, |view, cx| {
            let limit = Limit {
                resets_at: Some(monocode_core::time::now_ms() as i64 + 3_600_000),
                resume_at_reset: true,
            };
            view.settings.usage_limit = Some(limit.clone());
            view.transcript.update(cx, |transcript, cx| {
                transcript.patch(
                    0,
                    vec![Row {
                        role: "user".into(),
                        text: "Keep going".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    }],
                    cx,
                );
            });
            view.apply_model_pick(&ModelPicked(Kind::Codex, None), cx);
            assert!(view.settings.usage_limit.is_none());
            view.apply_model_pick(&ModelPicked(Kind::Claude, None), cx);
            assert_eq!(view.settings.usage_limit, Some(limit));
            assert!(view.follow_ups.paused_for_test());
            assert!(view.usage_notice(false, cx).is_some());
        });
    }

    #[gpui::test]
    fn usage_banner_matches_the_composer_and_can_arm_and_cancel(cx: &mut gpui::TestAppContext) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let mut summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        summary.has_messages = true;
        let id = summary.id;
        let saved = store.clone();
        let window = cx.update(|cx| {
            crate::accounts::install(store.clone(), cx);
            crate::accounts::get(cx).unwrap().update(cx, |center, _| {
                center.add_test_account(Kind::Claude, "Other account");
            });
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, store, cx);
                    view.turn.set_loaded(true);
                    view.turn.set_status("Claude Code reached its usage limit.");
                    view.settings.usage_limit = Some(Limit {
                        resets_at: Some(monocode_core::time::now_ms() as i64 + 3_600_000),
                        resume_at_reset: false,
                    });
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        let banner = visual.debug_bounds("usage-limit-banner").unwrap();
        let composer = visual.debug_bounds("composer-box").unwrap();
        let resume = visual.debug_bounds("resume-usage-limit").unwrap();
        let account = visual.debug_bounds("usage-account-picker").unwrap();
        assert!(visual.debug_bounds("dismiss-usage-limit").is_none());
        assert!(banner.size.height >= px(32.));
        assert_eq!(resume.size.height, px(24.));
        assert_eq!(banner.bottom(), composer.top());
        assert_eq!(banner.left(), composer.left() + px(8.));
        assert_eq!(banner.right(), composer.right() - px(8.));
        assert!(account.right() <= resume.left());
        assert!(visual.debug_bounds("usage-model-picker").is_none());
        assert!(visual.debug_bounds("provider-status").is_none());

        visual.simulate_click(resume.center(), Default::default());
        assert!(
            window
                .update(visual, |v, _, _| v
                    .settings
                    .usage_limit
                    .as_ref()
                    .unwrap()
                    .resume_at_reset)
                .unwrap()
        );
        visual.run_until_parked();
        assert!(
            locked(&saved)
                .unwrap()
                .agent_settings(id)
                .unwrap()
                .unwrap()
                .usage_limit
                .unwrap()
                .resume_at_reset
        );
        visual.refresh().unwrap();
        let resume = visual.debug_bounds("resume-usage-limit").unwrap();
        visual.simulate_click(resume.center(), Default::default());
        assert!(
            !window
                .update(visual, |v, _, _| v
                    .settings
                    .usage_limit
                    .as_ref()
                    .unwrap()
                    .resume_at_reset)
                .unwrap()
        );

        // Unknown or elapsed reset times still offer a manual retry.
        for resets_at in [None, Some(monocode_core::time::now_ms() as i64 - 1_000)] {
            window
                .update(visual, |v, _, cx| {
                    let limit = v.settings.usage_limit.as_mut().unwrap();
                    limit.resets_at = resets_at;
                    limit.resume_at_reset = true;
                    cx.notify();
                })
                .unwrap();
            visual.refresh().unwrap();
            let cancel = visual.debug_bounds("resume-usage-limit").unwrap();
            visual.simulate_click(cancel.center(), Default::default());
            window
                .update(visual, |view, _, _| {
                    assert!(!view.settings.usage_limit.as_ref().unwrap().resume_at_reset);
                    assert!(!view.turn.busy());
                })
                .unwrap();
        }
        assert!(visual.debug_bounds("usage-limit-notice").is_some());
        assert!(visual.debug_bounds("dismiss-usage-limit").is_none());
        window
            .update(visual, |view, _, cx| {
                view.settings.usage_limit = Some(Limit {
                    resets_at: Some(monocode_core::time::now_ms() as i64 + 3_600_000),
                    resume_at_reset: true,
                });
                cx.notify();
            })
            .unwrap();
        for width in [240., 480.] {
            visual.simulate_resize(gpui::size(px(width), px(700.)));
            visual.refresh().unwrap();
            let banner = visual.debug_bounds("usage-limit-banner").unwrap();
            let resume = visual.debug_bounds("resume-usage-limit").unwrap();
            assert!(resume.left() >= banner.left() && resume.right() <= banner.right());
            assert!(resume.bottom() <= banner.bottom());
            assert_eq!(
                banner.bottom(),
                visual.debug_bounds("composer-box").unwrap().top()
            );
        }
    }

    #[gpui::test]
    fn continuation_due_after_history_restore_rechecks_cancel_and_resumes_once(
        cx: &mut gpui::TestAppContext,
    ) {
        for cancel in [false, true] {
            let store =
                Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
            let mut summary = locked(&store).unwrap().create("codex", "/fixture").unwrap();
            summary.has_messages = true;
            let id = summary.id;
            let limit = Limit {
                resets_at: Some(monocode_core::time::now_ms() as i64 - 31_000),
                resume_at_reset: true,
            };
            locked(&store)
                .unwrap()
                .save_agent_settings(
                    id,
                    &monocode_core::agent::Settings {
                        usage_limit: Some(limit.clone()),
                        ..Default::default()
                    },
                )
                .unwrap();
            let resumed = std::rc::Rc::new(std::cell::Cell::new(0));
            let view = cx.new(|cx| {
                let mut view = Conversation::new(summary, store.clone(), cx);
                view.settings.usage_limit = Some(limit);
                view.mono
                    .set_context_for_test(Some(monocode_core::agent::MonoContext {
                        mono: Default::default(),
                        root: "/fixture".into(),
                        executable: "/fixture/binary".into(),
                    }));
                view
            });
            cx.update(|cx| {
                let count = resumed.clone();
                cx.subscribe(&view, move |_, _: &UsageResumed, _| {
                    count.set(count.get() + 1)
                })
                .detach();
            });
            view.update(cx, |view, cx| {
                view.tick_usage(cx);
                assert!(view.turn.loading());
                if cancel {
                    view.cancel_usage_resume(cx);
                }
            });
            cx.run_until_parked();
            view.update(cx, |view, cx| {
                assert!(view.history_loaded());
                view.tick_usage(cx);
                view.tick_usage(cx);
                assert_eq!(resumed.get(), usize::from(!cancel));
                assert_eq!(view.settings.usage_limit.is_some(), cancel);
            });
            cx.run_until_parked();
            let saved = locked(&store).unwrap().agent_settings(id).unwrap().unwrap();
            assert!(!saved.usage_limit.is_some_and(|limit| limit.resume_at_reset));
        }
    }

    #[gpui::test]
    fn subscription_limits_persist_and_release_a_mono_only_once_when_armed(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let id = summary.id;
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        cx.run_until_parked();
        view.update(cx, |v, cx| {
            v.mono
                .set_context_for_test(Some(monocode_core::agent::MonoContext {
                    mono: Default::default(),
                    root: "/fixture".into(),
                    executable: "/fixture/binary".into(),
                }));
            v.turn
                .set_status("Usage limit reached: Fixture subscription exhausted");
            v.detect_usage_limit(cx);
            assert!(v.settings.usage_limit.is_some());
            assert!(v.follow_ups.paused_for_test());
        });
        cx.run_until_parked();
        assert!(
            locked(&store)
                .unwrap()
                .agent_settings(id)
                .unwrap()
                .unwrap()
                .usage_limit
                .is_some()
        );
        let resumed = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let count = resumed.clone();
            cx.subscribe(&view, move |_, _: &UsageResumed, _| {
                count.set(count.get() + 1)
            })
            .detach();
        });
        view.update(cx, |v, cx| {
            v.settings.usage_limit.as_mut().unwrap().resets_at =
                Some(monocode_core::time::now_ms() as i64 - 31_000);
            // Continuing after the reset is on by default; cancelling holds it.
            assert!(v.settings.usage_limit.as_ref().unwrap().resume_at_reset);
            v.cancel_usage_resume(cx);
            v.tick_usage(cx);
            assert!(v.settings.usage_limit.is_some());
            v.settings.usage_limit.as_mut().unwrap().resume_at_reset = true;
            v.tick_usage(cx);
            assert!(v.settings.usage_limit.is_none());
            v.tick_usage(cx);
        });
        cx.run_until_parked();
        assert_eq!(resumed.get(), 1);
    }

    #[gpui::test]
    fn shared_usage_clock_ticks_only_limited_conversations_and_notifies_only_when_label_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| crate::accounts::install(store.clone(), cx));
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        let unlimited = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let limited = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let unlimited_view = cx.new(|cx| Conversation::new(unlimited, store.clone(), cx));
        let limited_view = cx.new(|cx| Conversation::new(limited, store, cx));
        let unlimited_notifies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let limited_notifies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let u_count = unlimited_notifies.clone();
        let l_count = limited_notifies.clone();
        cx.update(|cx| {
            cx.observe(&unlimited_view, move |_, _| {
                u_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
            cx.observe(&limited_view, move |_, _| {
                l_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
        });
        // Resets half a minute past a whole minute, so the countdown, which
        // reads whole minutes off the wall clock, stays the same while the
        // test runs.
        limited_view.update(cx, |v, cx| {
            v.settings.usage_limit = Some(Limit {
                resets_at: Some(monocode_core::time::now_ms() as i64 + 1_830_000),
                resume_at_reset: false,
            });
            v.sync_usage_watch(cx);
        });
        let u_before = unlimited_notifies.load(std::sync::atomic::Ordering::SeqCst);
        let l_before = limited_notifies.load(std::sync::atomic::Ordering::SeqCst);
        data.update(cx, |_, cx| {
            cx.emit(crate::accounts::UsageTick);
        });
        assert_eq!(
            unlimited_notifies.load(std::sync::atomic::Ordering::SeqCst),
            u_before,
            "unlimited conversation must not notify on UsageTick"
        );
        assert_eq!(
            limited_notifies.load(std::sync::atomic::Ordering::SeqCst),
            l_before,
            "limited conversation must not notify when countdown text is unchanged"
        );
        limited_view.update(cx, |v, _| {
            v.settings.usage_limit.as_mut().unwrap().resets_at =
                Some(monocode_core::time::now_ms() as i64 + 1_230_000);
        });
        data.update(cx, |_, cx| {
            cx.emit(crate::accounts::UsageTick);
        });
        assert_eq!(
            limited_notifies.load(std::sync::atomic::Ordering::SeqCst),
            l_before + 1,
            "limited conversation notifies once when countdown text changes"
        );
    }

    #[gpui::test]
    fn usage_watch_stays_synced_across_transferred_and_updated_settings(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::agent::Settings;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let interval = Duration::from_secs(30);
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| crate::accounts::install(store.clone(), cx));
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        let ticks = Arc::new(AtomicUsize::new(0));
        let tick_count = ticks.clone();
        let _tick_sub = cx.update(|cx| {
            cx.subscribe(&data, move |_, _: &crate::accounts::UsageTick, _| {
                tick_count.fetch_add(1, Ordering::SeqCst);
            })
        });

        // Let the shared limited-conversation clock park in Next::Idle.
        cx.executor().advance_clock(interval * 3);
        cx.run_until_parked();
        assert_eq!(ticks.load(Ordering::SeqCst), 0);

        let summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let view = cx.new(|cx| Conversation::new(summary.clone(), store.clone(), cx));

        // 1) Inheriting an armed limit with unknown reset time via install_transfer
        //    wakes the continuation scheduler to look up the reset time.
        let armed_unknown_limit = Settings {
            usage_limit: Some(Limit {
                resets_at: None,
                resume_at_reset: true,
            }),
            ..Default::default()
        };
        view.update(cx, |v, cx| {
            v.install_transfer(armed_unknown_limit.clone(), None, cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(interval);
        cx.run_until_parked();
        let after_transfer = ticks.load(Ordering::SeqCst);
        assert!(
            after_transfer > 0,
            "install_transfer with an armed usage limit must acquire the shared usage watch"
        );

        // 2) Replacing with usage_limit: None via install_transfer releases the watch.
        view.update(cx, |v, cx| {
            v.install_transfer(Settings::default(), None, cx);
        });
        cx.run_until_parked();
        let after_clear = ticks.load(Ordering::SeqCst);
        cx.executor().advance_clock(interval * 4);
        cx.run_until_parked();
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            after_clear,
            "install_transfer clearing usage_limit must release the idle timer"
        );

        // 3) worktree_deleted preserving an armed limit acquires the watch and clearing releases it.
        view.update(cx, |v, cx| {
            v.worktree_deleted(summary.clone(), armed_unknown_limit.clone(), cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(interval);
        cx.run_until_parked();
        let after_worktree = ticks.load(Ordering::SeqCst);
        assert!(
            after_worktree > after_clear,
            "worktree_deleted with an armed usage limit must acquire the shared usage watch"
        );

        view.update(cx, |v, cx| {
            v.worktree_deleted(summary, Settings::default(), cx);
        });
        cx.run_until_parked();
        let after_worktree_clear = ticks.load(Ordering::SeqCst);
        cx.executor().advance_clock(interval * 4);
        cx.run_until_parked();
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            after_worktree_clear,
            "worktree_deleted clearing usage_limit must release the idle timer"
        );

        // 4) seed_new_settings acquires the watch and quick_submit clearing it releases it.
        let seeded_summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let seeded = cx.new(|cx| Conversation::new(seeded_summary, store.clone(), cx));
        seeded.update(cx, |v, cx| v.seed_new_settings(armed_unknown_limit, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(interval);
        cx.run_until_parked();
        let after_seed = ticks.load(Ordering::SeqCst);
        assert!(
            after_seed > after_worktree_clear,
            "seed_new_settings with an armed usage limit must acquire the shared usage watch"
        );

        seeded.update(cx, |v, cx| {
            v.quick_submit(String::new(), Settings::default(), cx);
        });
        cx.run_until_parked();
        let after_quick_clear = ticks.load(Ordering::SeqCst);
        cx.executor().advance_clock(interval * 4);
        cx.run_until_parked();
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            after_quick_clear,
            "quick_submit clearing usage_limit must release the idle timer"
        );

        // 5) An inherited due limit on a Mono conversation auto-resumes on UsageTick.
        let mono_summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let mono_view = cx.new(|cx| {
            let mut v = Conversation::new(mono_summary, store, cx);
            v.set_mono_for_test(Some(monocode_core::agent::MonoContext {
                mono: Default::default(),
                root: "/fixture".into(),
                executable: "/fixture/binary".into(),
            }));
            v
        });
        let resumed = Arc::new(AtomicUsize::new(0));
        let resumed_count = resumed.clone();
        let _resumed_sub = cx.update(|cx| {
            cx.subscribe(&mono_view, move |_, _: &UsageResumed, _| {
                resumed_count.fetch_add(1, Ordering::SeqCst);
            })
        });
        let due_limit = Settings {
            usage_limit: Some(Limit {
                resets_at: Some(monocode_core::time::now_ms() as i64 - 31_000),
                resume_at_reset: true,
            }),
            ..Default::default()
        };
        mono_view.update(cx, |v, cx| v.install_transfer(due_limit, None, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(interval);
        cx.run_until_parked();
        assert_eq!(
            resumed.load(Ordering::SeqCst),
            1,
            "inherited due usage limit must auto-resume when the shared watch wakes"
        );
        mono_view.read_with(cx, |v, _| {
            assert!(v.settings.usage_limit.is_none());
        });
        let after_resume = ticks.load(Ordering::SeqCst);
        cx.executor().advance_clock(interval * 4);
        cx.run_until_parked();
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            after_resume,
            "auto-resume must release the shared usage watch"
        );
    }

    #[gpui::test]
    fn account_authenticated_clears_stale_auth_error_status_and_hides_notice(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Database::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        );
        let summary = locked(&store)
            .unwrap()
            .create("cursor", "/fixture")
            .unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store, cx));
        view.update(cx, |v, cx| {
            v.turn.set_status("Cursor CLI: not signed in");
            assert!(v.auth_notice(cx).is_some());
            v.account_authenticated(cx);
            assert_eq!(v.turn.status(), "Ready");
            assert!(v.auth_notice(cx).is_none());

            v.turn.set_status(
                "This provider account is no longer signed in. Choose another account to continue.",
            );
            assert!(v.auth_notice(cx).is_some());
            v.account_authenticated(cx);
            assert_eq!(v.turn.status(), "Ready");

            v.turn
                .set_status("Select a branch or worktree to continue this conversation.");
            v.account_authenticated(cx);
            assert_eq!(
                v.turn.status(),
                "Select a branch or worktree to continue this conversation."
            );
        });
    }

    #[gpui::test]
    fn resume_usage_preserves_staged_composer_mode_and_attachments_and_skips_cache_compaction(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut summary = store.create("claude", "/fixture").unwrap();
        summary.provider_id = Some("saved-claude-thread".into());
        summary.updated_at = 1;
        store
            .provider_id(summary.id, "saved-claude-thread")
            .unwrap();
        let db = Database::new(store);
        let window = cx.update(|cx| {
            crate::input::bind(cx);
            crate::outside::install(
                Arc::new(crate::outside::fake::Fake {
                    missing: vec![Kind::Claude],
                    ..Default::default()
                }),
                cx,
            );
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, db, cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.settings.usage_limit = Some(Limit::default());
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
        });
        let staged = std::path::PathBuf::from("/tmp/staged-by-user.png");
        window
            .update(cx, |view, _, cx| {
                assert!(view.cache_compaction_pending());
                view.settings.plan = true;
                view.composer.attachments_mut().paths = vec![staged.clone()];
                view.resume_usage(cx);
                assert!(view.turn.busy());
                assert!(
                    view.settings.plan,
                    "resume_usage must leave staged Plan mode untouched"
                );
                assert_eq!(
                    view.composer.attachments().paths,
                    vec![staged.clone()],
                    "resume_usage must not steal staged composer attachments"
                );
                assert!(
                    !view.turn.app_read_only(),
                    "resume_usage continuation must not inherit staged Plan mode"
                );
                let rows = view.transcript.read(cx).source_rows();
                assert!(
                    monocode_core::transcript::tool_call(rows, 0).is_none(),
                    "resume_usage must not trigger cache-lapsed compaction"
                );
                assert!(
                    rows.iter()
                        .any(|row| row.text == "Continue from where you left off.")
                );
                assert!(
                    !rows
                        .iter()
                        .any(|row| row.text.contains("staged-by-user.png")),
                    "continuation prompt must not include staged composer attachments"
                );
            })
            .unwrap();
    }
}
