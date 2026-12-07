use crate::ui::AnchorSlot;
use crate::ui::{icon, provider_icon};
use crate::{
    popover::{Anchor, Side, popover},
    theme::*,
};
use gpui::{
    App, Context, FocusHandle, FontWeight, KeyBinding, Role, Window, actions, div, prelude::*, px,
    rgb,
};
use monocode_core::{provider::Kind, usage};
use std::{collections::HashMap, time::Duration};

mod resets;

/// Coalesces clustered turn completions (e.g. subagents or back-to-back runs)
/// into a single usage refresh per provider/account/scope key.
const TURN_REFRESH_DEBOUNCE: Duration = Duration::from_millis(1500);
/// Minimum interval between automatic turn-completion refreshes for the same
/// key so rapid turns never spam OAuth endpoints or CLI subprocesses.
const TURN_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
/// Minimum age of the last usage attempt before window focus regain triggers an
/// automatic refresh (prevents rapid Alt-Tabbing from spamming).
const FOCUS_REFRESH_COOLDOWN: Duration = Duration::from_secs(300);

#[derive(Default)]
struct TurnRefreshQueue {
    next_id: u64,
    pending: HashMap<Key, (u64, gpui::Task<()>)>,
}
impl gpui::Global for TurnRefreshQueue {}

fn supports_auto_refresh(kind: Kind, model: Option<&str>) -> bool {
    match kind {
        Kind::Claude | Kind::Codex | Kind::Antigravity | Kind::Devin | Kind::OpenCode => true,
        Kind::Pi => usage::scope(kind, model).is_some(),
        _ => false,
    }
}

fn supports_focus_refresh(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Claude | Kind::Codex | Kind::Antigravity | Kind::Devin | Kind::OpenCode | Kind::Pi
    )
}

/// Schedules a one-shot debounced usage refresh after an agent turn completes.
/// Coalesces bursts for the same provider/account/scope key and honors
/// `TURN_REFRESH_COOLDOWN` with zero idle wakeups or background polling.
pub(crate) fn schedule_turn_refresh(
    kind: Kind,
    profile: monocode_core::accounts::Profile,
    model: Option<&str>,
    cx: &mut App,
) {
    if !supports_auto_refresh(kind, model) || crate::accounts::get(cx).is_none() {
        return;
    }
    let key = Key::new(kind, profile, model);
    if !cx.has_global::<TurnRefreshQueue>() {
        cx.set_global(TurnRefreshQueue::default());
    }
    let scheduled_at = cx.background_executor().now();
    let id = {
        let queue = cx.global_mut::<TurnRefreshQueue>();
        queue.next_id = queue.next_id.wrapping_add(1);
        queue.next_id
    };
    let task_key = key.clone();
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(TURN_REFRESH_DEBOUNCE).await;
        cx.update(|cx| {
            if cx.has_global::<TurnRefreshQueue>() {
                let queue = cx.global_mut::<TurnRefreshQueue>();
                if queue
                    .pending
                    .get(&task_key)
                    .is_some_and(|(stored, _)| *stored == id)
                {
                    queue.pending.remove(&task_key);
                }
            }
            let Some(data) = crate::accounts::get(cx) else {
                return;
            };
            let now = cx.background_executor().now();
            let should_refresh = {
                let cached = data.read(cx).cached(&task_key);
                match cached {
                    None => true,
                    Some(state) => {
                        !state.fetching
                            && !state.error.as_ref().is_some_and(|err| err.unavailable)
                            && state.attempted.is_none_or(|at| {
                                at < scheduled_at
                                    && now.saturating_duration_since(at) >= TURN_REFRESH_COOLDOWN
                            })
                    }
                }
            };
            if should_refresh {
                data.update(cx, |data, cx| data.refresh(task_key, true, cx));
            }
        });
    });
    cx.global_mut::<TurnRefreshQueue>()
        .pending
        .insert(key, (id, task));
}

fn cancel_turn_refresh(key: &Key, cx: &mut App) {
    if cx.has_global::<TurnRefreshQueue>() {
        cx.global_mut::<TurnRefreshQueue>().pending.remove(key);
    }
}

actions!(usage_footer, [DismissUsage, ToggleUsage, RefreshUsage]);
pub(crate) fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", DismissUsage, Some("UsageDetails")),
        KeyBinding::new("enter", ToggleUsage, Some("UsageChip")),
        KeyBinding::new("space", ToggleUsage, Some("UsageChip")),
        KeyBinding::new("enter", RefreshUsage, Some("UsageRefresh")),
        KeyBinding::new("space", RefreshUsage, Some("UsageRefresh")),
    ]);
}

use crate::accounts::{
    AccountEvent, AccountUiEvent, Cached as CachedUsage, Key, UsageWatch, WindowPresentation,
    display_preferences,
};

/// Its own cached surface: clock ticks and probe completions don't rebuild chat.
pub(crate) struct UsageFooter {
    kind: Kind,
    key: Key,
    project: String,
    session: Option<i64>,
    show_accounts: bool,
    confirm_reset: Option<String>,
    _data_observation: Option<gpui::Subscription>,
    _ui_observation: Option<gpui::Subscription>,
    _data_events: Option<gpui::Subscription>,
    _ui_events: Option<gpui::Subscription>,
    _prefs_observation: gpui::Subscription,
    _usage_watch: Option<UsageWatch>,
    anchor: AnchorSlot,
    trigger: FocusHandle,
    refresh_focus: FocusHandle,
    details: FocusHandle,
    auth_focus: FocusHandle,
    previous_focus: Option<FocusHandle>,
    open: bool,
    /// UsageFooter's `footer` variant: the classic layout's bordered strip.
    classic: bool,
    last_show_remaining: bool,
}
impl UsageFooter {
    pub(crate) fn context(
        &mut self,
        kind: Kind,
        profile: monocode_core::accounts::Profile,
        model: Option<&str>,
        project: String,
        session: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        let key = Key::new(kind, profile, model);
        self.project = project;
        self.session = session;
        if self.key != key {
            self.kind = kind;
            self.key = key.clone();
            self.open = false;
            self.hide_accounts(cx);
            self.confirm_reset = None;
            self._ui_observation = None;
            if let Some(center) = crate::accounts::ui(cx) {
                center.update(cx, |center, cx| center.clear_footer_auth(cx));
            }
            self._usage_watch = crate::accounts::get(cx)
                .map(|data| data.update(cx, |data, cx| data.watch_key(key, cx)));
            self.refresh(false, cx);
            cx.notify();
        }
    }
    pub(crate) fn new(kind: Kind, cx: &mut Context<Self>) -> Self {
        let key = Key::new(kind, Default::default(), None);
        let data_observation =
            crate::accounts::get(cx).map(|data| cx.observe(&data, |_, _, cx| cx.notify()));
        let usage_watch = crate::accounts::get(cx)
            .map(|data| data.update(cx, |data, cx| data.watch_key(key.clone(), cx)));
        let data_events = crate::accounts::get(cx).map(|data| {
            cx.subscribe(&data, |_, _, event: &AccountEvent, cx| {
                if matches!(event, AccountEvent::Select { .. }) {
                    cx.spawn(async move |this, cx| {
                        let _ = this.update_in(cx, |this, window, cx| this.dismiss(window, cx));
                    })
                    .detach();
                }
            })
        });
        let ui_events = crate::accounts::ui(cx).map(|center| {
            cx.subscribe(&center, |_, _, event: &AccountUiEvent, cx| {
                if matches!(event, AccountUiEvent::AuthStarted | AccountUiEvent::Manage) {
                    cx.spawn(async move |this, cx| {
                        let _ = this.update_in(cx, |this, window, cx| this.dismiss(window, cx));
                    })
                    .detach();
                }
            })
        });
        let last_show_remaining = display_preferences(cx).1;
        let prefs_observation = cx.observe_global::<crate::settings::Preferences>(|this, cx| {
            let remaining = display_preferences(cx).1;
            if this.last_show_remaining != remaining {
                this.last_show_remaining = remaining;
                cx.notify();
            }
        });
        cx.on_release(|this, cx| this.hide_accounts(cx)).detach();
        let mut this = Self {
            kind,
            key,
            project: String::new(),
            session: None,
            show_accounts: false,
            confirm_reset: None,
            _data_observation: data_observation,
            _ui_observation: None,
            _data_events: data_events,
            _ui_events: ui_events,
            _prefs_observation: prefs_observation,
            _usage_watch: usage_watch,
            anchor: AnchorSlot::default(),
            trigger: cx.focus_handle(),
            refresh_focus: cx.focus_handle(),
            details: cx.focus_handle(),
            auth_focus: cx.focus_handle(),
            previous_focus: None,
            open: false,
            classic: false,
            last_show_remaining,
        };
        this.refresh(false, cx);
        this
    }
    fn hide_accounts(&mut self, cx: &mut App) {
        if std::mem::take(&mut self.show_accounts)
            && let Some(center) = crate::accounts::ui(cx)
        {
            center.update(cx, |center, cx| center.close_picker(cx));
        }
    }
    fn show_remaining(&self, cx: &App) -> bool {
        display_preferences(cx).1
    }
    fn account_removed(&self, cx: &App) -> bool {
        self.key.profile.id != monocode_core::accounts::DEFAULT
            && crate::accounts::get(cx)
                .is_some_and(|data| !data.read(cx).exists(self.kind, &self.key.profile.id))
    }
    fn cached_usage(&self, cx: &App) -> CachedUsage {
        crate::accounts::get(cx)
            .and_then(|data| data.read(cx).cached(&self.key).cloned())
            .unwrap_or_default()
    }
    pub(crate) fn set_classic(&mut self, classic: bool, cx: &mut Context<Self>) {
        if self.classic != classic {
            self.classic = classic;
            cx.notify();
        }
    }
    #[cfg(test)]
    pub(crate) fn provider(&mut self, kind: Kind, cx: &mut Context<Self>) {
        if self.kind != kind {
            self.kind = kind;
            let key = Key::new(kind, Default::default(), None);
            self.key = key.clone();
            self.open = false;
            self._usage_watch = crate::accounts::get(cx)
                .map(|data| data.update(cx, |data, cx| data.watch_key(key, cx)));
            self.refresh(false, cx);
            cx.notify();
        }
    }
    fn refresh_button(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let fetching = !self.account_removed(cx) && self.cached_usage(cx).fetching;
        let classic = self.classic;
        div()
            .id("refresh-usage")
            .role(Role::Button)
            .aria_label("Refresh usage")
            .when(fetching, |d| d.aria_description("Refreshing usage"))
            .track_focus(&self.refresh_focus)
            .tab_index(0)
            .key_context("UsageRefresh")
            .map(|d| {
                if classic {
                    d.size(px(18.)).rounded_md()
                } else {
                    d.size(px(20.)).ml(px(-4.)).rounded_full()
                }
            })
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .opacity(if fetching { 0.5 } else { 1. })
            .when(!fetching, |d| d.hover(|s| s.bg(content(0.1))))
            .child(if fetching {
                crate::ui::live::turning("refresh", 12., crate::pulse::Rate::Half, content(0.55))
                    .into_any_element()
            } else {
                icon("refresh", 12.).into_any_element()
            })
            .on_click(cx.listener(|this, _, _, cx| this.refresh(true, cx)))
            .on_action(cx.listener(|this, _: &RefreshUsage, _, cx| this.refresh(true, cx)))
    }
    fn refresh(&mut self, force: bool, cx: &mut Context<Self>) {
        if force {
            cancel_turn_refresh(&self.key, cx);
        }
        if let Some(data) = crate::accounts::get(cx) {
            let key = self.key.clone();
            data.update(cx, |data, cx| data.refresh(key, force, cx));
        }
    }
    /// Refreshes stale usage when the app window regains focus, gated by
    /// `FOCUS_REFRESH_COOLDOWN` so rapid focus changes never spam providers.
    pub(crate) fn refresh_on_focus(&mut self, cx: &mut Context<Self>) {
        if !supports_focus_refresh(self.kind) || self.account_removed(cx) {
            return;
        }
        let Some(data) = crate::accounts::get(cx) else {
            return;
        };
        let now = cx.background_executor().now();
        let due = match data.read(cx).cached(&self.key) {
            None => true,
            Some(state) => {
                !state.fetching
                    && !state.error.as_ref().is_some_and(|err| err.unavailable)
                    && state.attempted.is_none_or(|at| {
                        now.saturating_duration_since(at) >= FOCUS_REFRESH_COOLDOWN
                    })
            }
        };
        if due {
            self.refresh(true, cx);
        }
    }
    #[cfg(test)]
    pub(crate) fn kind(&self) -> Kind {
        self.kind
    }
    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            self.dismiss(window, cx);
        } else {
            self.previous_focus = window.focused(cx).filter(|f| *f != self.trigger);
            self.open = true;
            self.hide_accounts(cx);
            self._ui_observation =
                crate::accounts::ui(cx).map(|ui| cx.observe(&ui, |_, _, cx| cx.notify()));
            if let Some(center) = crate::accounts::ui(cx) {
                center.update(cx, |center, _| center.hide_emails());
            }
            if let Some(data) = crate::accounts::get(cx) {
                let kind = self.kind;
                let key = self.key.clone();
                data.update(cx, |data, cx| {
                    data.clear_stale_reset_action(&key);
                    data.load_provider(kind, false, cx);
                });
            }
            window.focus(&self.details, cx);
            cx.notify();
        }
    }
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        self.open = false;
        self.hide_accounts(cx);
        self.confirm_reset = None;
        self._ui_observation = None;
        if let Some(center) = crate::accounts::ui(cx) {
            center.update(cx, |center, cx| center.clear_footer_auth(cx));
        }
        window.focus(self.previous_focus.as_ref().unwrap_or(&self.trigger), cx);
        cx.notify();
    }
    fn login_view(&self, cx: &App) -> bool {
        if self.account_removed(cx) {
            return false;
        }
        let state = self.cached_usage(cx);
        monocode_core::accounts::login_arguments(
            self.kind,
            monocode_core::accounts::AuthAction::SignIn,
        )
        .is_some()
            && state.snapshot.as_ref().is_none_or(|s| s.windows.is_empty())
            && (state.error.as_ref().is_some_and(|e| e.auth_required)
                || crate::accounts::ui(cx).is_some_and(|ui| {
                    ui.read(cx)
                        .has_footer_auth(self.kind, &self.key.profile.id, cx)
                }))
    }
    /// The account switch row, above the sign-in panel.
    fn account_row(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let label = crate::accounts::get(cx)
            .and_then(|data| data.read(cx).account_label(self.kind, &self.key.profile.id))
            .unwrap_or_else(|| "Removed account".into());
        div()
            .id("usage-switch-account")
            .role(Role::Button)
            .aria_label(format!("Switch account from {label}"))
            .h_8()
            .px(px(10.))
            .rounded_lg()
            .bg(content(0.045))
            .border_1()
            .border_color(content(0.06))
            .hover(|s| s.bg(content(0.08)))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(11.))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(content(0.4))
                    .child("Switch"),
            )
            .child(icon("chevron-right", 12.).text_color(content(0.35)))
            .on_click(cx.listener(|this, _, window, cx| this.open_accounts(window, cx)))
            .into_any_element()
    }
    fn details(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.show_accounts
            && let Some(center) = crate::accounts::ui(cx)
        {
            let kind = self.kind;
            let selected = self.key.profile.id.clone();
            let project = self.project.clone();
            let session = self.session;
            let weak_back = cx.weak_entity();
            let weak_dismiss = cx.weak_entity();
            let picker = center.update(cx, |center, cx| {
                center.picker(
                    crate::accounts::ui::PickerTarget {
                        kind,
                        selected: &selected,
                        project: &project,
                        session,
                    },
                    move |window, cx| {
                        let _ = weak_back.update(cx, |this, cx| {
                            this.hide_accounts(cx);
                            window.focus(&this.details, cx);
                            cx.notify();
                        });
                    },
                    move |window, cx| {
                        let _ = weak_dismiss.update(cx, |this, cx| this.dismiss(window, cx));
                    },
                    cx,
                )
            });
            return div()
                .id("footer-account-picker")
                .role(Role::Dialog)
                .aria_label("Choose account")
                .track_focus(&self.details)
                .key_context("UsageDetails")
                .on_action(
                    cx.listener(|this, _: &DismissUsage, window, cx| this.dismiss(window, cx)),
                )
                .child(picker)
                .into_any_element();
        }

        if self.login_view(cx)
            && let Some(center) = crate::accounts::ui(cx)
        {
            let panel = center.update(cx, |center, cx| {
                center.footer_auth_panel(self.kind, &self.key.profile.id, &self.auth_focus, cx)
            });
            return div()
                .id("usage-details-content")
                .role(Role::Dialog)
                .aria_label(format!("{} usage details", self.kind.label()))
                .track_focus(&self.details)
                .key_context("UsageDetails")
                .on_action(
                    cx.listener(|this, _: &DismissUsage, window, cx| this.dismiss(window, cx)),
                )
                .flex()
                .flex_col()
                .when(monocode_core::accounts::supports_accounts(self.kind), |d| {
                    d.child(div().px(px(10.)).pt(px(10.)).child(self.account_row(cx)))
                })
                .child(panel)
                .into_any_element();
        }
        let removed = self.account_removed(cx);
        let state = self.cached_usage(cx);
        let show_remaining = self.show_remaining(cx);
        let now = monocode_core::time::now_ms() as i64;
        let updated = match &state.snapshot {
            Some(snapshot) if snapshot.updated_at > 0 => {
                match (now - snapshot.updated_at).max(0) / 60_000 {
                    0 => "Updated just now".to_owned(),
                    minutes @ 1..60 => format!("Updated {minutes}m ago"),
                    minutes => format!("Updated {}h ago", minutes / 60),
                }
            }
            _ => "Rate-limit details".into(),
        };
        let groups = state
            .snapshot
            .as_ref()
            .filter(|s| s.groups.len() > 1)
            .map(|s| s.groups.as_slice());
        let windows = state.snapshot.iter().flat_map(|s| &s.windows);
        let has_windows = state
            .snapshot
            .as_ref()
            .is_some_and(|s| !s.windows.is_empty() || !s.groups.is_empty());
        div()
            .id("usage-details-content")
            .debug_selector(|| "usage-details-content".into())
            .role(Role::Dialog)
            .aria_label(format!("{} usage details", self.kind.label()))
            .track_focus(&self.details)
            .key_context("UsageDetails")
            .on_action(cx.listener(|this, _: &DismissUsage, window, cx| {
                this.dismiss(window, cx);
            }))
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_y_scroll()
            .text_size(px(11.))
            .text_color(content(1.))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .px_1()
                    .pt(px(2.))
                    .pb(px(10.))
                    .child(
                        div()
                            .size_7()
                            .flex_shrink_0()
                            .rounded_lg()
                            .bg(content(0.06))
                            .border_1()
                            .border_color(content(0.07))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(provider_icon(self.kind.id(), 16.)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(format!("{} usage", self.kind.label())),
                            )
                            .child(
                                div()
                                    .mt(px(2.))
                                    .text_size(px(10.))
                                    .line_height(px(16.))
                                    .text_color(content(0.4))
                                    .child(updated),
                            )
                            .when(monocode_core::accounts::supports_accounts(self.kind), |d| {
                                d.child(self.account_line(cx))
                            }),
                    )
                    .when(state.fetching, |d| {
                        d.child(
                            div()
                                .mt(px(2.))
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_size(px(10.))
                                .text_color(content(0.4))
                                .child(icon("refresh", 10.).text_color(content(0.4)))
                                .child("Updating"),
                        )
                    }),
            )
            .when(
                state.error.is_some() && (has_windows || self.has_banked_resets(cx)),
                |d| {
                    d.child(
                        div()
                            .mb_2()
                            .rounded_lg()
                            .px(px(10.))
                            .py_2()
                            .bg(crate::ui::warning(0.1))
                            .text_size(px(10.))
                            .line_height(px(16.))
                            .text_color(rgb(crate::ui::WARNING_TEXT))
                            .child("Couldn’t refresh. Showing the last available snapshot."),
                    )
                },
            )
            .when(!has_windows && !self.has_banked_resets(cx), |d| {
                let loading = !removed
                    && (state.fetching || (state.snapshot.is_none() && state.error.is_none()));
                d.child(
                    div()
                        .rounded_lg()
                        .bg(content(0.04))
                        .border_1()
                        .border_color(content(0.06))
                        .px_3()
                        .py_4()
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(content(0.65))
                                .child(if removed {
                                    "Account removed"
                                } else if loading {
                                    "Loading usage…"
                                } else if state.error.as_ref().is_some_and(|e| e.auth_required) {
                                    "Not connected"
                                } else {
                                    "Usage unavailable"
                                }),
                        )
                        .children(
                            if removed {
                                Some(
                                    "This account was removed. Switch accounts to continue."
                                        .to_owned(),
                                )
                            } else {
                                state.error.as_ref().map(|error| error.message.clone())
                            }
                            .map(|message| {
                                div()
                                    .mt_1()
                                    .max_w(px(240.))
                                    .text_center()
                                    .text_size(px(10.))
                                    .line_height(px(16.))
                                    .text_color(content(0.4))
                                    .child(message)
                            }),
                        ),
                )
            })
            .child(if let Some(groups) = groups {
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap(px(10.))
                    .children(groups.iter().map(|group| {
                        let id = group.id.clone();
                        div()
                            .id(gpui::SharedString::from(format!("usage-quota-group-{id}")))
                            .debug_selector(move || format!("usage-quota-group-{id}"))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .px_1()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(content(0.45))
                                    .child(group.label.clone()),
                            )
                            .children(
                                group
                                    .windows
                                    .iter()
                                    .map(|w| self.window_card(w, now, show_remaining)),
                            )
                    }))
            } else {
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap(px(6.))
                    .children(windows.map(|w| self.window_card(w, now, show_remaining)))
            })
            .children(
                state
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.extra_usage_balance)
                    .map(|balance| {
                        div()
                            .mt(px(6.))
                            .rounded_lg()
                            .bg(content(0.045))
                            .border_1()
                            .border_color(content(0.06))
                            .px_3()
                            .py(px(10.))
                            .flex()
                            .justify_between()
                            .items_baseline()
                            .gap_3()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(content(0.65))
                                    .child("Extra usage balance"),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(format!("${balance:.2}")),
                            )
                    }),
            )
            .children(self.suggestion(cx))
            .children(self.banked_resets(cx))
            .into_any()
    }
    /// The active account under the title: "Default account Pro · email ›".
    fn account_line(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let kind = self.kind;
        let id = self.key.profile.id.clone();
        let center = crate::accounts::ui(cx);
        let label = crate::accounts::get(cx)
            .and_then(|data| data.read(cx).account_label(kind, &id))
            .unwrap_or_else(|| "Removed account".into());
        let subtitle = center
            .and_then(|center| center.update(cx, |center, cx| center.subtitle(kind, &id, cx)));
        div()
            .id("usage-switch-account")
            .role(Role::Button)
            .aria_label(format!("Switch {} account", kind.label()))
            .mt_1()
            .ml(px(-4.))
            .max_w_full()
            .px_1()
            .py(px(2.))
            .rounded_sm()
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(10.))
            .text_color(content(0.55))
            .cursor_pointer()
            .hover(|s| s.bg(content(0.1)))
            .child(
                div()
                    .max_w(gpui::relative(0.6))
                    .flex_shrink_0()
                    .truncate()
                    .child(label),
            )
            .children(subtitle.map(|d| d.text_color(content(0.35))))
            .child(icon("chevron-right", 10.).text_color(content(0.55)))
            .on_click(cx.listener(|this, _, window, cx| this.open_accounts(window, cx)))
            .into_any_element()
    }
    fn open_accounts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_reset = None;
        self.show_accounts = true;
        if let Some(center) = crate::accounts::ui(cx) {
            center.update(cx, |center, cx| {
                center.open_picker(
                    self.kind,
                    &self.key.profile.id,
                    &self.project,
                    self.session,
                    window,
                    cx,
                )
            });
        }
        cx.notify();
    }
    /// " · even pace N%", flipped like the fill; empty without a reset time.
    fn pace_label(w: &usage::Window, now: i64, show_remaining: bool) -> String {
        w.pace(now)
            .map(|p| {
                let shown = if show_remaining { 100. - p } else { p };
                format!(" · even pace {:.0}%", shown)
            })
            .unwrap_or_default()
    }
    fn window_card(&self, w: &usage::Window, now: i64, show_remaining: bool) -> gpui::Div {
        let presentation = WindowPresentation::new(w, now, show_remaining);
        div()
            .rounded_lg()
            .bg(content(0.045))
            .border_1()
            .border_color(content(0.06))
            .px_3()
            .py(px(10.))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_baseline()
                    .gap_3()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(content(0.65))
                            .child(w.title()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::MEDIUM)
                            .child(presentation.long_label()),
                    ),
            )
            .child(
                div()
                    .relative()
                    .mt_2()
                    .h(px(6.))
                    .w_full()
                    .rounded_full()
                    .bg(content(0.1))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(gpui::relative(presentation.fraction()))
                            .rounded_full()
                            .bg(usage_color(presentation.used)),
                    )
                    .children(pace_marker(w, now, show_remaining)),
            )
            .child(
                div()
                    .mt(px(6.))
                    .flex()
                    .justify_between()
                    .gap_3()
                    .text_size(px(10.))
                    .line_height(px(16.))
                    .text_color(content(0.4))
                    .child(format!(
                        "{:.0}% {}{}",
                        100. - presentation.shown,
                        if show_remaining { "used" } else { "remaining" },
                        Self::pace_label(w, now, show_remaining)
                    ))
                    .child(div().truncate().child(
                        if self.kind == Kind::Antigravity
                            && presentation.used == 0.
                            && w.resets_at.is_none()
                        {
                            "Quota available".into()
                        } else {
                            w.reset_label(now)
                        },
                    )),
            )
    }
    fn suggestion(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let data = crate::accounts::get(cx)?;
        let account = data.read(cx).suggestion(self.kind, &self.key.profile.id)?;
        let kind = self.kind;
        let project = self.project.clone();
        let session = self.session;
        let (status, exhausted, working) = {
            let data = data.read(cx);
            (
                data.status(kind, &account.id),
                data.status(kind, &self.key.profile.id).tone == crate::accounts::Tone::Exhausted,
                data.working(),
            )
        };
        Some(
            div()
                .mt_2()
                .rounded_lg()
                .bg(content(0.045))
                .border_1()
                .border_color(content(0.06))
                .px_3()
                .py(px(10.))
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(10.))
                                .line_height(px(16.))
                                .text_color(content(0.45))
                                .child(format!(
                                    "{} · switch to",
                                    if exhausted {
                                        "Out of usage"
                                    } else {
                                        "Running low"
                                    }
                                )),
                        )
                        .child(
                            div()
                                .mt(px(2.))
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(account.label.clone()),
                                )
                                .child(
                                    crate::accounts::ui::status_label(&status).text_size(px(10.)),
                                ),
                        ),
                )
                .child(
                    crate::ui::primary_button(
                        "switch-suggested-account",
                        "Switch account",
                        working,
                    )
                    .h_7()
                    .flex_shrink_0()
                    .px(px(10.))
                    .rounded_md()
                    .text_size(px(11.))
                    .child("Switch")
                    .when(!working, |d| {
                        d.on_click(cx.listener(move |_, _, _, cx| {
                            data.update(cx, |data, cx| {
                                data.choose(kind, account.id.clone(), project.clone(), session, cx)
                            });
                        }))
                    }),
                )
                .into_any_element(),
        )
    }
}
use crate::accounts::ui::{bar_color as usage_color, pace_marker};
impl Render for UsageFooter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let removed = self.account_removed(cx);
        let state = self.cached_usage(cx);
        let show_remaining = self.show_remaining(cx);
        let now = monocode_core::time::now_ms() as i64;
        let label = if removed {
            "account removed".into()
        } else if state
            .snapshot
            .as_ref()
            .is_some_and(|s| s.windows.is_empty() && !s.groups.is_empty())
        {
            "quota details".into()
        } else if let Some(snapshot) = &state.snapshot {
            snapshot
                .windows
                .iter()
                .map(|w| {
                    let presentation = WindowPresentation::new(w, now, show_remaining);
                    format!("{:.0}% {}", presentation.shown, w.countdown(now))
                })
                .collect::<Vec<_>>()
                .join(" · ")
        } else if state.fetching || state.error.is_none() {
            "···".into()
        } else if state.error.as_ref().is_some_and(|e| e.auth_required) {
            "not connected".into()
        } else {
            "usage unavailable".into()
        };
        let description = if removed {
            "This account was removed. Switch accounts to continue.".into()
        } else {
            state
                .snapshot
                .as_ref()
                .map(|s| {
                    s.windows
                        .iter()
                        .map(|w| {
                            let presentation = WindowPresentation::new(w, now, show_remaining);
                            format!(
                                "{} · {}{}",
                                presentation.short_label(),
                                w.reset_label(now),
                                Self::pace_label(w, now, show_remaining)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" · ")
                })
                .or_else(|| state.error.as_ref().map(|e| e.message.clone()))
                .unwrap_or_else(|| "Loading usage".into())
        };
        let tightest = (!removed)
            .then(|| {
                state.snapshot.as_ref().and_then(|s| {
                    s.windows
                        .iter()
                        .map(|w| w.effective_used_percent(now))
                        .reduce(f64::max)
                })
            })
            .flatten();
        let weak = cx.weak_entity();
        let classic = self.classic;
        div()
            .id("usage-footer")
            .role(Role::Group)
            .aria_label("Provider usage")
            .h(px(if classic { 28. } else { 30. }))
            .w_full()
            .flex_shrink_0()
            .when(!classic, |d| d.pb(px(2.)))
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(px(11.))
            .text_color(content(0.55))
            .child(
                div()
                    .id("usage-provider-chip")
                    .role(Role::Button)
                    .aria_label(format!("{} usage details", self.kind.label()))
                    .aria_description(description)
                    .track_focus(&self.trigger)
                    .key_context("UsageChip")
                    .tab_index(0)
                    .relative()
                    .h(px(20.))
                    .map(|d| {
                        if classic {
                            d.mx(px(-4.)).px(px(4.)).rounded_md()
                        } else {
                            d.px(px(8.)).rounded_full()
                        }
                    })
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                    .child(self.anchor.probe())
                    .child(provider_icon(self.kind.id(), 12.))
                    .when_some(tightest, |d, used| {
                        let presentation = WindowPresentation::from_used(used, show_remaining);
                        d.child(
                            div()
                                .w(px(32.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(content(0.1))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(presentation.fraction()))
                                        .rounded_full()
                                        .bg(usage_color(presentation.used)),
                                ),
                        )
                    })
                    .child(label)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle(window, cx)))
                    .on_action(
                        cx.listener(|this, _: &ToggleUsage, window, cx| this.toggle(window, cx)),
                    ),
            )
            .child(self.refresh_button(cx))
            .when(self.open, |d| {
                d.child(
                    popover("usage-details", Anchor::Slot(self.anchor.clone()))
                        .side(Side::Top)
                        .gap(7.)
                        .width(if self.show_accounts { 340. } else { 300. })
                        .max_height(460.)
                        .padding(if !self.show_accounts && self.login_view(cx) {
                            0.
                        } else {
                            10.
                        })
                        .on_dismiss(move |window, cx| {
                            let _ = weak.update(cx, |this, cx| this.dismiss(window, cx));
                        })
                        .child(self.details(cx)),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::usage::Snapshot;
    use std::{path::Path, sync::Arc};

    #[gpui::test]
    fn details_open_with_keyboard_escape_restores_focus_and_provider_caches_stay_separate(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        cx.update(|cx| {
            bind(cx);
            crate::accounts::install(store, cx);
        });
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| UsageFooter::new(Kind::Codex, cx))
            })
            .unwrap()
        });
        data.update(cx, |data, cx| {
            data.set_usage_entry(
                Key::new(Kind::Codex, Default::default(), None),
                Snapshot {
                    windows: vec![monocode_core::usage::Window {
                        used_percent: 28.,
                        minutes: 300,
                        resets_at: None,
                    }],
                    updated_at: monocode_core::time::now_ms() as i64,
                    ..Default::default()
                },
                cx,
            );
        });
        window
            .update(cx, |footer, w, cx| {
                w.focus(&footer.trigger, cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |footer, w, cx| {
                assert!(footer.open);
                assert!(footer.details.is_focused(w));
                cx.notify();
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "escape");
        cx.run_until_parked();
        window
            .update(cx, |footer, w, cx| {
                assert!(!footer.open);
                assert!(footer.trigger.is_focused(w));
                footer.provider(Kind::Claude, cx);
                assert!(footer.cached_usage(cx).snapshot.is_none());
            })
            .unwrap();
        // A late Codex response belongs to Codex, while Claude stays in view.
        data.update(cx, |data, cx| {
            data.set_usage_entry(
                Key::new(Kind::Codex, Default::default(), None),
                Snapshot {
                    windows: vec![monocode_core::usage::Window {
                        used_percent: 42.,
                        minutes: 300,
                        resets_at: None,
                    }],
                    updated_at: monocode_core::time::now_ms() as i64,
                    ..Default::default()
                },
                cx,
            );
        });
        window
            .update(cx, |footer, _, cx| {
                assert!(footer.cached_usage(cx).snapshot.is_none());
                footer.provider(Kind::Codex, cx);
                assert_eq!(
                    footer.cached_usage(cx).snapshot.as_ref().unwrap().windows[0].used_percent,
                    42.
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn picker_dismiss_and_manage_events_close_the_usage_popover(cx: &mut gpui::TestAppContext) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        cx.update(|cx| {
            bind(cx);
            crate::accounts::install(store, cx);
        });
        let ui = cx.update(|cx| crate::accounts::ui(cx).unwrap());
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| UsageFooter::new(Kind::Codex, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |footer, window, cx| {
                footer.toggle(window, cx);
                footer.open_accounts(window, cx);
                assert!(footer.open);
                assert!(footer.show_accounts);
            })
            .unwrap();
        assert!(ui.read_with(cx, |ui, cx| ui.modal_open(cx)));
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "escape");
        cx.run_until_parked();
        assert!(
            !ui.read_with(cx, |ui, cx| ui.modal_open(cx)),
            "dismissing the popover closes the picker"
        );
        window
            .update(cx, |footer, window, cx| {
                assert!(!footer.open);
                footer.toggle(window, cx);
                footer.open_accounts(window, cx);
                assert!(footer.open);
            })
            .unwrap();
        ui.update(cx, |_, cx| {
            cx.emit(AccountUiEvent::Manage);
        });
        cx.run_until_parked();
        window
            .update(cx, |footer, _, _| {
                assert!(!footer.open);
            })
            .unwrap();
    }

    #[gpui::test]
    fn providers_without_usage_source_do_not_trigger_login_panel_and_removed_accounts_do_not_spin(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        cx.update(|cx| {
            bind(cx);
            crate::accounts::install(store, cx);
        });
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        data.update(cx, |data, _| {
            data.set_usage_fetcher(Arc::new(|kind, profile, _| {
                monocode_core::usage::fetch_for(kind, profile, None)
            }));
        });
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| UsageFooter::new(Kind::Cursor, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        window
            .update(cx, |footer, _, cx| {
                assert!(
                    !footer.login_view(cx),
                    "Cursor has no usage API and must not show Authentication required"
                );
            })
            .unwrap();

        // A removed non-default account must report removed instead of loading/login.
        let added = data.update(cx, |data, _| data.add_test_account(Kind::Codex, "Work"));
        window
            .update(cx, |footer, _, cx| {
                let profile = data.read(cx).profile(&added.id);
                footer.context(Kind::Codex, profile, None, "/p".into(), None, cx);
                assert!(!footer.account_removed(cx));
            })
            .unwrap();
        data.update(cx, |data, cx| {
            data.replace_book_for_test(monocode_core::accounts::Book::default(), cx);
        });
        window
            .update(cx, |footer, _, cx| {
                assert!(footer.account_removed(cx));
                assert!(!footer.login_view(cx));
            })
            .unwrap();
    }

    #[gpui::test]
    fn typing_account_name_does_not_notify_closed_footer_or_account_data(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        cx.update(|cx| {
            bind(cx);
            crate::accounts::install(store, cx);
        });
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        let ui = cx.update(|cx| crate::accounts::ui(cx).unwrap());
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| UsageFooter::new(Kind::Codex, cx))
            })
            .unwrap()
        });
        let footer = window.entity(cx).unwrap();
        let data_notifies = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let footer_notifies = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let d_count = data_notifies.clone();
        let f_count = footer_notifies.clone();
        cx.update(|cx| {
            cx.observe(&data, move |_, _| {
                d_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
            cx.observe(&footer, move |_, _| {
                f_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
        });
        window
            .update(cx, |_, window, cx| {
                ui.update(cx, |ui, cx| {
                    ui.start_edit(Kind::Codex, None, false, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        let d_before = data_notifies.load(std::sync::atomic::Ordering::SeqCst);
        let f_before = footer_notifies.load(std::sync::atomic::Ordering::SeqCst);
        ui.update(cx, |ui, cx| {
            ui.set_editor_text_for_test("Work", cx);
        });
        cx.run_until_parked();
        assert_eq!(
            data_notifies.load(std::sync::atomic::Ordering::SeqCst),
            d_before,
            "typing account name must not notify AccountData"
        );
        assert_eq!(
            footer_notifies.load(std::sync::atomic::Ordering::SeqCst),
            f_before,
            "typing account name in Settings must not notify closed UsageFooter"
        );
    }

    #[gpui::test]
    fn remaining_mode_and_expired_windows_render_consistently(cx: &mut gpui::TestAppContext) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        cx.update(|cx| {
            bind(cx);
            let mut prefs = crate::settings::Preferences::default();
            prefs.show_remaining_usage = true;
            cx.set_global(prefs);
            crate::accounts::install(store, cx);
        });
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| UsageFooter::new(Kind::Codex, cx))
            })
            .unwrap()
        });
        let now = monocode_core::time::now_ms() as i64;
        data.update(cx, |data, cx| {
            data.set_usage_entry(
                Key::new(Kind::Codex, Default::default(), None),
                Snapshot {
                    windows: vec![
                        monocode_core::usage::Window {
                            used_percent: 95.,
                            minutes: 300,
                            resets_at: Some(now - 1_000),
                        },
                        monocode_core::usage::Window {
                            used_percent: 80.,
                            minutes: 10_080,
                            resets_at: Some(now + 600_000),
                        },
                    ],
                    updated_at: now,
                    ..Default::default()
                },
                cx,
            );
        });
        window
            .update(cx, |footer, window, cx| {
                footer.toggle(window, cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        window
            .update(cx, |footer, _, cx| {
                assert!(footer.show_remaining(cx));
                let snap = footer.cached_usage(cx).snapshot.unwrap();
                let expired = WindowPresentation::new(&snap.windows[0], now, true);
                let active = WindowPresentation::new(&snap.windows[1], now, true);
                assert_eq!(expired.used, 0.);
                assert_eq!(expired.shown, 100.);
                assert_eq!(active.used, 80.);
                assert_eq!(active.shown, 20.);
                assert_eq!(active.short_label(), "20% left");
            })
            .unwrap();
    }

    #[gpui::test]
    fn antigravity_usage_scopes_by_model_group_and_shows_all_groups_in_details(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        cx.update(|cx| {
            bind(cx);
            crate::accounts::install(store, cx);
        });
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| UsageFooter::new(Kind::Antigravity, cx))
            })
            .unwrap()
        });
        let now = monocode_core::time::now_ms() as i64;
        let gemini_windows = vec![
            monocode_core::usage::Window {
                used_percent: 3.,
                minutes: 300,
                resets_at: Some(now + 7_200_000),
            },
            monocode_core::usage::Window {
                used_percent: 41.,
                minutes: 10_080,
                resets_at: Some(now + 500_000_000),
            },
        ];
        let third_party_windows = vec![
            monocode_core::usage::Window {
                used_percent: 0.,
                minutes: 300,
                resets_at: None,
            },
            monocode_core::usage::Window {
                used_percent: 39.,
                minutes: 10_080,
                resets_at: Some(now + 250_000_000),
            },
        ];
        let groups = vec![
            monocode_core::usage::QuotaGroup {
                id: "gemini".into(),
                label: "Gemini Models".into(),
                windows: gemini_windows.clone(),
            },
            monocode_core::usage::QuotaGroup {
                id: "3p".into(),
                label: "Claude and GPT models".into(),
                windows: third_party_windows.clone(),
            },
        ];
        data.update(cx, |data, cx| {
            data.set_usage_entry(
                Key::new(
                    Kind::Antigravity,
                    Default::default(),
                    Some("gemini-4-neon-high"),
                ),
                Snapshot {
                    windows: gemini_windows.clone(),
                    groups: groups.clone(),
                    updated_at: now,
                    ..Default::default()
                },
                cx,
            );
            data.set_usage_entry(
                Key::new(
                    Kind::Antigravity,
                    Default::default(),
                    Some("claude-opus-5-5-high"),
                ),
                Snapshot {
                    windows: third_party_windows.clone(),
                    groups: vec![groups[1].clone(), groups[0].clone()],
                    updated_at: now,
                    ..Default::default()
                },
                cx,
            );
        });
        window
            .update(cx, |footer, window, cx| {
                footer.context(
                    Kind::Antigravity,
                    Default::default(),
                    Some("gemini-4-neon-high"),
                    "/tmp".into(),
                    None,
                    cx,
                );
                footer.toggle(window, cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        window
            .update(cx, |footer, _, cx| {
                let snap = footer.cached_usage(cx).snapshot.unwrap();
                assert_eq!(snap.groups.len(), 2);
                assert_eq!(snap.windows[1].used_percent, 41.);
            })
            .unwrap();
        window
            .update(cx, |footer, _, cx| {
                footer.context(
                    Kind::Antigravity,
                    Default::default(),
                    Some("claude-opus-5-5-high"),
                    "/tmp".into(),
                    None,
                    cx,
                );
            })
            .unwrap();
        cx.refresh().unwrap();
        window
            .update(cx, |footer, _, cx| {
                let snap = footer.cached_usage(cx).snapshot.unwrap();
                assert_eq!(snap.groups[0].id, "3p");
                assert_eq!(snap.windows[1].used_percent, 39.);
            })
            .unwrap();
    }

    #[gpui::test]
    fn refresh_motion_follows_fetch_reduced_motion_and_stops_when_idle(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        cx.update(|cx| {
            bind(cx);
            cx.set_reduce_motion(false);
            crate::accounts::install(store, cx);
        });
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        let (view, cx) = cx.add_window_view(|_, cx| UsageFooter::new(Kind::Codex, cx));
        let codex = Key::new(Kind::Codex, Default::default(), None);
        let claude = Key::new(Kind::Claude, Default::default(), None);

        let check = |cx: &mut gpui::VisualTestContext, busy: bool, spinning: bool| {
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(2));
            cx.run_until_parked();
            cx.update(|_, cx| assert_eq!(crate::pulse::running(cx), spinning));
            view.update(cx, |footer, cx| {
                use gpui::Element;
                let button = footer.refresh_button(cx);
                assert_eq!(button.a11y_role(), Some(Role::Button));
                let mut node = gpui::accesskit::Node::new(Role::Button);
                button.write_a11y_info(&mut node);
                assert_eq!(node.label(), Some("Refresh usage"));
                assert_eq!(
                    node.description(),
                    if busy { Some("Refreshing usage") } else { None }
                );
            });
        };

        // Idle: not spinning, no pulse wakeups.
        check(cx, false, false);

        // Fetching starts: rotates and sets "Refreshing usage".
        data.update(cx, |data, cx| {
            data.set_usage_fetching(codex.clone(), true, cx)
        });
        check(cx, true, true);

        // Reduced motion stops the pulse while keeping the accessible description.
        cx.update(|_, cx| cx.set_reduce_motion(true));
        view.update(cx, |_, cx| cx.notify());
        check(cx, true, false);
        cx.update(|_, cx| cx.set_reduce_motion(false));
        view.update(cx, |_, cx| cx.notify());
        check(cx, true, true);

        // Switching to a provider that is not fetching stops spinning immediately.
        view.update(cx, |footer, cx| {
            footer.context(
                Kind::Claude,
                Default::default(),
                None,
                "/fixture".into(),
                None,
                cx,
            );
        });
        check(cx, false, false);

        // Fetching Claude spins again, then completing parks the pulse cleanly.
        data.update(cx, |data, cx| {
            data.set_usage_fetching(claude.clone(), true, cx)
        });
        check(cx, true, true);
        data.update(cx, |data, cx| {
            data.set_usage_entry(claude.clone(), Snapshot::default(), cx)
        });
        check(cx, false, false);
    }

    #[gpui::test]
    fn turn_refresh_debounces_coalesces_and_respects_cooldown(cx: &mut gpui::TestAppContext) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        cx.update(|cx| {
            crate::accounts::install(store, cx);
            let data = crate::accounts::get(cx).unwrap();
            data.update(cx, |data, _| {
                data.set_usage_fetcher(Arc::new(move |_, _, _| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(Snapshot {
                        updated_at: monocode_core::time::now_ms() as i64,
                        ..Default::default()
                    })
                }));
            });
        });

        // Unsupported provider triggers nothing.
        cx.update(|cx| schedule_turn_refresh(Kind::Cursor, Default::default(), None, cx));
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Rapid turn completions for the same provider coalesce into one fetch.
        for _ in 0..4 {
            cx.update(|cx| schedule_turn_refresh(Kind::Claude, Default::default(), None, cx));
            cx.executor().advance_clock(Duration::from_millis(400));
            cx.run_until_parked();
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "debounce must hold until the burst settles"
        );
        cx.executor().advance_clock(TURN_REFRESH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Another turn completion inside the cooldown window is skipped.
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.update(|cx| schedule_turn_refresh(Kind::Claude, Default::default(), None, cx));
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "turn completions inside cooldown must not spam usage fetches"
        );

        // Once the cooldown elapses, the next turn completion refreshes again.
        cx.executor().advance_clock(TURN_REFRESH_COOLDOWN);
        cx.update(|cx| schedule_turn_refresh(Kind::Claude, Default::default(), None, cx));
        cx.executor().advance_clock(TURN_REFRESH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Antigravity quota-scoped turns also auto-refresh after debounce.
        cx.update(|cx| {
            schedule_turn_refresh(
                Kind::Antigravity,
                Default::default(),
                Some("claude-opus-5-5-high"),
                cx,
            )
        });
        cx.executor().advance_clock(TURN_REFRESH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // A manual refresh during the debounce window cancels the pending auto-refresh.
        cx.executor().advance_clock(TURN_REFRESH_COOLDOWN);
        cx.update(|cx| schedule_turn_refresh(Kind::Claude, Default::default(), None, cx));
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.update(|cx| {
            let key = Key::new(Kind::Claude, Default::default(), None);
            cancel_turn_refresh(&key, cx);
            crate::accounts::get(cx)
                .unwrap()
                .update(cx, |data, cx| data.refresh(key, true, cx));
        });
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "manual refresh must cancel any queued turn refresh instead of double-fetching"
        );
        cx.update(|cx| {
            assert!(
                cx.global::<TurnRefreshQueue>().pending.is_empty(),
                "turn refresh queue must leave zero pending timers when idle"
            );
        });
    }

    #[gpui::test]
    fn focus_refresh_respects_cooldown_and_has_zero_idle_wakeups(cx: &mut gpui::TestAppContext) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        cx.update(|cx| {
            bind(cx);
            crate::accounts::install(store, cx);
            let data = crate::accounts::get(cx).unwrap();
            data.update(cx, |data, _| {
                data.set_usage_fetcher(Arc::new(move |_, _, _| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(Snapshot {
                        updated_at: monocode_core::time::now_ms() as i64,
                        ..Default::default()
                    })
                }));
            });
        });
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| UsageFooter::new(Kind::Claude, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "initial mount fetch");

        // Rapid Alt-Tabbing within cooldown triggers zero extra fetches.
        for _ in 0..5 {
            cx.executor().advance_clock(Duration::from_secs(10));
            window
                .update(cx, |footer, _, cx| footer.refresh_on_focus(cx))
                .unwrap();
            cx.run_until_parked();
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "rapid focus changes inside 5m cooldown must not refetch"
        );

        // Idle time without focus or turn events causes ZERO idle wakeups or refreshes
        // (past the 5m focus cooldown, well under AccountData's 15m REFRESH_INTERVAL).
        cx.executor().advance_clock(Duration::from_secs(600));
        cx.run_until_parked();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "idle app without focus/turn events must have zero auto-refresh wakeups"
        );
        cx.update(|cx| {
            assert!(
                !cx.has_global::<TurnRefreshQueue>()
                    || cx.global::<TurnRefreshQueue>().pending.is_empty(),
                "no lingering background refresh tasks when idle"
            );
        });

        // Regaining focus after >= FOCUS_REFRESH_COOLDOWN triggers exactly one refresh.
        window
            .update(cx, |footer, _, cx| footer.refresh_on_focus(cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "stale snapshot refreshes once on focus regain"
        );

        // Immediate second focus event is gated by the refreshed cooldown.
        cx.executor().advance_clock(Duration::from_secs(1));
        window
            .update(cx, |footer, _, cx| footer.refresh_on_focus(cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
