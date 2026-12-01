//! Chart helpers over the halftone grid: scales, curves, labels, the hover
//! readout and the entrance clock.
use super::halftone::{Grid, light};
use crate::theme::content;
use gpui::{App, Bounds, FontWeight, Hsla, Pixels, Point, TextRun, Window, fill, point, px, size};
use std::{cell::Cell, rc::Rc, time::Instant};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Align {
    Left,
    Center,
    Right,
}

/// Small type for axes and captions.
pub(crate) struct Label {
    pub size: f32,
    pub color: Hsla,
    pub mono: bool,
    pub weight: FontWeight,
}
impl Label {
    pub fn mono(size: f32, color: Hsla) -> Self {
        Self {
            size,
            color,
            mono: true,
            weight: FontWeight::NORMAL,
        }
    }
    pub fn sans(size: f32, color: Hsla, weight: FontWeight) -> Self {
        Self {
            size,
            color,
            mono: false,
            weight,
        }
    }
    fn shape(&self, text: &str, window: &mut Window) -> gpui::ShapedLine {
        let mut font = window.text_style().font();
        if self.mono {
            font.family = crate::fonts::mono().into();
        }
        font.weight = self.weight;
        font.features = crate::ui::tabular();
        let run = TextRun {
            len: text.len(),
            font,
            color: self.color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        window
            .text_system()
            .shape_line(text.to_owned().into(), px(self.size), &[run], None)
    }
    pub fn measure(&self, text: &str, window: &mut Window) -> f32 {
        if text.is_empty() {
            return 0.;
        }
        self.shape(text, window).width.as_f32()
    }
    /// Paints `text` with its vertical centre at `at.y`. Returns its width.
    pub fn paint(
        &self,
        text: &str,
        at: Point<Pixels>,
        align: Align,
        window: &mut Window,
        cx: &mut App,
    ) -> f32 {
        if text.is_empty() {
            return 0.;
        }
        let line = self.shape(text, window);
        let width = line.width.as_f32();
        let x = match align {
            Align::Left => 0.,
            Align::Center => width / 2.,
            Align::Right => width,
        };
        let height = self.size * 1.3;
        let _ = line.paint(
            at - point(px(x), px(height / 2.)),
            px(height),
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        );
        width
    }
}

/// A visual's entrance clock: charts draw themselves in once, from when the
/// visual is first painted, unless the system asks for reduced motion. Clones
/// share the clock, so a view rebuilt for the same visual does not replay it.
#[derive(Clone, Default)]
pub(crate) struct Motion(Rc<Cell<Option<Instant>>>);
impl Motion {
    /// A clock that started at `at`.
    pub fn since(at: Instant) -> Self {
        Self(Rc::new(Cell::new(Some(at))))
    }
    /// Eased progress, 0 to 1, of a step lasting `ms` that starts `delay` ms
    /// in. Keeps the view repainting on the shared clock until it settles; any
    /// number of steps in one paint share its single frame.
    pub fn at(&self, delay: f32, ms: f32, window: &mut Window, cx: &mut App) -> f32 {
        if cx.reduce_motion() {
            return 1.;
        }
        let eased = self.progress(delay, ms, crate::motion::now(cx));
        if eased < 1. {
            crate::pulse::request(crate::pulse::Rate::Smooth, window, cx);
        }
        eased
    }
    #[cfg(test)]
    pub(crate) fn same_clock(&self, other: &Motion) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
    fn progress(&self, delay: f32, ms: f32, now: Instant) -> f32 {
        let start = self.0.get().unwrap_or_else(|| {
            self.0.set(Some(now));
            now
        });
        let t = ((now.saturating_duration_since(start).as_secs_f32() * 1000. - delay) / ms)
            .clamp(0., 1.);
        // A quartic ease-out.
        1. - (1. - t).powi(4)
    }
}

/// The pointer, relative to `bounds`' origin, while it is over them.
pub(crate) fn pointer(bounds: Bounds<Pixels>, window: &Window) -> Option<(f32, f32)> {
    let at = window.mouse_position();
    bounds.contains(&at).then(|| {
        (
            (at.x - bounds.origin.x).as_f32(),
            (at.y - bounds.origin.y).as_f32(),
        )
    })
}

/// A chart canvas drawn by `paint`, which repaints as the pointer moves over
/// it and leaves. The paint is live paint, so the pointer redraws only the
/// chart, not the view it sits in.
pub(crate) fn hoverable(
    id: gpui::SharedString,
    paint: impl Fn(Bounds<Pixels>, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    use gpui::{
        InteractiveElement, ParentElement, StatefulInteractiveElement, Styled, canvas, div,
    };
    let view = Rc::new(Cell::new(None));
    let repaint = {
        let view = view.clone();
        move |cx: &mut App| {
            if let Some(view) = view.get() {
                cx.notify_live(view);
            }
        }
    };
    let paint = Rc::new(paint);
    div()
        .id(id)
        .on_mouse_move({
            let repaint = repaint.clone();
            move |_, _, cx| repaint(cx)
        })
        .on_hover(move |_, _, cx| repaint(cx))
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    view.set(Some(window.current_view()));
                    let paint = paint.clone();
                    window.paint_live(
                        bounds,
                        move |bounds, window, cx| paint(bounds, window, cx),
                        cx,
                    );
                },
            )
            .size_full(),
        )
}

/// The details card next to a hovered point: a title, then one row per
/// series with its swatch, name and value. Kept inside `bounds`.
pub(crate) fn readout(
    title: &str,
    rows: &[(Hsla, String, String)],
    anchor: Point<Pixels>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let head = Label::mono(10., content(0.55));
    let name = Label::sans(12., content(0.75), gpui::FontWeight::NORMAL);
    let value = Label::mono(12., content(1.));
    let pad = 10.;
    let line = 20.;
    let names = rows
        .iter()
        .map(|(_, n, _)| name.measure(n, window))
        .fold(0f32, f32::max);
    let values = rows
        .iter()
        .map(|(_, _, v)| value.measure(v, window))
        .fold(0f32, f32::max);
    let width = (pad * 2. + 16. + names + 16. + values).max(head.measure(title, window) + pad * 2.);
    let height = pad * 2. + 16. + rows.len() as f32 * line;
    let (bx, by) = (bounds.origin.x.as_f32(), bounds.origin.y.as_f32());
    let (bw, bh) = (bounds.size.width.as_f32(), bounds.size.height.as_f32());
    let mut x = anchor.x.as_f32() + 14.;
    if x + width > bx + bw {
        x = anchor.x.as_f32() - 14. - width;
    }
    let x = x.max(bx);
    let y = (anchor.y.as_f32() - height / 2.).clamp(by, (by + bh - height).max(by));
    // The same surface as the app's popovers: frosted glass over the chart
    // in dark themes, an opaque card in light ones.
    let card = Bounds::new(point(px(x), px(y)), size(px(width), px(height)));
    crate::ui::paint_card(card, window);
    head.paint(
        title,
        point(px(x + pad), px(y + pad + 7.)),
        Align::Left,
        window,
        cx,
    );
    for (i, (color, n, v)) in rows.iter().enumerate() {
        let cy = y + pad + 16. + (i as f32 + 0.5) * line;
        window.paint_quad(fill(
            Bounds::new(point(px(x + pad), px(cy - 4.)), size(px(8.), px(8.))),
            *color,
        ));
        name.paint(n, point(px(x + pad + 16.), px(cy)), Align::Left, window, cx);
        value.paint(
            v,
            point(px(x + width - pad), px(cy)),
            Align::Right,
            window,
            cx,
        );
    }
}

/// A dashed vertical guide at `x`, from `top` down `height` px.
pub(super) fn crosshair(origin: Point<Pixels>, x: f32, height: f32, window: &mut Window) {
    let mut y = 0.;
    while y < height {
        window.paint_quad(fill(
            Bounds::new(
                origin + point(px(x.round()), px(y)),
                size(px(1.), px((height - y).min(2.))),
            ),
            content(0.35),
        ));
        y += 5.;
    }
}

/// A y domain with round ticks covering every value, as charts want.
pub(super) struct Scale {
    pub min: f64,
    pub max: f64,
    pub step: f64,
}
impl Scale {
    pub fn nice(values: impl IntoIterator<Item = f64>, zero: bool) -> Self {
        let (mut low, mut high) = if zero {
            (0f64, 0f64)
        } else {
            (f64::MAX, f64::MIN)
        };
        for v in values.into_iter().filter(|v| v.is_finite()) {
            low = low.min(v);
            high = high.max(v);
        }
        if low > high {
            (low, high) = (0., 1.);
        }
        let span = if high - low > 0. {
            high - low
        } else if high.abs() > 0. {
            high.abs()
        } else {
            1.
        };
        let raw = span / 4.;
        let magnitude = 10f64.powf(raw.log10().floor());
        let step = [1., 2., 2.5, 5., 10.]
            .into_iter()
            .find(|c| c * magnitude >= raw)
            .unwrap_or(10.)
            * magnitude;
        Self {
            min: (low / step).floor() * step,
            max: (high / step).ceil() * step,
            step,
        }
        .widened()
    }
    // A flat series still needs a range to sit in.
    fn widened(mut self) -> Self {
        if self.max <= self.min {
            self.max = self.min + self.step;
        }
        self
    }
    pub fn ticks(&self) -> Vec<f64> {
        let count = ((self.max - self.min) / self.step).round() as usize;
        (0..=count.min(12))
            .map(|i| self.min + self.step * i as f64)
            .collect()
    }
    /// Where `value` falls, 0 at `max` and 1 at `min`.
    pub fn depth(&self, value: f64) -> f32 {
        ((self.max - value) / (self.max - self.min)) as f32
    }
    /// A tick label: compact, with only the decimals the step needs.
    pub fn label(&self, value: f64) -> String {
        crate::ui::compact(value, self.step)
    }
}

/// A smooth curve through points that never overshoots them (monotone
/// cubic, Fritsch–Carlson), so peaks stay at the data.
pub(super) struct Curve {
    xs: Vec<f32>,
    ys: Vec<f32>,
    ms: Vec<f32>,
}
impl Curve {
    pub fn new(points: &[[f32; 2]]) -> Self {
        let xs: Vec<f32> = points.iter().map(|p| p[0]).collect();
        let ys: Vec<f32> = points.iter().map(|p| p[1]).collect();
        let n = points.len();
        let mut ms = vec![0.; n];
        if n >= 2 {
            let d: Vec<f32> = (0..n - 1)
                .map(|k| (ys[k + 1] - ys[k]) / (xs[k + 1] - xs[k]).max(1e-6))
                .collect();
            ms[0] = d[0];
            ms[n - 1] = d[n - 2];
            for k in 1..n - 1 {
                ms[k] = if d[k - 1] * d[k] <= 0. {
                    0.
                } else {
                    (d[k - 1] + d[k]) / 2.
                };
            }
            for k in 0..n - 1 {
                if d[k] == 0. {
                    ms[k] = 0.;
                    ms[k + 1] = 0.;
                    continue;
                }
                let (a, b) = (ms[k] / d[k], ms[k + 1] / d[k]);
                let s = a * a + b * b;
                if s > 9. {
                    let t = 3. / s.sqrt();
                    ms[k] = t * a * d[k];
                    ms[k + 1] = t * b * d[k];
                }
            }
        }
        Self { xs, ys, ms }
    }
    pub fn first_x(&self) -> f32 {
        self.xs.first().copied().unwrap_or(0.)
    }
    pub fn last_x(&self) -> f32 {
        self.xs.last().copied().unwrap_or(0.)
    }
    /// The curve's y at `x`, clamped to its ends.
    pub fn at(&self, x: f32) -> f32 {
        let n = self.xs.len();
        if n == 0 {
            return 0.;
        }
        if n == 1 || x <= self.xs[0] {
            return self.ys[0];
        }
        if x >= self.xs[n - 1] {
            return self.ys[n - 1];
        }
        let k = self
            .xs
            .partition_point(|&v| v <= x)
            .saturating_sub(1)
            .min(n - 2);
        let h = (self.xs[k + 1] - self.xs[k]).max(1e-6);
        let t = (x - self.xs[k]) / h;
        let (t2, t3) = (t * t, t * t * t);
        (2. * t3 - 3. * t2 + 1.) * self.ys[k]
            + (t3 - 2. * t2 + t) * h * self.ms[k]
            + (-2. * t3 + 3. * t2) * self.ys[k + 1]
            + (t3 - t2) * h * self.ms[k + 1]
    }
    /// The curve's y at the centre of each of `cols` grid columns.
    pub fn columns(&self, cols: i32) -> Vec<f32> {
        (0..cols)
            .map(|col| self.at(Grid::center(col, 0).0))
            .collect()
    }
    /// Points along the curve every `step` px, for stroking.
    pub fn samples(&self, step: f32) -> Vec<[f32; 2]> {
        let (a, b) = (self.first_x(), self.last_x());
        if self.xs.len() < 2 {
            return self
                .xs
                .iter()
                .zip(&self.ys)
                .map(|(x, y)| [*x, *y])
                .collect();
        }
        let count = ((b - a) / step).ceil().max(1.) as usize;
        (0..=count)
            .map(|i| {
                let x = a + (b - a) * i as f32 / count as f32;
                [x, self.at(x)]
            })
            .collect()
    }
}

/// Strokes `points` (relative to `origin`) with a soft glow under the line.
pub(super) fn glowing_line(
    points: &[[f32; 2]],
    origin: Point<Pixels>,
    width: f32,
    color: Hsla,
    window: &mut Window,
) {
    let dim = if light() { 0.45 } else { 1. };
    for (spread, alpha) in [(10., 0.07), (5., 0.14)] {
        let mut halo = color;
        halo.a = alpha * dim;
        super::paint_path(points, origin, 1., width + spread, false, halo, window);
    }
    super::paint_path(points, origin, 1., width, false, color, window);
}

/// A square end marker in a faint halo of its colour.
pub(super) fn marker(window: &mut Window, center: Point<Pixels>, side: f32, color: Hsla) {
    let mut halo = color;
    halo.a = 0.25;
    for (side, color) in [(side + 6., halo), (side, color)] {
        window.paint_quad(fill(
            Bounds::new(
                center - point(px(side / 2.), px(side / 2.)),
                size(px(side), px(side)),
            ),
            color,
        ));
    }
}

/// A legend swatch: a translucent body under a solid cap, like a bar.
pub(super) fn swatch(color: Hsla) -> gpui::Div {
    use gpui::{Styled, div, prelude::*};
    let mut body = color;
    body.a = 0.4;
    div()
        .size(px(10.))
        .flex_shrink_0()
        .bg(body)
        .child(div().h(px(2.)).w_full().bg(color))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entrance_starts_at_first_paint_and_is_shared_by_clones() {
        let motion = Motion::default();
        let first_paint = Instant::now() + std::time::Duration::from_secs(5);
        assert_eq!(motion.progress(0., 1000., first_paint), 0.);
        let rebuilt = motion.clone();
        let later = first_paint + std::time::Duration::from_millis(500);
        let halfway = rebuilt.progress(0., 1000., later);
        assert!(halfway > 0.9 && halfway < 1.);
        assert_eq!(
            motion.progress(0., 1000., first_paint + std::time::Duration::from_secs(2)),
            1.
        );
        assert_eq!(
            Motion::default().progress(0., 1000., later),
            0.,
            "a new clock starts over"
        );
    }

    #[gpui::test]
    fn the_pointer_over_a_chart_repaints_only_the_chart(cx: &mut gpui::TestAppContext) {
        use gpui::{Context, Render, div, point, prelude::*};
        use std::cell::Cell;

        struct Chart {
            renders: Rc<Cell<usize>>,
            hovers: Rc<Cell<usize>>,
        }
        impl Render for Chart {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                let hovers = self.hovers.clone();
                div().size(px(200.)).child(
                    hoverable("chart".into(), move |bounds, window, _| {
                        if pointer(bounds, window).is_some() {
                            hovers.set(hovers.get() + 1);
                        }
                    })
                    .size_full(),
                )
            }
        }
        let (renders, hovers) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (_, cx) = cx.add_window_view(|_, _| Chart {
            renders: renders.clone(),
            hovers: hovers.clone(),
        });
        cx.run_until_parked();
        let rendered = renders.get();
        for x in [40., 60., 80.] {
            cx.simulate_mouse_move(point(px(x), px(50.)), None, Default::default());
            cx.run_until_parked();
        }
        assert_eq!(renders.get(), rendered, "nothing renders for the pointer");
        assert!(hovers.get() >= 3, "each move repaints the hovered chart");
    }

    #[gpui::test]
    fn a_chart_entrance_leases_one_shared_frame_however_many_steps_it_has(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Context, Render, canvas, div, prelude::*};
        use std::{cell::Cell, time::Duration};

        struct Bars {
            motion: Motion,
            paints: Rc<Cell<usize>>,
        }
        impl Render for Bars {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let (motion, paints) = (self.motion.clone(), self.paints.clone());
                div().size(px(100.)).child(
                    canvas(
                        |_, _, _| {},
                        move |_, _, window, cx| {
                            paints.set(paints.get() + 1);
                            // One bar per category, each with its own delay.
                            for bar in 0..8 {
                                motion.at(bar as f32 * 30., 700., window, cx);
                            }
                        },
                    )
                    .size_full(),
                )
            }
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        let paints = Rc::new(Cell::new(0));
        let (_view, cx) = cx.add_window_view(|_, _| Bars {
            motion: Motion::default(),
            paints: paints.clone(),
        });
        cx.run_until_parked();
        let first = paints.get();
        assert!(first > 0);
        let queued = cx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(queued, 0, "no display-rate frame is requested per step");
        assert!(cx.update(|_, cx| crate::pulse::running(cx)));
        cx.executor().advance_clock(crate::motion::FRAME_30 * 3);
        cx.run_until_parked();
        assert!(paints.get() > first, "the entrance repaints on the clock");
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        cx.executor().advance_clock(crate::motion::FRAME_30 * 40);
        cx.run_until_parked();
        assert!(
            !cx.update(|_, cx| crate::pulse::running(cx)),
            "a finished entrance releases the clock"
        );
    }

    #[test]
    fn nice_scales_round_their_ends_and_include_zero() {
        let scale = Scale::nice([42., 74.], true);
        assert_eq!((scale.min, scale.max, scale.step), (0., 80., 20.));
        assert_eq!(scale.ticks(), [0., 20., 40., 60., 80.]);
        let flat = Scale::nice([5., 5.], false);
        assert!(flat.max > flat.min);
    }

    #[test]
    fn a_column_reads_the_curve_at_its_centre() {
        let curve = Curve::new(&[[0., 10.], [30., 0.], [60., 25.]]);
        let columns = curve.columns(20);
        assert_eq!(columns.len(), 20);
        for (col, y) in columns.iter().enumerate() {
            assert_eq!(*y, curve.at(Grid::center(col as i32, 0).0));
        }
    }

    #[test]
    fn monotone_curves_pass_through_points_without_overshooting() {
        let curve = Curve::new(&[[0., 10.], [10., 0.], [20., 0.], [30., 10.]]);
        assert_eq!(curve.at(10.), 0.);
        for x in 10..=20 {
            assert!(curve.at(x as f32).abs() < 1e-4, "flat between equal points");
        }
        for x in 0..=30 {
            let y = curve.at(x as f32);
            assert!((0. ..=10.).contains(&y));
        }
    }
}
