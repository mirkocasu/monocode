use super::{
    Monos, NotificationChanged, NotificationFinished,
    panels::{
        Field, HabitField, OpenPicker, Route, button, empty_note, empty_state, matches_query,
        search_bar, section_title,
    },
};
use crate::{
    conversation::{Conversation, SessionChanged},
    input::{self, Input},
    markdown::{self, MarkdownRow},
    popover::{Anchor, Menu, MenuEvent},
    store::{Database, locked},
    theme::*,
    ui::{AnchorSlot, icon},
};
use gpui::{
    AnyElement, App, Context, Entity, Focusable, Role, SharedString, Subscription, Window, div,
    prelude::*, px, rgb,
};
use monocode_core::{
    agent::{AccessMode, Settings},
    inbox,
    mono::{
        self, Message, Mono,
        habits::{self, Habit, Outcome, Run, Schedule},
        heartbeat,
    },
    provider::Kind,
    time::{elapsed, now_ms},
};
use std::{
    collections::{HashMap, HashSet},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

pub(super) struct RunningHabit {
    pub(super) mono: String,
    /// None for a heartbeat.
    pub(super) habit: Option<String>,
    pub(super) view: Entity<Conversation>,
    pub(super) launched: u64,
    pub(super) failure: Option<String>,
    /// When the run began waiting on an approval or question, while it does.
    pub(super) waiting_since: Option<u64>,
    /// The run's answer has yielded and its result is recorded: the schedule
    /// moved on, while the conversation and its background tasks go on until
    /// its turn really ends.
    pub(super) recorded: bool,
    /// The report already handed to the Mono's chat, so a run that yields
    /// again reports only an answer it has not posted.
    pub(super) reported: Option<String>,
    /// A card was handed to the Mono's chat after the run was recorded; it may
    /// point at the run's session, which is then kept.
    pub(super) carded: bool,
    pub(super) cards: Vec<serde_json::Value>,
    pub(super) mailbox: Vec<String>,
    _changed: Subscription,
}

/// How long a run may wait on an approval or question nobody answers before
/// it is stopped, so one unattended run does not block every habit. Work is
/// never timed.
const APPROVAL_WAIT_MS: u64 = 12 * 60 * 60 * 1000;

#[derive(Default)]
pub(super) struct State {
    pub(super) habits: Vec<Habit>,
    pub(super) ui: HabitUi,
    pub(super) running: HashMap<i64, RunningHabit>,
    pub(super) active_run: Option<i64>,
    /// Generation and Mono id of an asynchronous `start_run` reservation (`active_run == Some(-1)`).
    pub(super) starting: Option<(u64, String)>,
    pub(super) run_token: u64,
    /// Habit settlements whose habits.json write hasn't landed yet.
    pub(super) finishing: usize,
    pub(super) run_hooks: RunHooks,
    /// The minute the clock labels were last drawn for.
    pub(super) clock_minute: u64,
    /// A pass claiming due habits is under way.
    pub(super) scheduling: bool,
    /// A heartbeat is being prepared. Habits are still claimed meanwhile: its
    /// inbox fetch may take a minute.
    pub(super) beating: bool,
    /// A prepared heartbeat waiting for the current run to end.
    pub(super) beat_ready: Option<(String, String)>,
    /// Whether a scheduling pass has recorded the runs the last process left
    /// unfinished. Only that first pass may: later, a claimed habit is one
    /// this app or the desktop app sharing habits.json is running.
    pub(super) recovered: bool,
    pub(super) tick_job: Option<crate::schedule::JobId>,
    pub(super) tick_idle: bool,
    #[cfg(test)]
    pub(super) ticks: usize,
    #[cfg(test)]
    pub(super) schedule_passes: usize,
}

/// What a worker needs to decide whether a Mono's heartbeat is due.
pub(super) struct HeartbeatCandidate {
    mono: Mono,
    /// The Mono's own chat, habit runs and other app-hidden sessions.
    pub(super) skip: Arc<HashSet<i64>>,
}
/// What one scheduling pass did to a Mono's habits.
#[derive(Debug, Default)]
struct Pass {
    /// False when the habits were left as they were: nothing to write.
    changed: bool,
    claimed: Option<Habit>,
}
/// Records the runs a restart interrupted (on the first pass after launch,
/// when `recover` is set), moves habits missed beyond the grace period to
/// their next slot, and claims the first due habit.
fn schedule_pass(all: &mut [Habit], now: u64, recover: bool) -> Result<Pass, String> {
    let mut changed = false;
    for h in all.iter_mut() {
        // A process restart cannot resume an old provider turn.
        // Record the interruption instead of leaving it claimed forever.
        if let Some(start) = h.running_since.filter(|_| recover) {
            h.finish(Run {
                at: start,
                duration_ms: now.saturating_sub(start),
                outcome: Outcome::Interrupted,
                report: None,
                error: Some("The app closed before this run finished".into()),
            });
            changed = true;
        }
        if h.enabled && h.next_run_at < now && now - h.next_run_at > habits::GRACE_MS {
            h.next_run_at = h.schedule.next(now)?;
            changed = true;
        }
    }
    let Some(h) = all.iter_mut().find(|h| h.due(now)) else {
        return Ok(Pass {
            changed,
            claimed: None,
        });
    };
    h.running_since = Some(now);
    let manual = std::mem::take(&mut h.run_requested);
    if !manual || h.next_run_at <= now {
        h.next_run_at = h.schedule.next(now)?;
    }
    Ok(Pass {
        changed: true,
        claimed: Some(h.clone()),
    })
}
/// Claims `id`'s first due habit, writing habits.json only when the pass
/// changes it.
fn claim_habit(
    root: &std::path::Path,
    id: &str,
    legacy_project: Option<&str>,
    now: u64,
    recover: bool,
) -> Result<Option<Habit>, String> {
    if !schedule_pass(
        &mut habits::load_for(root, id, legacy_project)?,
        now,
        recover,
    )?
    .changed
    {
        return Ok(None);
    }
    habits::update_for(root, id, legacy_project, |all| {
        Ok(schedule_pass(all, now, recover)?.claimed)
    })
}
/// How a habit or heartbeat run reaches outside the app. Tests swap these so
/// a run neither starts a provider turn nor asks the inbox providers.
#[derive(Clone, Copy)]
pub(super) struct RunHooks {
    pub(super) dispatch: fn(&mut Conversation, &Message, &mut Context<Conversation>) -> bool,
    pub(super) inbox: Option<fn(&Database, &Mono) -> InboxFetch>,
}
impl Default for RunHooks {
    fn default() -> Self {
        Self {
            dispatch: Conversation::mono_dispatch,
            inbox: None,
        }
    }
}
pub(super) type InboxFetch = Pin<Box<dyn Future<Output = Vec<inbox::Item>> + Send>>;
/// How long a heartbeat waits for its own inbox fetch before it goes ahead
/// without inbox lines. The next heartbeat reads the inbox from where this
/// one could not.
const INBOX_DEADLINE: Duration = Duration::from_secs(60);
/// The user's inbox across the Mono's projects. Fetched without holding the
/// database or reading the Inbox UI's filters: providers are network calls.
fn fetch_inbox(store: &Database, mono: &Mono) -> InboxFetch {
    let store = store.clone();
    let projects = mono.projects.clone();
    Box::pin(async move {
        let Some(data_dir) = locked(&store)
            .ok()
            .and_then(|db| db.data_dir().map(std::path::Path::to_path_buf))
        else {
            return Vec::new();
        };
        heartbeat::fetch_inbox(&data_dir, &projects)
    })
}
/// What a due heartbeat found before it reads the inbox.
struct Gathered {
    state: heartbeat::State,
    rows: Vec<monocode_core::transcript::Row>,
    sessions: Vec<heartbeat::SessionLead>,
    notes: Vec<heartbeat::NoteLead>,
}
/// Runs on a worker. None when no heartbeat is due; seeds the cursor on the
/// first sight of a Mono.
fn gather_heartbeat(
    store: &Database,
    root: &std::path::Path,
    beat: &HeartbeatCandidate,
    now: u64,
) -> Result<Option<Gathered>, String> {
    let mono = &beat.mono;
    let legacy = mono.legacy_project_hint();
    let state = heartbeat::load_for(root, &mono.id, legacy)?;
    if state.last_run_at == 0 {
        // Enabling heartbeats or a first launch is not inactivity.
        heartbeat::update_for(root, &mono.id, legacy, |s| s.last_run_at = now)?;
        return Ok(None);
    }
    let Some((rows, idle, notes)) = store.read(|db| {
        let chat = mono
            .session_id
            .map(|id| db.mono_session(id))
            .transpose()?
            .flatten();
        let activity = chat.as_ref().map_or(0, |s| s.updated_at);
        if !heartbeat::due(mono.heartbeat_minutes, &state, activity, now) {
            return Ok(None);
        }
        let rows = chat
            .map(|s| db.recent_turns(s.id, heartbeat::BRIEF_TURNS))
            .transpose()?
            .unwrap_or_default();
        if activity > state.last_run_at {
            heartbeat::update_for(root, &mono.id, legacy, |s| s.quiet_streak = 0)?;
        }
        let all = db.sessions()?;
        let since = state.last_run_at;
        let idle: Vec<_> = heartbeat::idle_sessions(
            &all,
            &mono.projects,
            |id| beat.skip.contains(&id),
            since,
            now,
        )
        .into_iter()
        .take(5)
        .cloned()
        .collect();
        let notes = heartbeat::changed_notes(&db.list_notes()?, &mono.projects, since, now);
        Ok(Some((rows, idle, notes)))
    })?
    else {
        return Ok(None);
    };
    let mut sessions = Vec::new();
    for s in idle {
        let rows = store.read(|db| db.recent_turns(s.id, 1))?;
        let (user, agent) = heartbeat::last_exchange(&rows);
        sessions.push(heartbeat::SessionLead {
            id: s.id,
            title: s.title,
            idle_ms: now.saturating_sub(s.updated_at),
            user,
            agent,
        });
    }
    Ok(Some(Gathered {
        state,
        rows,
        sessions,
        notes,
    }))
}
/// Runs on a worker. Advances the cursor whenever a heartbeat is due, even when
/// nothing changed, so a quiet Mono costs no model call. `inbox` holds the
/// items as they stood at `through`.
fn compose_heartbeat(
    root: &std::path::Path,
    mono: &Mono,
    gathered: Gathered,
    inbox: &[inbox::Item],
    through: u64,
    now: u64,
) -> Result<Option<String>, String> {
    let Gathered {
        state,
        rows,
        sessions,
        notes,
    } = gathered;
    let since = state.last_run_at;
    heartbeat::update_for(root, &mono.id, mono.legacy_project_hint(), |s| {
        s.advance(now, through)
    })?;
    let inbox = heartbeat::changed_inbox(inbox, &mono.projects, state.inbox_since(), now);
    let files = mono::load_files(root, mono)?;
    let standing = files
        .soul
        .as_deref()
        .and_then(heartbeat::standing_instructions);
    let digest = heartbeat::digest(sessions, notes, inbox);
    if digest.is_empty() && standing.is_none() {
        return Ok(None);
    }
    let brief = heartbeat::brief(&rows);
    Ok(Some(heartbeat::message(
        standing.as_deref(),
        &digest,
        &state.recent,
        &brief,
        since,
        now,
    )))
}

#[derive(Default)]
pub(super) struct HabitUi {
    saving: bool,
    revision: u64,
    error: Option<String>,
    /// The runs shown open, with their reports parsed once.
    pub(super) expanded: HashMap<(String, u64), Vec<MarkdownRow>>,
}

fn when(at: u64, now: u64) -> String {
    let Some(at) = chrono::DateTime::from_timestamp_millis(at as i64) else {
        return String::new();
    };
    let at = at.with_timezone(&chrono::Local);
    let today = chrono::DateTime::from_timestamp_millis(now as i64)
        .map(|d| d.with_timezone(&chrono::Local).date_naive());
    if Some(at.date_naive()) == today {
        format!("Today {}", at.format("%H:%M"))
    } else if now.saturating_sub(at.timestamp_millis().max(0) as u64) < 6 * 24 * 60 * 60 * 1000 {
        at.format("%a %H:%M").to_string()
    } else {
        at.format("%b %-d, %H:%M").to_string()
    }
}
fn same_day(a: u64, b: u64) -> bool {
    let day = |at| {
        chrono::DateTime::from_timestamp_millis(at as i64)
            .map(|d| d.with_timezone(&chrono::Local).date_naive())
    };
    day(a).is_some() && day(a) == day(b)
}
/// One row per habit, following HabitsList's today/upcoming/done/later order.
fn grouped_habits(
    habits: &[Habit],
    now: u64,
    running: impl Fn(&Habit) -> Option<u64>,
) -> [Vec<usize>; 3] {
    let mut upcoming = Vec::new();
    let mut done = Vec::new();
    let mut later = Vec::new();
    for (ix, h) in habits.iter().enumerate() {
        if let Some(since) = running(h) {
            upcoming.push((0, since, ix));
        } else if h.run_requested || h.enabled && h.next_run_at <= now {
            upcoming.push((1, now, ix));
        } else if h.enabled && same_day(h.next_run_at, now) {
            upcoming.push((2, h.next_run_at, ix));
        } else if let Some(last) = h
            .runs
            .first()
            .map(|r| r.at)
            .or(h.last_run_at)
            .filter(|at| same_day(*at, now))
        {
            done.push((last, ix));
        } else {
            later.push((!h.enabled, h.next_run_at, ix));
        }
    }
    upcoming.sort_by_key(|item| (item.0, item.1));
    done.sort_by_key(|item| item.0);
    later.sort_by_key(|item| (item.0, item.1));
    [
        upcoming.into_iter().map(|item| item.2).collect(),
        done.into_iter().map(|item| item.1).collect(),
        later.into_iter().map(|item| item.2).collect(),
    ]
}
fn section(title: &'static str) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .border_t_1()
        .border_color(content(0.1))
        .px_2()
        .pt_3()
        .pb_4()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title(title).px_2())
}
fn property(label: &'static str, value: impl IntoElement) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .items_start()
        .gap_2()
        .text_size(px(12.))
        .line_height(px(28.))
        .child(
            div()
                .w(px(80.))
                .flex_shrink_0()
                .text_color(content(0.45))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(content(0.85))
                .child(value),
        )
}
/// Fixed controls must never be compressed by a large, scrollable draft.
fn habit_field(field: Entity<Input>) -> gpui::Div {
    div()
        .px_2()
        .py_1()
        .rounded_md()
        .hover(|s| s.bg(content(0.05)))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .overflow_hidden()
        .child(field)
}
fn habit_icon_button(
    id: SharedString,
    label: &'static str,
    glyph: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .flex_shrink_0()
        .size(px(24.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .text_color(content(0.5))
        .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
        .child(icon(glyph, 14.))
}
impl Monos {
    pub(super) fn attention_views(&self, id: &str, cx: &App) -> Vec<Entity<Conversation>> {
        self.scheduler
            .running
            .iter()
            .filter(|(_, r)| r.mono == id)
            .flat_map(|(&session, _)| self.run_attention_views(session, cx))
            .collect()
    }
    /// The views of one run, and of the child launches it awaits, that wait on
    /// an approval or question.
    fn run_attention_views(&self, session: i64, cx: &App) -> Vec<Entity<Conversation>> {
        let mut views = Vec::new();
        let Some(run) = self.scheduler.running.get(&session) else {
            return views;
        };
        if run.view.read(cx).needs_approval() {
            views.push(run.view.clone());
        }
        if let Some(owner) = self.owner.upgrade() {
            for launch in self
                .roster
                .data
                .monos
                .iter()
                .flat_map(|m| m.launches.iter())
                .filter(|l| l.awaits(session))
            {
                if let Some(view) = owner
                    .read(cx)
                    .mono_session_entity(launch.session_id)
                    .filter(|v| v.read(cx).needs_approval())
                {
                    views.push(view);
                }
            }
        }
        views
    }

    pub(super) fn habit_running_since(&self, habit: &Habit) -> Option<u64> {
        self.scheduler
            .running
            .values()
            .find(|r| {
                !r.recorded
                    && r.habit.as_ref() == Some(&habit.id)
                    && self.roster.active.as_deref() == Some(r.mono.as_str())
            })
            .map(|r| r.launched)
            .or(habit.running_since)
    }
    fn habit_busy(&self, habit: &Habit) -> bool {
        self.habit_running_since(habit).is_some()
            || habit.run_requested
            || habit.enabled && habit.next_run_at <= now_ms()
    }
    pub(super) fn habits_list(&mut self, mono: &Mono, cx: &mut Context<Self>) -> AnyElement {
        let filter = self.field(Field::HabitSearch, "Search habits…", String::new(), cx);
        let query = filter.read(cx).text().to_string();
        let groups = grouped_habits(&self.scheduler.habits, now_ms(), |h| {
            self.habit_running_since(h)
        })
        .map(|items| {
            items
                .into_iter()
                .filter(|ix| {
                    let h = &self.scheduler.habits[*ix];
                    matches_query(
                        &query,
                        &format!("{} {} {}", h.name, h.instructions, h.schedule.label()),
                    )
                })
                .collect::<Vec<_>>()
        });
        let no_matches =
            !self.scheduler.habits.is_empty() && groups.iter().all(|items| items.is_empty());
        let list = div()
            .id("mono-habits-list")
            .debug_selector(|| "mono-habits-list".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap_4()
            .when(no_matches, |d| {
                d.child(empty_state("search-01", "No habits match this search."))
            })
            .when(self.scheduler.habits.is_empty(), |d| {
                d.child(
                    empty_note("clock")
                        .flex_1()
                        .min_h(px(160.))
                        .child(format!(
                            "Ask {} to put recurring work on a schedule, like a morning digest or a weekly report.",
                            mono.label()
                        )),
                )
            })
            .children(
                ["Up next today", "Done today", "Later"]
                    .into_iter()
                    .zip(groups)
                    .filter(|(_, items)| !items.is_empty())
                    .map(|(title, items)| {
                        div()
                            .flex_shrink_0()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(div().px_2().text_size(px(11.)).text_color(content(0.4)).child(title))
                            .children(
                                items
                                    .into_iter()
                                    .map(|ix| self.habit_row(&self.scheduler.habits[ix], mono, cx)),
                            )
                    }),
            );
        div()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .when(!self.scheduler.habits.is_empty(), |d| {
                d.child(search_bar(filter))
            })
            .child(list)
            .into_any_element()
    }
    fn habit_row(&self, h: &Habit, mono: &Mono, cx: &mut Context<Self>) -> AnyElement {
        let id = h.id.clone();
        let since = self.habit_running_since(h);
        let subtitle = if let Some(since) = since {
            format!("Running now · {}", elapsed(now_ms().saturating_sub(since)))
        } else if self.habit_busy(h) {
            "Starting…".into()
        } else if h.enabled {
            h.schedule.label()
        } else {
            format!("Paused · {}", h.schedule.label())
        };
        super::panels::outlined(div().id(SharedString::from(format!("mono-habit-{id}"))))
            .debug_selector({
                let id = id.clone();
                move || format!("mono-habit-{id}")
            })
            .group("mono-habit")
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                div()
                    .id(SharedString::from(format!("mono-habit-open-{id}")))
                    .role(Role::Button)
                    .aria_label(h.name.clone())
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .px(px(10.))
                    .py_2()
                    .child(
                        div()
                            .size(px(28.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .bg(content(0.06))
                            .child(if since.is_some() {
                                div()
                                    .size(px(8.))
                                    .rounded_full()
                                    .bg(rgb(mono.color))
                                    .into_any_element()
                            } else {
                                icon("clock", 14.)
                                    .text_color(content(if h.enabled { 0.6 } else { 0.3 }))
                                    .into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(20.))
                                    .truncate()
                                    .text_color(content(if h.enabled || since.is_some() {
                                        0.85
                                    } else {
                                        0.45
                                    }))
                                    .child(h.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .truncate()
                                    .text_color(content(0.4))
                                    .child(subtitle),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.surfaces.overview.route = Some(Route::Habit(id.clone()));
                        this.clear_habit_fields();
                        cx.notify();
                    })),
            )
            .child(self.habit_actions(h, false, cx).pr_2())
            .into_any_element()
    }
    fn habit_actions(&self, h: &Habit, page: bool, cx: &mut Context<Self>) -> gpui::Div {
        let busy = self.habit_busy(h);
        let running = self.habit_running_since(h).is_some();
        let run = h.id.clone();
        let toggle = h.id.clone();
        let remove = h.id.clone();
        let suffix = if page {
            String::new()
        } else {
            format!("-{}", h.id)
        };
        div()
            .when(!page, |d| {
                d.opacity(0.).group_hover("mono-habit", |s| s.opacity(1.))
            })
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                habit_icon_button(
                    SharedString::from(format!("mono-habit-run{suffix}")),
                    if running {
                        "Already running"
                    } else if busy {
                        "Starting"
                    } else {
                        "Run now"
                    },
                    "zap",
                )
                .debug_selector({
                    let suffix = suffix.clone();
                    move || format!("mono-habit-run{suffix}")
                })
                .when(busy, |d| d.opacity(0.35))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !busy {
                        this.request_habit(&run, cx);
                    }
                })),
            )
            .child(
                habit_icon_button(
                    SharedString::from(format!("mono-habit-toggle{suffix}")),
                    if h.enabled { "Pause" } else { "Resume" },
                    if h.enabled {
                        "queue-pause"
                    } else {
                        "queue-play"
                    },
                )
                .debug_selector({
                    let suffix = suffix.clone();
                    move || format!("mono-habit-toggle{suffix}")
                })
                .on_click(cx.listener(move |this, _, _, cx| this.habit_toggle(&toggle, cx))),
            )
            .child(
                habit_icon_button(
                    SharedString::from(format!("mono-habit-delete{suffix}")),
                    "Remove",
                    "trash",
                )
                .debug_selector(move || format!("mono-habit-delete{suffix}"))
                .on_click(cx.listener(move |this, _, _, cx| this.remove_habit(&remove, cx))),
            )
    }
    pub(super) fn clear_habit_fields(&mut self) {
        self.surfaces
            .editor
            .retain_fields(|key| !matches!(key, Field::Habit(_)));
        self.scheduler.ui.error = None;
        self.scheduler.ui.revision = self.scheduler.ui.revision.wrapping_add(1);
    }
    pub(super) fn habit_toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(mono) = self.roster.active.clone() else {
            return;
        };
        let root = self.root.clone();
        let legacy = self.legacy_project(&mono);
        let target = mono.clone();
        let id = id.to_string();
        self.file_work(
            mono,
            move || {
                habits::update_for(&root, &target, legacy.as_deref(), |all| {
                    let h = all
                        .iter_mut()
                        .find(|h| h.id == id)
                        .ok_or("Habit not found")?;
                    h.enabled = !h.enabled;
                    if h.enabled {
                        h.next_run_at = h.schedule.next(now_ms())?;
                    }
                    Ok(())
                })
            },
            cx,
        );
    }
    pub(super) fn habit_page(
        &mut self,
        mono: &Mono,
        id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(id) = id {
            let Some(h) = self.scheduler.habits.iter().find(|h| h.id == id).cloned() else {
                return div()
                    .size_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(self.page_header("Habit", cx))
                    .child(
                        div()
                            .p_4()
                            .text_size(px(12.))
                            .text_color(content(0.45))
                            .child("This habit is no longer available."),
                    )
                    .into_any_element();
            };
            return self.habit_detail(mono, h, cx);
        }
        self.new_habit_page(window, cx)
    }
    fn habit_detail(&self, mono: &Mono, h: Habit, cx: &mut Context<Self>) -> AnyElement {
        let since = self.habit_running_since(&h);
        let mut info = div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .px_4()
            .py_3()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(property(
                "Runs",
                if h.enabled {
                    h.schedule.label()
                } else {
                    "Paused".into()
                },
            ));
        if since.is_none() && self.habit_busy(&h) {
            info = info.child(property("Next", "Starting…"));
        } else if h.enabled {
            info = info.child(property("Next", when(h.next_run_at, now_ms())));
        }
        let mut history = section("Recent runs");
        if let Some(since) = since {
            history = history.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .px_2()
                    .py_2()
                    .text_size(px(12.))
                    .child(
                        div()
                            .size(px(8.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(rgb(mono.color)),
                    )
                    .child(div().flex_1().min_w_0().child("Running now"))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(content(0.4))
                            .child(elapsed(now_ms().saturating_sub(since))),
                    ),
            );
        }
        if h.runs.is_empty() && since.is_none() {
            history = history.child(
                div()
                    .px_2()
                    .py_3()
                    .text_size(px(12.))
                    .text_color(content(0.4))
                    .child("It hasn't run yet."),
            );
        }
        for run in &h.runs {
            history = history.child(self.habit_run_row(mono, &h, run, cx));
        }
        div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                self.page_header(&h.name, cx)
                    .child(self.habit_actions(&h, true, cx)),
            )
            .child(
                div()
                    .id("mono-habit-editor")
                    .debug_selector(|| "mono-habit-editor".into())
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(info)
                    .child(
                        section("What it does").child(
                            div()
                                .id("mono-habit-instructions")
                                .debug_selector(|| "mono-habit-instructions".into())
                                .w_full()
                                .min_w_0()
                                .flex_shrink_0()
                                .px_2()
                                .text_size(px(12.))
                                .line_height(px(20.))
                                .text_color(content(0.75))
                                .child(h.instructions.clone()),
                        ),
                    )
                    .child(history),
            )
            .into_any_element()
    }
    fn habit_run_row(
        &self,
        mono: &Mono,
        h: &Habit,
        run: &Run,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = (h.id.clone(), run.at);
        let expanded = self.scheduler.ui.expanded.contains_key(&key);
        let detail = run
            .report
            .as_ref()
            .or(run.error.as_ref())
            .is_some_and(|text| !text.is_empty());
        let (label, color) = match run.outcome {
            Outcome::Posted => ("Messaged you", rgb(mono.color).into()),
            Outcome::Quiet => ("Nothing to report", content(0.25)),
            Outcome::Failed | Outcome::Interrupted => {
                ("Couldn't finish", rgb(crate::ui::DANGER).into())
            }
        };
        let time = format!(
            "{}{}",
            when(run.at, now_ms()),
            if run.duration_ms > 0 {
                format!(" · {}", elapsed(run.duration_ms))
            } else {
                String::new()
            }
        );
        let mut card = div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .rounded_md()
            .when(expanded && detail, |d| d.bg(content(0.05)))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "mono-habit-history-{}-{}",
                        h.id, run.at
                    )))
                    .debug_selector({
                        let id = h.id.clone();
                        let at = run.at;
                        move || format!("mono-habit-history-{id}-{at}")
                    })
                    .role(Role::Button)
                    .aria_label(format!("{label}, {time}"))
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .py_2()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2p5()
                    .text_size(px(12.))
                    .when(detail, |d| {
                        d.aria_expanded(expanded).hover(|s| s.bg(content(0.05)))
                    })
                    .child(div().size(px(8.)).flex_shrink_0().rounded_full().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(72.))
                            .truncate()
                            .text_color(content(0.85))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(content(0.4))
                            .child(time),
                    )
                    .on_click({
                        let key = key.clone();
                        let project = mono.projects.first().cloned().unwrap_or_default();
                        cx.listener(move |this, _, _, cx| {
                            if detail {
                                if this.scheduler.ui.expanded.remove(&key).is_none() {
                                    let rows = this.report_rows(&key, &project);
                                    this.scheduler.ui.expanded.insert(key.clone(), rows);
                                }
                                cx.notify();
                            }
                        })
                    }),
            );
        if expanded && detail {
            let mut body = div()
                .id(SharedString::from(format!(
                    "mono-habit-report-{}-{}",
                    h.id, run.at
                )))
                .debug_selector({
                    let id = h.id.clone();
                    let at = run.at;
                    move || format!("mono-habit-report-{id}-{at}")
                })
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .overflow_hidden()
                .pl(px(26.))
                .pr_3()
                .pb_3()
                .text_size(px(12.))
                .line_height(px(20.));
            if run.report.is_some() {
                body = body.children(
                    self.scheduler
                        .ui
                        .expanded
                        .get(&key)
                        .into_iter()
                        .flatten()
                        .enumerate()
                        .map(|(ix, row)| {
                            markdown::document_row(
                                row,
                                format!("habit-report-{}-{}-{ix}", h.id, run.at).into(),
                                None,
                            )
                        }),
                );
            } else if let Some(error) = &run.error {
                body = body.child(
                    div()
                        .text_color(rgb(crate::ui::DANGER))
                        .child(error.clone()),
                );
            }
            card = card.child(body);
        }
        card.into_any_element()
    }
    fn report_rows(&self, (habit, at): &(String, u64), project: &str) -> Vec<MarkdownRow> {
        let Some(report) = self
            .scheduler
            .habits
            .iter()
            .find(|h| &h.id == habit)
            .and_then(|h| h.runs.iter().find(|r| r.at == *at))
            .and_then(|r| r.report.as_deref())
        else {
            return Vec::new();
        };
        let mut rows = markdown::document_rows(report, Some(project), false);
        if let Some(first) = rows.first_mut() {
            first.gap = 0.;
        }
        rows
    }
    fn new_habit_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let fresh = !self
            .surfaces
            .editor
            .fields
            .contains_key(&Field::Habit(HabitField::Name));
        let name = self.field(Field::Habit(HabitField::Name), "Name", String::new(), cx);
        let instructions = self.field(
            Field::Habit(HabitField::Instructions),
            "",
            String::new(),
            cx,
        );
        if fresh {
            // Views are rendered lazily during prepaint. The chat composer may
            // already have claimed this frame's accessibility focus, so moving
            // focus here would let the new field claim it a second time.
            let manager = cx.weak_entity();
            let focus = name.focus_handle(cx);
            let field_id = name.entity_id();
            let revision = self.scheduler.ui.revision;
            window.on_next_frame(move |window, cx| {
                let _ = manager.update(cx, |this, cx| {
                    if this.surfaces.overview.route == Some(Route::NewHabit)
                        && this.scheduler.ui.revision == revision
                        && this
                            .surfaces
                            .editor
                            .fields
                            .get(&Field::Habit(HabitField::Name))
                            .is_some_and(|field| field.entity_id() == field_id)
                    {
                        window.focus(&focus, cx);
                    }
                });
            });
            name.update(cx, |f, _| f.set_max_chars(80));
            instructions.update(cx, |f, _| {
                f.set_max_chars(4000);
                f.set_font_size(12.);
                f.set_line_height(20.);
            });
            for field in [&name, &instructions] {
                let submitted = cx.subscribe(field, |this, _, _: &input::Submitted, cx| {
                    this.save_habit(cx)
                });
                self.surfaces.editor.observe_field(field, submitted);
            }
        }
        for (key, text) in [
            (HabitField::Kind, "daily"),
            (HabitField::Time, "09:00"),
            (HabitField::Minute, "0"),
            (HabitField::Weekday, "1"),
        ] {
            self.field(Field::Habit(key), key.id(), text.into(), cx);
        }
        self.surfaces.editor.fields[&Field::Habit(HabitField::Time)]
            .update(cx, |f, _| f.set_max_chars(5));
        let ready = !self.scheduler.ui.saving
            && !self.habit_value(HabitField::Name, cx).trim().is_empty()
            && !self
                .habit_value(HabitField::Instructions, cx)
                .trim()
                .is_empty();
        let next = self
            .habit_schedule(cx)
            .next(now_ms())
            .map(|at| when(at, now_ms()))
            .unwrap_or_else(|_| "Choose a valid time (HH:MM)".into());
        div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                self.page_header("New habit", cx).child(
                    button(
                        "mono-habit-save",
                        if self.scheduler.ui.saving {
                            "Creating…"
                        } else {
                            "Create"
                        },
                    )
                    .debug_selector(|| "mono-habit-save".into())
                    .flex_shrink_0()
                    .h(px(24.))
                    .py_0()
                    .px_2()
                    .bg(content(0.1))
                    .when(!ready, |d| d.opacity(0.4))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if ready {
                            this.save_habit(cx);
                        }
                    })),
                ),
            )
            .child(
                div()
                    .id("mono-habit-editor")
                    .debug_selector(|| "mono-habit-editor".into())
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("mono-habit-name-field")
                            .debug_selector(|| "mono-habit-name-field".into())
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .px_2()
                            .pt_3()
                            .child(
                                habit_field(name)
                                    .h(px(32.))
                                    .py_1p5()
                                    .font_weight(gpui::FontWeight::MEDIUM),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .px_4()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(property("Runs", self.schedule_controls(cx)))
                            .child(property("Next", next)),
                    )
                    .child(
                        section("What it does")
                            .child(
                                div()
                                    .id("mono-habit-prompt-field")
                                    .debug_selector(|| "mono-habit-prompt-field".into())
                                    .w_full()
                                    .min_w_0()
                                    .flex_shrink_0()
                                    .child(habit_field(instructions)),
                            )
                            .when_some(self.scheduler.ui.error.clone(), |d, error| {
                                d.child(
                                    div()
                                        .px_2()
                                        .pt_2()
                                        .text_size(px(12.))
                                        .text_color(rgb(crate::ui::DANGER))
                                        .child(error),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }
    fn habit_schedule(&self, cx: &App) -> Schedule {
        Schedule {
            schedule_kind: self.habit_value(HabitField::Kind, cx),
            time: self.habit_value(HabitField::Time, cx).trim().into(),
            minute: self
                .habit_value(HabitField::Minute, cx)
                .parse()
                .unwrap_or(60),
            day_of_week: self
                .habit_value(HabitField::Weekday, cx)
                .parse()
                .unwrap_or(7),
        }
    }
    fn habit_value(&self, field: HabitField, cx: &App) -> String {
        self.value(&Field::Habit(field), cx)
    }
    fn schedule_picker(
        &self,
        field: HabitField,
        label: &'static str,
        current: String,
        choices: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = choices
            .iter()
            .find(|(value, _)| value == &current)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| current.clone());
        let anchor = AnchorSlot::default();
        let focus = self.surfaces.editor.fields[&Field::Habit(field)].focus_handle(cx);
        let keyboard_choices = choices.clone();
        let keyboard_anchor = anchor.clone();
        let expanded = self
            .surfaces
            .overlays
            .picker
            .as_ref()
            .is_some_and(|p| p.schedule == Some(field));
        div()
            .id(field.id())
            .debug_selector(move || format!("mono-{}-picker", field.id()))
            .role(Role::ComboBox)
            .aria_label(format!("{label}: {selected}"))
            .aria_expanded(expanded)
            .track_focus(&focus)
            .tab_index(0)
            .relative()
            .h(px(28.))
            .max_w_full()
            .flex_shrink_0()
            .px_2()
            .rounded_md()
            .bg(content(0.1))
            .hover(|s| s.bg(content(0.14)))
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(12.))
            .line_height(px(16.))
            .child(anchor.probe())
            .child(div().min_w_0().truncate().child(selected))
            .child(icon("chevron-down", 12.))
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if matches!(
                        event.keystroke.key.as_str(),
                        "enter" | "space" | "down" | "up"
                    ) {
                        this.open_schedule_picker(
                            field,
                            label,
                            keyboard_choices.clone(),
                            keyboard_anchor.clone(),
                            window,
                            cx,
                        );
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(
                    &this.surfaces.editor.fields[&Field::Habit(field)].focus_handle(cx),
                    cx,
                );
                this.open_schedule_picker(
                    field,
                    label,
                    choices.clone(),
                    anchor.clone(),
                    window,
                    cx,
                );
            }))
            .into_any_element()
    }
    fn open_schedule_picker(
        &mut self,
        field: HabitField,
        label: &'static str,
        choices: Vec<(String, String)>,
        anchor: AnchorSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.habit_value(field, cx);
        let items = choices
            .into_iter()
            .map(|(value, label)| {
                crate::popover::MenuAction::new(value.clone(), label)
                    .checked(value == current)
                    .into()
            })
            .collect();
        let menu = cx.new(|cx| {
            Menu::new(label, items, window, cx)
                .width(240.)
                .select_value(&current)
        });
        let picked = cx.subscribe(&menu, move |this, _, event: &MenuEvent, cx| {
            if let MenuEvent::Picked(value, _) = event
                && let Some(input) = this.surfaces.editor.fields.get(&Field::Habit(field))
            {
                input.update(cx, |input, cx| input.set_text(value.to_string(), cx));
            }
            this.surfaces.overlays.picker = None;
            cx.notify();
        });
        self.surfaces.overlays.picker = Some(OpenPicker {
            schedule: Some(field),
            menu,
            anchor: Anchor::Slot(anchor),
            width: 240.,
            align: crate::popover::Align::Start,
            _events: vec![picked],
        });
        cx.notify();
    }
    fn schedule_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let kind = self.habit_value(HabitField::Kind, cx);
        let choices = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(value, label)| (value.to_string(), label.to_string()))
                .collect()
        };
        let days = [
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
        ];
        div()
            .id("mono-habit-schedule")
            .debug_selector(|| "mono-habit-schedule".into())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .py_0p5()
            .child(self.schedule_picker(
                HabitField::Kind,
                "Repeats",
                kind.clone(),
                choices(&[
                    ("daily", "Daily"),
                    ("weekdays", "Weekdays"),
                    ("weekly", "Weekly"),
                    ("hourly", "Hourly"),
                ]),
                cx,
            ))
            .when(kind == "weekly", |d| {
                d.child(div().text_color(content(0.45)).child("on")).child(
                    self.schedule_picker(
                        HabitField::Weekday,
                        "Day",
                        self.habit_value(HabitField::Weekday, cx),
                        days.into_iter()
                            .enumerate()
                            .map(|(ix, label)| (ix.to_string(), label.into()))
                            .collect(),
                        cx,
                    ),
                )
            })
            .child(div().text_color(content(0.45)).child("at"))
            .when(kind == "hourly", |d| {
                d.child(
                    self.schedule_picker(
                        HabitField::Minute,
                        "Minute",
                        self.habit_value(HabitField::Minute, cx),
                        [0, 15, 30, 45]
                            .into_iter()
                            .map(|minute| (minute.to_string(), format!(":{minute:02}")))
                            .collect(),
                        cx,
                    ),
                )
            })
            .when(kind != "hourly", |d| {
                d.child(
                    habit_field(
                        self.surfaces.editor.fields[&Field::Habit(HabitField::Time)].clone(),
                    )
                    .w(px(84.))
                    .h(px(28.))
                    .bg(content(0.1)),
                )
            })
            .into_any_element()
    }
    fn save_habit(&mut self, cx: &mut Context<Self>) {
        if self.scheduler.ui.saving || self.surfaces.overview.route != Some(Route::NewHabit) {
            return;
        }
        let Some(mono) = self.roster.active.clone() else {
            return;
        };
        let name = self
            .habit_value(HabitField::Name, cx)
            .trim()
            .chars()
            .take(80)
            .collect();
        let instructions = self
            .habit_value(HabitField::Instructions, cx)
            .trim()
            .chars()
            .take(4000)
            .collect();
        let habit = match Habit::new(name, instructions, self.habit_schedule(cx), now_ms()) {
            Ok(h) => h,
            Err(error) => {
                self.scheduler.ui.error = Some(error);
                cx.notify();
                return;
            }
        };
        self.scheduler.ui.saving = true;
        self.scheduler.ui.error = None;
        let root = self.root.clone();
        let legacy = self.legacy_project(&mono);
        let target = mono.clone();
        let revision = self.scheduler.ui.revision;
        let work = cx.background_executor().spawn(async move {
            habits::update_for(&root, &target, legacy.as_deref(), |all| {
                all.push(habit.clone());
                Ok(())
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.scheduler.ui.saving = false;
                match result {
                    Ok(()) => {
                        this.reload_files(&mono, cx);
                        if this.roster.active.as_deref() == Some(&mono)
                            && this.surfaces.overview.route == Some(Route::NewHabit)
                            && this.scheduler.ui.revision == revision
                        {
                            this.surfaces.overview.route = None;
                            this.clear_habit_fields();
                        }
                    }
                    Err(error) => {
                        if this.roster.active.as_deref() == Some(&mono)
                            && this.scheduler.ui.revision == revision
                        {
                            this.scheduler.ui.error = Some(error);
                        }
                    }
                }
                this.changed(cx);
            });
        })
        .detach();
        cx.notify();
    }
    fn request_habit(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .scheduler
            .habits
            .iter()
            .find(|h| h.id == id)
            .is_none_or(|h| self.habit_busy(h))
        {
            return;
        }
        let Some(mono) = self.roster.active.clone() else {
            return;
        };
        let root = self.root.clone();
        let legacy = self.legacy_project(&mono);
        let target = mono.clone();
        let id = id.to_string();
        if let Some(h) = self.scheduler.habits.iter_mut().find(|h| h.id == id) {
            h.run_requested = true;
        }
        let work = cx.background_executor().spawn(async move {
            habits::update_for(&root, &target, legacy.as_deref(), |all| {
                all.iter_mut()
                    .find(|h| h.id == id)
                    .ok_or("Habit not found")?
                    .run_requested = true;
                Ok(())
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.error = Some(error);
                }
                this.reload_files(&mono, cx);
                this.check_habits(now_ms(), cx);
                this.changed(cx);
            });
        })
        .detach();
        cx.notify();
    }
    fn remove_habit(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(mono) = self.roster.active.clone() else {
            return;
        };
        let root = self.root.clone();
        let legacy = self.legacy_project(&mono);
        let target = mono.clone();
        let id = id.to_string();
        let removed = id.clone();
        let work = cx.background_executor().spawn(async move {
            habits::update_for(&root, &target, legacy.as_deref(), |all| {
                all.retain(|h| h.id != id);
                Ok(())
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.reload_files(&mono, cx);
                        if this.roster.active.as_deref() == Some(&mono)
                            && this.surfaces.overview.route == Some(Route::Habit(removed.clone()))
                        {
                            this.surfaces.overview.route = None;
                            this.clear_habit_fields();
                        }
                    }
                    Err(error) => this.error = Some(error),
                }
                this.changed(cx);
            });
        })
        .detach();
    }
    /// Monos whose chat is idle with nothing queued; habits run first.
    pub(super) fn heartbeat_candidates(&self, cx: &App) -> Vec<HeartbeatCandidate> {
        let mut skip: HashSet<i64> = self.roster.data.hidden_sessions.iter().copied().collect();
        for m in &self.roster.data.monos {
            skip.extend(m.session_id);
            skip.extend(m.habit_sessions.iter().copied());
        }
        let skip = Arc::new(skip);
        self.roster
            .data
            .monos
            .iter()
            .filter(|m| self.may_beat(m, cx))
            .map(|m| HeartbeatCandidate {
                mono: m.clone(),
                skip: Arc::clone(&skip),
            })
            .collect()
    }
    /// Whether a heartbeat for `m` may run now: heartbeats are on and its chat
    /// has nothing of its own under way.
    fn may_beat(&self, m: &Mono, cx: &App) -> bool {
        m.heartbeat_minutes > 0
            && m.session_id.is_some()
            && m.outbox.is_empty()
            && !self
                .roster
                .chats
                .get(&m.id)
                .is_some_and(|v| v.read(cx).is_busy())
            && !self.roster.inflight.contains_key(&m.id)
    }
    /// Starts a prepared heartbeat if its Mono may still beat. One whose Mono
    /// is busy waits for a later pass; one whose Mono stopped beating is
    /// dropped.
    fn start_prepared_heartbeat(&mut self, id: String, text: String, cx: &mut Context<Self>) {
        let Some(mono) = self.roster.get(&id) else {
            return;
        };
        if mono.heartbeat_minutes == 0 || mono.session_id.is_none() {
            return;
        }
        if self.may_beat(mono, cx) {
            self.start_heartbeat(&id, text, cx);
        } else {
            self.scheduler.beat_ready = Some((id, text));
        }
    }
    /// A quiet heartbeat leaves nothing behind: no hidden session, no history.
    fn discard_quiet_heartbeat(&mut self, mono: &str, session: i64, cx: &mut Context<Self>) {
        if let Some(m) = self.roster.get_mut(mono) {
            m.habit_sessions.retain(|&s| s != session);
        }
        self.roster.data.hidden_sessions.retain(|&s| s != session);
        self.save(cx);
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let recordings = locked(&store)?.delete(session)?;
            recordings.forget();
            Ok(())
        });
        self.surface(work, cx);
    }
    pub(super) fn needs_tick(&self) -> bool {
        self.prefs.monos
            && (!self.roster.data.monos.is_empty()
                || !self.scheduler.running.is_empty()
                || self.scheduler.active_run.is_some()
                || self.scheduler.finishing > 0
                || self.scheduler.beat_ready.is_some())
    }
    pub(super) fn wake_tick(&mut self, cx: &mut Context<Self>) {
        if self.scheduler.tick_idle && self.needs_tick() {
            self.scheduler.tick_idle = false;
            if let Some(job) = self.scheduler.tick_job {
                crate::schedule::wake(job, cx);
            }
        }
    }
    pub(super) fn tick(&mut self, cx: &mut Context<Self>) -> crate::schedule::Next {
        #[cfg(test)]
        {
            self.scheduler.ticks += 1;
        }
        self.scheduler.tick_idle = false;
        self.sweep_receipts(cx);
        if !self.needs_tick() {
            self.scheduler.tick_idle = true;
            return crate::schedule::Next::Idle;
        }
        let now = now_ms();
        self.check_habits(now, cx);
        if self.clock_labels_moved(now) {
            cx.notify();
        }
        crate::schedule::Next::Every
    }
    /// Whether a label that counts time could read differently than when the
    /// clock last redrew: a run's duration counts seconds, every other one
    /// minutes; a run whose answer is recorded counts nothing. Nothing else on
    /// the Mono pages moves with the clock.
    pub(super) fn clock_labels_moved(&mut self, now: u64) -> bool {
        let minute = now / 60_000;
        let rolled = std::mem::replace(&mut self.scheduler.clock_minute, minute) != minute;
        let shown = self.roster.active.is_some() || !self.floating.windows.is_empty();
        let counting = self.scheduler.running.values().any(|run| !run.recorded);
        shown && (rolled || counting)
    }
    /// Stops a run that has waited on an approval or question for longer than
    /// `APPROVAL_WAIT_MS`: it waits on a person, not on work. A run whose
    /// answer is already recorded blocks nothing and is left alone.
    fn stop_unanswered_runs(&mut self, now: u64, cx: &mut Context<Self>) {
        let waiting = self
            .scheduler
            .running
            .iter()
            .filter(|(id, r)| !r.recorded && !self.run_attention_views(**id, cx).is_empty())
            .map(|(&id, _)| id)
            .collect::<HashSet<_>>();
        let timed_out: Vec<_> = self
            .scheduler
            .running
            .iter_mut()
            .filter_map(|(&id, run)| {
                if run.recorded || !waiting.contains(&id) {
                    run.waiting_since = None;
                    return None;
                }
                let since = *run.waiting_since.get_or_insert(now);
                (now.saturating_sub(since) > APPROVAL_WAIT_MS).then_some(id)
            })
            .collect();
        for id in timed_out {
            if let Some(run) = self.scheduler.running.get_mut(&id) {
                run.failure = Some("Habit timed out while waiting for work or an answer".into());
                run.mailbox.clear();
                run.view.update(cx, |v, cx| v.stop_if_busy(cx));
            }
            let children = self
                .roster
                .data
                .monos
                .iter_mut()
                .flat_map(|m| m.launches.iter_mut())
                .filter(|l| l.awaits(id))
                .map(|l| {
                    l.dismissed = true;
                    l.session_id
                })
                .collect::<Vec<_>>();
            if let Some(owner) = self.owner.upgrade() {
                for child in children {
                    if let Some(view) = owner.read(cx).mono_session_entity(child) {
                        view.update(cx, |v, cx| v.stop_if_busy(cx));
                    }
                }
            }
            self.habit_changed(id, cx);
        }
    }
    pub(super) fn check_habits(&mut self, now: u64, cx: &mut Context<Self>) {
        if let Some(id) = self.roster.active.clone() {
            self.refresh_work(&id, cx);
        }
        self.refresh_cards(cx);
        self.stop_unanswered_runs(now, cx);
        self.check_completions(cx);
        // A finished run's habits.json write may not have landed yet; a pass
        // now would record that run as interrupted.
        if self.scheduler.scheduling
            || self.scheduler.active_run.is_some()
            || self.scheduler.finishing > 0
        {
            return;
        }
        let ids: Vec<_> = self
            .roster
            .data
            .monos
            .iter()
            .map(|m| (m.id.clone(), m.legacy_project_hint().map(str::to_owned)))
            .collect();
        if ids.is_empty() {
            self.heartbeat(now, cx);
            return;
        }
        #[cfg(test)]
        {
            self.scheduler.schedule_passes += 1;
        }
        self.scheduler.scheduling = true;
        let root = self.root.clone();
        let recover = !self.scheduler.recovered;
        let work = cx.background_executor().spawn(async move {
            for (id, legacy) in ids {
                if let Some(habit) = claim_habit(&root, &id, legacy.as_deref(), now, recover)? {
                    return Ok::<_, String>(Some((id, habit)));
                }
            }
            Ok(None)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.scheduler.scheduling = false;
                // A claim returns before the later Monos were recovered.
                this.scheduler.recovered |= recover && matches!(result, Ok(None));
                match result {
                    Ok(Some((id, habit))) => {
                        if this.roster.get(&id).is_some() {
                            this.start_habit(&id, habit, cx);
                        }
                    }
                    Ok(None) => this.heartbeat(now, cx),
                    Err(e) => {
                        this.error = Some(e);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    /// Habits go first: a heartbeat runs once a pass found no habit due.
    fn heartbeat(&mut self, now: u64, cx: &mut Context<Self>) {
        if let Some((id, text)) = self.scheduler.beat_ready.take() {
            self.start_prepared_heartbeat(id, text, cx);
            return;
        }
        if self.scheduler.beating {
            return;
        }
        let beats = self.heartbeat_candidates(cx);
        if beats.is_empty() {
            return;
        }
        self.scheduler.beating = true;
        let store = self.store.clone();
        let root = self.root.clone();
        let fetch = self.scheduler.run_hooks.inbox.or_else(|| {
            crate::outside::live(cx).then_some(fetch_inbox as fn(&Database, &Mono) -> InboxFetch)
        });
        cx.spawn(async move |this, cx| {
            let result = async {
                for beat in beats {
                    let (beat, gathered) = cx
                        .background_executor()
                        .spawn({
                            let (store, root) = (store.clone(), root.clone());
                            async move {
                                let gathered = gather_heartbeat(&store, &root, &beat, now);
                                (beat, gathered)
                            }
                        })
                        .await;
                    let Some(gathered) = gathered? else {
                        continue;
                    };
                    let since = gathered.state.inbox_since();
                    let mono = beat.mono;
                    let shown = this
                        .update(cx, |this, cx| this.inbox_shown(&mono.projects, since, cx))
                        .ok()
                        .flatten();
                    let (items, through) = match shown {
                        Some(shown) => shown,
                        None => match fetch {
                            Some(fetch) => {
                                let fetched = cx.background_executor().spawn(fetch(&store, &mono));
                                let deadline = cx.background_executor().timer(INBOX_DEADLINE);
                                match crate::schedule::within(fetched, deadline).await {
                                    Some(items) => (items, now),
                                    None => (Vec::new(), since),
                                }
                            }
                            None => (Vec::new(), since),
                        },
                    };
                    let root = root.clone();
                    let id = mono.id.clone();
                    let text = cx
                        .background_executor()
                        .spawn(async move {
                            compose_heartbeat(&root, &mono, gathered, &items, through, now)
                        })
                        .await?;
                    if let Some(text) = text {
                        return Ok::<_, String>(Some((id, text)));
                    }
                }
                Ok(None)
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.scheduler.beating = false;
                match result {
                    Ok(Some((id, text))) => {
                        if this.scheduler.scheduling
                            || this.scheduler.active_run.is_some()
                            || this.scheduler.finishing > 0
                        {
                            this.scheduler.beat_ready = Some((id, text));
                        } else {
                            this.start_prepared_heartbeat(id, text, cx);
                        }
                    }
                    Ok(None) => (),
                    Err(e) => {
                        this.error = Some(e);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    /// The Inbox's last rows when they answer what a heartbeat for `projects`
    /// would fetch, with the time that fetch began.
    fn inbox_shown(
        &self,
        projects: &[String],
        since: u64,
        cx: &App,
    ) -> Option<(Vec<inbox::Item>, u64)> {
        let shell = self.owner.upgrade()?;
        shell.read(cx).inbox_for_heartbeat(projects, since, cx)
    }
    fn start_habit(&mut self, id: &str, habit: Habit, cx: &mut Context<Self>) {
        let text = format!(
            "[Scheduled habit: {}]\n{}\n\nDo this scheduled work independently. Return a concise report; if nothing requires attention, reply exactly NOTHING_TO_REPORT. Any session you start belongs to this habit. Do not change the habit unless asked.",
            habit.name, habit.instructions
        );
        self.start_run(id, Some(habit.id), habit.name, text, cx);
    }
    pub(super) fn start_heartbeat(&mut self, id: &str, text: String, cx: &mut Context<Self>) {
        self.start_run(id, None, "Heartbeat".into(), text, cx);
    }
    /// Habits and heartbeats run alike: a hidden side session that reports
    /// back into the Mono's chat only when it has something to say. A run
    /// with no habit is a heartbeat.
    fn start_run(
        &mut self,
        id: &str,
        habit: Option<String>,
        name: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let triage = habit.is_none();
        let Some(mono) = self.roster.get(id).cloned() else {
            return;
        };
        self.scheduler.run_token = self.scheduler.run_token.wrapping_add(1);
        let token = self.scheduler.run_token;
        self.scheduler.starting = Some((token, id.to_string()));
        self.scheduler.active_run = Some(-1);
        self.ensure_chat(id, cx);
        // A chat that isn't loaded yet still has its settings in the store.
        let live = self.roster.chats.get(id).map(|v| {
            let v = v.read(cx);
            (v.summary().provider.clone(), v.mono_launch_settings())
        });
        let default_provider = self
            .prefs
            .default_provider
            .as_deref()
            .and_then(Kind::parse)
            .unwrap_or(Kind::Codex);
        let hooks = self.scheduler.run_hooks;
        let outside = crate::outside::get(cx);
        let store = self.store.clone();
        let target = id.to_string();
        let habit_id = habit.clone();
        let work = cx.background_executor().spawn(async move {
            let db = locked(&store)?;
            let (provider, mut inherited) = match (live, mono.session_id) {
                (Some(live), _) => live,
                (None, Some(chat)) => (
                    db.mono_session(chat)?
                        .map_or_else(|| default_provider.id().to_string(), |s| s.provider),
                    db.agent_settings(chat)?.unwrap_or_default(),
                ),
                (None, None) => (default_provider.id().to_string(), Settings::default()),
            };
            let cwd = monocode_core::util::env::home()
                .map_or(".".into(), |home| home.display().to_string());
            let mut s = db.create(&provider, &cwd)?;
            s.title = format!("{} · {}", mono.label(), name);
            db.title(s.id, &s.title)?;
            drop(db);
            if triage && inherited.usage_limit.is_none() {
                // The catalog is cached for a few minutes; a miss keeps the Mono's model.
                let models = Kind::parse(&provider)
                    .zip(outside)
                    .and_then(|(kind, outside)| outside.models(kind, &inherited.account).ok())
                    .unwrap_or_default();
                if let Some((model, effort)) =
                    heartbeat::model(&provider, inherited.model.as_deref(), &models)
                {
                    inherited.model = Some(model);
                    inherited.effort = effort;
                    inherited.model_settings.clear();
                    inherited.fast = false;
                    inherited.service_tier = None;
                }
            }
            Ok::<_, String>((s, mono, inherited))
        });
        let cleanup_store = self.store.clone();
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let owns_slot = this
                    .scheduler
                    .starting
                    .as_ref()
                    .is_some_and(|(t, _)| *t == token);
                if owns_slot {
                    this.scheduler.starting = None;
                }
                if !owns_slot || this.roster.get(&target).is_none() {
                    if owns_slot && this.scheduler.active_run == Some(-1) {
                        this.scheduler.active_run = None;
                    }
                    if let Ok((summary, _, _)) = result {
                        let session = summary.id;
                        let cleanup = cx.background_executor().spawn(async move {
                            let recordings = locked(&cleanup_store)?.delete(session)?;
                            recordings.forget();
                            Ok(())
                        });
                        this.surface(cleanup, cx);
                    }
                    this.changed(cx);
                    return;
                }
                match result {
                    Err(e) => {
                        if this.scheduler.active_run == Some(-1) {
                            this.scheduler.active_run = None;
                        }
                        this.error = Some(e);
                        if let Some(habit) = habit_id {
                            this.release_habit(target, habit, cx);
                        }
                    }
                    Ok((summary, mono, mut settings)) => {
                        let session = summary.id;
                        let view = cx.new(|cx| Conversation::new(summary, this.store.clone(), cx));
                        let root = this.root.clone();
                        let env = this.host.environment(session);
                        if !triage {
                            settings.access = AccessMode::FullAccess;
                        }
                        view.update(cx, |v, cx| {
                            v.install_transfer(settings, None, cx);
                            v.configure_mono(mono, root, env, cx);
                        });
                        let changed = cx
                            .subscribe(&view, move |this, _, _: &SessionChanged, cx| {
                                this.habit_changed(session, cx)
                            });
                        this.scheduler.running.insert(
                            session,
                            RunningHabit {
                                mono: target.clone(),
                                habit,
                                view: view.clone(),
                                launched: now_ms(),
                                failure: None,
                                waiting_since: None,
                                recorded: false,
                                reported: None,
                                carded: false,
                                cards: Vec::new(),
                                mailbox: Vec::new(),
                                _changed: changed,
                            },
                        );
                        this.scheduler.active_run = Some(session);
                        this.roster.data.hidden_sessions.push(session);
                        if let Some(m) = this.roster.get_mut(&target) {
                            m.habit_sessions.push(session);
                        }
                        this.save(cx);
                        let message = Message {
                            sent_at: Some(monocode_core::time::now_ms()),
                            id: monocode_core::util::ids::new_id(),
                            text,
                            internal: true,
                            error: None,
                            attachments: Vec::new(),
                        };
                        view.update(cx, |v, cx| (hooks.dispatch)(v, &message, cx));
                    }
                }
                this.changed(cx);
            });
        })
        .detach();
    }
    pub(super) fn habit_changed(&mut self, session: i64, cx: &mut Context<Self>) {
        cx.emit(NotificationChanged);
        let Some(run) = self.scheduler.running.get(&session) else {
            return;
        };
        let (busy, yielded) = {
            let view = run.view.read(cx);
            (view.is_busy(), view.background_yielded())
        };
        if run.recorded {
            self.follow_recorded_run(session, busy, yielded, cx);
            return;
        }
        // A yielded answer completes the run for the schedule; its turn stays
        // open for the background tasks and is not stopped.
        if busy && !yielded {
            self.changed(cx);
            return;
        }
        if !busy
            && let Some(text) = self.scheduler.running.get_mut(&session).and_then(|r| {
                if r.mailbox.is_empty() {
                    None
                } else {
                    Some(r.mailbox.remove(0))
                }
            })
        {
            let view = self.scheduler.running[&session].view.clone();
            let dispatch = self.scheduler.run_hooks.dispatch;
            let message = Message {
                id: monocode_core::util::ids::new_id(),
                text,
                sent_at: Some(monocode_core::time::now_ms()),
                internal: true,
                error: None,
                attachments: Vec::new(),
            };
            view.update(cx, |v, cx| dispatch(v, &message, cx));
            return;
        }
        if self
            .roster
            .data
            .monos
            .iter()
            .flat_map(|m| m.launches.iter())
            .any(|l| l.notify_on_complete && l.awaits(session))
        {
            self.changed(cx);
            return;
        }
        let mut run = self.scheduler.running.remove(&session).unwrap();
        self.scheduler.active_run = None;
        // Reports that arrive after this go to the Mono's chat. Those still
        // waiting for the run's turn to end go there now.
        for message in std::mem::take(&mut run.mailbox) {
            self.enqueue(&run.mono, message, Vec::new(), true, cx);
            self.ensure_chat(&run.mono, cx);
        }
        let completion = {
            let view = run.view.read(cx);
            NotificationFinished {
                summary: view.summary().clone(),
                body: view.notification_reply_body(cx),
                habit: true,
                was_cancelled: view.notification_was_cancelled(),
            }
        };
        cx.emit(completion);
        let (mut ok, mut text) = run.view.read(cx).external_outcome(cx);
        // A yielded answer is a finished one, whatever the open turn says.
        ok |= busy;
        if let Some(error) = run.failure.take() {
            ok = false;
            text = error;
        }
        let report = ok
            .then(|| {
                habits::report(&monocode_core::response::final_prose(
                    run.view.read(cx).mono_rows(cx),
                ))
            })
            .flatten();
        let root = self.root.clone();
        let id = run.mono.clone();
        let habit = run.habit.clone();
        let at = run.launched;
        let duration = now_ms().saturating_sub(at);
        let error = (!ok).then_some(text);
        let stored = report.clone();
        let result = Run {
            at,
            duration_ms: duration,
            outcome: match (ok, report.is_some()) {
                (false, _) => Outcome::Failed,
                (true, true) => Outcome::Posted,
                (true, false) => Outcome::Quiet,
            },
            report: stored,
            error,
        };
        let beat = habit.is_none();
        if let Some(habit) = habit {
            self.finish_habit(id, habit, move |h| h.finish(result.clone()), cx);
        } else {
            let remembered = report.clone();
            let quiet = ok && report.is_none();
            let legacy = self.legacy_project(&id);
            self.file_work(
                id.clone(),
                move || {
                    heartbeat::update_for(&root, &id, legacy.as_deref(), |state| {
                        if let Some(report) = &remembered {
                            state.remember(report);
                            state.quiet_streak = 0;
                        } else if quiet {
                            state.quiet_streak = state.quiet_streak.saturating_add(1);
                        }
                    })
                },
                cx,
            );
            if ok && report.is_none() && run.cards.is_empty() && !busy {
                self.discard_quiet_heartbeat(&run.mono, session, cx);
            }
        }
        if let Some(report) = &report {
            self.post_run_report(&run.mono, beat, report, &run.cards, cx);
        }
        if busy {
            // Kept so the run's tools, approvals and Stop still reach it.
            run.recorded = true;
            run.reported = report;
            self.scheduler.running.insert(session, run);
        }
        self.changed(cx);
    }
    /// Hands a run's report, and the cards it held, to the Mono's chat.
    fn post_run_report(
        &mut self,
        mono: &str,
        beat: bool,
        report: &str,
        cards: &[serde_json::Value],
        cx: &mut Context<Self>,
    ) {
        if let Some(m) = self.roster.get_mut(mono) {
            m.pending_reports.push(if beat {
                report.to_owned()
            } else {
                format!("**Habit report**\n\n{report}")
            });
            for card in cards {
                m.pending_reports.push(format!("mono-card:{card}"));
            }
        }
        self.ensure_chat(mono, cx);
        self.save(cx);
        self.dispatch(mono, cx);
    }
    /// A run whose answer yielded was recorded then; its turn goes on. Each
    /// final answer it yields afterwards, or ends with, is reported once, and
    /// the turn's real end closes the run.
    fn follow_recorded_run(
        &mut self,
        session: i64,
        busy: bool,
        yielded: bool,
        cx: &mut Context<Self>,
    ) {
        if busy && !yielded {
            // Working: its answer is not final yet.
            return;
        }
        let Some(run) = self.scheduler.running.get(&session) else {
            return;
        };
        let (ready, _) = run.view.read(cx).external_status();
        let ok = (ready || busy) && run.failure.is_none();
        let report = ok
            .then(|| {
                habits::report(&monocode_core::response::final_prose(
                    run.view.read(cx).mono_rows(cx),
                ))
            })
            .flatten()
            .filter(|report| run.reported.as_ref() != Some(report));
        let run_reported = run.reported.clone();
        let (mono, habit, at) = (run.mono.clone(), run.habit.clone(), run.launched);
        if let Some(report) = &report {
            let root = self.root.clone();
            match &habit {
                Some(habit) => {
                    let report = report.clone();
                    self.finish_habit(
                        mono.clone(),
                        habit.clone(),
                        move |h| {
                            if let Some(run) = h.runs.iter_mut().find(|r| r.at == at) {
                                run.report = Some(report.clone());
                                run.outcome = Outcome::Posted;
                                run.error = None;
                            }
                            if h.last_run_at == Some(at) {
                                h.last_outcome = Some(Outcome::Posted);
                                h.last_error = None;
                            }
                        },
                        cx,
                    );
                }
                None => {
                    let remembered = report.clone();
                    let id = mono.clone();
                    let legacy = self.legacy_project(&mono);
                    self.file_work(
                        mono.clone(),
                        move || {
                            heartbeat::update_for(&root, &id, legacy.as_deref(), |state| {
                                state.remember(&remembered);
                                state.quiet_streak = 0;
                            })
                        },
                        cx,
                    );
                }
            }
            // A wake can grow the answer's own row: only the new text is news.
            let news = run_reported
                .as_deref()
                .and_then(|before| report.strip_prefix(before))
                .map(str::trim)
                .unwrap_or(report);
            if !news.is_empty() {
                self.post_run_report(&mono, habit.is_none(), news, &[], cx);
            }
        }
        if let Some(run) = self.scheduler.running.get_mut(&session) {
            if let Some(report) = report {
                run.reported = Some(report);
            }
            if !busy {
                let quiet = habit.is_none()
                    && ok
                    && run.reported.is_none()
                    && run.cards.is_empty()
                    && !run.carded;
                self.scheduler.running.remove(&session);
                if self.scheduler.active_run == Some(session) {
                    self.scheduler.active_run = None;
                }
                if quiet {
                    self.discard_quiet_heartbeat(&mono, session, cx);
                }
            }
        }
        self.changed(cx);
    }
    /// A run that never started gives its habit back to the schedule.
    pub(super) fn release_habit(&mut self, mono: String, habit: String, cx: &mut Context<Self>) {
        self.finish_habit(mono, habit, |h| h.running_since = None, cx);
    }
    /// Settles a claimed habit in habits.json. Scheduling waits for the write.
    fn finish_habit(
        &mut self,
        mono: String,
        habit: String,
        settle: impl Fn(&mut Habit) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let root = self.root.clone();
        let legacy = self.legacy_project(&mono);
        self.scheduler.finishing += 1;
        let work = cx.background_executor().spawn({
            let mono = mono.clone();
            async move {
                habits::update_for(&root, &mono, legacy.as_deref(), |all| {
                    if let Some(h) = all.iter_mut().find(|h| h.id == habit) {
                        settle(h);
                    }
                    Ok(())
                })
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.scheduler.finishing -= 1;
                match result {
                    Ok(()) => this.reload_files(&mono, cx),
                    Err(e) => {
                        this.error = Some(e);
                        // The habit is still claimed in habits.json and would
                        // never run again: the next pass records it as
                        // interrupted, as after a restart.
                        this.scheduler.recovered = false;
                    }
                }
                this.changed(cx);
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use monocode_core::transcript::Role as RowRole;

    #[test]
    fn heartbeat_seeds_waits_for_quiet_then_raises_a_left_session_once() {
        let dir = crate::shell::scratch_dir::ScratchDir::new("mono-heartbeat");
        let project = dir.to_string_lossy().to_string();
        let store =
            Database::new(monocode_core::store::Store::open(&dir.join("native.sqlite")).unwrap());
        let root = dir.join("monos");
        let (chat, left) = {
            let db = locked(&store).unwrap();
            let chat = db.create("codex", &project).unwrap();
            let left = db.create("codex", &project).unwrap();
            db.title(left.id, "Hermes effort").unwrap();
            let mut t = monocode_core::transcript::Transcript::default();
            t.begin(RowRole::User);
            t.append("lets do option B");
            t.begin(RowRole::Assistant);
            t.append("Plan ready. Want me to start?");
            db.write_rows(left.id, 0, &t.rows).unwrap();
            (chat.id, left.id)
        };
        let beat = HeartbeatCandidate {
            mono: Mono {
                session_id: Some(chat),
                projects: vec![project.clone()],
                ..Default::default()
            },
            skip: Arc::new(HashSet::from([chat])),
        };
        let t = now_ms();
        let min = 60_000;
        let prepare = |at| {
            gather_heartbeat(&store, &root, &beat, at)
                .unwrap()
                .and_then(|gathered| {
                    compose_heartbeat(&root, &beat.mono, gathered, &[], at, at).unwrap()
                })
        };
        assert_eq!(prepare(t), None, "the first sight only seeds the cursor");
        assert_eq!(prepare(t + 10 * min), None, "not quiet for long enough");
        let text =
            prepare(t + 2 * heartbeat::IDLE_MS).expect("a left session is worth a heartbeat");
        assert!(text.contains(&format!("\"Hermes effort\" (sessionId {left})")));
        assert!(text.contains("lets do option B"));
        assert!(text.contains("Want me to start?"));
        assert_eq!(
            prepare(t + 2 * heartbeat::IDLE_MS + 31 * min),
            None,
            "nothing new and no standing instructions costs no model call"
        );
        assert_eq!(
            heartbeat::load(&root, &beat.mono.id).unwrap().last_run_at,
            t + 2 * heartbeat::IDLE_MS + 31 * min
        );
    }

    #[test]
    fn habits_list_groups_today_with_running_first_and_paused_last() {
        let at = |day, hour| {
            chrono::Local
                .with_ymd_and_hms(2026, 10, day, hour, 0, 0)
                .single()
                .unwrap()
                .timestamp_millis() as u64
        };
        let now = at(12, 12);
        let make = |name: &str, next_run_at| {
            let mut h = Habit::new(
                name.into(),
                "Check updates".into(),
                Schedule::default(),
                now,
            )
            .unwrap();
            h.id = name.into();
            h.next_run_at = next_run_at;
            h
        };
        let mut morning = make("Morning", at(13, 9));
        morning.last_run_at = Some(at(12, 8));
        let mut paused = make("Paused", at(13, 7));
        paused.enabled = false;
        let mut starting = make("Starting", at(13, 9));
        starting.run_requested = true;
        let habits = [
            make("Weekly", at(16, 9)),
            make("Evening", at(12, 18)),
            morning,
            paused,
            starting,
            make("Running", at(13, 9)),
        ];
        assert_eq!(
            grouped_habits(&habits, now, |h| (h.id == "Running").then_some(at(12, 11))),
            [vec![5, 4, 1], vec![2], vec![0, 3]]
        );
    }

    #[test]
    fn a_habit_that_ran_and_is_due_again_today_is_only_upcoming() {
        let now = chrono::Local
            .with_ymd_and_hms(2026, 10, 12, 12, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        let mut h = Habit::new(
            "Hourly".into(),
            "Check builds".into(),
            Schedule {
                schedule_kind: "hourly".into(),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        h.last_run_at = Some(now - 60_000);
        assert_eq!(
            grouped_habits(&[h], now, |_| None),
            [vec![0], vec![], vec![]]
        );
    }
}
