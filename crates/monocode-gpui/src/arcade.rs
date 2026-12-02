//! The Pac-man and Snake boards, run by the arcade engine and painted with GPUI.
use crate::js_service::{ArcadeEngine, BoardStep};
use crate::theme::*;
use crate::ui::AnchorSlot;
use crate::ui::provider_icon;
use gpui::{
    App, Context, FocusHandle, Focusable, Render, Role, Window, canvas, div, fill, point,
    prelude::*, px, size,
};
use serde::Deserialize;
use std::time::{Duration, Instant};

/// Side of a cell and of the dot drawn in it, in logical pixels.
const CELL: f32 = 7.;
const DOT: f32 = 6.;

/// The board's cell grid, which the engine steps on and paint maps indices with.
#[derive(Clone, Copy, Default)]
struct Grid {
    cols: usize,
    rows: usize,
}
impl Grid {
    fn fit(size: gpui::Size<gpui::Pixels>) -> Self {
        Self {
            cols: (size.width.as_f32() / CELL).ceil().clamp(7., 400.) as usize,
            rows: (size.height.as_f32() / CELL).ceil().clamp(5., 250.) as usize,
        }
    }
}

#[derive(Clone, Default, Deserialize)]
struct Frame {
    #[serde(skip)]
    grid: Grid,
    cells: Vec<(usize, f32)>,
    sprites: Vec<Sprite>,
    pickup: Option<Pickup>,
    bubble: Option<Bubble>,
    score: u32,
    lives: u32,
    dim: f32,
    fade: f32,
}
#[derive(Clone, Deserialize)]
struct Sprite {
    kind: String,
    cx: f32,
    cy: f32,
    size: f32,
    dx: f32,
    dy: f32,
    alpha: f32,
    mouth: f32,
    rows: Option<Vec<String>>,
    eyes: Option<bool>,
}
#[derive(Clone, Deserialize)]
struct Pickup {
    harness: String,
    x: f32,
    y: f32,
    cells: f32,
    alpha: f32,
}
#[derive(Clone, Deserialize)]
struct Bubble {
    text: String,
    x: f32,
    y: f32,
    alpha: f32,
}
pub(crate) struct Arcade {
    engine: ArcadeEngine,
    frame: Frame,
    anchor: AnchorSlot,
    focus: FocusHandle,
    previous: Option<FocusHandle>,
    playing: bool,
    index: usize,
    mode: &'static str,
    heading: (i32, i32),
    last: Instant,
    switched: Instant,
    /// Wakes the board when its window becomes active again.
    activation: Option<gpui::Subscription>,
    stepped: bool,
}
impl Arcade {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            engine: ArcadeEngine::new().expect("arcade engines"),
            frame: Frame::default(),
            anchor: Default::default(),
            focus: cx.focus_handle(),
            previous: None,
            playing: false,
            index: 0,
            mode: "mid",
            heading: (0, 0),
            last: Instant::now(),
            switched: Instant::now(),
            activation: None,
            stepped: false,
        }
    }
    fn tick(&mut self, reduced: bool) {
        let now = Instant::now();
        if now.duration_since(self.last) < crate::motion::FRAME_30 && !self.frame.cells.is_empty() {
            return;
        }
        if !self.playing && now.duration_since(self.switched) > Duration::from_secs(16) {
            self.index = 1 - self.index;
            self.switched = now;
        }
        let grid = Grid::fit(self.anchor.get().unwrap_or_default().size);
        let dt = if reduced && !self.playing {
            0.
        } else {
            now.duration_since(self.last).as_secs_f32().min(0.1) * 1000.
        };
        self.last = now;
        let (dx, dy) = std::mem::take(&mut self.heading);
        let result = self.engine.board(BoardStep {
            cols: grid.cols,
            rows: grid.rows,
            dt,
            playing: self.playing,
            game: self.index,
            mode: self.mode,
            heading: (dx, dy),
        });
        self.stepped = true;
        if let Ok(json) = result
            && let Ok(mut frame) = serde_json::from_str::<Frame>(&json)
        {
            frame.grid = grid;
            self.frame = frame;
        }
    }
    pub(crate) fn take_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.previous = window.focused(cx);
        self.playing = true;
        window.focus(&self.focus, cx);
        cx.notify();
    }
    pub(crate) fn release(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.playing = false;
        self.switched = Instant::now();
        if let Some(focus) = self.previous.take() {
            window.focus(&focus, cx);
        }
        cx.notify();
    }
}
impl Focusable for Arcade {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Render for Arcade {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.activation
            .get_or_insert_with(|| cx.observe_window_activation(window, |_, _, cx| cx.notify()));
        // The resting board has nothing to show to a window nobody is using,
        // so it holds its last frame until the window is active again.
        let resting = !self.playing && self.stepped && !window.is_window_active();
        if !resting {
            self.tick(cx.reduce_motion());
            // The engine steps at most every 33ms, so repaint on the shared 30fps
            // clock. A game in play keeps running under reduced motion.
            if self.playing {
                crate::pulse::request_unreduced(crate::pulse::Rate::Smooth, window, cx);
            } else {
                crate::pulse::request(crate::pulse::Rate::Smooth, window, cx);
            }
        }
        let frame = self.frame.clone();
        let playing = self.playing;
        let index = self.index;
        let mode = self.mode;
        let mut root = div()
            .id("empty-session-arcade")
            .group("empty-session-arcade")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .overflow_hidden()
            .track_focus(&self.focus)
            .when(playing, |d| d.h_full().bg(shell_fill()).occlude())
            .when(!playing, |d| d.h(px(192.)))
            .child(self.anchor.layout_probe())
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if !this.playing
                    || event.keystroke.modifiers.platform
                    || event.keystroke.modifiers.control
                    || event.keystroke.modifiers.alt
                {
                    return;
                }
                let heading = match event.keystroke.key.as_str() {
                    "up" | "w" => (0, -1),
                    "down" | "s" => (0, 1),
                    "left" | "a" => (-1, 0),
                    "right" | "d" => (1, 0),
                    "escape" => {
                        this.release(window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    _ => return,
                };
                this.heading = heading;
                cx.stop_propagation();
                cx.notify();
            }))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let cols = frame.grid.cols;
                        let h = bounds.size.height.as_f32();
                        // The resting dots cover the board as it is now; the
                        // engine's cells keep the grid it stepped on.
                        let dot_cols = (bounds.size.width.as_f32() / CELL).ceil().max(7.) as usize;
                        let dot_rows = (h / CELL).ceil() as usize;
                        let opacity = |y: f32| {
                            if playing {
                                1.
                            } else {
                                (1. - ((y / h - 0.65) / 0.35).clamp(0., 1.)).max(0.)
                            }
                        };
                        for y in 0..dot_rows {
                            for x in 0..dot_cols {
                                let a = 0.06 * frame.fade * opacity(y as f32 * CELL);
                                if a > 0.005 {
                                    window.paint_quad(fill(
                                        gpui::Bounds::new(
                                            bounds.origin
                                                + point(px(x as f32 * CELL), px(y as f32 * CELL)),
                                            size(px(DOT), px(DOT)),
                                        ),
                                        content(a),
                                    ));
                                }
                            }
                        }
                        for (index, alpha) in &frame.cells {
                            let x = index % cols;
                            let y = index / cols;
                            window.paint_quad(fill(
                                gpui::Bounds::new(
                                    bounds.origin + point(px(x as f32 * CELL), px(y as f32 * CELL)),
                                    size(px(DOT), px(DOT)),
                                ),
                                content(alpha * 0.72 * frame.dim * opacity(y as f32 * CELL)),
                            ));
                        }
                        for sprite in &frame.sprites {
                            let side = sprite.size * CELL * 0.8;
                            let x = sprite.cx * CELL + DOT / 2.;
                            let y = sprite.cy * CELL + DOT / 2.;
                            let alpha = sprite.alpha * frame.dim * opacity(y);
                            if sprite.kind == "pacman" {
                                let angle = sprite.dy.atan2(sprite.dx);
                                let mouth = sprite.mouth * std::f32::consts::PI;
                                let mut path = gpui::PathBuilder::fill();
                                let center = bounds.origin + point(px(x), px(y));
                                path.move_to(center);
                                for i in 0..=32 {
                                    let a = angle
                                        + mouth
                                        + (std::f32::consts::TAU - 2. * mouth) * i as f32 / 32.;
                                    path.line_to(
                                        center
                                            + point(
                                                px(a.cos() * side / 2.),
                                                px(a.sin() * side / 2.),
                                            ),
                                    );
                                }
                                path.close();
                                if let Ok(path) = path.build() {
                                    window.paint_path(path, content(alpha * 0.92));
                                }
                            } else if let Some(rows) = &sprite.rows {
                                let unit = side / 8.;
                                for (iy, row) in rows.iter().enumerate() {
                                    for (ix, pixel) in row.bytes().enumerate() {
                                        if pixel == b'#' && !sprite.eyes.unwrap_or(false) {
                                            window.paint_quad(fill(
                                                gpui::Bounds::new(
                                                    bounds.origin
                                                        + point(
                                                            px(x - side / 2. + ix as f32 * unit),
                                                            px(y - side / 2. + iy as f32 * unit),
                                                        ),
                                                    size(px(unit), px(unit)),
                                                ),
                                                content(alpha * 0.8),
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    },
                )
                .absolute()
                .size_full(),
            );
        if let Some(pickup) = &self.frame.pickup {
            root = root.child(
                div()
                    .absolute()
                    .left(px(pickup.x * CELL))
                    .top(px(pickup.y * CELL))
                    .opacity(pickup.alpha * 0.7 * self.frame.dim)
                    .child(provider_icon(&pickup.harness, pickup.cells * CELL - 1.)),
            );
        }
        if let Some(bubble) = &self.frame.bubble {
            root = root.child(
                div()
                    .absolute()
                    .left(px((bubble.x * CELL).max(4.)))
                    .top(px((bubble.y * CELL - 24.).max(4.)))
                    .text_size(px(9.))
                    .font_family(crate::fonts::mono())
                    .text_color(content(bubble.alpha * 0.9 * self.frame.dim))
                    .child(bubble.text.clone()),
            );
        }
        if playing {
            let difficulties = div()
                .flex()
                .gap_1()
                .children(["low", "mid", "hard"].map(|m| {
                    div()
                        .id(m)
                        .role(Role::Button)
                        .aria_label(format!("Difficulty {m}"))
                        .px_2()
                        .py_1()
                        .border_1()
                        .border_color(content(if mode == m { 0.4 } else { 0.1 }))
                        .child(m)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.mode = m;
                            cx.notify();
                        }))
                }));
            let release = div()
                .id("release-arcade")
                .role(Role::Button)
                .aria_label("Release game")
                .cursor_pointer()
                .child("esc · release")
                .on_click(cx.listener(|this, _, window, cx| this.release(window, cx)));
            root = root.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .p_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.))
                    .font_family(crate::fonts::mono())
                    .child(format!(
                        "score {} {}",
                        self.frame.score,
                        if index == 0 {
                            "•".repeat(self.frame.lives as usize)
                        } else {
                            String::new()
                        }
                    ))
                    .child(difficulties)
                    .child(release),
            );
        } else {
            let play = div()
                .id("play-arcade")
                .role(Role::Button)
                .aria_label(if index == 0 {
                    "Take control of Pac-man"
                } else {
                    "Take control of Snake"
                })
                .opacity(0.)
                .group_hover("empty-session-arcade", |s| s.opacity(1.))
                .cursor_pointer()
                .font_family(crate::fonts::mono())
                .text_size(px(11.))
                .child(if index == 0 {
                    "[ take control · pac-man ]"
                } else {
                    "[ take control · snake ]"
                })
                .on_click(cx.listener(|this, _, window, cx| this.take_control(window, cx)));
            let games = div()
                .absolute()
                .bottom(px(6.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .gap_1()
                .children([0, 1].map(|i| {
                    div()
                        .id(("game", i))
                        .role(Role::Button)
                        .aria_label(if i == 0 { "pac-man" } else { "snake" })
                        .size_4()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size(px(6.))
                                .bg(content(if index == i { 0.45 } else { 0.15 })),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.index = i;
                            this.switched = Instant::now();
                            cx.notify();
                        }))
                }));
            root = root
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(play),
                )
                .child(games);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext, Bounds, point, px, size};

    #[gpui::test]
    fn a_wide_pane_paints_the_grid_the_engine_stepped(cx: &mut gpui::TestAppContext) {
        let view = cx.new(super::Arcade::new);
        view.update(cx, |a, _| {
            a.anchor.set(Some(Bounds::new(
                point(px(0.), px(0.)),
                size(px(3008.), px(800.)),
            )));
            a.tick(false);
            assert_eq!(a.frame.grid.cols, 400);
            assert_eq!(a.frame.grid.rows, 115);
        });
    }

    #[gpui::test]
    fn a_game_in_play_keeps_the_shared_clock_under_reduced_motion(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (view, cx) = cx.add_window_view(|_, cx| super::Arcade::new(cx));
        cx.run_until_parked();
        cx.update(|_, cx| assert!(!crate::pulse::running(cx), "the resting board is still"));
        view.update_in(cx, |a, window, cx| a.take_control(window, cx));
        cx.run_until_parked();
        cx.update(|_, cx| assert!(crate::pulse::running(cx)));
        view.update_in(cx, |a, window, cx| a.release(window, cx));
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|_, cx| assert!(!crate::pulse::running(cx)));
    }
    #[gpui::test]
    fn the_resting_board_stops_stepping_in_a_window_nobody_is_using(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| super::Arcade::new(cx));
        cx.run_until_parked();
        cx.update(|_, cx| assert!(crate::pulse::running(cx), "the board animates"));
        let window = cx.windows()[0];
        cx.update(|_, cx| {
            cx.open_window(Default::default(), |_, cx| cx.new(|_| gpui::Empty))
                .unwrap();
        });
        assert!(
            !window
                .update(cx, |_, window, _| window.is_window_active())
                .unwrap()
        );
        let before = view.read_with(cx, |a, _| a.last);
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|_, cx| assert!(!crate::pulse::running(cx), "nothing wakes the board"));
        assert_eq!(view.read_with(cx, |a, _| a.last), before, "it did not step");
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update(|_, cx| assert!(crate::pulse::running(cx), "it resumes when activated"));
    }

    #[gpui::test]
    fn original_engines_support_both_games(cx: &mut gpui::TestAppContext) {
        let view = cx.new(super::Arcade::new);
        view.update(cx, |a, _| {
            for index in [0usize, 1usize] {
                let result = a
                    .engine
                    .board(crate::js_service::BoardStep {
                        cols: 120,
                        rows: 50,
                        dt: 33.,
                        playing: true,
                        game: index,
                        mode: "mid",
                        heading: (0, 0),
                    })
                    .unwrap();
                let frame: super::Frame = serde_json::from_str(&result).unwrap();
                assert_eq!(frame.dim, 1.);
                assert!(!frame.cells.is_empty());
            }
        });
    }
}
