//! One shared clock for decorative loops: spinners, mascots, avatars and the
//! composer runner.
//!
//! A view that paints a loop leases the clock for itself. Each tick notifies
//! every leased view together, so all loops land in one frame instead of one
//! frame per spinner, and at 30Hz or less instead of the display's 120Hz. A
//! loop drawn by live paint only runs that paint again; any other loop
//! renders its view again. A lease ends when its view was notified but did
//! not draw a loop again, so a closed, scrolled-away or hidden spinner stops
//! costing anything, and the clock parks once no lease is left. While no
//! window is visible the clock slows every loop down further; a visible
//! window behind another app's keeps the full pace, since its loops are still
//! on screen.
//!
//! The clock is a job of the [scheduler](crate::schedule) on a grid of
//! [`TICK`]s. It sleeps until the first tick any lease or waiter is due, not
//! every tick, and a new item that falls due sooner wakes it.
use crate::schedule::{self, JobId, Next, Rule, Tick};
use gpui::{App, EntityId, Global, Window};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const TICK: Duration = crate::motion::FRAME_30;
/// A hidden app's loops tick this many times slower.
const BACKGROUND_STRIDE: u64 = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rate {
    /// About 30fps: rotations and fades that must look continuous.
    Smooth,
    /// About 15fps: small loaders.
    Half,
    /// About 7.5fps: pixel art that steps between a few poses.
    Low,
}
impl Rate {
    fn stride(self) -> u64 {
        match self {
            Rate::Smooth => 1,
            Rate::Half => 2,
            Rate::Low => 4,
        }
    }
}

type FrameCallback = Box<dyn FnOnce(&mut App)>;
struct Lease {
    /// How often it ticks until it next falls due.
    rate: Rate,
    /// The fastest rate a loop asked for since it last fell due. None when
    /// no loop was drawn, which ends the lease.
    requested: Option<Rate>,
    /// A loop asked while rendering, so the view renders again; otherwise
    /// only its live paint runs again.
    renders: bool,
}

#[derive(Default)]
struct Clock {
    epoch: Option<Instant>,
    leases: HashMap<EntityId, Lease>,
    /// Work waiting for a tick of its rate, see [`request_frame`].
    frames: Vec<(Rate, FrameCallback)>,
    /// Waiters for the next tick, see [`beat`].
    beats: Vec<async_channel::Sender<()>>,
    job: Option<JobId>,
    /// Where the tick grid started, set when the clock starts running.
    origin: Option<Instant>,
    /// The last grid tick handled.
    last: u64,
    /// The grid tick the job is set to wake at.
    planned: u64,
    #[cfg(test)]
    wakeups: usize,
    /// No window is visible: every rate is [`BACKGROUND_STRIDE`] times slower.
    background: bool,
    running: bool,
}
impl Global for Clock {}

/// Keeps the view being rendered repainting at `rate`. Call it while rendering
/// or painting a loop, every time the loop is drawn. Returns false, and
/// leases nothing, under reduced motion: draw the loop's resting frame.
pub(crate) fn request(rate: Rate, window: &Window, cx: &mut App) -> bool {
    !cx.reduce_motion() && lease(rate, true, window, cx)
}

/// [`request`] for motion the user drives, such as a game being played, which
/// keeps its pace under reduced motion.
pub(crate) fn request_unreduced(rate: Rate, window: &Window, cx: &mut App) {
    lease(rate, true, window, cx);
}

/// [`request`] for a loop drawn by live paint (see [`crate::ui::live`]): its
/// ticks run that paint again without rendering any view. Call it from the
/// live paint, every time it runs.
pub(crate) fn request_live(rate: Rate, window: &Window, cx: &mut App) -> bool {
    !cx.reduce_motion() && lease(rate, false, window, cx)
}

/// Runs `on_tick` on the next tick of `rate`, on the coalesced 30Hz wakeup
/// decorative loops share. Stream presentation advances its state there
/// rather than spawning a timer. It leases no view: the loops of the view
/// that asked keep their own pace. Returns false under reduced motion.
pub(crate) fn request_frame(
    rate: Rate,
    cx: &mut App,
    on_tick: impl FnOnce(&mut App) + 'static,
) -> bool {
    if cx.reduce_motion() {
        return false;
    }
    cx.default_global::<Clock>()
        .frames
        .push((rate, Box::new(on_tick)));
    arm(Some(rate), cx);
    true
}

fn lease(rate: Rate, renders: bool, window: &Window, cx: &mut App) -> bool {
    let view = window.current_view();
    let clock = cx.default_global::<Clock>();
    let lease = clock.leases.entry(view).or_insert(Lease {
        rate,
        requested: None,
        renders: false,
    });
    lease.renders |= renders;
    lease.requested = Some(match lease.requested {
        Some(old) if old.stride() <= rate.stride() => old,
        _ => rate,
    });
    if lease.rate.stride() > rate.stride() {
        lease.rate = rate;
    }
    arm(Some(rate), cx);
    true
}

/// Starts the clock if it is parked, and wakes it if what was just added
/// falls due before it next would. `rate` is None for a beat waiter.
fn arm(rate: Option<Rate>, cx: &mut App) {
    let now = cx.background_executor().now();
    let clock = cx.default_global::<Clock>();
    if !clock.running {
        clock.running = true;
        clock.origin = Some(now);
        clock.last = 0;
        clock.planned = u64::MAX;
    }
    let due = clock.next_due(rate, now);
    if due >= clock.planned {
        return;
    }
    clock.planned = due;
    let job = match clock.job {
        Some(job) => job,
        None => {
            let job = schedule::every_app(cx, TICK, Rule::Always, pulse);
            cx.global_mut::<Clock>().job = Some(job);
            job
        }
    };
    schedule::wake(job, cx);
}

impl Clock {
    fn grid_tick(&self, now: Instant) -> u64 {
        let origin = self.origin.unwrap_or(now);
        (now.saturating_duration_since(origin).as_nanos() / TICK.as_nanos()) as u64
    }
    fn modulus(&self, rate: Rate) -> u64 {
        rate.stride()
            * if self.background {
                BACKGROUND_STRIDE
            } else {
                1
            }
    }
    /// The first grid tick after now at which something of `rate` is due.
    fn next_due(&self, rate: Option<Rate>, now: Instant) -> u64 {
        let tick = self.grid_tick(now).max(self.last);
        match rate {
            None => tick + 1,
            Some(rate) => {
                let m = self.modulus(rate);
                (tick / m + 1) * m
            }
        }
    }
}

/// Time on the shared clock, so loops of one period stay in step.
pub(crate) fn elapsed(cx: &mut App) -> Duration {
    let now = cx.background_executor().now();
    let clock = cx.default_global::<Clock>();
    now - *clock.epoch.get_or_insert(now)
}

/// The fraction of `period` the shared clock is into, in `0..1`.
pub(crate) fn phase(period: Duration, cx: &mut App) -> f32 {
    if period.is_zero() {
        return 0.;
    }
    let into = elapsed(cx).as_nanos() % period.as_nanos();
    into as f32 / period.as_nanos() as f32
}

#[cfg(test)]
pub(crate) fn running(cx: &App) -> bool {
    cx.try_global::<Clock>().is_some_and(|clock| clock.running)
}

/// Waits for the clock's next tick, starting the clock when no loop runs, so
/// work that would otherwise draw a frame of its own, such as a streamed
/// reply's updates, lands in one 30Hz frame whatever is on screen.
pub(crate) async fn beat(cx: &mut gpui::AsyncApp) {
    // Tests park the executor without advancing the clock, so a tick would
    // never come; they apply updates as soon as they arrive.
    if cfg!(test) {
        return;
    }
    next_beat(cx).await;
}

async fn next_beat(cx: &mut gpui::AsyncApp) {
    let beat = cx.update(|cx| {
        let (tx, rx) = async_channel::bounded(1);
        cx.default_global::<Clock>().beats.push(tx);
        arm(None, cx);
        rx
    });
    beat.recv().await.ok();
}

fn pulse(cx: &mut App, schedule: Tick) -> Next {
    let now = cx.background_executor().now();
    let clock = cx.global_mut::<Clock>();
    clock.background = !schedule.visibility.is_visible();
    if !clock.running {
        return Next::Idle;
    }
    let tick = clock.grid_tick(now);
    let last = clock.last;
    let background = clock.background;
    if tick <= last {
        return plan(clock, now);
    }
    // Before the loops notify, so whatever the waiters change draws with them.
    for beat in clock.beats.drain(..) {
        beat.try_send(()).ok();
    }
    clock.last = tick;
    #[cfg(test)]
    {
        clock.wakeups += 1;
    }
    let due_at = |rate: Rate| {
        let m = rate.stride() * if background { BACKGROUND_STRIDE } else { 1 };
        tick / m > last / m
    };
    let mut due = Vec::new();
    clock.leases.retain(|view, lease| {
        if !due_at(lease.rate) {
            return true;
        }
        let Some(rate) = lease.requested.take() else {
            return false;
        };
        lease.rate = rate;
        due.push((*view, std::mem::take(&mut lease.renders)));
        true
    });
    let (frames, waiting) = std::mem::take(&mut clock.frames)
        .into_iter()
        .partition::<Vec<_>, _>(|(rate, _)| due_at(*rate));
    clock.frames = waiting;
    let next = plan(clock, now);
    for (_, callback) in frames {
        callback(cx);
    }
    for (view, renders) in due {
        if renders {
            // A loop's frames keep its size; views can keep their measurements.
            cx.notify_paint(view);
        } else {
            cx.notify_live(view);
        }
    }
    next
}

/// Parks the clock when nothing is left, else sleeps until the first tick
/// anything is due.
fn plan(clock: &mut Clock, now: Instant) -> Next {
    if clock.leases.is_empty() && clock.frames.is_empty() && clock.beats.is_empty() {
        clock.running = false;
        clock.planned = u64::MAX;
        return Next::Idle;
    }
    let tick = clock.last;
    let next = clock
        .leases
        .values()
        .map(|lease| lease.rate)
        .chain(clock.frames.iter().map(|(rate, _)| *rate))
        .map(|rate| {
            let m = clock.modulus(rate);
            (tick / m + 1) * m
        })
        .chain((!clock.beats.is_empty()).then_some(tick + 1))
        .min()
        .unwrap_or(tick + 1);
    clock.planned = next;
    let origin = clock.origin.unwrap_or(now);
    let at = origin + TICK * next as u32;
    Next::After(at.saturating_duration_since(now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Context, Render, TestAppContext, div, prelude::*};
    use std::{cell::Cell, rc::Rc};

    /// A loop that renders its view again on every frame, as a hand-drawn
    /// canvas would.
    fn render_loop(rate: Rate) -> impl IntoElement {
        gpui::canvas(
            move |_, window, cx| {
                request(rate, window, cx);
            },
            |_, _, _, _| {},
        )
        .size_1()
    }

    struct Spinner {
        spinning: bool,
        renders: Rc<Cell<usize>>,
    }
    impl Render for Spinner {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let spinning = self.spinning;
            div()
                .size_4()
                .when(spinning, |d| d.child(render_loop(Rate::Smooth)))
        }
    }

    #[gpui::test]
    fn a_loop_repaints_on_the_clock_and_parks_once_it_is_gone(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(false));
        let renders = Rc::new(Cell::new(0));
        let (view, cx) = cx.add_window_view(|_, _| Spinner {
            spinning: true,
            renders: renders.clone(),
        });
        cx.run_until_parked();
        let first = renders.get();
        cx.executor().advance_clock(TICK * 2);
        cx.run_until_parked();
        assert!(renders.get() > first, "a leased view repaints on ticks");

        view.update(cx, |view, cx| {
            view.spinning = false;
            cx.notify();
        });
        cx.run_until_parked();
        cx.executor()
            .advance_clock(TICK * BACKGROUND_STRIDE as u32 * 3);
        cx.run_until_parked();
        let stopped = renders.get();
        cx.executor()
            .advance_clock(TICK * BACKGROUND_STRIDE as u32 * 3);
        cx.run_until_parked();
        assert_eq!(
            renders.get(),
            stopped,
            "an unpainted loop releases the clock"
        );
        cx.update(|_, cx| assert!(!cx.global::<Clock>().running));
    }

    #[gpui::test]
    fn a_visible_window_keeps_full_pace_and_a_hidden_one_slows(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(false));
        let renders = Rc::new(Cell::new(0));
        let (_view, cx) = cx.add_window_view(|_, _| Spinner {
            spinning: true,
            renders: renders.clone(),
        });
        cx.run_until_parked();
        // A test window is visible but never active, like one behind another app.
        let start = renders.get();
        cx.executor().advance_clock(TICK * BACKGROUND_STRIDE as u32);
        cx.run_until_parked();
        assert_eq!(renders.get() - start, BACKGROUND_STRIDE as usize);

        cx.simulate_visibility_change(gpui::WindowVisibility::Hidden);
        cx.run_until_parked();
        let hidden = renders.get();
        cx.executor()
            .advance_clock(TICK * BACKGROUND_STRIDE as u32 * 2);
        cx.run_until_parked();
        assert!(
            renders.get() - hidden <= 2,
            "a hidden app's loops slow down"
        );
    }

    #[gpui::test]
    fn the_clock_sleeps_until_the_slowest_loop_is_due(cx: &mut TestAppContext) {
        struct Slow(Rc<Cell<usize>>);
        impl Render for Slow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div().size_4().child(render_loop(Rate::Low))
            }
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        let renders = Rc::new(Cell::new(0));
        let (_view, cx) = cx.add_window_view(|_, _| Slow(renders.clone()));
        cx.run_until_parked();
        let wakeups = cx.update(|_, cx| cx.global::<Clock>().wakeups);
        let first = renders.get();
        cx.executor().advance_clock(TICK * 16);
        cx.run_until_parked();
        assert_eq!(
            renders.get() - first,
            4,
            "a slow loop still draws at its rate"
        );
        assert_eq!(
            cx.update(|_, cx| cx.global::<Clock>().wakeups) - wakeups,
            4,
            "and the main thread wakes only for those frames"
        );
    }

    #[gpui::test]
    fn a_beat_wakes_a_clock_that_is_sleeping_through_a_slow_loop(cx: &mut TestAppContext) {
        struct Slow;
        impl Render for Slow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_4().child(render_loop(Rate::Low))
            }
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        let (_view, cx) = cx.add_window_view(|_, _| Slow);
        cx.run_until_parked();
        let beat = Rc::new(Cell::new(false));
        cx.spawn({
            let beat = beat.clone();
            async move |mut cx| {
                next_beat(&mut cx).await;
                beat.set(true);
            }
        })
        .detach();
        cx.run_until_parked();
        cx.executor().advance_clock(TICK);
        cx.run_until_parked();
        assert!(
            beat.get(),
            "the beat does not wait for the slow loop's turn"
        );
    }

    #[gpui::test]
    fn reduced_motion_leases_nothing(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let renders = Rc::new(Cell::new(0));
        let (_view, cx) = cx.add_window_view(|_, _| Spinner {
            spinning: true,
            renders: renders.clone(),
        });
        cx.run_until_parked();
        let first = renders.get();
        cx.executor()
            .advance_clock(TICK * BACKGROUND_STRIDE as u32 * 3);
        cx.run_until_parked();
        assert_eq!(renders.get(), first);
    }

    struct Mixed {
        smooth: bool,
        stream: bool,
        renders: Rc<Cell<usize>>,
    }
    impl Render for Mixed {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let (smooth, stream) = (self.smooth, self.stream);
            let view = cx.entity().downgrade();
            div()
                .size_4()
                .child(render_loop(Rate::Half))
                .child(gpui::canvas(
                    move |_, window, cx| {
                        if smooth {
                            request(Rate::Smooth, window, cx);
                        }
                        if stream {
                            // A stream step that finds nothing to show and
                            // doesn't notify.
                            request_frame(Rate::Smooth, cx, move |cx| {
                                let _ =
                                    view.update(cx, |mixed: &mut Mixed, _| mixed.stream = false);
                            });
                        }
                    },
                    |_, _, _, _| {},
                ))
        }
    }

    #[gpui::test]
    fn a_lease_slows_back_down_once_its_fast_loop_stops(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(false));
        let renders = Rc::new(Cell::new(0));
        let (view, cx) = cx.add_window_view(|_, _| Mixed {
            smooth: true,
            stream: false,
            renders: renders.clone(),
        });
        cx.run_until_parked();
        view.update(cx, |view, _| view.smooth = false);
        // One tick still at the fast rate, which renders without it.
        cx.executor().advance_clock(TICK * 2);
        cx.run_until_parked();
        let start = renders.get();
        cx.executor().advance_clock(TICK * 8);
        cx.run_until_parked();
        assert_eq!(renders.get() - start, 4, "half rate: every other tick");
    }

    #[gpui::test]
    fn a_stream_step_that_does_not_notify_keeps_the_views_loops_going(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(false));
        let renders = Rc::new(Cell::new(0));
        let (_view, cx) = cx.add_window_view(|_, _| Mixed {
            smooth: false,
            stream: true,
            renders: renders.clone(),
        });
        cx.run_until_parked();
        let start = renders.get();
        cx.executor().advance_clock(TICK * 8);
        cx.run_until_parked();
        assert_eq!(
            renders.get() - start,
            4,
            "the half-rate loop keeps its pace"
        );
    }

    #[gpui::test]
    fn a_beat_comes_on_the_next_tick_without_any_loop(cx: &mut TestAppContext) {
        let beat = Rc::new(Cell::new(false));
        cx.spawn({
            let beat = beat.clone();
            async move |mut cx| {
                next_beat(&mut cx).await;
                beat.set(true);
            }
        })
        .detach();
        cx.run_until_parked();
        assert!(!beat.get(), "a beat waits for the clock");
        assert!(cx.update(|cx| running(cx)));
        cx.executor().advance_clock(TICK);
        cx.run_until_parked();
        assert!(beat.get());
        assert!(
            !cx.update(|cx| running(cx)),
            "the clock parks after the beat"
        );
    }

    #[gpui::test]
    fn stream_callbacks_share_the_clock_and_release_their_lease(cx: &mut TestAppContext) {
        struct Stream {
            active: bool,
            ticks: Rc<Cell<usize>>,
        }
        impl Render for Stream {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let active = self.active;
                let view = cx.entity().downgrade();
                div().size_4().child(gpui::canvas(
                    move |_, _, cx| {
                        if active {
                            request_frame(Rate::Smooth, cx, move |cx| {
                                let _ = view.update(cx, |stream, cx| {
                                    if stream.active {
                                        stream.ticks.set(stream.ticks.get() + 1);
                                        cx.notify();
                                    }
                                });
                            });
                        }
                    },
                    |_, _, _, _| {},
                ))
            }
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        let ticks = Rc::new(Cell::new(0));
        let (view, cx) = cx.add_window_view(|_, _| Stream {
            active: true,
            ticks: ticks.clone(),
        });
        cx.run_until_parked();
        cx.executor().advance_clock(TICK);
        cx.run_until_parked();
        assert_eq!(ticks.get(), 1);
        view.update(cx, |stream, cx| {
            stream.active = false;
            cx.notify();
        });
        cx.run_until_parked();
        cx.executor()
            .advance_clock(TICK * BACKGROUND_STRIDE as u32 * 3);
        cx.run_until_parked();
        assert_eq!(ticks.get(), 1);
        cx.update(|_, cx| assert!(!running(cx)));
    }
}
