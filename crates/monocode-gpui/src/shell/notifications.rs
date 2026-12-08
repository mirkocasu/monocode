//! Hosts the notification stack and routes native clicks.
use super::{Shell, session_groups::local_reminder_label};
use crate::{
    conversation::Conversation,
    notifications::{
        app_update::{self, WhatsNew, WhatsNewEvent},
        approvals::{self, ApprovalNotices, SessionInputs},
        delivery::{self, Permission, Target},
        errors, file_error,
        github_activity::{self, GithubActivity, GithubActivityEvent},
        harness_updates::{HarnessUpdates, HarnessUpdatesEvent},
        layout_notice,
        linked_activity::{LinkedActivity, LinkedActivityEvent},
        platform, reminders,
        updater::{self, Event as UpdaterEvent, Updater},
    },
    schedule::{self, Next, Rule},
    store::{Database, locked},
    ui::{AnchorSlot, icon_button},
    workspace::Workspace,
};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, MouseButton, Subscription, Window,
    div, px,
};
use monocode_core::{provider::Kind, store::Session, util::paths::basename};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

const LINKED_POLL_INTERVAL: Duration = Duration::from_secs(60);

#[cfg(test)]
#[derive(Default)]
pub(super) struct NoticeProbe {
    pub(super) chats_inspected: usize,
    pub(super) deadline_ticks: usize,
    pub(super) presence_ticks: usize,
    pub(super) linked_polls: usize,
    pub(super) delivered: Vec<(i64, String, String)>,
}

pub(super) struct State {
    pub region: AnchorSlot,
    pub harness: Entity<HarnessUpdates>,
    pub approvals: Entity<ApprovalNotices>,
    pub reminders: Entity<reminders::View>,
    pub updater: Entity<Updater>,
    pub file_error: Option<String>,
    pub installed: Option<String>,
    pub reminder_error: Option<String>,
    pub github: Entity<GithubActivity>,
    linked: HashMap<i64, (Entity<LinkedActivity>, Subscription)>,
    linked_seen_ready: bool,
    linked_poll_active: bool,
    linked_last_poll: Option<Instant>,
    linked_revisions: HashMap<String, i64>,
    linked_primed: bool,
    linked_started_at: u64,
    linked_seen_writes: Option<gpui::Task<()>>,
    pub(super) whats_new: Option<(Entity<WhatsNew>, Subscription, FocusHandle)>,
    permission: Permission,
    permission_probe: Option<gpui::Task<()>>,
    /// Badge-only authorization request, awaited to repaint an early badge.
    badge_probe: Option<gpui::Task<()>>,
    clicks: Option<gpui::Task<()>>,
    announcements: approvals::InputAnnouncements,
    chats: BTreeMap<i64, SessionInputs>,
    mono_chats: HashMap<i64, Entity<Conversation>>,
    /// True while `Monos` is calling into `Shell`, so badge/chat lookups must
    /// not re-enter `self.monos.read(cx)`.
    pub(super) in_mono_call: bool,
    focus_subscriptions: HashMap<i64, [Subscription; 2]>,
    responding: HashSet<i64>,
    /// The answer each session last announced, so a yield that repeats with no
    /// new answer, and the real end after it, announce nothing.
    pub(super) announced: HashMap<i64, (usize, usize, usize)>,
    /// Sessions whose announced answer was still unseen when work resumed: the
    /// same answer settling again gets its Done mark back.
    pub(super) resumed_unseen: HashSet<i64>,
    /// Sessions whose last turn finished and the user has not looked at yet.
    pub(super) finished: HashSet<i64>,
    sequence: u64,
    badge: usize,
    sounds_enabled: bool,
    sounds_enabled_at: u64,
    deadline_job: Option<schedule::JobId>,
    presence_job: Option<schedule::JobId>,
    github_job: Option<schedule::JobId>,
    #[cfg(test)]
    pub(super) probe: NoticeProbe,
}

impl State {
    pub(super) fn new(workspace: &Workspace, store: Database, cx: &mut Context<Shell>) -> Self {
        Self {
            region: AnchorSlot::default(),
            harness: cx
                .new(|cx| HarnessUpdates::new(workspace.preferences.hidden_providers.clone(), cx)),
            approvals: cx.new(|_| ApprovalNotices::default()),
            reminders: cx.new(|_| reminders::View::default()),
            updater: updater::shared(store, cx),
            file_error: None,
            installed: None,
            reminder_error: None,
            github: cx.new(|_| GithubActivity::new(HashMap::new())),
            linked: HashMap::new(),
            linked_seen_ready: false,
            linked_poll_active: false,
            linked_last_poll: None,
            linked_revisions: HashMap::new(),
            linked_primed: false,
            linked_started_at: monocode_core::time::now_ms(),
            linked_seen_writes: None,
            whats_new: None,
            permission: Permission::Unsupported,
            permission_probe: None,
            badge_probe: None,
            clicks: None,
            announcements: Default::default(),
            chats: BTreeMap::new(),
            mono_chats: HashMap::new(),
            in_mono_call: false,
            focus_subscriptions: HashMap::new(),
            responding: HashSet::new(),
            announced: HashMap::new(),
            resumed_unseen: HashSet::new(),
            finished: HashSet::new(),
            sequence: 0,
            badge: 0,
            sounds_enabled: workspace.preferences.sounds,
            sounds_enabled_at: 0,
            deadline_job: None,
            presence_job: None,
            github_job: None,
            #[cfg(test)]
            probe: NoticeProbe::default(),
        }
    }
}

impl Shell {
    pub(super) fn app_update_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.notification_state;
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .when_some(state.installed.as_deref(), |d, version| {
                let open_version = version.to_owned();
                d.child(div().mx_2().mt_2().child(app_update::installed_notice(
                    version,
                    cx.listener(move |this, _, _, cx| {
                        this.open_whats_new(open_version.clone(), cx);
                    }),
                    cx.listener(|this, _, _, cx| {
                        this.notification_state.installed = None;
                        this.invalidate_chrome(cx);
                        cx.notify();
                    }),
                )))
            })
            .when(state.updater.read(cx).actionable(), |d| {
                d.child(
                    div()
                        .mx_2()
                        .mt_2()
                        .child(updater::row(state.updater.clone(), cx)),
                )
            })
            .into_any_element()
    }
    pub(super) fn refresh_notification_permission(&mut self, cx: &mut Context<Self>) {
        self.probe_notification_permission(platform::permission(), cx);
    }

    fn probe_notification_permission(
        &mut self,
        answer: async_channel::Receiver<Permission>,
        cx: &mut Context<Self>,
    ) {
        self.notification_state.permission_probe = Some(cx.spawn(async move |this, cx| {
            if let Ok(permission) = answer.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.notification_state.permission = permission;
                    // macOS drops badge writes made before the grant, and the
                    // cached count does not change on its own: resend it.
                    platform::set_dock_badge(this.notification_state.badge);
                    cx.notify();
                });
            }
        }));
    }

    pub(super) fn sync_notification_preferences(&mut self, cx: &mut Context<Self>) {
        self.refresh_notification_permission(cx);
        let sounds = self.workspace.preferences.sounds;
        if self.notification_state.sounds_enabled != sounds {
            self.notification_state.sounds_enabled = sounds;
            if sounds {
                self.notification_state.sounds_enabled_at = monocode_core::time::now_ms();
            }
        }
        self.sync_approval_notices(cx);
        self.sync_reminder_notices(cx);
        self.sync_linked_activity(cx);
        self.reschedule_notification_deadlines(cx);
    }

    pub(super) fn notification_session_changed(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(view) = self.notification_chat(id, cx) else {
            self.forget_notification_session(id, cx);
            return;
        };
        if github_activity::has_linked_item(view.read(cx).summary()) {
            self.ensure_linked_polling(cx);
        }
        self.update_chat_inputs(&view, cx);
        let chat = view.read(cx);
        if chat.responding() {
            self.notification_state.responding.insert(id);
            self.reconcile_dock_badge(cx);
            self.sync_approval_notices(cx);
            return;
        }
        // A yield to background tasks finishes the answer just as the turn's
        // end does. The id leaves `responding` there, so the later real end
        // sends nothing more, and a wake that answers again announces anew.
        let ended = self.notification_state.responding.remove(&id)
            && (!chat.is_busy() || chat.background_yielded());
        if ended {
            if chat.notification_was_cancelled()
                || chat.summary().archived
                || !self.sessions.is_live(id)
                || self
                    .monos
                    .as_ref()
                    .is_some_and(|monos| monos.read(cx).is_mono_session(id))
            {
                // Ended with no finish to send, as when stopped.
                self.mobile_turn_ended(id);
            } else if !self.answer_announced(id, cx) {
                let summary = chat.summary().clone();
                let body = chat.notification_reply_body(cx);
                if let Some(key) = chat.notification_answer_key(cx) {
                    self.notification_state.announced.insert(id, key);
                }
                self.deliver_session_notice(
                    &summary,
                    "agentFinished",
                    &body,
                    Some(crate::sound::Cue::Finished),
                    cx,
                );
                self.reconcile_dock_badge(cx);
            }
        }
        self.sync_approval_notices(cx);
    }

    /// Whether the session's latest answer was already announced.
    pub(super) fn answer_announced(&self, id: i64, cx: &gpui::App) -> bool {
        let Some(view) = self.sessions.view(id) else {
            return false;
        };
        let key = view.read(cx).notification_answer_key(cx);
        key.is_some() && self.notification_state.announced.get(&id) == key.as_ref()
    }

    pub(super) fn forget_notification_session(&mut self, id: i64, cx: &mut Context<Self>) {
        self.notification_state.responding.remove(&id);
        self.notification_state.announced.remove(&id);
        self.notification_state.resumed_unseen.remove(&id);
        self.notification_state.finished.remove(&id);
        self.notification_state.chats.remove(&id);
        self.notification_state.mono_chats.remove(&id);
        self.notification_state.focus_subscriptions.remove(&id);
        self.notification_state.announcements.remove_session(id);
        self.notification_state
            .approvals
            .update(cx, |notices, _| notices.remove_session(id));
        if !self.sessions.contains(id) && self.notification_chat(id, cx).is_none() {
            let prefix = format!("{id}:");
            self.notification_state
                .linked_revisions
                .retain(|key, _| !key.starts_with(&prefix));
        }
        self.reconcile_dock_badge(cx);
        self.sync_approval_notices(cx);
        self.sync_linked_activity(cx);
        self.sync_reminder_notices(cx);
        self.reschedule_notification_deadlines(cx);
    }

    pub(super) fn bind_notices(&mut self, cx: &mut Context<Self>) {
        self.bind_linked_activity(cx);
        self.observations.push(
            cx.observe_global::<crate::settings::Preferences>(|this, cx| {
                if this.has_held_mobile_notices() {
                    this.poll_presence(cx);
                }
            }),
        );
        self.observations.push(cx.subscribe(
            &self.notification_state.updater,
            |this, _, event: &UpdaterEvent, cx| {
                if let UpdaterEvent::Error(error) = event {
                    this.error = Some(error.clone());
                }
                this.invalidate_chrome(cx);
                cx.notify();
            },
        ));
        self.observations.push(cx.subscribe(
            &self.notification_state.harness,
            |this, _, event, cx| {
                if let HarnessUpdatesEvent::Updated(kind) = event {
                    for view in this.notification_chats(cx) {
                        if Kind::from_id(&view.read(cx).summary().provider) == *kind {
                            view.update(cx, |view, cx| {
                                view.refresh_models_after_harness_update(cx)
                            });
                        }
                    }
                    this.sync_settings(cx);
                }
                cx.notify();
            },
        ));
        self.observations.push(cx.subscribe(
            &self.notification_state.approvals,
            |this, _, event, cx| match event {
                approvals::Action::OpenSession { session_id } => {
                    this.open_notice_target(Target::Session(*session_id), cx);
                }
                approvals::Action::Decide {
                    session_id,
                    request_id,
                    decision,
                } => {
                    if let Some(view) = this.notification_chat(*session_id, cx) {
                        view.update(cx, |view, cx| {
                            view.decide_notification_request(request_id, decision.clone(), cx);
                        });
                    }
                    cx.notify();
                }
            },
        ));
        self.observations.push(cx.subscribe(
            &self.notification_state.reminders,
            |this, _, event, cx| match event {
                reminders::Action::Open { session_id, due_at } => this.open_notice_target(
                    Target::Reminder {
                        session_id: *session_id,
                        due_at: *due_at,
                    },
                    cx,
                ),
                reminders::Action::Dismiss { session_id, due_at } => {
                    this.clear_notification_reminder(*session_id, *due_at, cx)
                }
                reminders::Action::Snooze {
                    session_id,
                    expected_due_at,
                    due_at,
                } => this.snooze_notification_reminder(*session_id, *expected_due_at, *due_at, cx),
                reminders::Action::Retry => this.reload_notification_reminders(cx),
                reminders::Action::OpenSettings => {
                    cx.spawn(async move |this, cx| {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.open_settings(crate::settings::Section::General, window, cx)
                        });
                    })
                    .detach();
                }
            },
        ));
        if let Some(monos) = self.monos.clone() {
            self.observations.push(cx.subscribe(
                &monos,
                |this, _, _: &crate::monos::NotificationChanged, cx| {
                    this.sync_mono_notification_inputs(cx);
                    cx.notify()
                },
            ));
            self.observations.push(cx.subscribe(
                &monos,
                |this, _, event: &crate::monos::NotificationPosted, cx| {
                    this.notify_mobile_post(event.session, &event.body, cx)
                },
            ));
            self.observations.push(cx.subscribe(
                &monos,
                |this, _, event: &crate::monos::NotificationFinished, cx| {
                    if !event.was_cancelled && !event.habit && !event.summary.archived {
                        this.deliver_session_notice(
                            &event.summary,
                            "agentFinished",
                            &event.body,
                            Some(crate::sound::Cue::Finished),
                            cx,
                        );
                        this.reconcile_dock_badge(cx);
                    }
                },
            ));
        }
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            locked(&store).and_then(|store| app_update::consume_installed_update(&store))
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Some(version)) = work.await {
                let _ = this.update(cx, |this, cx| {
                    this.notification_state.installed = Some(version);
                    this.invalidate_chrome(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn start_native_notifications(&mut self, cx: &mut Context<Self>) {
        platform::set_dock_badge(0);
        // macOS 12+ ignores Dock badges until the app has been granted the
        // badge option, which the Notifications toggle may never have asked for.
        self.notification_state.badge_probe =
            platform::request_badge_authorization().map(|answer| {
                cx.spawn(async move |this, cx| {
                    if let Ok(Permission::Granted) = answer.recv().await {
                        let _ = this.update(cx, |this, _| {
                            platform::set_dock_badge(this.notification_state.badge);
                        });
                    }
                })
            });
        if platform::initialize() {
            self.notification_state.permission = Permission::Prompt;
            // A stored toggle means the user opted in; macOS stays undecided
            // until the app asks, and until then banners and the badge stay off.
            let answer = if self.workspace.preferences.notifications {
                platform::request_permission()
            } else {
                platform::permission()
            };
            self.probe_notification_permission(answer, cx);
        }
        self.notification_state.badge = 0;
        self.sync_all_notification_inputs(cx);
        self.sync_reminder_notices(cx);
        let clicks = platform::clicks_received();
        self.notification_state.clicks = Some(cx.spawn(async move |this, cx| {
            while let Ok(target) = clicks.recv().await {
                if this
                    .update(cx, |this, cx| this.open_notice_target(target, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
        let deadline_job = schedule::every(
            cx,
            Duration::from_secs(1),
            Rule::Always,
            |this: &mut Self, _, cx| {
                #[cfg(test)]
                {
                    this.notification_state.probe.deadline_ticks += 1;
                }
                this.poll_reminders(cx);
                this.sync_approval_notices(cx);
                this.sync_reminder_notices(cx);
                this.next_notification_wait(monocode_core::time::now_ms())
            },
        );
        self.notification_state.deadline_job = Some(deadline_job);
        schedule::wake(deadline_job, cx);
        let presence_job = schedule::every(
            cx,
            Duration::from_secs(1),
            Rule::Always,
            |this: &mut Self, _, cx| {
                if !this.has_held_mobile_notices() {
                    return Next::Idle;
                }
                #[cfg(test)]
                {
                    this.notification_state.probe.presence_ticks += 1;
                }
                this.poll_presence(cx);
                if this.has_held_mobile_notices() {
                    Next::Every
                } else {
                    Next::Idle
                }
            },
        );
        self.notification_state.presence_job = Some(presence_job);
        schedule::wake(presence_job, cx);
        let github_job = schedule::every(
            cx,
            LINKED_POLL_INTERVAL,
            Rule::Always,
            |this: &mut Self, _, cx| {
                let active = this.has_linked_sessions(cx);
                this.notification_state.linked_poll_active = active;
                if !active {
                    return Next::Idle;
                }
                let now = cx.background_executor().now();
                if let Some(wait) = this
                    .notification_state
                    .linked_last_poll
                    .map(|at| (at + LINKED_POLL_INTERVAL).saturating_duration_since(now))
                    .filter(|wait| !wait.is_zero())
                {
                    return Next::After(wait);
                }
                if this.poll_linked_activity(cx) {
                    this.notification_state.linked_last_poll = Some(now);
                }
                Next::After(LINKED_POLL_INTERVAL)
            },
        );
        self.notification_state.github_job = Some(github_job);
    }

    pub(super) fn reschedule_notification_deadlines(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.notification_state.deadline_job {
            schedule::wake(job, cx);
        }
    }

    pub(super) fn wake_mobile_presence(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.notification_state.presence_job {
            schedule::wake(job, cx);
        }
    }

    pub(super) fn wake_linked_activity(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.notification_state.github_job {
            schedule::wake(job, cx);
        }
    }

    pub(super) fn ensure_linked_polling(&mut self, cx: &mut Context<Self>) {
        if self.notification_state.linked_seen_ready && !self.notification_state.linked_poll_active
        {
            self.notification_state.linked_poll_active = true;
            self.notification_state.linked_last_poll = None;
            self.wake_linked_activity(cx);
        }
    }

    fn next_notification_deadline(&self, now: u64) -> Option<u64> {
        let reminder = self
            .notification_state
            .reminder_error
            .is_none()
            .then(|| {
                self.reminders
                    .iter()
                    .filter(|reminder| reminder.fired_at.is_none())
                    .map(|reminder| reminder.due_at)
                    .min()
            })
            .flatten();
        let rule =
            delivery::next_rule_deadline(&self.workspace.preferences.project_notifications, now);
        [reminder, rule].into_iter().flatten().min()
    }

    fn next_notification_wait(&self, now: u64) -> Next {
        match self.next_notification_deadline(now) {
            Some(at) => Next::After(Duration::from_millis(at.saturating_sub(now).max(1))),
            None => Next::Idle,
        }
    }

    pub(super) fn notification_chats(&self, cx: &App) -> Vec<Entity<Conversation>> {
        let mut views: Vec<_> = self
            .sessions
            .live_views()
            .map(|(_, view)| view.clone())
            .collect();
        if let Some(monos) = &self.monos {
            views.extend(monos.read(cx).all_notification_chats(cx));
        }
        let mut seen = HashSet::new();
        views.retain(|view| seen.insert(view.read(cx).summary().id));
        views.sort_by_key(|view| view.read(cx).summary().id);
        views
    }

    pub(super) fn notification_chat(&self, id: i64, cx: &App) -> Option<Entity<Conversation>> {
        self.sessions
            .view(id)
            .cloned()
            .or_else(|| self.notification_state.mono_chats.get(&id).cloned())
            .or_else(|| {
                (!self.notification_state.in_mono_call)
                    .then(|| self.monos.as_ref()?.read(cx).notification_entity(id, cx))
                    .flatten()
            })
    }

    fn build_chat_inputs(&self, chat: &Conversation, cx: &App) -> SessionInputs {
        let id = chat.summary().id;
        let conversation_focused = self
            .notification_state
            .chats
            .get(&id)
            .is_some_and(|prev| prev.conversation_focused);
        SessionInputs {
            session_id: id,
            title: chat.display_title().to_owned(),
            provider: chat.summary().provider.clone(),
            harness: Kind::from_id(&chat.summary().provider).label().to_owned(),
            cwd: chat.summary().cwd.clone(),
            pending: chat.pending_notification_inputs(cx),
            inbox_ask: false,
            orchestration_worker: self.orchestration_worker(id),
            conversation_focused,
        }
    }

    fn update_chat_inputs(&mut self, view: &Entity<Conversation>, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.notification_state.probe.chats_inspected += 1;
        }
        let inputs = self.build_chat_inputs(view.read(cx), cx);
        let id = inputs.session_id;
        self.notification_state
            .approvals
            .update(cx, |notices, _| notices.track_session(&inputs));
        let announced = self
            .notification_state
            .announcements
            .reconcile_session(&inputs);
        self.notification_state.chats.insert(id, inputs);
        self.reconcile_dock_badge(cx);
        if let Some(input) = announced {
            let summary = view.read(cx).summary().clone();
            let body = approvals::notice_body(&input);
            self.deliver_session_notice(
                &summary,
                "agentInput",
                &body,
                Some(crate::sound::Cue::Input),
                cx,
            );
        }
    }

    /// Drop completion marks the user has already seen, then push the badge:
    /// one count per session that waits for input or finished unseen. Call it
    /// after any event that changes either side; render is not guaranteed.
    pub(super) fn reconcile_dock_badge(&mut self, cx: &mut Context<Self>) {
        if self.notification_state.in_mono_call {
            cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |this, cx| this.reconcile_dock_badge(cx));
            })
            .detach();
            return;
        }
        let finished_ids: Vec<i64> = self.notification_state.finished.iter().copied().collect();
        for id in finished_ids {
            let seen = self.notification_chat(id, cx).is_some_and(|view| {
                let chat = view.read(cx);
                chat.responding()
                    || chat.summary().archived
                    || self
                        .monos
                        .as_ref()
                        .is_some_and(|monos| monos.read(cx).floating_shows_session(id, cx))
                    || (self.window_active && self.notice_session_visible(id, cx))
            });
            if seen {
                self.notification_state.finished.remove(&id);
            }
        }
        let finished = &self.notification_state.finished;
        let badge = delivery::dock_badge_count(
            self.notification_state
                .chats
                .iter()
                .filter(|&(&id, _)| {
                    self.notification_chat(id, cx)
                        .is_none_or(|view| !view.read(cx).summary().archived)
                })
                .map(|(&id, inputs)| {
                    let pending = !inputs.pending.is_empty()
                        || self
                            .notification_chat(id, cx)
                            .is_some_and(|v| v.read(cx).has_pending_notification_inputs());
                    (id, pending || finished.contains(&id))
                })
                .chain(finished.iter().copied().map(|id| (id, true))),
        );
        if badge != self.notification_state.badge {
            self.notification_state.badge = badge;
            platform::set_dock_badge(badge);
        }
    }

    fn sync_all_notification_inputs(&mut self, cx: &mut Context<Self>) {
        for view in self.notification_chats(cx) {
            self.update_chat_inputs(&view, cx);
        }
        self.sync_approval_notices(cx);
    }

    fn sync_mono_notification_inputs(&mut self, cx: &mut Context<Self>) {
        let views = self
            .monos
            .as_ref()
            .map(|m| m.read(cx).all_notification_chats(cx))
            .unwrap_or_default();
        let next_chats: HashMap<i64, Entity<Conversation>> = views
            .iter()
            .map(|v| (v.read(cx).summary().id, v.clone()))
            .collect();
        let stale: Vec<i64> = self
            .notification_state
            .mono_chats
            .keys()
            .copied()
            .filter(|id| !next_chats.contains_key(id) && !self.sessions.is_live(*id))
            .collect();
        self.notification_state.mono_chats = next_chats;
        for id in stale {
            self.notification_state.finished.remove(&id);
            self.notification_state.chats.remove(&id);
            self.notification_state.focus_subscriptions.remove(&id);
            self.notification_state.announcements.remove_session(id);
            self.notification_state
                .approvals
                .update(cx, |notices, _| notices.remove_session(id));
        }
        for view in views {
            if github_activity::has_linked_item(view.read(cx).summary()) {
                self.ensure_linked_polling(cx);
            }
            self.update_chat_inputs(&view, cx);
        }
        self.reconcile_dock_badge(cx);
        self.sync_approval_notices(cx);
    }

    fn chat_composer_focused(&self, id: i64, window: &Window, cx: &App) -> bool {
        let visible = self.notice_session_visible(id, cx);
        let mono_visible = self.mono_active(cx) && visible;
        // A Mono split pane keeps its pane id in `active`, not the chat id.
        let focused = self.workspace.active == Some(id)
            || self
                .workspace
                .active
                .and_then(|pane| self.mono_pane_chat_id(pane, cx))
                == Some(id);
        self.window_active
            && (focused || mono_visible)
            && visible
            && self
                .notification_chat(id, cx)
                .is_some_and(|view| view.read(cx).composer_focused(window, cx))
    }

    fn update_chat_focus(&mut self, id: i64, window: &Window, cx: &mut Context<Self>) {
        let focused = self.chat_composer_focused(id, window, cx);
        if let Some(entry) = self.notification_state.chats.get_mut(&id)
            && entry.conversation_focused != focused
        {
            entry.conversation_focused = focused;
            self.sync_approval_notices(cx);
        }
    }

    pub(super) fn sync_notice_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending_ids: Vec<i64> = self
            .notification_state
            .chats
            .values()
            .filter(|s| !s.pending.is_empty())
            .map(|s| s.session_id)
            .collect();
        if pending_ids.is_empty() {
            self.notification_state.focus_subscriptions.clear();
            return;
        }
        self.notification_state
            .focus_subscriptions
            .retain(|id, _| pending_ids.contains(id));
        let mut changed = false;
        for id in pending_ids {
            if !self
                .notification_state
                .focus_subscriptions
                .contains_key(&id)
                && let Some(view) = self.notification_chat(id, cx)
            {
                let handle = view.read(cx).input().focus_handle(cx);
                let focus_in = cx.on_focus_in(&handle, window, move |this, window, cx| {
                    this.update_chat_focus(id, window, cx);
                });
                let blur = cx.on_blur(&handle, window, move |this, window, cx| {
                    this.update_chat_focus(id, window, cx);
                });
                self.notification_state
                    .focus_subscriptions
                    .insert(id, [focus_in, blur]);
            }
            let focused = self.chat_composer_focused(id, window, cx);
            if let Some(entry) = self.notification_state.chats.get_mut(&id)
                && entry.conversation_focused != focused
            {
                entry.conversation_focused = focused;
                changed = true;
            }
        }
        if changed {
            self.sync_approval_notices(cx);
        }
    }

    pub(super) fn sync_approval_notices(&mut self, cx: &mut Context<Self>) {
        let now = monocode_core::time::now_ms();
        let prefs = &self.workspace.preferences;
        let chats = &self.notification_state.chats;
        self.notification_state.approvals.update(cx, |notices, cx| {
            notices.sync_sessions(
                chats.values(),
                |session, at| {
                    let occurred = at
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        .min(u64::MAX as u128) as u64;
                    delivery::allows_path(
                        &prefs.project_notifications,
                        &prefs.notification_projects,
                        &session.cwd,
                        "agentInput",
                        Some(occurred),
                        now,
                    )
                },
                cx,
            );
        });
    }

    pub(super) fn sync_reminder_notices(&mut self, cx: &mut Context<Self>) {
        let now = monocode_core::time::now_ms();
        let prefs = &self.workspace.preferences;
        let due = self
            .reminders
            .iter()
            .filter(|r| r.due_at <= now)
            .filter_map(|r| {
                let summary = self.sessions.summary(r.session_id)?;
                delivery::allows_path(
                    &prefs.project_notifications,
                    &prefs.notification_projects,
                    &summary.cwd,
                    "reminders",
                    Some(r.due_at),
                    now,
                )
                .then(|| reminders::Snapshot {
                    session_id: r.session_id,
                    due_at: r.due_at,
                    title: summary.title.clone(),
                    project: basename(&summary.cwd),
                    time_label: local_reminder_label(r.due_at),
                })
            })
            .collect();
        let error = self.notification_state.reminder_error.clone();
        self.notification_state.reminders.update(cx, |notices, cx| {
            notices.sync(due, error, prefs.notifications, cx)
        });
    }

    /// True when the user can actually see this session's chat right now.
    pub(super) fn notice_session_visible(&self, id: i64, cx: &App) -> bool {
        if self.page_open() {
            return false;
        }
        if self.mono_active(cx) {
            return self.monos.as_ref().is_some_and(|monos| {
                let monos = monos.read(cx);
                monos.active_notification_session(cx) == Some(id)
                    || (self.workspace.right_panel_open && monos.routed_session() == Some(id))
            });
        }
        self.workspace.active_tab().is_some_and(|tab| {
            self.workspace
                .layout(tab)
                .leaf_ids()
                .into_iter()
                .any(|pane| {
                    (self.workspace.session_for_pane(pane) == id
                        && self
                            .review_state(pane, cx)
                            .is_none_or(|review| !review.chat_hidden)
                        || self.mono_pane_chat_id(pane, cx) == Some(id))
                        && !self.workspace.is_detached_pane(pane)
                })
        })
    }

    /// A Mono split pane shows its Mono's chat, which `session_for_pane`
    /// cannot map: the pane carries the Mono id, not the chat session id.
    fn mono_pane_chat_id(&self, pane: i64, cx: &App) -> Option<i64> {
        let mono = self.mono_pane_id(pane)?;
        Some(
            self.monos
                .as_ref()?
                .read(cx)
                .open_chat(mono)?
                .read(cx)
                .summary()
                .id,
        )
    }

    pub(super) fn deliver_session_notice(
        &mut self,
        summary: &Session,
        category: &str,
        body: &str,
        cue: Option<crate::sound::Cue>,
        cx: &mut Context<Self>,
    ) {
        if category == "agentFinished" {
            self.notification_state.finished.insert(summary.id);
        }
        #[cfg(test)]
        self.notification_state.probe.delivered.push((
            summary.id,
            category.to_owned(),
            body.to_owned(),
        ));
        self.notify_mobile(summary, category, body, cx);
        self.dispatch_notice(
            summary,
            category,
            Target::Session(summary.id),
            body,
            cue,
            cx,
        );
    }

    pub(super) fn deliver_reminder_notice(&mut self, id: i64, due_at: u64, cx: &mut Context<Self>) {
        if let Some(summary) = self.sessions.summary(id).cloned() {
            self.dispatch_notice(
                &summary,
                "reminders",
                Target::Reminder {
                    session_id: id,
                    due_at,
                },
                &summary.title,
                None,
                cx,
            );
        }
    }

    fn dispatch_notice(
        &mut self,
        summary: &Session,
        category: &str,
        target: Target,
        body: &str,
        cue: Option<crate::sound::Cue>,
        cx: &mut Context<Self>,
    ) {
        let now = monocode_core::time::now_ms();
        let occurred = match target {
            Target::Session(_) => now,
            Target::Reminder { due_at, .. } => due_at,
        };
        let prefs = &self.workspace.preferences;
        if !delivery::allows_path(
            &prefs.project_notifications,
            &prefs.notification_projects,
            &summary.cwd,
            category,
            Some(occurred),
            now,
        ) {
            return;
        }
        let notify = delivery::should_notify(
            prefs.notifications,
            self.notification_state.permission,
            self.window_active,
            category != "reminders" && self.notice_session_visible(summary.id, cx),
        );
        if !notify {
            if prefs.sounds
                && occurred >= self.notification_state.sounds_enabled_at
                && let Some(cue) = cue
            {
                crate::sound::play(cue, cx);
            }
            return;
        }
        self.notification_state.sequence = self.notification_state.sequence.wrapping_add(1);
        let body = if body.trim().is_empty() && category == "agentFinished" {
            format!("{} finished", Kind::from_id(&summary.provider).label())
        } else {
            body.to_owned()
        };
        let receiver = platform::show(platform::Notification {
            tag: target.tag(self.notification_state.sequence),
            subtitle: if category == "reminders" {
                "Session reminder".into()
            } else {
                summary.title.clone()
            },
            body: delivery::clip_body(&body),
            sound: prefs.sounds,
        });
        let directory = summary.cwd.clone();
        let category = category.to_owned();
        let work = cx.background_executor().spawn(async move {
            receiver
                .recv_timeout(Duration::from_secs(5))
                .ok()
                .is_some_and(|result| result.is_ok())
        });
        cx.spawn(async move |this, cx| {
            let accepted = work.await;
            let _ = this.update(cx, |this, cx| {
                let now = monocode_core::time::now_ms();
                let prefs = &this.workspace.preferences;
                if !accepted
                    && prefs.sounds
                    && occurred >= this.notification_state.sounds_enabled_at
                    && delivery::allows_path(
                        &prefs.project_notifications,
                        &prefs.notification_projects,
                        &directory,
                        &category,
                        Some(occurred),
                        now,
                    )
                    && let Some(cue) = cue
                {
                    crate::sound::play(cue, cx);
                }
            });
        })
        .detach();
    }

    fn open_notice_target(&mut self, target: Target, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let _ = this.update_in(cx, |this, window, cx| {
                let id = match target {
                    Target::Session(id) => id,
                    Target::Reminder { session_id, due_at } => {
                        this.clear_notification_reminder(session_id, due_at, cx);
                        session_id
                    }
                };
                this.close_settings(window, cx);
                this.leave_app_views(cx);
                this.leave_app_search(cx);
                if let Some(monos) = this.monos.clone()
                    && monos.update(cx, |m, cx| m.open_notification_session(id, window, cx))
                {
                    window.activate_window();
                    return;
                }
                // Habit runs share their live Conversation with the Mono
                // manager. Adopt that entity so controls answer the running
                // provider, rather than constructing a disconnected history.
                if !this.sessions.is_live(id)
                    && let Some(view) = this.notification_chat(id, cx)
                {
                    this.wire_session(view, cx);
                }
                if this.sessions.contains(id) {
                    // `open` normally dismisses today's due reminder. A stale
                    // OS target must preserve a newer occurrence instead.
                    let newer = match target {
                        Target::Reminder { due_at, .. } => this
                            .reminders
                            .iter()
                            .find(|r| r.session_id == id && r.due_at != due_at)
                            .cloned(),
                        _ => None,
                    };
                    if newer.is_some() {
                        this.reminders.retain(|r| r.session_id != id);
                    }
                    this.close_settings(window, cx);
                    this.open(id, window, cx);
                    if let Some(newer) = newer {
                        this.reminders.push(newer);
                    }
                    window.activate_window();
                }
            });
        })
        .detach();
    }

    pub(super) fn clear_notification_reminder(
        &mut self,
        id: i64,
        expected: u64,
        cx: &mut Context<Self>,
    ) {
        let removed = self
            .reminders
            .iter()
            .find(|r| r.session_id == id && r.due_at == expected)
            .cloned();
        self.reminders
            .retain(|r| !(r.session_id == id && r.due_at == expected));
        platform::dismiss(
            &Target::Reminder {
                session_id: id,
                due_at: expected,
            }
            .tag(0),
        );
        let task = self
            .store
            .write(cx, move |s| s.clear_reminders(&[id], Some(expected)));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Err(error) => {
                        if let Some(removed) = removed
                            && !this.reminders.iter().any(|r| r.session_id == id)
                        {
                            this.reminders.push(removed);
                        }
                        this.notification_state.reminder_error = Some(error);
                    }
                    Ok(()) => this.notification_state.reminder_error = None,
                }
                this.invalidate_chrome(cx);
                this.sync_reminder_notices(cx);
                this.reschedule_notification_deadlines(cx);
                cx.notify();
            });
        })
        .detach();
        self.sync_reminder_notices(cx);
        self.reschedule_notification_deadlines(cx);
        self.invalidate_chrome(cx);
        cx.notify();
    }

    fn snooze_notification_reminder(
        &mut self,
        id: i64,
        expected: u64,
        due_at: u64,
        cx: &mut Context<Self>,
    ) {
        if !self
            .reminders
            .iter()
            .any(|r| r.session_id == id && r.due_at == expected)
        {
            return;
        }
        let task = self
            .store
            .write(cx, move |s| s.snooze_reminder_if(id, expected, due_at));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(_) => {
                    platform::dismiss(
                        &Target::Reminder {
                            session_id: id,
                            due_at: expected,
                        }
                        .tag(0),
                    );
                    this.notification_state.reminder_error = None;
                    this.reload_notification_reminders(cx);
                }
                Err(error) => {
                    this.notification_state.reminder_error = Some(error);
                    this.sync_reminder_notices(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn reload_notification_reminders(&mut self, cx: &mut Context<Self>) {
        let expected_snapshot = self.reminders.clone();
        let task = self.store.write(cx, |s| s.reminders());
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(reminders) => {
                        // Preserve a newer optimistic schedule/cancel while its
                        // ordered write waits behind this reload operation.
                        if this.reminders == expected_snapshot {
                            this.reminders = reminders;
                        }
                        this.notification_state.reminder_error = None;
                        this.poll_reminders(cx);
                    }
                    Err(error) => this.notification_state.reminder_error = Some(error),
                }
                this.sync_reminder_notices(cx);
                this.reschedule_notification_deadlines(cx);
                this.invalidate_chrome(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn open_whats_new(&mut self, version: String, cx: &mut Context<Self>) {
        let view = cx.new(|_| WhatsNew::new(version.clone()));
        let weak = view.downgrade();
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            locked(&store).and_then(|store| app_update::recorded_notes(&store, &version))
        });
        cx.spawn(async move |_, cx| {
            if let Ok(Some(body)) = work.await {
                let _ = weak.update(cx, |view, cx| view.set_release_notes(&body, cx));
            }
        })
        .detach();
        let events = cx.subscribe(&view, |this, _, _: &WhatsNewEvent, cx| {
            this.notification_state.whats_new = None;
            cx.notify();
        });
        self.notification_state.whats_new = Some((view, events, cx.focus_handle()));
        cx.notify();
    }

    pub(super) fn notices_overlay(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let archive_undo = self.archive_undo_toast(cx);
        let state = &self.notification_state;
        let mono_error = self.monos.as_ref().and_then(|monos| {
            monos
                .read(cx)
                .error()
                .map(|message| (monos.clone(), message.to_owned()))
        });
        let stack = div()
            .id("notification-stack")
            .absolute()
            .top(px(12.))
            .right(px(12.))
            .w(px(360.))
            .max_w(px((self.viewport_width - 24.).max(0.)))
            .flex()
            .flex_col()
            .items_end()
            .gap(px(8.))
            .child(state.region.probe())
            .when_some(self.error.clone(), |stack, message| {
                stack.child(errors::card(
                    "app-error",
                    message,
                    icon_button("dismiss-error", "Dismiss error", "close")
                        .debug_selector(|| "dismiss-error".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.error = None;
                            cx.notify();
                        })),
                ))
            })
            .children(archive_undo)
            .when_some(mono_error, |stack, (monos, message)| {
                stack.child(errors::card(
                    "mono-error",
                    message,
                    icon_button("mono-error-close", "Dismiss Mono error", "close")
                        .debug_selector(|| "mono-error-close".into())
                        .on_click(cx.listener(move |_, _, _, cx| {
                            monos.update(cx, |monos, cx| monos.dismiss_error(cx));
                        })),
                ))
            })
            .when_some(state.file_error.clone(), |stack, message| {
                stack.child(file_error::render(
                    message,
                    cx.listener(|this, _, _, cx| {
                        this.notification_state.file_error = None;
                        cx.notify();
                    }),
                ))
            })
            .when(!state.reminders.read(cx).is_empty(), |d| {
                d.child(
                    div()
                        .w(px(320.))
                        .max_w_full()
                        .child(state.reminders.clone()),
                )
            })
            .when(state.harness.read(cx).is_visible(), |d| {
                d.child(div().w(px(340.)).max_w_full().child(state.harness.clone()))
            })
            .when(
                self.layout_mode().is_classic() && !self.workspace.new_layout_prompt_dismissed,
                |d| {
                    d.child(div().w(px(340.)).max_w_full().child(layout_notice::render(
                        cx.listener(|this, _, _, cx| {
                            this.workspace.new_layout_prompt_dismissed = true;
                            this.save(cx);
                            cx.notify();
                        }),
                        cx.listener(|this, _, _, cx| {
                            if this.layout_mode().is_classic() {
                                // Dismisses the notice and picks the default frame.
                                this.toggle_layout(cx);
                            } else {
                                this.workspace.new_layout_prompt_dismissed = true;
                                this.save(cx);
                                cx.notify();
                            }
                        }),
                    )))
                },
            )
            .when(!state.approvals.read(cx).is_empty(), |d| {
                d.child(
                    div()
                        .w(px(360.))
                        .max_w_full()
                        .child(state.approvals.clone()),
                )
            });
        // Toasts remain actionable above dialogs, including Mono settings.
        gpui::deferred(stack).with_priority(110).into_any_element()
    }

    pub(super) fn notice_modals(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut elements = Vec::new();
        if let Some((view, _, focus)) = &self.notification_state.whats_new {
            let view = view.clone();
            let focus = focus.clone();
            if !focus.contains_focused(window, cx) {
                window.focus(&focus, cx);
            }
            elements.push(
                div()
                    .id("whats-new-overlay")
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(crate::modal::scrim("whats-new-scrim"))
                    .track_focus(&focus)
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            this.notification_state.whats_new = None;
                            cx.notify();
                            cx.stop_propagation();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.notification_state.whats_new = None;
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(view),
                    )
                    .into_any_element(),
            );
        }
        elements
    }
}

impl Shell {
    fn bind_linked_activity(&mut self, cx: &mut Context<Self>) {
        self.observations.push(cx.subscribe(
            &self.notification_state.github,
            |this, _, event, cx| match event {
                GithubActivityEvent::Acknowledged(seen) => {
                    let seen = seen.clone();
                    let store = this.store.clone();
                    let previous = this.notification_state.linked_seen_writes.take();
                    this.notification_state.linked_seen_writes =
                        Some(cx.spawn(async move |_, cx| {
                            if let Some(previous) = previous {
                                previous.await;
                            }
                            cx.background_executor()
                                .spawn(async move {
                                    let _ = locked(&store)
                                        .and_then(|s| github_activity::save_seen(&s, &seen));
                                })
                                .await;
                        }));
                }
                GithubActivityEvent::Changed => {
                    this.observe_linked_activity(cx);
                    this.sync_linked_activity(cx);
                    cx.notify();
                }
            },
        ));
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            locked(&store).and_then(|s| github_activity::load_seen_with_desktop(&s))
        });
        cx.spawn(async move |this, cx| {
            let seen = work.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.notification_state
                    .github
                    .update(cx, |feed, cx| feed.restore_seen(seen, cx));
                this.notification_state.linked_seen_ready = true;
                this.wake_linked_activity(cx);
            });
        })
        .detach();
    }

    fn has_linked_sessions(&self, cx: &App) -> bool {
        self.sessions
            .summaries()
            .any(|(_, s)| github_activity::has_linked_item(s))
            || self
                .notification_chats(cx)
                .into_iter()
                .any(|view| github_activity::has_linked_item(view.read(cx).summary()))
    }

    fn poll_linked_activity(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.notification_state.linked_seen_ready || !self.has_linked_sessions(cx) {
            return false;
        }
        let mut sessions: HashMap<i64, Session> = self
            .sessions
            .summaries()
            .filter(|(_, s)| github_activity::has_linked_item(s))
            .map(|(id, s)| (id, s.clone()))
            .collect();
        for view in self.notification_chats(cx) {
            let summary = view.read(cx).summary();
            if github_activity::has_linked_item(summary) {
                sessions.insert(summary.id, summary.clone());
            }
        }
        if sessions.is_empty() {
            return false;
        }
        #[cfg(test)]
        {
            self.notification_state.probe.linked_polls += 1;
        }
        self.notification_state.github.update(cx, |feed, cx| {
            feed.poll(sessions.into_values().collect(), cx)
        });
        true
    }

    pub(super) fn finish_linked_cleanup(
        &mut self,
        id: i64,
        succeeded: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(notice) = self
            .notification_state
            .linked
            .get(&id)
            .map(|(notice, _)| notice.clone())
        else {
            return;
        };
        notice.update(cx, |notice, cx| notice.finish_cleanup(succeeded, cx));
        if succeeded {
            self.notification_state
                .github
                .update(cx, |feed, cx| feed.acknowledge(id, cx));
        }
        self.sync_linked_activity(cx);
    }

    fn linked_activity_allowed(&self, card: &github_activity::Card) -> bool {
        let project = card.notification_project();
        let category = card.item_kind().category();
        let occurred = u64::try_from(card.updated_at).ok();
        occurred.is_some()
            && delivery::allows_project(
                &self.workspace.preferences.project_notifications,
                &project,
                category,
                occurred,
                monocode_core::time::now_ms(),
            )
    }

    fn observe_linked_activity(&mut self, cx: &mut Context<Self>) {
        let now_sounds_at = self.notification_state.sounds_enabled_at;
        let started_at = self.notification_state.linked_started_at;
        let primed = self.notification_state.linked_primed;
        let sounds = self.workspace.preferences.sounds;
        let play_chime = {
            let github = self.notification_state.github.read(cx);
            let mut chime = false;
            for card in github.cards().values() {
                let key = format!(
                    "{}:{}:{:?}:{}",
                    card.session,
                    card.item.repo.to_lowercase(),
                    card.item_kind(),
                    card.item.number
                );
                let previous = self.notification_state.linked_revisions.get(&key).copied();
                self.notification_state
                    .linked_revisions
                    .insert(key, previous.unwrap_or(0).max(card.updated_at));
                // The first successful feed is a baseline, never a new-activity
                // announcement. Acknowledgment and local-turn cutoffs are applied
                // by the feed before a card enters this collection.
                let newly_changed = primed && previous.is_none_or(|at| card.updated_at > at);
                let occurred = u64::try_from(card.updated_at).unwrap_or(0);
                if newly_changed
                    && !card.details_error
                    && self.linked_activity_allowed(card)
                    && sounds
                    && occurred >= now_sounds_at
                    && occurred >= started_at
                {
                    chime = true;
                }
            }
            chime
        };
        if play_chime {
            // A chime only: no OS banner for linked activity.
            crate::sound::play(crate::sound::Cue::LinkedActivity, cx);
        }
        self.notification_state.linked_primed = true;
    }

    fn sync_linked_activity(&mut self, cx: &mut Context<Self>) {
        let allowed_cards: Vec<(i64, bool)> = self
            .notification_state
            .github
            .read(cx)
            .cards()
            .iter()
            .filter(|(_, card)| self.linked_activity_allowed(card))
            .map(|(&id, _)| {
                let can_cleanup = self.sessions.summary(id).is_some_and(|s| !s.archived);
                (id, can_cleanup)
            })
            .collect();
        self.notification_state
            .linked
            .retain(|id, _| allowed_cards.iter().any(|(allowed, _)| allowed == id));
        let github = self.notification_state.github.clone();
        for (id, can_cleanup) in allowed_cards {
            if let Some((notice, _)) = self.notification_state.linked.get(&id) {
                notice.update(cx, |notice, cx| {
                    notice.set_cleanup_allowed(can_cleanup, can_cleanup, cx)
                });
            } else {
                let notice = cx.new(|cx| {
                    LinkedActivity::new(id, github.clone(), can_cleanup, can_cleanup, cx)
                });
                let sub = cx.subscribe(&notice, |this, _, event, cx| {
                    this.handle_linked_activity(event.clone(), cx)
                });
                self.notification_state.linked.insert(id, (notice, sub));
            }
        }
    }

    /// The pane host positions the returned card at top/right 12px, clipped to
    /// the exact session surface, so split chats and Mono sessions stay scoped.
    pub(super) fn linked_notice(&self, id: i64, _cx: &App) -> Option<Entity<LinkedActivity>> {
        self.notification_state
            .linked
            .get(&id)
            .map(|(notice, _)| notice.clone())
    }

    fn open_work_link_later(&mut self, url: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let _ = this.update_in(cx, |this, window, cx| this.open_work_link(&url, window, cx));
        })
        .detach();
    }

    fn handle_linked_activity(&mut self, event: LinkedActivityEvent, cx: &mut Context<Self>) {
        match event {
            LinkedActivityEvent::Acknowledge(id) | LinkedActivityEvent::Dismiss(id) => {
                self.notification_state
                    .github
                    .update(cx, |feed, cx| feed.acknowledge(id, cx));
            }
            LinkedActivityEvent::OpenUrl(url) => self.open_work_link_later(url, cx),
            LinkedActivityEvent::OpenDiscussion(id) => {
                // A native threaded discussion pane is not implemented yet.
                if let Some(item) = self.sessions.summary(id).and_then(|s| s.work_item.as_ref()) {
                    let url = item.url.clone();
                    self.open_work_link_later(url, cx);
                }
            }
            LinkedActivityEvent::AddToChat(id, prompt) => {
                cx.spawn(async move |this, cx| {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.close_settings(window, cx);
                        let opened_mono = this.monos.clone().is_some_and(|monos| {
                            monos.update(cx, |m, cx| m.open_notification_session(id, window, cx))
                        });
                        if !opened_mono {
                            this.open(id, window, cx);
                        }
                        if let Some(view) = this.notification_chat(id, cx)
                            && view.update(cx, |view, cx| view.append_to_draft(&prompt, cx))
                        {
                            window.focus(&view.read(cx).composer_focus(cx), cx);
                        }
                        window.activate_window();
                        cx.notify();
                    });
                })
                .detach();
            }
            LinkedActivityEvent::Archive(id) => {
                self.toggle_archive(id, cx);
                if !self.archiving.contains(&id)
                    && let Some((notice, _)) = self.notification_state.linked.get(&id)
                {
                    notice.update(cx, |notice, cx| notice.finish_cleanup(false, cx));
                }
            }
            LinkedActivityEvent::Delete(id) => {
                cx.spawn(async move |this, cx| {
                    let prompt = this.update_in(cx, |_, window, cx| {
                        window.prompt(
                            gpui::PromptLevel::Critical,
                            "Delete this conversation permanently?",
                            Some("Its messages and saved settings will be removed."),
                            &["Delete", "Cancel"],
                            cx,
                        )
                    });
                    let confirmed = match prompt {
                        Ok(prompt) => matches!(prompt.await, Ok(0)),
                        Err(_) => false,
                    };
                    let _ = this.update_in(cx, |this, window, cx| {
                        if confirmed {
                            this.delete_session(id, window, cx);
                        }
                        if !this.deleting.contains(&id)
                            && let Some((notice, _)) = this.notification_state.linked.get(&id)
                        {
                            notice.update(cx, |notice, cx| notice.finish_cleanup(false, cx));
                        }
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{conversation::Conversation, store::locked};
    use gpui::px;
    use gpui::{TestAppContext, VisualTestContext};

    #[test]
    fn deadline_scheduling_parks_when_empty_and_wakes_at_nearest_deadline() {
        let now = 1_000_000;
        let mut rules = serde_json::json!({});
        delivery::mute_projects(
            &mut rules,
            &["local:/work/repo".into()],
            Some(delivery::Mute::Until(now + 60_000)),
            now,
        );
        assert_eq!(
            delivery::next_rule_deadline(&rules, now),
            Some(now + 60_000)
        );
        assert_eq!(delivery::next_rule_deadline(&rules, now + 60_000), None);
    }

    #[gpui::test]
    fn error_cards_share_top_right_stack_and_dismiss_independently(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let body = visual.debug_bounds("main-pane-frame").unwrap();
        window
            .update(visual, |shell, _, cx| {
                shell.error = Some("Could not save workspace".into());
                shell.notification_state.file_error = Some("Could not rename file".into());
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        let app = visual.debug_bounds("app-error").unwrap();
        let file = visual.debug_bounds("file-action-error").unwrap();
        let viewport = window.update(visual, |_, w, _| w.viewport_size()).unwrap();
        assert_eq!(app.top(), px(12.));
        assert_eq!(app.right(), viewport.width - px(12.));
        assert_eq!(app.size.width, px(360.));
        assert_eq!(file.size.width, app.size.width);
        assert_eq!(file.right(), app.right());
        assert_eq!(file.top(), app.bottom() + px(8.));
        assert_eq!(visual.debug_bounds("main-pane-frame").unwrap(), body);

        let close = visual.debug_bounds("dismiss-error").unwrap();
        visual.simulate_click(close.center(), Default::default());
        visual.run_until_parked();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("app-error").is_none());
        assert_eq!(
            visual.debug_bounds("file-action-error").unwrap().top(),
            px(12.)
        );

        visual.simulate_resize(gpui::size(px(300.), px(800.)));
        visual.run_until_parked();
        visual.refresh().unwrap();
        let file = visual.debug_bounds("file-action-error").unwrap();
        assert_eq!(file.left(), px(12.));
        assert_eq!(file.right(), px(288.));
        let close = visual.debug_bounds("dismiss-file-action-error").unwrap();
        visual.simulate_click(close.center(), Default::default());
        visual.run_until_parked();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("file-action-error").is_none());
        window
            .update(visual, |shell, _, _| {
                assert!(shell.error.is_none());
                assert!(shell.notification_state.file_error.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn dismissing_installed_update_does_not_open_whats_new(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |shell, _, cx| {
                shell.notification_state.installed = Some("1.2.3".into());
                shell.invalidate_chrome(cx);
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        let close = visual.debug_bounds("dismiss-installed-update").unwrap();
        visual.simulate_click(close.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.notification_state.installed.is_none());
                assert!(shell.notification_state.whats_new.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn one_approval_produces_consistent_body_updates_hidden_and_skips_render_work(
        cx: &mut TestAppContext,
    ) {
        let (window, a, b) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |shell, _, cx| {
                shell.ensure_session(b, cx);
                shell.window_active = false;
                shell.notification_state.probe.chats_inspected = 0;
                shell.notification_state.probe.delivered.clear();
            })
            .unwrap();

        // Drawing frames without session changes must inspect zero chats.
        visual.refresh().unwrap();
        visual.refresh().unwrap();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.notification_state.probe.chats_inspected, 0);
            })
            .unwrap();

        // Pushing an approval on `a` while hidden updates only `a` (1 chat, not 2)
        // and updates ApprovalNotices + badge + announcement body before any render.
        window
            .update(visual, |shell, _, cx| {
                let chat_a = shell.sessions[&a].clone();
                chat_a.update(cx, |chat, cx| {
                    chat.push_approval_for_test(
                        monocode_core::agent::Approval {
                            instance: monocode_core::agent::next_approval_instance(),
                            id: "req-1".into(),
                            title: "Run tests".into(),
                            detail: "cargo test".into(),
                            can_remember: true,
                            remember_scope: None,
                        },
                        cx,
                    );
                });
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.notification_state.probe.chats_inspected, 1);
                assert_eq!(shell.notification_state.badge, 1);
                assert!(!shell.notification_state.approvals.read(cx).is_empty());
                assert_eq!(
                    shell.notification_state.probe.delivered,
                    vec![(a, "agentInput".into(), "Approve: Run tests".into())]
                );
            })
            .unwrap();

        // Forgetting `a` clears its approval notice and badge.
        window
            .update(visual, |shell, _, cx| {
                shell.workspace.close_pane(a);
                shell.forget_notification_session(a, cx);
                assert_eq!(shell.notification_state.badge, 0);
                assert!(shell.notification_state.approvals.read(cx).is_empty());
            })
            .unwrap();
    }

    #[gpui::test]
    fn idle_notification_scheduler_parks_without_one_second_wakeups(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        window
            .update(visual, |shell, _, _| {
                shell.notification_state.probe.deadline_ticks = 0;
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(10));
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(
                    shell.notification_state.probe.deadline_ticks, 0,
                    "idle scheduler must not wake every second when nothing is due"
                );
            })
            .unwrap();

        // Scheduling a mute deadline wakes once to arm, then waits until the deadline.
        let deadline = monocode_core::time::now_ms() + 5_000;
        window
            .update(visual, |shell, _, cx| {
                let prefs = &mut *shell.workspace.preferences;
                delivery::mute_projects(
                    &mut prefs.project_notifications,
                    &["local:/work/monocode".into()],
                    Some(delivery::Mute::Until(deadline)),
                    deadline - 5_000,
                );
                shell.reschedule_notification_deadlines(cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                shell.notification_state.probe.deadline_ticks = 0;
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(4));
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.notification_state.probe.deadline_ticks, 0);
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(2));
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.notification_state.probe.deadline_ticks >= 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn new_layout_notice_renders_from_workspace_and_dismisses(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.new_layout_prompt_dismissed = false;
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        let dismiss = visual.debug_bounds("new-layout-not-now").unwrap();
        visual.simulate_click(dismiss.center(), Default::default());
        visual.run_until_parked();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("new-layout-notice").is_none());
        window
            .update(visual, |shell, _, _| {
                assert!(shell.workspace.new_layout_prompt_dismissed);
            })
            .unwrap();
    }

    #[gpui::test]
    fn linked_activity_skips_empty_polls_and_acknowledges_on_cleanup(cx: &mut TestAppContext) {
        use super::github_activity::{Card, Entry, EntryKind};
        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |shell, _, cx| {
                shell.notification_state.linked_seen_ready = true;
                shell.notification_state.probe.linked_polls = 0;
                shell.poll_linked_activity(cx);
                assert_eq!(
                    shell.notification_state.probe.linked_polls, 0,
                    "polling must be skipped when no session has a linked work item"
                );

                let card = Card {
                    session: a,
                    item: monocode_core::session_groups::WorkItem {
                        kind: "pr".into(),
                        repo: "org/repo".into(),
                        number: 7,
                        url: "https://github.com/org/repo/pull/7".into(),
                    },
                    title: "Fix".into(),
                    state: "merged".into(),
                    updated_at: 123,
                    entries: vec![Entry {
                        id: "1".into(),
                        kind: EntryKind::Comment,
                        author: "alice".into(),
                        text: "Merged".into(),
                        created_at: "2026-01-01T00:00:00Z".into(),
                        url: String::new(),
                    }],
                    details_error: false,
                    truncated: false,
                };
                shell
                    .notification_state
                    .github
                    .update(cx, |feed, cx| feed.insert_card_for_test(card, cx));
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(shell.linked_notice(a, cx).is_some());
                shell.finish_linked_cleanup(a, true, cx);
                assert!(shell.linked_notice(a, cx).is_none());
                assert!(shell.notification_state.github.read(cx).card(a).is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_first_poll_that_finds_nothing_still_primes_linked_activity(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(!shell.notification_state.linked_primed);
                shell
                    .notification_state
                    .github
                    .update(cx, |feed, cx| feed.poll(Vec::new(), cx));
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(
                    shell.notification_state.linked_primed,
                    "activity found by the next poll is new and chimes"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn linked_activity_wakes_when_work_item_added_after_idling(cx: &mut TestAppContext) {
        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        window
            .update(visual, |shell, _, _| {
                shell.notification_state.linked_seen_ready = true;
                shell.notification_state.probe.linked_polls = 0;
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(65));
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.notification_state.probe.linked_polls, 0);
            })
            .unwrap();

        let item = monocode_core::session_groups::WorkItem {
            kind: "pr".into(),
            repo: "org/repo".into(),
            number: 9,
            url: "https://github.com/org/repo/pull/9".into(),
        };
        window
            .update(visual, |shell, _, cx| {
                if let Some(summary) = shell.sessions.summary_mut(a) {
                    summary.work_item = Some(item.clone());
                }
                let chat = shell.sessions[&a].clone();
                chat.update(cx, |chat, cx| {
                    chat.set_work_item(Some(item));
                    cx.emit(crate::conversation::SessionChanged::Summary);
                });
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.notification_state.probe.linked_polls, 1);
                let chat = shell.sessions[&a].clone();
                chat.update(cx, |_, cx| {
                    cx.emit(crate::conversation::SessionChanged::Summary);
                });
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(
                    shell.notification_state.probe.linked_polls, 1,
                    "active linked polling must not re-wake on every SessionChanged"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn linked_activity_keeps_polling_while_window_is_hidden(cx: &mut TestAppContext) {
        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        let item = monocode_core::session_groups::WorkItem {
            kind: "pr".into(),
            repo: "org/repo".into(),
            number: 11,
            url: "https://github.com/org/repo/pull/11".into(),
        };
        window
            .update(visual, |shell, _, cx| {
                shell.notification_state.linked_seen_ready = true;
                if let Some(summary) = shell.sessions.summary_mut(a) {
                    summary.work_item = Some(item.clone());
                }
                let chat = shell.sessions[&a].clone();
                chat.update(cx, |chat, cx| {
                    chat.set_work_item(Some(item));
                    cx.emit(crate::conversation::SessionChanged::Summary);
                });
            })
            .unwrap();
        visual.run_until_parked();

        visual.simulate_visibility_change(gpui::WindowVisibility::Hidden);
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                shell.notification_state.probe.linked_polls = 0;
            })
            .unwrap();

        cx.executor().advance_clock(Duration::from_secs(65));
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(
                    shell.notification_state.probe.linked_polls, 1,
                    "linked GitHub activity must keep polling while the window is hidden"
                );
                if let Some(summary) = shell.sessions.summary_mut(a) {
                    summary.work_item = None;
                }
                let chat = shell.sessions[&a].clone();
                chat.update(cx, |chat, _| chat.set_work_item(None));
            })
            .unwrap();

        // Once no session has a linked work item, the hidden job returns to idle.
        cx.executor().advance_clock(Duration::from_secs(65));
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.notification_state.probe.linked_polls, 1);
                assert!(!shell.notification_state.linked_poll_active);
            })
            .unwrap();
    }

    #[gpui::test]
    fn linked_activity_does_not_fetch_without_live_outside(cx: &mut TestAppContext) {
        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        let item = monocode_core::session_groups::WorkItem {
            kind: "pr".into(),
            repo: "acme/app".into(),
            number: 42,
            url: "https://github.com/acme/app/pull/42".into(),
        };
        window
            .update(visual, |shell, _, cx| {
                shell.notification_state.linked_seen_ready = true;
                shell.notification_state.probe.linked_polls = 0;
                if let Some(summary) = shell.sessions.summary_mut(a) {
                    summary.work_item = Some(item.clone());
                }
                let chat = shell.sessions[&a].clone();
                chat.update(cx, |chat, _| chat.set_work_item(Some(item)));
                shell.poll_linked_activity(cx);
                assert_eq!(shell.notification_state.probe.linked_polls, 1);
                assert!(
                    !shell.notification_state.github.read(cx).is_checking(),
                    "poll_linked_activity must not spawn gh outside live mode"
                );
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(!shell.notification_state.github.read(cx).is_checking());
                assert!(!shell.notification_state.linked_primed);
            })
            .unwrap();
    }

    #[gpui::test]
    fn adopted_mono_notification_session_receives_full_shell_wiring(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let (id, view) = window
            .update(cx, |shell, window, cx| {
                let summary = locked(&shell.store)
                    .unwrap()
                    .create("codex", "/work/habit")
                    .unwrap();
                let id = summary.id;
                let store = shell.store.clone();
                let view = cx.new(|cx| Conversation::new(summary, store, cx));
                assert!(!shell.sessions.is_live(id));
                shell.wire_session(view.clone(), cx);
                assert!(shell.sessions.is_live(id));
                assert!(shell.order.contains(&id));
                shell.open(id, window, cx);
                (id, view)
            })
            .unwrap();
        cx.run_until_parked();
        view.update(cx, |chat, cx| {
            chat.settings_mut().worktree_cwd = Some("/work/habit-wt".into());
            cx.emit(crate::conversation::SessionChanged::Worktree);
            cx.emit(crate::conversation::ChooseFolder(
                crate::ui::AnchorSlot::default(),
            ));
        });
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(
                    shell.sessions.worktree(id).flatten(),
                    Some("/work/habit-wt")
                );
                assert!(shell.folder_picker.is_some());
            })
            .unwrap();
    }

    #[gpui::test]
    fn linked_activity_visibility_flips_respect_60s_cooldown(cx: &mut TestAppContext) {
        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        let item = monocode_core::session_groups::WorkItem {
            kind: "pr".into(),
            repo: "org/repo".into(),
            number: 17,
            url: "https://github.com/org/repo/pull/17".into(),
        };
        window
            .update(visual, |shell, _, cx| {
                shell.notification_state.linked_seen_ready = true;
                shell.notification_state.probe.linked_polls = 0;
                if let Some(summary) = shell.sessions.summary_mut(a) {
                    summary.work_item = Some(item.clone());
                }
                let chat = shell.sessions[&a].clone();
                chat.update(cx, |chat, cx| {
                    chat.set_work_item(Some(item.clone()));
                    cx.emit(crate::conversation::SessionChanged::Summary);
                });
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |shell, _| {
                assert_eq!(shell.notification_state.probe.linked_polls, 1);
            })
            .unwrap();

        // Repeated hide/show transitions within 60s must not trigger extra polls.
        for vis in [
            gpui::WindowVisibility::Hidden,
            gpui::WindowVisibility::Visible,
            gpui::WindowVisibility::Hidden,
            gpui::WindowVisibility::Visible,
        ] {
            cx.executor().advance_clock(Duration::from_secs(5));
            visual.simulate_visibility_change(vis);
            visual.run_until_parked();
            window
                .read_with(visual, |shell, _| {
                    assert_eq!(
                        shell.notification_state.probe.linked_polls, 1,
                        "visibility flip within 60s cooldown must not re-poll"
                    );
                })
                .unwrap();
        }

        // At 59s total elapsed, still no second poll.
        cx.executor().advance_clock(Duration::from_secs(39));
        visual.run_until_parked();
        window
            .read_with(visual, |shell, _| {
                assert_eq!(shell.notification_state.probe.linked_polls, 1);
            })
            .unwrap();

        // Once 60s has elapsed, the scheduled poll fires.
        cx.executor().advance_clock(Duration::from_secs(2));
        visual.run_until_parked();
        window
            .read_with(visual, |shell, _| {
                assert_eq!(shell.notification_state.probe.linked_polls, 2);
            })
            .unwrap();

        // Idling when unlinked and then linking a new session within 60s wakes immediately.
        window
            .update(visual, |shell, _, cx| {
                if let Some(summary) = shell.sessions.summary_mut(a) {
                    summary.work_item = None;
                }
                let chat = shell.sessions[&a].clone();
                chat.update(cx, |chat, _| chat.set_work_item(None));
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(5));
        visual.simulate_visibility_change(gpui::WindowVisibility::Hidden);
        visual.run_until_parked();
        window
            .read_with(visual, |shell, _| {
                assert!(!shell.notification_state.linked_poll_active);
                assert_eq!(shell.notification_state.probe.linked_polls, 2);
            })
            .unwrap();

        cx.executor().advance_clock(Duration::from_secs(5));
        window
            .update(visual, |shell, _, cx| {
                if let Some(summary) = shell.sessions.summary_mut(a) {
                    summary.work_item = Some(item.clone());
                }
                let chat = shell.sessions[&a].clone();
                chat.update(cx, |chat, cx| {
                    chat.set_work_item(Some(item));
                    cx.emit(crate::conversation::SessionChanged::Summary);
                });
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |shell, _| {
                assert_eq!(
                    shell.notification_state.probe.linked_polls, 3,
                    "a newly linked session waking from idle must poll immediately"
                );
            })
            .unwrap();
    }

    /// A turn that yields to background tasks announces its answer at the yield
    /// and, if the provider wakes and answers again, once more.
    #[gpui::test]
    fn a_yielded_answer_is_announced_once_per_answer_and_never_by_the_real_end(
        cx: &mut TestAppContext,
    ) {
        use crate::runtime::Update;
        use monocode_core::provider::BackgroundTask;
        use monocode_core::transcript::{Role as RowRole, Row};

        let (window, a, b) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        let watcher = || BackgroundTask {
            id: "watcher".into(),
            description: "Watch the build".into(),
            agent: false,
            command: Some("npm run dev".into()),
            started_at: monocode_core::time::now_ms(),
        };
        let apply = |visual: &mut VisualTestContext, update: Update| {
            window
                .update(visual, |shell, _, cx| {
                    shell.sessions[&a].update(cx, |chat, cx| {
                        chat.apply_background_update_for_test(update, cx)
                    });
                })
                .unwrap();
            visual.run_until_parked();
        };
        let finished = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |shell, _| {
                    (
                        shell
                            .notification_state
                            .probe
                            .delivered
                            .iter()
                            .filter(|(id, category, _)| *id == a && category == "agentFinished")
                            .count(),
                        shell.sessions.is_unseen_finished(a),
                    )
                })
                .unwrap()
        };
        window
            .update(visual, |shell, _, cx| {
                // `a` is in the background while `b` is in front.
                shell.window_active = true;
                assert_eq!(shell.workspace.active, Some(b));
                shell.notification_state.probe.delivered.clear();
                shell.sessions[&a].update(cx, |chat, cx| {
                    chat.set_busy_for_test(true);
                    chat.transcript()
                        .clone()
                        .update(cx, |transcript, cx| transcript.streaming(true, cx));
                    cx.emit(crate::conversation::SessionChanged::Busy);
                });
            })
            .unwrap();

        // The model answers while the task runs: working, nothing announced.
        let mut update = Update::rows(
            0,
            &[
                row(RowRole::User, "Start the watcher"),
                row(RowRole::Assistant, "The watcher is up"),
            ],
            "Streaming…",
        );
        update.background = Some(vec![watcher()]);
        apply(visual, update);
        assert_eq!(finished(visual), (0, false));

        // It yields: that answer is finished, so it is announced and marked done.
        let mut update = Update::status("Waiting for background tasks…");
        update.yielded = Some(true);
        apply(visual, update);
        assert_eq!(finished(visual), (1, true));

        // Repeated updates of the yielded turn announce nothing more.
        apply(visual, Update::status("Waiting for background tasks…"));
        assert_eq!(finished(visual), (1, true));

        // It wakes by itself: working again, the mark is cleared.
        let mut update = Update::status("Streaming…");
        update.yielded = Some(false);
        apply(visual, update);
        assert_eq!(finished(visual), (1, false));

        // The new answer yields too and is announced in its own right.
        let mut update = Update::rows(
            2,
            &[row(RowRole::Assistant, "Build is green")],
            "Streaming…",
        );
        update.yielded = Some(true);
        apply(visual, update);
        assert_eq!(finished(visual), (2, true));

        // The real end of a turn already announced at its yield sends nothing.
        let mut update = Update::status("Ready");
        update.background = Some(Vec::new());
        update.end = Some(crate::runtime::End::Ready);
        apply(visual, update);
        window
            .read_with(visual, |shell, cx| {
                assert!(!shell.sessions[&a].read(cx).is_busy());
            })
            .unwrap();
        assert_eq!(finished(visual), (2, true));
    }

    /// The provider's own yield settles the turn; the task list is only the
    /// shelf. A list that empties while the provider is still yielded (Claude
    /// keeps the turn open for a self-wake) neither works the session again nor
    /// announces the answer a second time.
    #[gpui::test]
    fn a_yield_stays_settled_when_its_tasks_end_and_is_announced_once(cx: &mut TestAppContext) {
        use crate::runtime::{End, Update};
        use monocode_core::provider::BackgroundTask;
        use monocode_core::transcript::{Role as RowRole, Row};

        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        let apply = |visual: &mut VisualTestContext, update: Update| {
            window
                .update(visual, |shell, _, cx| {
                    shell.sessions[&a].update(cx, |chat, cx| {
                        chat.apply_background_update_for_test(update, cx)
                    });
                })
                .unwrap();
            visual.run_until_parked();
        };
        // (agentFinished notices, responding)
        let state = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |shell, cx| {
                    (
                        shell
                            .notification_state
                            .probe
                            .delivered
                            .iter()
                            .filter(|(id, category, _)| *id == a && category == "agentFinished")
                            .count(),
                        shell.sessions[&a].read(cx).responding(),
                    )
                })
                .unwrap()
        };
        let start = |visual: &mut VisualTestContext| {
            window
                .update(visual, |shell, _, cx| {
                    shell.window_active = true;
                    shell.notification_state.probe.delivered.clear();
                    shell.sessions[&a].update(cx, |chat, cx| {
                        chat.set_busy_for_test(true);
                        chat.transcript()
                            .clone()
                            .update(cx, |transcript, cx| transcript.streaming(true, cx));
                        cx.emit(crate::conversation::SessionChanged::Busy);
                    });
                })
                .unwrap();
        };
        let watcher = || BackgroundTask {
            id: "watcher".into(),
            description: "Watch the build".into(),
            agent: false,
            command: Some("npm run dev".into()),
            started_at: monocode_core::time::now_ms(),
        };
        start(visual);

        // The answer yields with one task and is announced.
        let mut update = Update::rows(
            0,
            &[
                row(RowRole::User, "Start the watcher"),
                row(RowRole::Assistant, "The watcher is up"),
            ],
            "Streaming…",
        );
        update.background = Some(vec![watcher()]);
        update.yielded = Some(true);
        apply(visual, update);
        assert_eq!(state(visual), (1, false));

        // The task ends while the provider waits for a wake: still settled,
        // not working, nothing announced again.
        let mut update = Update::status("Waiting for background tasks…");
        update.background = Some(Vec::new());
        apply(visual, update);
        assert_eq!(state(visual), (1, false));

        // The wake window closes: the real end is silent.
        let mut update = Update::status("Ready");
        update.end = Some(End::Ready);
        apply(visual, update);
        assert_eq!(state(visual), (1, false));
    }

    /// A yield with no task at all, only a self-wake window, is settled and
    /// announced once at the yield; the window's real end is silent. A wake that
    /// answers again is announced in its own right.
    #[gpui::test]
    fn a_yield_without_tasks_is_announced_once_and_a_wake_answers_anew(cx: &mut TestAppContext) {
        use crate::runtime::{End, Update};
        use monocode_core::transcript::{Role as RowRole, Row};

        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        let apply = |visual: &mut VisualTestContext, update: Update| {
            window
                .update(visual, |shell, _, cx| {
                    shell.sessions[&a].update(cx, |chat, cx| {
                        chat.apply_background_update_for_test(update, cx)
                    });
                })
                .unwrap();
            visual.run_until_parked();
        };
        let state = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |shell, cx| {
                    (
                        shell
                            .notification_state
                            .probe
                            .delivered
                            .iter()
                            .filter(|(id, category, _)| *id == a && category == "agentFinished")
                            .count(),
                        shell.sessions[&a].read(cx).responding(),
                    )
                })
                .unwrap()
        };
        window
            .update(visual, |shell, _, cx| {
                shell.window_active = true;
                shell.notification_state.probe.delivered.clear();
                shell.sessions[&a].update(cx, |chat, cx| {
                    chat.set_busy_for_test(true);
                    chat.transcript()
                        .clone()
                        .update(cx, |transcript, cx| transcript.streaming(true, cx));
                    cx.emit(crate::conversation::SessionChanged::Busy);
                });
            })
            .unwrap();
        let mut update = Update::rows(
            0,
            &[
                row(RowRole::User, "Check the build"),
                row(RowRole::Assistant, "All quiet"),
            ],
            "Streaming…",
        );
        update.yielded = Some(true);
        apply(visual, update);
        assert_eq!(state(visual), (1, false));

        let mut update = Update::status("Streaming…");
        update.yielded = Some(false);
        apply(visual, update);
        assert_eq!(state(visual), (1, true), "the wake is work again");
        let mut update = Update::rows(
            2,
            &[row(RowRole::Assistant, "One more thing")],
            "Streaming…",
        );
        update.yielded = Some(true);
        apply(visual, update);
        assert_eq!(state(visual), (2, false));

        let mut update = Update::status("Ready");
        update.end = Some(End::Ready);
        apply(visual, update);
        assert_eq!(state(visual), (2, false), "the real end is silent");
    }

    /// The provider's flag can go true, false, true with no new answer written
    /// between (a subagent's permission request answered): one answer is
    /// announced once, its Done mark survives while unseen, and its real end
    /// adds nothing.
    #[gpui::test]
    fn a_yield_repeated_without_a_new_answer_is_not_announced_again(cx: &mut TestAppContext) {
        repeated_yield(false, cx);
    }

    /// An answer the user looked at before work resumed is not marked again.
    #[gpui::test]
    fn a_seen_answer_that_yields_again_is_not_marked_done_again(cx: &mut TestAppContext) {
        repeated_yield(true, cx);
    }

    fn repeated_yield(seen: bool, cx: &mut TestAppContext) {
        use crate::runtime::{End, Update};
        use monocode_core::transcript::{Role as RowRole, Row};

        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        let apply = |visual: &mut VisualTestContext, update: Update| {
            window
                .update(visual, |shell, _, cx| {
                    shell.sessions[&a].update(cx, |chat, cx| {
                        chat.apply_background_update_for_test(update, cx)
                    });
                })
                .unwrap();
            visual.run_until_parked();
        };
        let state = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |shell, cx| {
                    (
                        shell
                            .notification_state
                            .probe
                            .delivered
                            .iter()
                            .filter(|(id, category, _)| *id == a && category == "agentFinished")
                            .count(),
                        shell.sessions[&a].read(cx).responding(),
                        shell.sessions.is_unseen_finished(a),
                    )
                })
                .unwrap()
        };
        window
            .update(visual, |shell, _, cx| {
                shell.window_active = true;
                shell.notification_state.probe.delivered.clear();
                shell.sessions[&a].update(cx, |chat, cx| {
                    chat.set_busy_for_test(true);
                    chat.transcript()
                        .clone()
                        .update(cx, |transcript, cx| transcript.streaming(true, cx));
                    cx.emit(crate::conversation::SessionChanged::Busy);
                });
            })
            .unwrap();
        let mut update = Update::rows(
            0,
            &[
                row(RowRole::User, "Check the build"),
                row(RowRole::Assistant, "All quiet"),
            ],
            "Streaming…",
        );
        update.yielded = Some(true);
        apply(visual, update);
        assert_eq!(state(visual), (1, false, true));
        if seen {
            window
                .update(visual, |shell, _, _| {
                    shell.sessions.set_unseen_finished(a, false)
                })
                .unwrap();
        }
        let marked = !seen;

        let mut update = Update::status("Streaming…");
        update.yielded = Some(false);
        apply(visual, update);
        assert!(state(visual).1, "the flag going false is work again");
        let mut update = Update::status("Streaming…");
        update.yielded = Some(true);
        apply(visual, update);
        assert_eq!(
            state(visual),
            (1, false, marked),
            "the same answer is announced once and keeps its unseen mark"
        );

        // The wake ends the turn without writing anything new.
        let mut update = Update::status("Streaming…");
        update.yielded = Some(false);
        apply(visual, update);
        let mut update = Update::status("Ready");
        update.end = Some(End::Ready);
        apply(visual, update);
        assert_eq!(state(visual), (1, false, marked));
    }

    /// A wake that answers again and ends without yielding is announced by the
    /// end, as any turn is.
    #[gpui::test]
    fn an_answer_after_a_wake_is_announced_when_the_turn_ends(cx: &mut TestAppContext) {
        use crate::runtime::Update;
        use monocode_core::provider::BackgroundTask;
        use monocode_core::transcript::{Role as RowRole, Row};

        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        let apply = |visual: &mut VisualTestContext, update: Update| {
            window
                .update(visual, |shell, _, cx| {
                    shell.sessions[&a].update(cx, |chat, cx| {
                        chat.apply_background_update_for_test(update, cx)
                    });
                })
                .unwrap();
            visual.run_until_parked();
        };
        let delivered = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |shell, _| {
                    shell
                        .notification_state
                        .probe
                        .delivered
                        .iter()
                        .filter(|(id, category, _)| *id == a && category == "agentFinished")
                        .count()
                })
                .unwrap()
        };
        window
            .update(visual, |shell, _, cx| {
                shell.window_active = true;
                shell.notification_state.probe.delivered.clear();
                shell.sessions[&a].update(cx, |chat, cx| {
                    chat.set_busy_for_test(true);
                    chat.transcript()
                        .clone()
                        .update(cx, |transcript, cx| transcript.streaming(true, cx));
                    cx.emit(crate::conversation::SessionChanged::Busy);
                });
            })
            .unwrap();
        let mut update = Update::rows(
            0,
            &[
                row(RowRole::User, "Start the watcher"),
                row(RowRole::Assistant, "The watcher is up"),
            ],
            "Streaming…",
        );
        update.background = Some(vec![BackgroundTask {
            id: "watcher".into(),
            description: "Watch".into(),
            agent: false,
            command: None,
            started_at: monocode_core::time::now_ms(),
        }]);
        update.yielded = Some(true);
        apply(visual, update);
        assert_eq!(delivered(visual), 1);

        let mut update = Update::rows(2, &[row(RowRole::Assistant, "Done")], "Streaming…");
        update.yielded = Some(false);
        apply(visual, update);
        let mut update = Update::status("Ready");
        update.background = Some(Vec::new());
        update.end = Some(crate::runtime::End::Ready);
        apply(visual, update);
        assert_eq!(delivered(visual), 2);
    }

    /// Stopping a yielded turn is not an answer finishing.
    #[gpui::test]
    fn stopping_a_yielded_turn_announces_nothing(cx: &mut TestAppContext) {
        use crate::runtime::Update;
        use monocode_core::provider::BackgroundTask;
        use monocode_core::transcript::{Role as RowRole, Row};

        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        window
            .update(visual, |shell, _, cx| {
                shell.window_active = true;
                shell.notification_state.probe.delivered.clear();
                shell.sessions[&a].update(cx, |chat, cx| {
                    chat.set_busy_for_test(true);
                    chat.transcript()
                        .clone()
                        .update(cx, |transcript, cx| transcript.streaming(true, cx));
                    cx.emit(crate::conversation::SessionChanged::Busy);
                });
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                shell.sessions[&a].update(cx, |chat, cx| {
                    let mut update = Update::rows(
                        0,
                        &[
                            row(RowRole::User, "Start the watcher"),
                            row(RowRole::Assistant, "The watcher is up"),
                        ],
                        "Streaming…",
                    );
                    update.background = Some(vec![BackgroundTask {
                        id: "watcher".into(),
                        description: "Watch".into(),
                        agent: false,
                        command: None,
                        started_at: monocode_core::time::now_ms(),
                    }]);
                    update.yielded = Some(true);
                    chat.apply_background_update_for_test(update, cx);
                });
            })
            .unwrap();
        visual.run_until_parked();
        let count = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |shell, _| {
                    shell.notification_state.probe.delivered.len()
                })
                .unwrap()
        };
        assert_eq!(count(visual), 1);
        window
            .update(visual, |shell, _, cx| {
                shell.sessions[&a].update(cx, |chat, cx| chat.stop_if_busy(cx));
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(count(visual), 1, "Stop announces no second finish");
    }

    #[gpui::test]
    fn dock_badge_counts_unseen_finished_sessions_once_and_clears_when_viewed_or_archived(
        cx: &mut TestAppContext,
    ) {
        let (window, a, b) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        // `b` is active, `a` is hidden. When `a` finishes, the badge counts it.
        window
            .update(visual, |shell, _, cx| {
                shell.window_active = true;
                assert_eq!(shell.workspace.active, Some(b));
                let summary_a = shell.sessions[&a].read(cx).summary().clone();
                shell.deliver_session_notice(&summary_a, "agentFinished", "Done", None, cx);
                shell.reconcile_dock_badge(cx);
                assert!(shell.notification_state.finished.contains(&a));
                assert_eq!(shell.notification_state.badge, 1);

                // Adding a pending approval on `a` still counts `a` once.
                let chat_a = shell.sessions[&a].clone();
                chat_a.update(cx, |chat, cx| {
                    chat.push_approval_for_test(
                        monocode_core::agent::Approval {
                            instance: monocode_core::agent::next_approval_instance(),
                            id: "req-finish".into(),
                            title: "Run tests".into(),
                            detail: "cargo test".into(),
                            can_remember: true,
                            remember_scope: None,
                        },
                        cx,
                    );
                });
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |shell, _| {
                assert_eq!(shell.notification_state.badge, 1);
            })
            .unwrap();

        // While the window is inactive, even the active session `b` finishing counts.
        window
            .update(visual, |shell, _, cx| {
                shell.window_active = false;
                let summary_b = shell.sessions[&b].read(cx).summary().clone();
                shell.deliver_session_notice(&summary_b, "agentFinished", "Done B", None, cx);
                shell.reconcile_dock_badge(cx);
                assert!(shell.notification_state.finished.contains(&b));
                assert_eq!(shell.notification_state.badge, 2);

                // Activating the window clears `b` because `b` is visible; `a` stays.
                shell.window_active = true;
                shell.reconcile_dock_badge(cx);
                assert!(!shell.notification_state.finished.contains(&b));
                assert!(shell.notification_state.finished.contains(&a));
                assert_eq!(shell.notification_state.badge, 1);

                // Archiving `a` drops its badge immediately.
                shell.sessions[&a].update(cx, |chat, _| chat.set_archived(true));
                shell.reconcile_dock_badge(cx);
                assert!(!shell.notification_state.finished.contains(&a));
                assert_eq!(shell.notification_state.badge, 0);
            })
            .unwrap();
    }
}
