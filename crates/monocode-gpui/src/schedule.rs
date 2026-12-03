//! Who is looking, and the one scheduler for periodic work.
//!
//! The app is [`Hidden`](Visibility::Hidden) when no window is presented,
//! [`Inactive`](Visibility::Inactive) when a window is on screen without focus
//! and [`Active`](Visibility::Active) when one has focus. Every question of the
//! form "is anyone looking?" reads this one value.
//!
//! A periodic job registers a cadence and a [`Rule`] naming the visibility it
//! runs in. One loop sleeps until the next job that may run is due and parks
//! when there is none, so a hidden app has no timers ticking. When the app is
//! shown or hidden, every job that may run in the new state runs once at
//! once, so a job sees the new state without waiting for its cadence; a focus
//! change alone runs only the jobs it lets run again, since focus moves
//! often and the other jobs run the same either way. A job that has nothing
//! to do returns [`Next::Idle`] and sleeps until it is woken.
use gpui::{App, Context, Global, Subscription, Window};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Visibility {
    /// No window is presented: minimised, fully covered or on a sleeping
    /// display. Timers of a hidden app are throttled by the system.
    Hidden,
    /// A window is on screen, but another app has focus.
    Inactive,
    Active,
}
impl Visibility {
    pub(crate) fn is_visible(self) -> bool {
        self != Self::Hidden
    }
    pub(crate) fn is_active(self) -> bool {
        self == Self::Active
    }
}

pub(crate) fn visibility(cx: &mut App) -> Visibility {
    let mut visible = false;
    for window in cx.windows() {
        let (shown, active) = window
            .update(cx, |_, window, _| {
                (window.is_visible(), window.is_window_active())
            })
            .unwrap_or_default();
        if active {
            return Visibility::Active;
        }
        visible |= shown;
    }
    if visible {
        Visibility::Inactive
    } else {
        Visibility::Hidden
    }
}

/// The visibility a job runs in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rule {
    Always,
    Visible,
    Active,
}
impl Rule {
    fn allows(self, visibility: Visibility) -> bool {
        match self {
            Self::Always => true,
            Self::Visible => visibility.is_visible(),
            Self::Active => visibility.is_active(),
        }
    }
}

/// When a job runs again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Next {
    /// After its cadence.
    Every,
    After(Duration),
    /// Not until [`wake`], or until the app is shown or hidden.
    Idle,
    /// Never again.
    Done,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tick {
    pub(crate) visibility: Visibility,
    /// How long after its deadline the job ran, not counting time it could
    /// not run in: the main thread's lateness.
    pub(crate) late: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct JobId(u64);

struct Entry {
    id: JobId,
    period: Duration,
    rule: Rule,
    /// None while idle.
    due: Option<Instant>,
    running: bool,
    woken: bool,
}

/// Cadences that are whole multiples of this fall due on one shared grid of
/// it, so jobs that run together wake the main thread once.
const GRID: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Queue {
    entries: Vec<Entry>,
    next_id: u64,
    seen: Option<Visibility>,
    changed_at: Option<Instant>,
    /// Where the grid starts.
    epoch: Option<Instant>,
}
impl Queue {
    fn add(&mut self, period: Duration, rule: Rule, now: Instant) -> JobId {
        self.next_id += 1;
        let id = JobId(self.next_id);
        self.epoch.get_or_insert(now);
        let due = self.on_grid(now + period, period);
        self.entries.push(Entry {
            id,
            period,
            rule,
            due: Some(due),
            running: false,
            woken: false,
        });
        id
    }
    /// `at` moved to the nearest grid point, when `period` keeps to the grid.
    fn on_grid(&self, at: Instant, period: Duration) -> Instant {
        let grid = GRID.as_nanos();
        let Some(epoch) = self.epoch else { return at };
        if period.is_zero() || !period.as_nanos().is_multiple_of(grid) {
            return at;
        }
        let offset = at.saturating_duration_since(epoch).as_nanos();
        let steps = (offset + grid / 2) / grid;
        epoch + Duration::from_nanos((steps * grid) as u64)
    }
    fn entry(&mut self, id: JobId) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|slot| slot.id == id)
    }
    fn contains(&self, id: JobId) -> bool {
        self.entries.iter().any(|slot| slot.id == id)
    }
    fn cancel(&mut self, id: JobId) {
        self.entries.retain(|slot| slot.id != id);
    }
    fn wake(&mut self, id: JobId, now: Instant) {
        if let Some(slot) = self.entry(id) {
            if slot.running {
                slot.woken = true;
            } else {
                slot.due = Some(now);
            }
        }
    }
    fn observe(&mut self, visibility: Visibility, now: Instant) {
        if self.seen == Some(visibility) {
            return;
        }
        if let Some(seen) = self.seen {
            let shown = seen.is_visible() != visibility.is_visible();
            for slot in self.entries.iter_mut().filter(|s| !s.running) {
                if slot.rule.allows(visibility) && (shown || !slot.rule.allows(seen)) {
                    slot.due = Some(now);
                }
            }
        }
        self.seen = Some(visibility);
        self.changed_at = Some(now);
    }
    fn allowed(&self, slot: &Entry) -> bool {
        self.seen.is_none_or(|seen| slot.rule.allows(seen))
    }
    /// The jobs to run now, with how late each is.
    fn take_due(&mut self, now: Instant) -> Vec<(JobId, Duration)> {
        let changed_at = self.changed_at;
        let seen = self.seen;
        let mut due = Vec::new();
        for slot in &mut self.entries {
            let Some(at) = slot.due else { continue };
            if slot.running || at > now || seen.is_some_and(|seen| !slot.rule.allows(seen)) {
                continue;
            }
            slot.running = true;
            let from = changed_at.map_or(at, |changed| at.max(changed));
            due.push((slot.id, now.saturating_duration_since(from)));
        }
        due
    }
    fn finish(&mut self, id: JobId, next: Next, now: Instant) {
        if next == Next::Done {
            self.cancel(id);
            return;
        }
        let Some(period) = self.entry(id).map(|slot| slot.period) else {
            return;
        };
        let every = self.on_grid(now + period, period);
        let Some(slot) = self.entry(id) else { return };
        slot.running = false;
        slot.due = match next {
            Next::Every => Some(every),
            Next::After(wait) => Some(now + wait),
            Next::Idle | Next::Done => None,
        };
        if std::mem::take(&mut slot.woken) {
            slot.due = Some(now);
        }
    }
    /// The deadline of the first job that may run, if any.
    fn next_wake(&self) -> Option<Instant> {
        self.entries
            .iter()
            .filter(|slot| !slot.running && self.allowed(slot))
            .filter_map(|slot| slot.due)
            .min()
    }
}

type Callback = Box<dyn FnMut(&mut App, Tick) -> Next>;

#[derive(Default)]
struct Scheduler {
    queue: Queue,
    jobs: HashMap<JobId, Callback>,
    kick: Option<async_channel::Sender<()>>,
}
impl Global for Scheduler {}

/// Runs `job` every `period` while the app's visibility allows `rule`. The
/// first run is one period from now, give or take half a [`GRID`] step.
pub(crate) fn every_app(
    cx: &mut App,
    period: Duration,
    rule: Rule,
    job: impl FnMut(&mut App, Tick) -> Next + 'static,
) -> JobId {
    let now = cx.background_executor().now();
    let scheduler = cx.default_global::<Scheduler>();
    let id = scheduler.queue.add(period, rule, now);
    scheduler.jobs.insert(id, Box::new(job));
    start(cx);
    kick(cx);
    id
}

/// [`every_app`] for a job that works on the view that registered it; the
/// job ends when the view is gone.
pub(crate) fn every<T: 'static>(
    cx: &mut Context<T>,
    period: Duration,
    rule: Rule,
    mut job: impl FnMut(&mut T, Tick, &mut Context<T>) -> Next + 'static,
) -> JobId {
    let view = cx.weak_entity();
    let id = every_app(cx, period, rule, move |cx, tick| {
        view.update(cx, |view, cx| job(view, tick, cx))
            .unwrap_or(Next::Done)
    });
    cx.on_release(move |_, cx| cancel(id, cx)).detach();
    id
}

/// Runs the job as soon as its rule allows, whatever its deadline was.
pub(crate) fn wake(id: JobId, cx: &mut App) {
    let now = cx.background_executor().now();
    cx.default_global::<Scheduler>().queue.wake(id, now);
    kick(cx);
}

pub(crate) fn cancel(id: JobId, cx: &mut App) {
    let scheduler = cx.default_global::<Scheduler>();
    scheduler.queue.cancel(id);
    scheduler.jobs.remove(&id);
}

/// Lets the scheduler see a window's visibility and focus changes. Hold the
/// subscriptions for the window's life.
pub(crate) fn follow_window<T: 'static>(
    window: &mut Window,
    cx: &mut Context<T>,
) -> [Subscription; 2] {
    [
        cx.observe_window_visibility(window, |_, _, _, cx| kick(cx)),
        cx.observe_window_activation(window, |_, _, cx| kick(cx)),
    ]
}

fn kick(cx: &mut App) {
    if let Some(kick) = &cx.default_global::<Scheduler>().kick {
        kick.try_send(()).ok();
    }
}

fn start(cx: &mut App) {
    let scheduler = cx.default_global::<Scheduler>();
    if scheduler.kick.is_some() {
        return;
    }
    let (kick, kicked) = async_channel::bounded(1);
    scheduler.kick = Some(kick);
    cx.spawn(async move |cx| {
        loop {
            let wait = cx.update(run_due);
            let timer = wait.map(|wait| cx.background_executor().timer(wait));
            if !sleep_until_kicked(timer, &kicked).await {
                break;
            }
        }
    })
    .detach();
}

/// Waits for the timer or a kick, whichever comes first. False when the
/// scheduler is gone.
async fn sleep_until_kicked(
    mut timer: Option<gpui::Task<()>>,
    kicked: &async_channel::Receiver<()>,
) -> bool {
    let mut kick = Box::pin(kicked.recv());
    std::future::poll_fn(|cx| {
        if let Some(timer) = timer.as_mut()
            && Pin::new(timer).poll(cx).is_ready()
        {
            return Poll::Ready(true);
        }
        kick.as_mut().poll(cx).map(|kick| kick.is_ok())
    })
    .await
}

/// A value some thread produces once and any number of tasks await, instead
/// of polling for it on a timer.
pub(crate) struct Slot<T> {
    state: std::sync::Mutex<(Option<T>, Vec<async_channel::Sender<()>>)>,
}
impl<T: Clone> Slot<T> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new((None, Vec::new())),
        })
    }
    pub(crate) fn set(&self, value: T) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = Some(value);
        for waiting in state.1.drain(..) {
            waiting.try_send(()).ok();
        }
    }
    pub(crate) async fn wait(&self) -> T {
        loop {
            let ready = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.0.clone() {
                    Some(value) => Ok(value),
                    None => {
                        let (set, ready) = async_channel::bounded(1);
                        state.1.push(set);
                        Err(ready)
                    }
                }
            };
            match ready {
                Ok(value) => return value,
                Err(ready) => {
                    ready.recv().await.ok();
                }
            }
        }
    }
}

/// `value`, unless `timeout` ends first.
pub(crate) async fn within<T>(
    value: impl Future<Output = T>,
    mut timeout: gpui::Task<()>,
) -> Option<T> {
    let mut value = std::pin::pin!(value);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(value) = value.as_mut().poll(cx) {
            return Poll::Ready(Some(value));
        }
        Pin::new(&mut timeout).poll(cx).map(|()| None)
    })
    .await
}

/// Runs what is due; returns how long until the next job that may run.
fn run_due(cx: &mut App) -> Option<Duration> {
    let now = cx.background_executor().now();
    let visibility = visibility(cx);
    let due = {
        let scheduler = cx.global_mut::<Scheduler>();
        scheduler.queue.observe(visibility, now);
        scheduler.queue.take_due(now)
    };
    for (id, late) in due {
        let Some(mut job) = cx.global_mut::<Scheduler>().jobs.remove(&id) else {
            continue;
        };
        let next = job(cx, Tick { visibility, late });
        let now = cx.background_executor().now();
        let scheduler = cx.global_mut::<Scheduler>();
        // A job that cancelled itself while running is gone from the queue.
        if !scheduler.queue.contains(id) {
            continue;
        }
        if next != Next::Done {
            scheduler.jobs.insert(id, job);
        }
        scheduler.queue.finish(id, next, now);
    }
    let now = cx.background_executor().now();
    cx.global::<Scheduler>()
        .queue
        .next_wake()
        .map(|at| at.saturating_duration_since(now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Render, TestAppContext, WindowVisibility, div, prelude::*};
    use std::{cell::Cell, rc::Rc};

    const SECOND: Duration = Duration::from_secs(1);

    fn start_of_time() -> Instant {
        Instant::now()
    }

    #[test]
    fn a_job_runs_once_per_cadence_and_a_late_one_reports_how_late() {
        let t0 = start_of_time();
        let mut queue = Queue::default();
        queue.observe(Visibility::Active, t0);
        let id = queue.add(SECOND, Rule::Always, t0);
        assert!(queue.take_due(t0).is_empty());
        assert_eq!(queue.next_wake(), Some(t0 + SECOND));

        let due = queue.take_due(t0 + SECOND * 3);
        assert_eq!(due, vec![(id, SECOND * 2)]);
        assert!(
            queue.take_due(t0 + SECOND * 3).is_empty(),
            "a running job is not taken again"
        );
        queue.finish(id, Next::Every, t0 + SECOND * 3);
        assert_eq!(queue.next_wake(), Some(t0 + SECOND * 4));
    }

    #[test]
    fn nothing_is_due_while_the_rule_forbids_and_the_wait_parks() {
        let t0 = start_of_time();
        let mut queue = Queue::default();
        queue.observe(Visibility::Active, t0);
        queue.add(SECOND, Rule::Visible, t0);
        queue.add(SECOND, Rule::Active, t0);
        queue.observe(Visibility::Hidden, t0 + SECOND / 2);
        assert!(queue.take_due(t0 + SECOND * 100).is_empty());
        assert_eq!(queue.next_wake(), None, "no timer while hidden");
    }

    #[test]
    fn a_visibility_change_runs_the_jobs_that_may_run_in_the_new_state() {
        let t0 = start_of_time();
        let mut queue = Queue::default();
        queue.observe(Visibility::Hidden, t0);
        let always = queue.add(SECOND * 60, Rule::Always, t0);
        let visible = queue.add(SECOND * 60, Rule::Visible, t0);
        let active = queue.add(SECOND * 60, Rule::Active, t0);
        let later = t0 + SECOND * 10;
        queue.observe(Visibility::Inactive, later);
        let mut ran: Vec<_> = queue.take_due(later).into_iter().map(|d| d.0).collect();
        ran.sort_by_key(|id| id.0);
        assert_eq!(ran, vec![always, visible]);
        queue.finish(always, Next::Every, later);
        queue.finish(visible, Next::Every, later);
        queue.observe(Visibility::Active, later + SECOND);
        let ran: Vec<_> = queue
            .take_due(later + SECOND)
            .into_iter()
            .map(|d| d.0)
            .collect();
        assert!(ran.contains(&active));
    }

    #[test]
    fn a_focus_change_runs_only_the_jobs_it_lets_run_again() {
        let t0 = start_of_time();
        let mut queue = Queue::default();
        queue.observe(Visibility::Active, t0);
        queue.add(SECOND * 60, Rule::Always, t0);
        queue.add(SECOND * 60, Rule::Visible, t0);
        let active = queue.add(SECOND * 60, Rule::Active, t0);
        let unfocused = t0 + SECOND;
        queue.observe(Visibility::Inactive, unfocused);
        assert!(
            queue.take_due(unfocused).is_empty(),
            "losing focus leaves the shown app's jobs on their cadence"
        );
        let focused = t0 + SECOND * 2;
        queue.observe(Visibility::Active, focused);
        let ran: Vec<_> = queue.take_due(focused).into_iter().map(|d| d.0).collect();
        assert_eq!(ran, vec![active]);
        assert_eq!(queue.next_wake(), Some(t0 + SECOND * 60));
    }

    #[test]
    fn time_spent_parked_is_not_lateness() {
        let t0 = start_of_time();
        let mut queue = Queue::default();
        queue.observe(Visibility::Active, t0);
        queue.add(SECOND, Rule::Visible, t0);
        queue.observe(Visibility::Hidden, t0 + SECOND / 2);
        let back = t0 + SECOND * 3600;
        queue.observe(Visibility::Active, back);
        let due = queue.take_due(back);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].1, Duration::ZERO);
    }

    #[test]
    fn an_idle_job_waits_for_a_wake_and_a_wake_during_a_run_is_kept() {
        let t0 = start_of_time();
        let mut queue = Queue::default();
        queue.observe(Visibility::Active, t0);
        let id = queue.add(SECOND, Rule::Always, t0);
        queue.take_due(t0 + SECOND);
        queue.finish(id, Next::Idle, t0 + SECOND);
        assert_eq!(queue.next_wake(), None);
        queue.wake(id, t0 + SECOND * 5);
        assert_eq!(queue.next_wake(), Some(t0 + SECOND * 5));

        queue.take_due(t0 + SECOND * 5);
        queue.wake(id, t0 + SECOND * 5);
        queue.finish(id, Next::Idle, t0 + SECOND * 5);
        assert_eq!(queue.next_wake(), Some(t0 + SECOND * 5));
        queue.take_due(t0 + SECOND * 5);
        queue.finish(id, Next::Done, t0 + SECOND * 5);
        assert!(!queue.contains(id));
    }

    #[test]
    fn periodic_jobs_wake_with_the_beat_instead_of_on_their_own() {
        let t0 = start_of_time();
        let mut queue = Queue::default();
        queue.observe(Visibility::Active, t0);
        let beat = queue.add(SECOND / 2, Rule::Always, t0);
        let mut others = Vec::new();
        for (seconds, registered_ms) in [(3, 7), (3, 8), (5, 130), (10, 260), (30, 410)] {
            let at = t0 + Duration::from_millis(registered_ms);
            others.push(queue.add(SECOND * seconds, Rule::Always, at));
        }
        let (mut wakes, mut beats, mut runs) = (0, 0, 0);
        while let Some(at) = queue.next_wake()
            && at < t0 + SECOND * 60
        {
            wakes += 1;
            // Timers fire a little late, and the jobs take a while.
            let now = at + Duration::from_millis(3);
            let due = queue.take_due(now);
            let done = now + Duration::from_millis(2);
            for (id, _) in due {
                if id == beat {
                    beats += 1;
                } else {
                    runs += 1;
                }
                queue.finish(id, Next::Every, done);
            }
        }
        assert_eq!(runs, 19 + 19 + 11 + 5 + 1, "every job keeps its cadence");
        assert_eq!(wakes, beats, "no job wakes the main thread on its own");
    }

    struct Probe {
        runs: Rc<Cell<usize>>,
        _watch: Vec<Subscription>,
    }
    impl Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_4()
        }
    }
    fn probe(
        cx: &mut TestAppContext,
        rule: Rule,
        next: Next,
    ) -> (Rc<Cell<usize>>, &mut gpui::VisualTestContext) {
        let runs = Rc::new(Cell::new(0));
        let counter = runs.clone();
        let (_view, cx) = cx.add_window_view(move |window, cx| {
            let watch = follow_window(window, cx);
            let runs = counter.clone();
            every(cx, SECOND, rule, move |probe: &mut Probe, _, _| {
                probe.runs.set(probe.runs.get() + 1);
                next
            });
            Probe {
                runs,
                _watch: watch.into(),
            }
        });
        cx.run_until_parked();
        (runs, cx)
    }

    #[gpui::test]
    fn a_job_runs_on_its_cadence(cx: &mut TestAppContext) {
        let (runs, cx) = probe(cx, Rule::Always, Next::Every);
        assert_eq!(runs.get(), 0);
        cx.executor().advance_clock(SECOND);
        cx.run_until_parked();
        assert_eq!(runs.get(), 1);
        cx.executor().advance_clock(SECOND * 3);
        cx.run_until_parked();
        assert_eq!(runs.get(), 4);
    }

    #[gpui::test]
    fn a_hidden_app_runs_no_visible_job_and_wakes_it_on_return(cx: &mut TestAppContext) {
        let (runs, cx) = probe(cx, Rule::Visible, Next::Every);
        cx.simulate_visibility_change(WindowVisibility::Hidden);
        cx.run_until_parked();
        let before = runs.get();
        cx.executor().advance_clock(SECOND * 60);
        cx.run_until_parked();
        assert_eq!(runs.get(), before, "no wakeups while hidden");
        assert!(
            cx.update(|_, cx| cx.global::<Scheduler>().queue.next_wake().is_none()),
            "the scheduler sleeps with nothing to wake it"
        );
        cx.simulate_visibility_change(WindowVisibility::Visible);
        cx.run_until_parked();
        assert_eq!(runs.get(), before + 1, "back in view it runs at once");
    }

    #[gpui::test]
    fn an_unfocused_window_runs_visible_jobs_but_not_active_ones(cx: &mut TestAppContext) {
        let (visible, cx) = probe(cx, Rule::Visible, Next::Every);
        cx.executor().advance_clock(SECOND * 2);
        cx.run_until_parked();
        assert_eq!(visible.get(), 2);
        let (active, cx) = probe(cx, Rule::Active, Next::Every);
        cx.executor().advance_clock(SECOND * 2);
        cx.run_until_parked();
        // A test window is visible and never focused.
        assert_eq!(active.get(), 0);
    }

    #[gpui::test]
    fn an_idle_job_stays_asleep_until_woken(cx: &mut TestAppContext) {
        let (runs, cx) = probe(cx, Rule::Always, Next::Idle);
        cx.executor().advance_clock(SECOND * 10);
        cx.run_until_parked();
        assert_eq!(runs.get(), 1);
        let job = cx.update(|_, cx| cx.global::<Scheduler>().queue.entries[0].id);
        cx.update(|_, cx| wake(job, cx));
        cx.run_until_parked();
        assert_eq!(runs.get(), 2);
    }

    #[gpui::test]
    fn a_slot_wakes_every_waiter_when_it_is_set_and_a_late_one_returns_at_once(
        cx: &mut TestAppContext,
    ) {
        let slot = Slot::<u32>::new();
        let seen = Rc::new(Cell::new(0));
        for _ in 0..2 {
            let (slot, seen) = (slot.clone(), seen.clone());
            cx.spawn(async move |_| {
                let value = slot.wait().await;
                seen.set(seen.get() + value);
            })
            .detach();
        }
        cx.run_until_parked();
        assert_eq!(seen.get(), 0, "nothing comes before the value");
        slot.set(5);
        cx.run_until_parked();
        assert_eq!(seen.get(), 10);
        let late = Rc::new(Cell::new(0));
        cx.spawn({
            let (slot, late) = (slot.clone(), late.clone());
            async move |_| late.set(slot.wait().await)
        })
        .detach();
        cx.run_until_parked();
        assert_eq!(late.get(), 5);
    }

    #[gpui::test]
    fn a_wait_gives_up_when_its_timeout_comes_first(cx: &mut TestAppContext) {
        let slot = Slot::<u32>::new();
        let outcome = Rc::new(Cell::new(None));
        let timeout = cx.executor().timer(SECOND);
        cx.spawn({
            let (slot, outcome) = (slot.clone(), outcome.clone());
            async move |_| outcome.set(Some(within(slot.wait(), timeout).await))
        })
        .detach();
        cx.run_until_parked();
        assert_eq!(outcome.get(), None);
        cx.executor().advance_clock(SECOND);
        cx.run_until_parked();
        assert_eq!(outcome.get(), Some(None), "it did not wait forever");
    }

    #[gpui::test]
    fn a_job_of_a_dropped_view_ends(cx: &mut TestAppContext) {
        let runs = Rc::new(Cell::new(0));
        let counter = runs.clone();
        let view = cx.new(move |cx| {
            let runs = counter.clone();
            every(cx, SECOND, Rule::Always, move |probe: &mut Probe, _, _| {
                probe.runs.set(probe.runs.get() + 1);
                Next::Every
            });
            Probe {
                runs,
                _watch: Vec::new(),
            }
        });
        cx.executor().advance_clock(SECOND);
        cx.run_until_parked();
        assert_eq!(runs.get(), 1);
        drop(view);
        cx.executor().advance_clock(SECOND * 2);
        cx.run_until_parked();
        assert_eq!(runs.get(), 1);
        assert!(
            cx.update(|cx| cx.global::<Scheduler>().queue.entries.is_empty()),
            "the job leaves the queue once its view is gone"
        );
    }

    #[gpui::test]
    fn an_idle_job_of_a_dropped_view_is_not_kept(cx: &mut TestAppContext) {
        let view = cx.new(|cx| {
            every(cx, SECOND, Rule::Always, |_: &mut Probe, _, _| Next::Idle);
            Probe {
                runs: Rc::default(),
                _watch: Vec::new(),
            }
        });
        cx.executor().advance_clock(SECOND);
        cx.run_until_parked();
        drop(view);
        // Released handles are let go of when the app next updates.
        cx.update(|_| {});
        assert!(
            cx.update(|cx| {
                let scheduler = cx.global::<Scheduler>();
                scheduler.queue.entries.is_empty() && scheduler.jobs.is_empty()
            }),
            "nothing would ever run it again to find its view gone"
        );
    }
}
