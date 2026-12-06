//! One home for the app's motion: easing and duration tokens, the tween and
//! the drag-reorder, zoom and pane-slide models built on them, and the effects
//! that animate on their own (tab strips, reflow, bursts).
//!
//! Models take the time as an argument. Callers read it from the executor's
//! clock with [`now`], so tests advance it instead of sleeping.
use gpui::{App, Window};
use std::time::{Duration, Instant};

pub(crate) mod burst;
mod disclosure;
mod ease;
pub(crate) mod reflow;
pub(crate) mod reorder;
pub(crate) mod slide;
pub(crate) mod tab_strip;
mod tween;
pub(crate) mod zoom;

pub(crate) use disclosure::DisclosureMotion;
pub(crate) use ease::{bezier, cubic_out, ease_out, lerp, quad_out};
pub(crate) use tween::Tween;

/// Tab slots, modals and the sidebar's tool tabs.
pub(crate) const MOTION: Duration = Duration::from_millis(200);
/// How long typing in a search box rests before the search runs.
pub(crate) const DEBOUNCE: Duration = Duration::from_millis(200);
/// One 60Hz frame, for work that paces itself to the display.
pub(crate) const FRAME_60: Duration = Duration::from_millis(16);
/// One frame of the shared 30Hz clock.
pub(crate) const FRAME_30: Duration = Duration::from_millis(33);

/// The time motion is measured on: the executor's clock, which tests advance.
pub(crate) fn now(cx: &App) -> Instant {
    cx.background_executor().now()
}

/// Draws the current view again next frame. Layout is kept: this is for
/// motion that moves or fades what already has its size.
pub(crate) fn paint_next_frame(window: &Window) {
    let view = window.current_view();
    window.on_next_frame(move |_, cx| cx.notify_paint(view));
}

/// Runs the current view's live paint again next frame, without rendering it.
pub(crate) fn live_next_frame(window: &Window) {
    let view = window.current_view();
    window.on_next_frame(move |_, cx| cx.notify_live(view));
}
