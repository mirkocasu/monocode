//! Leaves that animate by themselves: each is drawn by live paint, so a tick
//! of the shared clock runs only that paint again (see [`Window::paint_live`])
//! and no view around it renders. A loop drawn here leases the clock for the
//! view it sits in, but only its own pixels change.
use crate::pulse::{self, Rate};
use crate::theme::content;
use gpui::{
    AnyElement, App, Bounds, ContentMask, Context, Element, ElementId, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, LineLayout, Pixels, Render, SharedString, Style,
    StyleRefinement, Styled, StyledText, Task, TextOverflow, TransformationMatrix, TruncateFrom,
    Window, div, point, prelude::*, px, rgb,
};
use std::{
    f32::consts::TAU,
    rc::Rc,
    time::{Duration, Instant},
};

type LoopPaint = dyn Fn(Bounds<Pixels>, f32, &mut Window, &mut App);

/// A loop of `period` drawn by `paint` with the fraction of the period the
/// shared clock is into. Reduced motion draws phase zero and asks for no
/// frames. Size it with the [`Styled`] methods.
pub(crate) fn looping(
    period: Duration,
    rate: Rate,
    paint: impl Fn(Bounds<Pixels>, f32, &mut Window, &mut App) + 'static,
) -> Looping {
    Looping {
        style: StyleRefinement::default(),
        period,
        rate,
        paint: Rc::new(paint),
    }
}

pub(crate) struct Looping {
    style: StyleRefinement,
    period: Duration,
    rate: Rate,
    paint: Rc<LoopPaint>,
}
impl Styled for Looping {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}
impl IntoElement for Looping {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for Looping {
    type RequestLayoutState = ();
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.refine(&self.style);
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let (period, rate, paint) = (self.period, self.rate, self.paint.clone());
        window.paint_live(
            bounds,
            move |bounds, window, cx| {
                let phase = if pulse::request_live(rate, window, cx) {
                    pulse::phase(period, cx)
                } else {
                    0.
                };
                paint(bounds, phase, window, cx);
            },
            cx,
        );
    }
}

/// The period of one wave across the working spinner's grid.
const SPINNER_PERIOD: Duration = Duration::from_millis(1_200);

/// The working spinner turning on the shared clock at `rate`: A 12px 3×3 grid,
/// where a soft wave washes from the top-left corner to the bottom-right and
/// dots off the centre diagonal peak dimmer.
pub(crate) fn spinner(rate: Rate) -> Looping {
    looping(SPINNER_PERIOD, rate, |bounds, fraction, window, _| {
        let phase = fraction * TAU;
        for row in 0..3 {
            for col in 0..3 {
                let wave = (0.5 - 0.5 * (phase - (col + row) as f32 * 0.9).cos()).powf(3.52);
                let peak = 0.93 * (1. - 0.65 * (col as f32 - row as f32).abs() / 2.);
                let mut color: Hsla = rgb(crate::ui::WORKING_INK[row]).into();
                color.a = 0.07 + peak * wave;
                let side = px(2.5 * (0.89 + 0.11 * peak * wave));
                let inset = (px(4.) - side) / 2.;
                let origin =
                    bounds.origin + point(px(4. * col as f32) + inset, px(4. * row as f32) + inset);
                window.paint_quad(
                    gpui::fill(Bounds::new(origin, gpui::size(side, side)), color)
                        .corner_radii(side / 2.),
                );
            }
        }
    })
    .size(px(12.))
    .flex_shrink_0()
}

/// The `animate-spin` Loader: `path` turning once a second, in the icon ink.
pub(crate) fn loader(path: &'static str, side: f32) -> Looping {
    turning(path, side, Rate::Smooth, content(0.5))
}

/// An icon of `side` drawing `path` in `ink`, turning once a second.
pub(crate) fn turning(path: &'static str, side: f32, rate: Rate, ink: Hsla) -> Looping {
    looping(
        Duration::from_secs(1),
        rate,
        move |bounds, turn, window, cx| {
            let (center, scale) = (bounds.center(), window.scale_factor());
            let matrix = TransformationMatrix::unit()
                .translate(center.scale(scale))
                .rotate(gpui::radians(turn * TAU))
                .translate(center.scale(-scale));
            let _ = window.paint_svg(bounds, path.into(), None, matrix, ink, cx);
        },
    )
    .size(px(side))
    .flex_shrink_0()
}

/// How long a sweep takes to cross a line.
const SWEEP_PERIOD: Duration = Duration::from_millis(1600);

fn sweep_phase(elapsed: Duration) -> f32 {
    let period = SWEEP_PERIOD.as_nanos();
    ((elapsed.as_nanos() % period) as f64 / period as f64) as f32
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct PaintedSweep(pub f32);
#[cfg(test)]
impl gpui::Global for PaintedSweep {}

/// Paints `line` a glyph at a time, lit by a sweep at `phase` in `0..1`, or
/// in `ink` when `phase` is none.
fn paint_line(
    line: &LineLayout,
    origin: gpui::Point<Pixels>,
    line_height: Pixels,
    phase: Option<f32>,
    ink: Hsla,
    window: &mut Window,
) {
    let baseline = (line_height - line.ascent - line.descent) / 2. + line.ascent;
    let width = f32::from(line.width).max(1.);
    for run in &line.runs {
        for glyph in &run.glyphs {
            let at = origin + point(glyph.position.x, baseline + glyph.position.y);
            if glyph.is_emoji {
                let _ = window.paint_emoji(at, run.font_id, glyph.id, line.font_size);
                continue;
            }
            let color = phase.map_or(ink, |phase| {
                let center = -0.25 + phase * 1.5;
                let x = f32::from(glyph.position.x + line.font_size * 0.25) / width;
                let sweep = (1. - (x - center).abs() / (2. / 7.)).max(0.);
                content(0.4 + 0.6 * sweep)
            });
            let _ = window.paint_glyph(at, run.font_id, glyph.id, line.font_size, color);
        }
    }
}

/// `text` with a light sweeping across it since `started`, at 15fps.
/// Shades a fixed glyph layout: animated StyledText highlights would change
/// font-run boundaries (and kerning or ligatures) as neighbouring colours
/// become equal.
pub(crate) fn shimmer(text: impl Into<SharedString>, started: Instant) -> AnyElement {
    Shimmer {
        text: StyledText::new(text.into()),
        started: Some(started),
    }
    .into_any_element()
}

/// `text` with a light sweeping across it on the shared pulse clock, for
/// pending indicators that have no turn start time yet.
pub(crate) fn shimmer_on_clock(text: impl Into<SharedString>) -> AnyElement {
    Shimmer {
        text: StyledText::new(text.into()),
        started: None,
    }
    .into_any_element()
}

struct Shimmer {
    text: StyledText,
    started: Option<Instant>,
}
impl IntoElement for Shimmer {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for Shimmer {
    type RequestLayoutState = ();
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        self.text.request_layout(None, None, window, cx)
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.text.prepaint(None, None, bounds, state, window, cx);
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.text.layout();
        let line_height = layout.line_height();
        // Callers show one truncated line; StyledText's layout keeps its
        // overflow, font fallback and plain-text geometry.
        let lines = layout.line_layouts();
        let started = self.started;
        let ink = window.text_style().color;
        window.paint_live(
            bounds,
            move |bounds, window, cx| {
                let phase = pulse::request_live(Rate::Half, window, cx).then(|| {
                    started.map_or_else(
                        || pulse::phase(SWEEP_PERIOD, cx),
                        |started| sweep_phase(started.elapsed()),
                    )
                });
                #[cfg(test)]
                if let Some(phase) = phase {
                    cx.default_global::<PaintedSweep>().0 = phase;
                }
                window.paint_layer(bounds, |window| {
                    window.with_content_mask(Some(ContentMask { bounds }), |window| {
                        for wrapped in &lines {
                            paint_line(
                                &wrapped.unwrapped_layout,
                                bounds.origin,
                                line_height,
                                phase,
                                ink,
                                window,
                            );
                        }
                    });
                });
            },
            cx,
        );
    }
}

/// A one-line title that changes with the time since `started`, such as
/// "Working for 12s", filling its parent's width and truncated to it. Each
/// paint shapes it afresh, so the view around it never renders for the
/// clock: the sweep's ticks update it, and without motion the owner calls
/// `notify_live` as often as the text should change.
pub(crate) fn ticking_title(
    started: Instant,
    sweep: bool,
    title: impl Fn(Duration) -> String + 'static,
) -> AnyElement {
    TickingTitle {
        started,
        sweep,
        title: Rc::new(title),
    }
    .into_any_element()
}

struct TickingTitle {
    started: Instant,
    sweep: bool,
    title: Rc<dyn Fn(Duration) -> String>,
}
impl IntoElement for TickingTitle {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for TickingTitle {
    type RequestLayoutState = ();
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let line_height = window.line_height();
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = line_height.into();
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = bounds.size.height;
        let affix = match &style.text_overflow {
            Some(TextOverflow::Truncate(affix)) => Some(affix.clone()),
            _ => None,
        };
        let (started, sweep, title) = (self.started, self.sweep, self.title.clone());
        window.paint_live(
            bounds,
            move |bounds, window, cx| {
                let phase = (sweep && pulse::request_live(Rate::Half, window, cx))
                    .then(|| sweep_phase(started.elapsed()));
                let text: SharedString = title(started.elapsed()).into();
                let run = style.to_run(text.len());
                let (text, runs) = match &affix {
                    Some(affix) => {
                        let (text, runs) = cx
                            .text_system()
                            .line_wrapper(style.font(), font_size)
                            .truncate_line(
                                text,
                                bounds.size.width,
                                affix,
                                std::slice::from_ref(&run),
                                TruncateFrom::End,
                            );
                        (text, runs.into_owned())
                    }
                    None => (text, vec![run]),
                };
                let line = window
                    .text_system()
                    .shape_line(text, font_size, &runs, None);
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    paint_line(
                        &line,
                        bounds.origin,
                        line_height,
                        phase,
                        style.color,
                        window,
                    );
                });
            },
            cx,
        );
    }
}

/// The time since `started_ms` (Unix milliseconds) as a ticking label,
/// rendering itself once a second. Seconds stay padded once minutes appear.
pub(crate) struct ElapsedClock {
    started_ms: u64,
    _tick: Task<()>,
}
impl ElapsedClock {
    pub(crate) fn new(started_ms: u64, cx: &mut Context<Self>) -> Self {
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            started_ms,
            _tick: tick,
        }
    }
}
impl Render for ElapsedClock {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let ms = monocode_core::time::now_ms().saturating_sub(self.started_ms);
        div().child(elapsed(ms))
    }
}

fn elapsed(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let (minutes, rest) = (seconds / 60, seconds % 60);
    if minutes < 60 {
        return format!("{minutes}m {rest:02}s");
    }
    format!("{}h {:02}m", minutes / 60, minutes % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AnyView, Entity, TestAppContext, VisualTestContext, canvas};
    use std::cell::Cell;

    const TICK: Duration = crate::motion::FRAME_30;

    /// A cached panel around `leaf`, under an uncached root, counting renders.
    struct Panel {
        leaf: Rc<dyn Fn() -> AnyElement>,
        renders: Rc<Cell<usize>>,
    }
    impl Render for Panel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div().size_full().child((self.leaf)())
        }
    }
    struct Root {
        panel: Entity<Panel>,
        renders: Rc<Cell<usize>>,
    }
    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div().size_full().child(
                AnyView::from(self.panel.clone()).cached(StyleRefinement::default().size_full()),
            )
        }
    }

    struct Fixture {
        panel: Entity<Panel>,
        root: Entity<Root>,
        root_renders: Rc<Cell<usize>>,
        panel_renders: Rc<Cell<usize>>,
    }
    fn open(
        cx: &mut TestAppContext,
        leaf: impl Fn() -> AnyElement + 'static,
    ) -> (Fixture, &mut VisualTestContext) {
        cx.update(|cx| cx.set_reduce_motion(false));
        let (root_renders, panel_renders) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let panel = cx.new(|_| Panel {
            leaf: Rc::new(leaf),
            renders: panel_renders.clone(),
        });
        let (root, cx) = cx.add_window_view(|_, _| Root {
            panel: panel.clone(),
            renders: root_renders.clone(),
        });
        cx.run_until_parked();
        let fixture = Fixture {
            panel,
            root,
            root_renders,
            panel_renders,
        };
        (fixture, cx)
    }
    impl Fixture {
        fn renders(&self) -> (usize, usize) {
            (self.root_renders.get(), self.panel_renders.get())
        }
    }

    fn counting_loop(rate: Rate, paints: Rc<Cell<usize>>) -> AnyElement {
        looping(Duration::from_secs(1), rate, move |bounds, _, window, _| {
            paints.set(paints.get() + 1);
            window.paint_quad(gpui::fill(bounds, gpui::red()));
        })
        .size(px(12.))
        .into_any_element()
    }

    #[gpui::test]
    fn a_loop_ticks_without_rendering_its_view_or_the_root(cx: &mut TestAppContext) {
        let paints = Rc::new(Cell::new(0));
        let (fixture, cx) = open(cx, {
            let paints = paints.clone();
            move || counting_loop(Rate::Smooth, paints.clone())
        });
        let renders = fixture.renders();
        let quads =
            |cx: &mut VisualTestContext| cx.update(|window, _| window.rendered_scene().quads.len());
        let before = (paints.get(), quads(cx));
        cx.executor().advance_clock(TICK * 6);
        cx.run_until_parked();
        assert_eq!(fixture.renders(), renders, "no view renders for the loop");
        assert_eq!(paints.get(), before.0 + 6, "the loop paints on every tick");
        assert_eq!(quads(cx), before.1, "each repaint replaces the last");

        // Frames that render around it keep its paint and its pace.
        fixture.root.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(fixture.renders(), (renders.0 + 1, renders.1));
        let painted = paints.get();
        cx.executor().advance_clock(TICK * 2);
        cx.run_until_parked();
        assert_eq!(paints.get(), painted + 2);
        assert_eq!(quads(cx), before.1);

        // Gone from the panel, it stops asking for frames.
        fixture.panel.update(cx, |panel, cx| {
            panel.leaf = Rc::new(|| div().into_any_element());
            cx.notify();
        });
        cx.run_until_parked();
        cx.executor().advance_clock(TICK * 16);
        cx.run_until_parked();
        cx.update(|_, cx| assert!(!crate::pulse::running(cx)));
    }

    struct Target {
        focus: gpui::FocusHandle,
        clicks: Rc<Cell<usize>>,
        keys: Rc<Cell<usize>>,
        renders: usize,
    }
    impl Render for Target {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            let (clicks, keys) = (self.clicks.clone(), self.keys.clone());
            div()
                .id("target")
                .track_focus(&self.focus)
                .size_full()
                .on_mouse_down(gpui::MouseButton::Left, move |_, _, _| {
                    clicks.set(clicks.get() + 1)
                })
                .on_key_down(move |_, _, _| keys.set(keys.get() + 1))
                .child(spinner(Rate::Smooth))
        }
    }

    #[gpui::test]
    fn input_still_reaches_the_view_after_frames_that_only_ran_live_paint(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(false));
        let (clicks, keys) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (target, cx) = cx.add_window_view(|_, cx| Target {
            focus: cx.focus_handle(),
            clicks: clicks.clone(),
            keys: keys.clone(),
            renders: 0,
        });
        cx.update(|window, cx| target.read(cx).focus.clone().focus(window, cx));
        cx.run_until_parked();
        let renders = cx.read(|cx| target.read(cx).renders);
        cx.executor().advance_clock(TICK * 4);
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| target.read(cx).renders), renders);
        cx.simulate_click(point(px(20.), px(20.)), Default::default());
        cx.simulate_keystrokes("a");
        assert_eq!((clicks.get(), keys.get()), (1, 1));
        cx.update(|window, cx| assert!(target.read(cx).focus.is_focused(window)));
    }

    #[gpui::test]
    fn the_working_spinner_and_loader_leave_their_view_alone(cx: &mut TestAppContext) {
        let (fixture, cx) = open(cx, || {
            div()
                .child(spinner(Rate::Smooth))
                .child(loader("loader", 14.))
                .into_any_element()
        });
        let renders = fixture.renders();
        cx.executor().advance_clock(TICK * 4);
        cx.run_until_parked();
        assert_eq!(fixture.renders(), renders);
        cx.update(|_, cx| assert!(crate::pulse::running(cx)));
    }

    #[gpui::test]
    fn a_ticking_title_follows_the_clock_without_rendering(cx: &mut TestAppContext) {
        let titles = Rc::new(Cell::new(0));
        let started = Instant::now();
        let (fixture, cx) = open(cx, {
            let titles = titles.clone();
            move || {
                let titles = titles.clone();
                div()
                    .w(px(200.))
                    .truncate()
                    .child(ticking_title(started, false, move |elapsed| {
                        titles.set(titles.get() + 1);
                        format!("Working for {}s", elapsed.as_secs())
                    }))
                    .into_any_element()
            }
        });
        let renders = fixture.renders();
        let shown = titles.get();
        fixture.panel.update(cx, |_, cx| cx.notify_live());
        cx.run_until_parked();
        assert_eq!(titles.get(), shown + 1, "the title is shaped again");
        assert_eq!(fixture.renders(), renders);
    }

    #[gpui::test]
    fn an_elapsed_clock_renders_its_host_once_a_second(cx: &mut TestAppContext) {
        let clock = Rc::new(std::cell::RefCell::new(None::<Entity<ElapsedClock>>));
        let (fixture, cx) = open(cx, {
            let clock = clock.clone();
            move || {
                div()
                    .children(clock.borrow().clone())
                    .child(
                        looping(Duration::from_secs(2), Rate::Low, |_, _, _, _| {}).size(px(12.)),
                    )
                    .into_any_element()
            }
        });
        let entity = cx.new(|cx| ElapsedClock::new(monocode_core::time::now_ms(), cx));
        *clock.borrow_mut() = Some(entity);
        fixture.panel.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        let renders = fixture.renders();
        cx.executor().advance_clock(Duration::from_millis(900));
        cx.run_until_parked();
        assert_eq!(
            fixture.renders(),
            renders,
            "the breathing dot renders nothing"
        );
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(fixture.renders(), (renders.0 + 1, renders.1 + 1));
    }

    #[test]
    fn long_uptime_preserves_subsecond_sweep_steps_and_wraps() {
        let uptime = Duration::from_secs(100 * 24 * 3600);
        for millis in [0, 66, 132, 1599, 1600, 1666] {
            assert_eq!(
                sweep_phase(uptime + Duration::from_millis(millis)),
                (millis % 1600) as f32 / 1600.
            );
        }
    }

    #[test]
    fn elapsed_reads_as_a_running_clock() {
        assert_eq!(elapsed(4_200), "4s");
        assert_eq!(elapsed(72_000), "1m 12s");
        assert_eq!(elapsed(3_660_000), "1h 01m");
    }

    struct Preview {
        geometry: Rc<std::cell::RefCell<Option<(Pixels, String)>>>,
    }
    impl Render for Preview {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let geometry = self.geometry.clone();
            div()
                .text_size(px(14.))
                .line_height(px(20.))
                .truncate()
                .child(
                    canvas(
                        move |_, window, cx| {
                            let text = "GPT-6.1-Sol working for 29s · office AV café 漢字";
                            let shimmer = Shimmer {
                                text: StyledText::new(text),
                                started: Some(Instant::now()),
                            };
                            let layout = shimmer.text.layout().clone();
                            let mut shimmer = shimmer.into_any_element();
                            let available = gpui::size(
                                gpui::AvailableSpace::Definite(px(220.)),
                                gpui::AvailableSpace::MinContent,
                            );
                            let measured = shimmer.layout_as_root(available, window, cx);
                            let plain = StyledText::new(text);
                            let plain_layout = plain.layout().clone();
                            let plain = plain
                                .into_any_element()
                                .layout_as_root(available, window, cx);
                            assert_eq!(measured, plain);
                            let glyphs = |layout: &gpui::TextLayout| {
                                layout
                                    .line_layouts()
                                    .iter()
                                    .map(|line| format!("{:?}", line.unwrapped_layout.runs))
                                    .collect::<String>()
                            };
                            assert_eq!(glyphs(&layout), glyphs(&plain_layout));
                            *geometry.borrow_mut() = Some((measured.width, glyphs(&layout)));
                        },
                        |_, _, _, _| {},
                    )
                    .w_full()
                    .h(px(20.)),
                )
        }
    }
    #[gpui::test]
    fn a_shimmer_keeps_the_plain_texts_kerning_ligatures_and_glyph_positions(
        cx: &mut TestAppContext,
    ) {
        let geometry = Rc::new(std::cell::RefCell::new(None));
        let (_, cx) = cx.add_window_view(|_, _| Preview {
            geometry: geometry.clone(),
        });
        cx.run_until_parked();
        assert!(geometry.borrow().is_some(), "the shimmer was measured");
    }
}
