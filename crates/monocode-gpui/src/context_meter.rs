use crate::theme::*;
use gpui::{Bounds, Context, PathBuilder, canvas, div, fill, point, prelude::*, px, size};
use monocode_core::context::CacheState;
use std::{cell::Cell, time::Duration};

/// A 14px ring with a 2px stroke over a 25% track, filling clockwise from twelve.
pub(crate) fn ring(ratio: f32) -> impl IntoElement {
    let color = if ratio >= 0.9 {
        gpui::rgb(crate::ui::DANGER).into()
    } else if ratio >= 0.75 {
        gpui::rgb(crate::ui::WARNING).into()
    } else {
        content(0.45)
    };
    progress_ring(ratio, color)
}

/// The footer's meter: a 20px ring with the percentage inside it.
pub(crate) fn labeled_ring(ratio: f32) -> impl IntoElement {
    let color = if ratio >= 0.9 {
        gpui::rgb(crate::ui::DANGER).into()
    } else if ratio >= 0.75 {
        gpui::rgb(crate::ui::WARNING).into()
    } else {
        content(0.6)
    };
    let percent = ((ratio as f64) * 100.).round() as u64;
    div()
        .relative()
        .size(px(20.))
        .flex_shrink_0()
        .child(ring_of(20., ratio, color))
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(8.))
                .font_weight(gpui::FontWeight::MEDIUM)
                .font_features(crate::ui::tabular())
                .text_color(content(0.9))
                .child(percent.to_string()),
        )
}

pub(crate) fn progress_ring(ratio: f32, color: gpui::Hsla) -> impl IntoElement {
    div().size(px(14.)).child(ring_of(14., ratio, color))
}

fn ring_of(side: f32, ratio: f32, color: gpui::Hsla) -> impl IntoElement {
    let radius = side / 2. - 1.;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            for (amount, alpha) in [(1., 0.25), (ratio, 1.)] {
                if amount <= 0. {
                    continue;
                }
                let mut path = PathBuilder::stroke(px(2.));
                let steps = (amount * 100.).ceil() as usize;
                for step in 0..=steps {
                    let angle = (step as f32 / steps as f32 * amount) * std::f32::consts::TAU
                        - std::f32::consts::FRAC_PI_2;
                    let p = center + point(px(radius * angle.cos()), px(radius * angle.sin()));
                    if step == 0 {
                        path.move_to(p);
                    } else {
                        path.line_to(p);
                    }
                }
                let mut stroke: gpui::Hsla = color;
                stroke.a *= alpha;
                if amount == 1. {
                    path.close();
                }
                if let Ok(path) = path.build() {
                    window.paint_path(path, stroke);
                }
                if alpha == 1. && amount < 1. {
                    for angle in [
                        -std::f32::consts::FRAC_PI_2,
                        amount * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2,
                    ] {
                        let p = center
                            + point(px(radius * angle.cos() - 1.), px(radius * angle.sin() - 1.));
                        window.paint_quad(
                            fill(Bounds::new(p, size(px(2.), px(2.))), stroke).corner_radii(px(1.)),
                        );
                    }
                }
            }
        },
    )
    .size_full()
}

/// Drives one-second repaints of a prompt-cache countdown through the shared
/// scheduler (`Rule::Visible`), parking with `Next::Idle` as soon as the cache
/// expires or is no longer warm so there are zero idle wakeups.
#[derive(Default)]
pub(crate) struct CacheCountdown {
    job: Cell<Option<crate::schedule::JobId>>,
    idle: Cell<bool>,
    /// Whole-second bucket (`remaining_ms.div_ceil(1000)`) last shown while warm;
    /// `None` when idle, expired, or unarmed.
    shown_second: Cell<Option<u64>>,
}

impl CacheCountdown {
    /// Observes the current cache state during render, arming the 1-second
    /// visible scheduler job while `Warm` and disarming immediately otherwise.
    pub(crate) fn sync<T: 'static>(
        &self,
        cache: Option<CacheState>,
        cx: &mut Context<T>,
        probe: impl Fn(&T) -> Option<CacheState> + 'static,
        slot: impl Fn(&T) -> &Self + 'static,
    ) {
        if let Some(CacheState::Warm { remaining_ms, .. }) = cache {
            self.shown_second.set(Some(remaining_ms.div_ceil(1000)));
            match self.job.get() {
                None => {
                    let id = crate::schedule::every(
                        cx,
                        Duration::from_secs(1),
                        crate::schedule::Rule::Visible,
                        move |view, _, cx| {
                            let state = probe(view);
                            let countdown = slot(view);
                            let (notify, next) = countdown.step(state);
                            if notify {
                                cx.notify();
                            }
                            next
                        },
                    );
                    self.job.set(Some(id));
                    self.idle.set(false);
                }
                Some(id) if self.idle.replace(false) => {
                    crate::schedule::wake(id, cx);
                }
                Some(_) => {}
            }
        } else {
            self.shown_second.set(None);
            self.idle.set(true);
            if let Some(id) = self.job.take() {
                crate::schedule::cancel(id, cx);
            }
        }
    }

    /// Pure transition for one scheduler tick: returns `(should_notify, next)`.
    pub(crate) fn step(&self, cache: Option<CacheState>) -> (bool, crate::schedule::Next) {
        match cache {
            Some(CacheState::Warm { remaining_ms, .. }) => {
                let second = remaining_ms.div_ceil(1000);
                let changed = self.shown_second.replace(Some(second)) != Some(second);
                self.idle.set(false);
                (changed, crate::schedule::Next::Every)
            }
            _ => {
                let was_warm = self.shown_second.take().is_some();
                self.idle.set(true);
                (was_warm, crate::schedule::Next::Idle)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::{Next, follow_window};
    use gpui::{Render, Subscription, TestAppContext, Window, WindowVisibility};
    use std::rc::Rc;

    struct CountdownHarness {
        countdown: CacheCountdown,
        state: Rc<Cell<Option<CacheState>>>,
        ticks: Rc<Cell<usize>>,
        _watch: [Subscription; 2],
    }

    impl Render for CountdownHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let current = self.state.get();
            self.countdown.sync(
                current,
                cx,
                |this| {
                    this.ticks.set(this.ticks.get() + 1);
                    this.state.get()
                },
                |this| &this.countdown,
            );
            div().size_4()
        }
    }

    #[gpui::test]
    fn cache_countdown_has_zero_idle_wakeups_when_unarmed_hidden_or_expired(
        cx: &mut TestAppContext,
    ) {
        let state = Rc::new(Cell::new(None::<CacheState>));
        let ticks = Rc::new(Cell::new(0usize));
        let (view, visual) = cx.add_window_view({
            let state = state.clone();
            let ticks = ticks.clone();
            move |window, cx| CountdownHarness {
                countdown: CacheCountdown::default(),
                state,
                ticks,
                _watch: follow_window(window, cx),
            }
        });
        visual.run_until_parked();

        // 1. Unarmed: advancing clock causes zero wakeups.
        visual.executor().advance_clock(Duration::from_secs(30));
        visual.run_until_parked();
        assert_eq!(ticks.get(), 0, "unarmed countdown must never wake up");

        // 2. Armed while warm & visible: ticks once per second.
        state.set(Some(CacheState::Warm {
            remaining_ms: 5_000,
            warning: false,
        }));
        view.update(visual, |_, cx| cx.notify());
        visual.run_until_parked();
        state.set(Some(CacheState::Warm {
            remaining_ms: 4_000,
            warning: false,
        }));
        visual.executor().advance_clock(Duration::from_secs(1));
        visual.run_until_parked();
        assert_eq!(ticks.get(), 1, "visible warm countdown ticks after 1s");

        // 3. Hidden window: Rule::Visible suspends all wakeups.
        visual.simulate_visibility_change(WindowVisibility::Hidden);
        visual.run_until_parked();
        let before_hidden = ticks.get();
        visual.executor().advance_clock(Duration::from_secs(60));
        visual.run_until_parked();
        assert_eq!(ticks.get(), before_hidden, "zero wakeups while hidden");

        // 4. Returning visible after expiry transitions once to Cold, then zero idle wakeups.
        state.set(Some(CacheState::Cold));
        visual.simulate_visibility_change(WindowVisibility::Visible);
        visual.run_until_parked();
        let after_expire = ticks.get();
        assert_eq!(
            after_expire,
            before_hidden + 1,
            "runs once on return to settle Cold state"
        );
        visual.executor().advance_clock(Duration::from_secs(120));
        visual.run_until_parked();
        assert_eq!(
            ticks.get(),
            after_expire,
            "zero wakeups after cache expires"
        );

        // 5. Re-arming for a fresh warm turn resumes ticking cleanly.
        state.set(Some(CacheState::Warm {
            remaining_ms: 10_000,
            warning: false,
        }));
        view.update(visual, |_, cx| cx.notify());
        visual.run_until_parked();
        state.set(Some(CacheState::Warm {
            remaining_ms: 9_000,
            warning: false,
        }));
        visual.executor().advance_clock(Duration::from_secs(1));
        visual.run_until_parked();
        assert_eq!(
            ticks.get(),
            after_expire + 1,
            "re-armed countdown resumes ticking"
        );
    }

    #[test]
    fn cache_countdown_step_transitions_to_idle_when_expired_or_live() {
        let countdown = CacheCountdown::default();
        assert_eq!(countdown.step(None), (false, Next::Idle));
        assert_eq!(countdown.step(Some(CacheState::Cold)), (false, Next::Idle));
        assert_eq!(countdown.step(Some(CacheState::Live)), (false, Next::Idle));

        assert_eq!(
            countdown.step(Some(CacheState::Warm {
                remaining_ms: 3_200,
                warning: false,
            })),
            (true, Next::Every)
        );
        // Same displayed second does not request a redundant repaint.
        assert_eq!(
            countdown.step(Some(CacheState::Warm {
                remaining_ms: 3_100,
                warning: false,
            })),
            (false, Next::Every)
        );
        // Transition to Cold notifies once, then parks as Idle.
        assert_eq!(countdown.step(Some(CacheState::Cold)), (true, Next::Idle));
        assert_eq!(countdown.step(Some(CacheState::Cold)), (false, Next::Idle));
    }
}
