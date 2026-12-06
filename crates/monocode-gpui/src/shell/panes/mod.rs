//! Panes of a tab: the split tree, its headers and sashes, dragging panes,
//! tabs and sessions onto pane edges, and what each pane id shows,
//! dispatched once on its kind.
mod file_panes;
mod mono_panes;

use super::{
    ResizeTarget, Shell, resize_border, session_loading, tabs::PaneMark,
    terminals::terminal_drag_ghost,
};
use crate::theme::*;
use crate::{
    motion::slide::PaneSlide,
    pane_layout::{Edge, LayoutLeaf, Rect, SplitDir},
    store::locked,
    ui::{AnchorSlot, icon, provider_icon},
    workspace::{PaneKind, TitleTab},
};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, CursorStyle, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels,
    Point, Role, StyleRefinement, Window, div, px,
};
use monocode_core::provider::Kind;
use std::collections::{HashMap, HashSet};

/// What a pane drop carries: a split pane by its header, a title tab
/// pulled down out of the strip, or a sidebar session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum DragSource {
    Pane(i64),
    Review(i64),
    Tab(i64),
    Session(i64),
    /// A Mono tab pulled down out of the strip; it has no pane yet.
    MonoTab,
    /// A dock terminal pulled off the dock's strip; it has no pane yet.
    DockTerminal(usize),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PaneTarget {
    Pane(i64),
    MonoView,
}
impl DragSource {
    pub(super) fn session(self) -> Option<i64> {
        match self {
            DragSource::Pane(id)
            | DragSource::Review(id)
            | DragSource::Tab(id)
            | DragSource::Session(id) => Some(id),
            DragSource::MonoTab | DragSource::DockTerminal(_) => None,
        }
    }
}
/// A pane drag, and the external drops from the title bar and sidebar.
pub(super) struct PaneDrag {
    pub(super) source: DragSource,
    pub(super) start: Point<Pixels>,
    pub(super) position: Point<Pixels>,
    pub(super) active: bool,
    pub(super) over: Option<(PaneTarget, Edge)>,
    /// A pane pulled onto the title strip becomes a tab at this index.
    pub(super) insert: Option<usize>,
}
pub(super) struct SashDrag {
    tab: i64,
    path: Vec<usize>,
    index: usize,
    dir: SplitDir,
    group: Rect,
}
/// A pane split into the tree pushes in from its edge while its neighbours
/// follow; a closed pane's neighbours grow back over its room.
pub(super) struct PaneMotion {
    pub(super) tab: i64,
    pub(super) from: HashMap<i64, Rect>,
    pub(super) entering: HashMap<i64, Edge>,
    /// Closed panes riding their edge out: the old leaf, its edge and the
    /// collapsed rect it ends at.
    pub(super) leaving: Vec<(LayoutLeaf, Edge, Rect)>,
    /// The split header grows as a lone pane gains a neighbour, and shrinks
    /// as the split closes back to one pane.
    pub(super) header: Option<bool>,
    pub(super) slide: PaneSlide,
}
/// A sideways tab drag sags; only a deliberate pull below the strip targets a
/// pane.
pub(super) const PANE_DROP_PULL: f32 = 32.;

/// The pane tree's own state: its bounds, the sash being dragged and the
/// motion of panes entering and leaving.
#[derive(Default)]
pub(super) struct Panes {
    split_bounds: HashMap<i64, AnchorSlot>,
    bounds: AnchorSlot,
    /// The visible Mono's view, a drop target for tabs and panes.
    mono_bounds: AnchorSlot,
    sash: Option<SashDrag>,
    motion: Option<PaneMotion>,
}

impl Panes {
    pub(super) fn resizing(&self) -> bool {
        self.sash.is_some()
    }
    pub(super) fn end_resize(&mut self) -> bool {
        self.sash.take().is_some()
    }
    /// A pane placed without the split animation, such as a tab drop.
    pub(super) fn stop_motion(&mut self) {
        self.motion = None;
    }
    pub(super) fn mono_view_probe(&self) -> impl IntoElement {
        self.mono_bounds.layout_probe()
    }
    #[cfg(test)]
    pub(super) fn motion(&self) -> Option<&PaneMotion> {
        self.motion.as_ref()
    }
    #[cfg(test)]
    pub(super) fn split_bounds(&self, pane: i64) -> &AnchorSlot {
        &self.split_bounds[&pane]
    }
    #[cfg(test)]
    pub(super) fn bounds(&self) -> &AnchorSlot {
        &self.bounds
    }
}

/// A pane on an outer edge slides in from it; one in the middle opens from its
/// centre line.
fn enter_from(leaf: &LayoutLeaf) -> (Edge, Rect) {
    let r = leaf.rect;
    let edge = 0.001;
    if leaf.axis == SplitDir::Right {
        if r.x + r.w >= 1. - edge {
            return (
                Edge::Right,
                Rect {
                    x: r.x + r.w,
                    w: 0.,
                    ..r
                },
            );
        }
        if r.x <= edge {
            return (Edge::Left, Rect { w: 0., ..r });
        }
        (
            Edge::Right,
            Rect {
                x: r.x + r.w / 2.,
                w: 0.,
                ..r
            },
        )
    } else {
        if r.y + r.h >= 1. - edge {
            return (
                Edge::Bottom,
                Rect {
                    y: r.y + r.h,
                    h: 0.,
                    ..r
                },
            );
        }
        if r.y <= edge {
            return (Edge::Top, Rect { h: 0., ..r });
        }
        (
            Edge::Bottom,
            Rect {
                y: r.y + r.h / 2.,
                h: 0.,
                ..r
            },
        )
    }
}

impl Shell {
    /// Opens a review, Mono or terminal pane and returns true; a session's
    /// own pane is left to the caller.
    pub(super) fn open_side_pane(
        &mut self,
        id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.workspace.pane_kind(id) {
            PaneKind::Session => return false,
            PaneKind::Review => self.open_file_pane(id, window, cx),
            PaneKind::Mono => self.open_mono_pane(id, window, cx),
            PaneKind::Terminal => self.open_terminal_pane(id, window, cx),
        }
        true
    }
    /// A split pane's title: its chat's, Mono's or terminal's.
    pub(super) fn pane_title(&self, id: i64, cx: &App) -> Option<String> {
        match self.workspace.pane_kind(id) {
            PaneKind::Session => self.sessions.view(id).map(|s| s.read(cx).display_title()),
            PaneKind::Review | PaneKind::Mono | PaneKind::Terminal => self.side_pane_title(id, cx),
        }
    }
    /// The title of a Mono or terminal pane, which no session names.
    pub(super) fn side_pane_title(&self, id: i64, cx: &App) -> Option<String> {
        match self.workspace.pane_kind(id) {
            PaneKind::Mono => self.mono_pane_title(id, cx),
            PaneKind::Terminal => self.terminal_pane_title(id, cx),
            PaneKind::Session | PaneKind::Review => None,
        }
    }
    pub(super) fn side_pane_mark(&self, id: i64, cx: &App) -> Option<PaneMark> {
        match self.workspace.pane_kind(id) {
            PaneKind::Mono => self.mono_pane_mark(id, cx),
            PaneKind::Terminal => Some(PaneMark::Terminal),
            PaneKind::Session | PaneKind::Review => None,
        }
    }
    /// The session pane's split header: grip, focus dot, title and a close
    /// button. The header moves the chat independently of its review; closing a
    /// lone chat leaves the review in the tab. `shown` is the review split's
    /// progress: the header grows and fades with the slide instead of shifting
    /// the chat at once.
    pub(super) fn split_header(
        &self,
        id: i64,
        shown: f32,
        in_split: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = self.pane_title(id, cx).unwrap_or_default();
        let focused = self.workspace.active == Some(id) && !self.review_focused;
        div()
            .id(("split-chat-header", id as usize))
            .debug_selector(move || format!("split-header-{id}"))
            .h(px(36. * shown))
            .opacity(shown)
            .overflow_hidden()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .px_2()
            .border_b_1()
            .border_color(crate::ui::stroke())
            .cursor(CursorStyle::OpenHand)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.review_focused = false;
                    this.remember_session_focus(window, cx);
                    this.clear_session_terminal_focus(id);
                    if this.workspace.active == Some(id) {
                        this.focus_active(window, cx);
                    } else {
                        this.focus_pane(id, window, cx);
                    }
                    window.prevent_default();
                    this.tabs.cancel_drag();
                    this.pane_drag = Some(PaneDrag {
                        source: DragSource::Pane(id),
                        start: event.position,
                        position: event.position,
                        active: false,
                        over: None,
                        insert: None,
                    });
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id(("drag-session-pane", id as usize))
                    .debug_selector(move || format!("drag-session-pane-{id}"))
                    .role(Role::Button)
                    .aria_label("Drag to reorder pane")
                    .w(px(20.))
                    .h(px(30.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .text_color(content(0.35))
                    .hover(|s| s.bg(content(0.05)).text_color(content(0.7)))
                    .child(icon("grip-vertical", 14.)),
            )
            .child(
                div()
                    .size(px(8.))
                    .flex_shrink_0()
                    .rounded_full()
                    .when(focused, |d| d.bg(accent_color())),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(content(1.))
                    .child(title),
            )
            .child(
                div()
                    .id(("close-chat-pane", id as usize))
                    .role(Role::Button)
                    .aria_label("Close pane")
                    .group("close-chat-pane")
                    .size(px(20.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(content(0.1)))
                    .child(
                        icon("x", 12.)
                            .text_color(content(0.5))
                            .group_hover("close-chat-pane", |s| s.text_color(content(1.))),
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if in_split {
                            this.close_pane(id, window, cx);
                        } else if let Some(review) = this.reviews.get(&id).cloned() {
                            this.review_focused = true;
                            review.update(cx, |r, cx| {
                                r.set_chat_hidden(true, cx);
                                r.focus_active(window, cx);
                            });
                        }
                    })),
            )
            .into_any_element()
    }
    pub(super) fn split_width(&self) -> f32 {
        self.workspace
            .active
            .and_then(|id| self.panes.split_bounds.get(&id))
            .and_then(AnchorSlot::get)
            .map_or(800., |b| b.size.width.as_f32())
    }
    /// Absolutely placed panes, sashes on shared edges and a drop hint on the
    /// pane under a drag.
    pub(super) fn pane_tree(
        &mut self,
        tab: i64,
        leaves: Vec<LayoutLeaf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let size = self.panes.bounds.get().map_or((800., 600.), |b| {
            (b.size.width.as_f32(), b.size.height.as_f32())
        });
        let motion = match self.panes.motion.as_ref().filter(|m| m.tab == tab) {
            Some(motion) => {
                let (t, done) = motion.slide.at(crate::motion::now(cx));
                if done {
                    self.panes.motion = None;
                    // The panes that rode out leave the frame.
                    cx.defer_in(window, |this, window, cx| this.sync(window, cx));
                    None
                } else {
                    window.request_animation_frame();
                    Some(t)
                }
            }
            None => {
                self.panes.motion = None;
                None
            }
        };
        let dragging = self
            .pane_drag
            .as_ref()
            .filter(|d| d.active && !matches!(d.source, DragSource::Review(_)))
            .and_then(|d| d.source.session());
        let (header, leaving) = match (motion, self.panes.motion.as_ref()) {
            (Some(_), Some(m)) => (m.header, m.leaving.clone()),
            _ => (None, Vec::new()),
        };
        let t = motion.unwrap_or(1.);
        // A sliding pane holds its full size against the edge it rides; its
        // neighbours rewrap as they give way.
        let pinned = |leaf: &LayoutLeaf, edge: Edge, surface: AnyElement| {
            div()
                .absolute()
                .w(px(leaf.rect.w * size.0))
                .h(px(leaf.rect.h * size.1))
                .map(|d| match edge {
                    Edge::Left => d.top_0().right_0(),
                    Edge::Top => d.left_0().bottom_0(),
                    Edge::Right | Edge::Bottom => d.top_0().left_0(),
                })
                .flex()
                .flex_col()
                .child(surface)
        };
        let frame = |id: i64, rect: Rect| {
            div()
                .id(("pane", id as usize))
                .debug_selector(move || format!("pane-{id}"))
                .absolute()
                .left(gpui::relative(rect.x))
                .top(gpui::relative(rect.y))
                .w(gpui::relative(rect.w))
                .h(gpui::relative(rect.h))
                .overflow_hidden()
                .flex()
                .flex_col()
                .border_color(crate::ui::stroke())
                .when(rect.x > 0.001, |d| d.border_l_1())
                .when(rect.y > 0.001, |d| d.border_t_1())
        };
        let mut panes = Vec::with_capacity(leaves.len() + leaving.len());
        for leaf in &leaves {
            let id = leaf.id;
            let (rect, entering) = match (motion, self.panes.motion.as_ref()) {
                (Some(t), Some(m)) => (
                    m.from
                        .get(&id)
                        .copied()
                        .unwrap_or(leaf.rect)
                        .lerp(leaf.rect, t),
                    m.entering.get(&id).copied(),
                ),
                _ => (leaf.rect, None),
            };
            // A pane with its review keeps its header either way.
            let shown = if entering.is_some() || self.review_for(id, cx).is_some() {
                1.
            } else {
                match header {
                    Some(true) => t,
                    Some(false) => 1. - t,
                    None => 1.,
                }
            };
            // Once the last neighbour has left, render the lone-pane header
            // state on this frame too, rather than flashing a full header.
            let split = (leaves.len() > 1 || motion.is_some()).then_some(shown);
            let surface = self.session_surface(id, split, window, cx);
            let content = match entering {
                Some(edge) => pinned(leaf, edge, surface),
                None => div().size_full().flex().flex_col().child(surface),
            };
            panes.push(
                frame(id, rect)
                    .when(
                        dragging == Some(id)
                            && self.review_state(id, cx).is_none_or(|r| r.chat_hidden),
                        |d| d.opacity(0.4),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if this.workspace.active != Some(id) {
                                this.remember_session_focus(window, cx);
                                this.clear_session_terminal_focus(id);
                                this.focus_pane(id, window, cx);
                                window.prevent_default();
                            } else {
                                this.focus_pane(id, window, cx);
                                if !window.default_prevented() {
                                    window.prevent_default();
                                }
                            }
                        }),
                    )
                    .child(content)
                    .children(self.drop_hint(PaneTarget::Pane(id), cx))
                    .into_any_element(),
            );
        }
        // Leaving panes paint over the neighbours growing into their room.
        for (leaf, edge, to) in &leaving {
            let surface = self.session_surface(leaf.id, Some(1.), window, cx);
            panes.push(
                frame(leaf.id, leaf.rect.lerp(*to, t))
                    .opacity(1. - 0.5 * t)
                    .child(pinned(leaf, *edge, surface))
                    .into_any_element(),
            );
        }
        let sashes = if motion.is_some() {
            Vec::new()
        } else {
            self.workspace.layout(tab).sashes()
        };
        div()
            .id("pane-tree")
            .size_full()
            .relative()
            .child(self.panes.bounds.layout_probe())
            .children(panes)
            .children(sashes.into_iter().map(|sash| {
                let row = sash.dir == SplitDir::Right;
                let g = sash.group;
                let key = sash.path.iter().fold(sash.index, |k, ix| k * 31 + ix + 1);
                div()
                    .id(("pane-sash", key))
                    .group("resize-handle")
                    .role(Role::Splitter)
                    .aria_label("Resize panes")
                    .absolute()
                    .map(|d| {
                        if row {
                            d.left(gpui::relative(g.x + sash.boundary * g.w))
                                .top(gpui::relative(g.y))
                                .h(gpui::relative(g.h))
                                .ml(px(-5.5))
                                .w(px(12.))
                                .cursor(CursorStyle::ResizeLeftRight)
                        } else {
                            d.top(gpui::relative(g.y + sash.boundary * g.h))
                                .left(gpui::relative(g.x))
                                .w(gpui::relative(g.w))
                                .mt(px(-5.5))
                                .h(px(12.))
                                .cursor(CursorStyle::ResizeUpDown)
                        }
                    })
                    .child(resize_border(
                        row,
                        self.panes
                            .sash
                            .as_ref()
                            .is_some_and(|drag| drag.path == sash.path && drag.index == sash.index),
                    ))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.panes.sash = Some(SashDrag {
                                tab,
                                path: sash.path.clone(),
                                index: sash.index,
                                dir: sash.dir,
                                group: g,
                            });
                        }),
                    )
            }))
            .into_any_element()
    }
    /// Half the pane washed toward the edge it will take.
    pub(super) fn drop_hint(&self, id: PaneTarget, cx: &App) -> Option<AnyElement> {
        let drag = self.pane_drag.as_ref().filter(|d| d.active)?;
        let (target, edge) = drag.over?;
        if target != id {
            return None;
        }
        let wash = div().absolute().bg(accent_color()).opacity(0.15);
        let line = div().absolute().bg(accent_color());
        let (wash, line) = match edge {
            Edge::Left => (
                wash.top_0().bottom_0().left_0().w_1_2(),
                line.top_0().bottom_0().left_0().w(px(2.)),
            ),
            Edge::Right => (
                wash.top_0().bottom_0().right_0().w_1_2(),
                line.top_0().bottom_0().right_0().w(px(2.)),
            ),
            Edge::Top => (
                wash.left_0().right_0().top_0().h_1_2(),
                line.left_0().right_0().top_0().h(px(2.)),
            ),
            Edge::Bottom => (
                wash.left_0().right_0().bottom_0().h_1_2(),
                line.left_0().right_0().bottom_0().h(px(2.)),
            ),
        };
        let review_ratio = match id {
            PaneTarget::Pane(id) if drag.source == DragSource::Pane(id) => self
                .review_state(id, cx)
                .filter(|state| !state.chat_hidden)
                .map(|state| state.ratio),
            _ => None,
        };
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .when_some(review_ratio, |d, ratio| {
                    d.left(gpui::relative(1. - ratio)).w(gpui::relative(ratio))
                })
                .child(wash)
                .child(line)
                .into_any_element(),
        )
    }
    /// One session's surface: its chat, with its review pane beside it.
    /// `split` is the split header's progress while this is a pane of a
    /// split tab; None for a tab's lone session.
    pub(super) fn session_surface(
        &mut self,
        id: i64,
        split: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.workspace.pane_kind(id) {
            PaneKind::Mono => return self.mono_pane_surface(id, split, cx),
            PaneKind::Terminal => return self.terminal_pane_surface(id, split, cx),
            PaneKind::Session | PaneKind::Review => {}
        }
        let in_split = split.is_some();
        let chat = self.sessions.view(id).cloned();
        let now = crate::motion::now(cx);
        let sliding = self
            .review_slide
            .as_ref()
            .filter(|(sid, _, _)| *sid == id)
            .map(|(_, slide, review)| {
                let (width, done) = slide.at(now);
                (width, done, review.clone())
            });
        // A completed close must use the same surface as the next frame.
        // Keeping the removed review here would retain its collapsing header
        // and change the layout again on the following redraw.
        let sliding = match sliding {
            Some((_, true, _)) => {
                self.review_slide = None;
                cx.defer_in(window, |this, window, cx| this.sync(window, cx));
                None
            }
            sliding => sliding,
        };
        let review = sliding
            .as_ref()
            .map(|(_, _, review)| review.clone())
            .or_else(|| self.review_for(id, cx));
        if let Some(chat) = &chat {
            let beside = in_split || review.is_some();
            chat.update(cx, |session, cx| session.set_beside_pane(beside, cx));
        }
        let Some(review) = review else {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .when_some(split.filter(|p| *p > 0.), |d, p| {
                    d.child(self.split_header(id, p, true, cx))
                })
                .child(self.chat_with_background(id, chat, cx))
                .into_any_element();
        };
        let (state_ratio, chat_hidden) = {
            let state = review.read(cx).state();
            (state.ratio, state.chat_hidden)
        };
        let ratio = match sliding {
            Some((width, _, _)) => {
                window.request_animation_frame();
                width
            }
            None => state_ratio,
        };
        let header = if in_split {
            1.
        } else if state_ratio > 0. {
            (ratio / state_ratio).clamp(0., 1.)
        } else {
            1.
        };
        let header_shown = split.unwrap_or(header);
        let ratio = if chat_hidden { 1. } else { ratio.clamp(0., 1.) };
        let bounds = self.panes.split_bounds.entry(id).or_default().clone();
        let full_width = bounds
            .get()
            .map_or(600., |b| b.size.width.as_f32() * state_ratio);
        let dragging = self.review_drag && self.workspace.active == Some(id);
        let moving = self
            .pane_drag
            .as_ref()
            .is_some_and(|d| d.active && d.source == DragSource::Review(id));
        let moving_chat = self
            .pane_drag
            .as_ref()
            .is_some_and(|d| d.active && d.source == DragSource::Pane(id));
        let sliding_now = self
            .review_slide
            .as_ref()
            .is_some_and(|(sid, _, _)| *sid == id);
        div()
            .size_full()
            .relative()
            .flex()
            .child(bounds.layout_probe())
            .when(!chat_hidden, |d| {
                d.child(
                    div()
                        .h_full()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .when(moving_chat, |d| d.opacity(0.4))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                if this.review_focused {
                                    this.review_focused = false;
                                    cx.notify();
                                }
                            }),
                        )
                        .child(self.split_header(id, header_shown, in_split, cx))
                        .child(self.chat_with_background(id, chat, cx)),
                )
            })
            .child(
                div()
                    .id(("review-frame", id as usize))
                    .debug_selector(|| "review-frame".into())
                    .relative()
                    .h_full()
                    .flex_shrink_0()
                    .w(gpui::relative(ratio))
                    .overflow_hidden()
                    .when(moving, |d| d.opacity(0.4))
                    .when(!chat_hidden, |d| {
                        d.border_l_1().border_color(crate::ui::stroke())
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            if !this.review_focused {
                                this.review_focused = true;
                                cx.notify();
                            }
                        }),
                    )
                    // Ride the moving leading edge at a fixed layout width.
                    // Pinning to the outer right edge would only uncover the
                    // contents, losing the slide the whole surface should have.
                    .map(|d| {
                        // The same progress drives both directions, so a
                        // reversal cannot flash from a faded exit to opaque.
                        let d = d.opacity(if moving { header * 0.4 } else { header });
                        let review = review.cached(StyleRefinement::default().size_full());
                        if sliding_now && !chat_hidden {
                            d.child(
                                div()
                                    .id("review-content")
                                    .debug_selector(|| "review-content".into())
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .h_full()
                                    .w(px(full_width))
                                    .child(review),
                            )
                        } else {
                            d.child(div().id("review-content").size_full().child(review))
                        }
                    }),
            )
            .when(!chat_hidden && !sliding_now, |d| {
                d.child(
                    div()
                        .id(("review-sash", id as usize))
                        .group("resize-handle")
                        .role(Role::Splitter)
                        .aria_label("Resize panes")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(gpui::relative(1. - ratio))
                        .ml(px(-5.5))
                        .w(px(12.))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .child(resize_border(true, dragging))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                this.focus_pane(id, window, cx);
                                this.review_drag = true;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
            })
            .into_any_element()
    }
    /// The review panes beside the sessions on screen are visible, and their
    /// bodies wait while they slide in: cold file reads and diff
    /// construction cannot compete with the opening frames. A pane that left
    /// the screen hides its editors: a native video view would otherwise
    /// stay over the next session, and hidden files would keep polling the
    /// disk. Render only places the panes.
    pub(super) fn sync_reviews(&mut self, cx: &mut Context<Self>) {
        let now = crate::motion::now(cx);
        let mut shown = HashSet::new();
        for id in self.session_surfaces(now, cx) {
            if !matches!(
                self.workspace.pane_kind(id),
                PaneKind::Session | PaneKind::Review
            ) {
                continue;
            }
            let sliding = self
                .review_slide
                .as_ref()
                .filter(|(sid, slide, _)| *sid == id && !slide.at(now).1)
                .map(|(_, slide, review)| (review.clone(), slide.opening()));
            let Some((review, deferred)) =
                sliding.or_else(|| Some((self.review_for(id, cx)?, false)))
            else {
                continue;
            };
            shown.insert(id);
            review.update(cx, |r, cx| {
                r.set_visible(true, cx);
                r.set_deferred(deferred, cx);
            });
        }
        for (id, review) in &self.reviews {
            if !shown.contains(id) && review.read(cx).visible() {
                review.update(cx, |review, cx| review.set_visible(false, cx));
            }
        }
        self.shown_reviews = shown;
    }
    /// Marks review panes absent from the current session surfaces invisible
    /// before switching `self.git`'s project, so off-screen panes do not spawn
    /// foreign checkouts or reload diffs on `GitChanged`.
    pub(super) fn hide_offscreen_reviews(&mut self, cx: &mut Context<Self>) {
        if self.reviews.is_empty() {
            return;
        }
        let shown: HashSet<i64> = self
            .session_surfaces(crate::motion::now(cx), cx)
            .into_iter()
            .collect();
        for (id, review) in &self.reviews {
            if !shown.contains(id) && review.read(cx).visible() {
                review.update(cx, |review, cx| review.set_visible(false, cx));
            }
        }
        self.shown_reviews.retain(|id| shown.contains(id));
    }
    /// The panes [`Self::workspace_body`] draws: none while a page or a Mono
    /// covers the workspace.
    pub(super) fn session_surfaces(&self, now: std::time::Instant, cx: &App) -> Vec<i64> {
        if self.workspace_covered(cx) {
            return Vec::new();
        }
        let Some(id) = self.workspace.active else {
            return Vec::new();
        };
        let tab = self.workspace.tab_of(id).unwrap_or(id);
        let motion = self.panes.motion.as_ref().filter(|m| m.tab == tab);
        let layout = self.workspace.layout(tab);
        if !layout.is_split() && motion.is_none() {
            return vec![id];
        }
        let mut ids: Vec<i64> = layout.leaves().iter().map(|leaf| leaf.id).collect();
        if let Some(motion) = motion.filter(|m| !m.slide.at(now).1) {
            ids.extend(motion.leaving.iter().map(|(leaf, ..)| leaf.id));
        }
        ids
    }
    pub(super) fn drag_review(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !self.review_drag {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.review_drag = false;
            if let Some(review) = self.active_review(cx) {
                review.update(cx, |r, cx| r.commit_state(cx));
            }
            return;
        }
        let bounds = self
            .workspace
            .active
            .and_then(|id| self.panes.split_bounds.get(&id))
            .and_then(AnchorSlot::get);
        let (Some(bounds), Some(review)) = (bounds, self.active_review(cx)) else {
            return;
        };
        let width = bounds.size.width.as_f32().max(1.);
        let ratio = (1. - (event.position.x - bounds.left()).as_f32() / width).clamp(0.15, 0.85);
        review.update(cx, |r, cx| r.set_ratio(ratio, cx));
        cx.notify();
    }
    /// A click anywhere in a pane focuses it.
    pub(super) fn focus_pane(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        match self.workspace.pane_kind(id) {
            PaneKind::Mono if self.workspace.active == Some(id) => return,
            PaneKind::Session => {}
            PaneKind::Review | PaneKind::Mono | PaneKind::Terminal => {
                self.open_side_pane(id, window, cx);
                return;
            }
        }
        if self.workspace.active == Some(id) {
            return;
        }
        self.remember_session_focus(window, cx);
        self.navigation_revision += 1;
        self.history.record(id);
        self.workspace.open(id);
        if let Some(view) = self.sessions.view(id).cloned() {
            self.workspace.project = view.read(cx).summary().cwd.clone();
            self.workspace
                .project_focus
                .insert(self.workspace.project.clone(), id);
            view.update(cx, |v, cx| v.load(cx));
            self.record_worktree_session(id, cx);
        }
        if !self.review_focused {
            self.focus_active(window, cx);
        }
        self.reconcile_navigation(cx);
        cx.notify();
    }
    /// Close one pane of a split tab; the tab's only pane closes the tab.
    pub(super) fn close_pane(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .workspace
            .tab_of(id)
            .is_some_and(|tab| self.workspace.is_split(tab))
        {
            self.close(id, window, cx);
            return;
        }
        self.confirm_close_terminal_panes(&[id], window, cx, move |this, window, cx| {
            this.finish_close_pane(id, window, cx);
        });
    }
    pub(super) fn finish_close_pane(
        &mut self,
        id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self.workspace.active;
        let before = self.active_leaves();
        if !self.workspace.close_pane(id) {
            self.close(id, window, cx);
            return;
        }
        self.prune_terminal_panes();
        self.history
            .prune(&self.workspace.open_sessions(), self.workspace.active);
        self.navigation_revision += 1;
        self.begin_pane_motion(before, cx);
        self.fit_sidebar(cx);
        // A Mono left alone becomes its tab again, and shows when focused.
        self.settle_mono_panes(window, cx);
        if self.mono_active(cx) {
            return;
        }
        if self.workspace.active != active {
            if let Some(active) = self.workspace.active {
                self.open(active, window, cx);
            }
        } else {
            self.reconcile_navigation(cx);
            cx.notify();
        }
    }
    /// A new session beside the focused pane, with the focused session's
    /// provider.
    pub(super) fn split_session(&mut self, dir: SplitDir, cx: &mut Context<Self>) {
        if self.app_view_open() || self.workspace.active.is_none() {
            return;
        }
        let kind = self
            .active_session()
            .and_then(|id| self.sessions.view(id))
            .and_then(|s| Kind::parse(&s.read(cx).summary().provider))
            .unwrap_or(Kind::Codex);
        let defaults = session_loading::NewSessionDefaults::read(
            self.explicit_choice(kind),
            &self.workspace.project,
            cx,
        );
        let navigation_revision = self.navigation_revision;
        let target = self.workspace.active;
        let store = self.store.clone();
        let cwd = self.workspace.project.clone();
        let worktree = target.and_then(|id| {
            let path = self.session_working_copy(id, cx);
            (monocode_core::files::path_key(path) != monocode_core::files::path_key(&cwd)).then(
                || crate::worktree_switcher::WorktreeFocus {
                    path: path.into(),
                    branch: self.worktree_focus.get(&cwd).and_then(|f| f.branch.clone()),
                },
            )
        });
        let worktree_cwd = worktree.as_ref().map(|f| f.path.clone());
        let work = cx
            .background_executor()
            .spawn(async move { defaults.create(&*locked(&store)?, &cwd, worktree_cwd) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((summary, settings)) => {
                    let id = summary.id;
                    this.add(summary, cx);
                    if let Some(view) = this.sessions.view(id).cloned() {
                        view.update(cx, |view, cx| view.seed_new_settings(settings, cx));
                    }
                    this.seed_worktree(id, worktree.as_ref(), cx);
                    this.order.retain(|s| *s != id);
                    this.order.insert(0, id);
                    if this.navigation_revision != navigation_revision
                        || this.workspace.active != target
                    {
                        this.invalidate_chrome(cx);
                        cx.notify();
                        return;
                    }
                    let before = this.active_leaves();
                    this.workspace.split(id, dir);
                    this.begin_pane_motion(before, cx);
                    this.fit_sidebar(cx);
                    this.activate_session(id, window, cx);
                }
                Err(error) => {
                    this.error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }
    pub(super) fn focus_neighbor(
        &mut self,
        dir: Edge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.workspace.neighbor(dir) {
            self.review_focused = false;
            self.open(id, window, cx);
        }
    }
    pub(super) fn active_leaves(&self) -> Vec<LayoutLeaf> {
        self.workspace
            .active_tab()
            .map(|tab| self.workspace.layout(tab).leaves())
            .unwrap_or_default()
    }
    /// Animate the active tab from `before` to its current tree. New panes
    /// enter from the outer edge they sit on, or open from their middle.
    pub(super) fn begin_pane_motion(&mut self, before: Vec<LayoutLeaf>, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.active_tab() else {
            return;
        };
        let after = self.workspace.layout(tab).leaves();
        if cx.reduce_motion() || (after.len() < 2 && before.len() < 2) || before.is_empty() {
            self.panes.motion = None;
            return;
        }
        let (width, height) = self.panes.bounds.get().map_or((800., 600.), |b| {
            (b.size.width.as_f32(), b.size.height.as_f32())
        });
        let mut from = HashMap::new();
        let mut entering = HashMap::new();
        let mut travel: f32 = 0.;
        for leaf in &after {
            let start = match before.iter().find(|b| b.id == leaf.id) {
                Some(old) => old.rect,
                None => {
                    let (edge, start) = enter_from(leaf);
                    entering.insert(leaf.id, edge);
                    start
                }
            };
            travel = travel.max(
                ((start.w - leaf.rect.w).abs() * width)
                    .max((start.h - leaf.rect.h).abs() * height)
                    .max((start.x - leaf.rect.x).abs() * width)
                    .max((start.y - leaf.rect.y).abs() * height),
            );
            from.insert(leaf.id, start);
        }
        // A closed pane slides back out the way a new one comes in. One that
        // moved to another tab is shown there instead.
        let open = self.workspace.open_sessions();
        let leaving: Vec<_> = before
            .iter()
            .filter(|old| {
                !after.iter().any(|leaf| leaf.id == old.id)
                    && !open.contains(&old.id)
                    && self.sessions.is_live(old.id)
            })
            .map(|old| {
                let (edge, to) = enter_from(old);
                travel = travel.max((old.rect.w * width).max(old.rect.h * height) * 0.5);
                (*old, edge, to)
            })
            .collect();
        if travel < 1. {
            self.panes.motion = None;
            return;
        }
        let header = match (before.len() > 1, after.len() > 1) {
            (false, true) => Some(true),
            (true, false) => Some(false),
            _ => None,
        };
        self.panes.motion = Some(PaneMotion {
            tab,
            from,
            entering,
            leaving,
            header,
            slide: PaneSlide::new(0., 1., travel),
        });
    }
    /// The pane under a point and the edge it would take, in the active tab.
    pub(super) fn pane_hit(&self, position: Point<Pixels>, cx: &App) -> Option<(PaneTarget, Edge)> {
        if self.app_view_open() {
            return None;
        }
        // The visible Mono hides the tab's panes and stands in for them.
        if self.mono_active(cx) {
            return self.mono_view_hit(position, cx);
        }
        let bounds = self.panes.bounds.get()?;
        if !bounds.contains(&position) {
            return None;
        }
        let tab = self.workspace.active_tab()?;
        let (w, h) = (bounds.size.width.as_f32(), bounds.size.height.as_f32());
        let (x, y) = (
            (position.x - bounds.left()).as_f32(),
            (position.y - bounds.top()).as_f32(),
        );
        self.workspace
            .layout(tab)
            .leaves()
            .into_iter()
            .find_map(|leaf| {
                let r = Rect {
                    x: leaf.rect.x * w,
                    y: leaf.rect.y * h,
                    w: leaf.rect.w * w,
                    h: leaf.rect.h * h,
                };
                (x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h).then(|| {
                    (
                        PaneTarget::Pane(leaf.id),
                        crate::pane_layout::edge_from_point(x, y, r),
                    )
                })
            })
    }
    pub(super) fn move_pane_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.pane_drag.as_ref() else {
            return;
        };
        if matches!(drag.source, DragSource::Tab(_)) {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.cancel_pane_drag(cx);
            return;
        }
        let source = drag.source;
        let start = drag.start;
        let delta = event.position - start;
        if !drag.active && delta.x.as_f32().hypot(delta.y.as_f32()) < 5. {
            return;
        }
        let insert = match source {
            DragSource::Pane(_) | DragSource::Review(_) | DragSource::DockTerminal(_) => {
                self.tab_insert_at(event.position, cx)
            }
            _ => None,
        };
        let over = if insert.is_some() {
            None
        } else {
            self.pane_hit(event.position, cx)
                .and_then(|(target, edge)| match target {
                    PaneTarget::MonoView => Some((target, edge)),
                    PaneTarget::Pane(id) => {
                        if Some(id) != source.session()
                            || matches!(source, DragSource::Review(id) if self.review_state(id, cx).is_some_and(|r| !r.chat_hidden))
                        {
                            Some((target, edge))
                        } else if matches!(source, DragSource::Pane(_)) {
                            self.session_review_hit(id, event.position, cx)
                                .map(|edge| (target, edge))
                        } else {
                            None
                        }
                    }
                })
        };
        let drag = self.pane_drag.as_mut().unwrap();
        if !drag.active {
            self.drop_targets = None;
            if matches!(source, DragSource::Session(_)) {
                self.skip_session_click = true;
            }
        }
        drag.active = true;
        drag.position = event.position;
        drag.over = over;
        if drag.insert != insert {
            drag.insert = insert;
            self.tabs_frame.update(cx, |_, cx| cx.notify());
        }
        let drop = if let DragSource::Session(id) = source {
            let targets = match self.drop_targets.take() {
                Some(targets) => targets,
                None => self.sidebar_drop_targets(id, cx),
            };
            let drop = self.sidebar_drop_at(event.position, &targets);
            self.drop_targets = Some(targets);
            drop
        } else {
            None
        };
        if self.sidebar_drop != drop {
            self.sidebar_drop = drop;
            self.repaint_sidebar(cx);
        }
        cx.notify();
    }
    pub(super) fn cancel_pane_drag(&mut self, cx: &mut Context<Self>) {
        self.drop_targets = None;
        if self.sidebar_drop.take().is_some() {
            self.repaint_sidebar(cx);
        }
        if let Some(drag) = self.pane_drag.take() {
            if drag.insert.is_some() {
                self.tabs_frame.update(cx, |_, cx| cx.notify());
            }
            cx.notify();
        }
    }
    pub(super) fn finish_pane_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.pane_drag.take() else {
            return;
        };
        self.drop_targets = None;
        self.tabs_frame.update(cx, |_, cx| cx.notify());
        cx.notify();
        if !drag.active {
            return;
        }
        if let (Some(id), Some(target)) = (drag.source.session(), self.sidebar_drop.take()) {
            self.apply_sidebar_drop(id, target, window, cx);
            return;
        }
        let mono = match drag.source {
            DragSource::Pane(pane) => self.workspace.mono_pane_tab(pane).cloned(),
            _ => None,
        };
        if let DragSource::DockTerminal(ix) = drag.source {
            self.drop_dock_terminal(ix, drag.over, drag.insert, window, cx);
            return;
        }
        let mut over = drag
            .over
            .and_then(|(target, edge)| self.resolve_mono_target(target, cx).map(|id| (id, edge)));
        let mut before = self.active_leaves();
        let Some(id) = drag.source.session() else {
            return;
        };
        if matches!(drag.source, DragSource::Pane(_))
            && (over.is_some() || drag.insert.is_some())
            && let Some(review) = self.separate_session_review(id, cx)
        {
            // The file keeps the old pane's place while the chat moves.
            for leaf in &mut before {
                if leaf.id == id {
                    leaf.id = review;
                }
            }
            if let Some((target, _)) = &mut over
                && *target == id
            {
                *target = review;
            }
        }
        match (drag.source, over, drag.insert) {
            (DragSource::Review(_), over, insert) if over.is_some() || insert.is_some() => {
                let Some(id) = self.independent_file_pane(id, cx) else {
                    return;
                };
                if let Some(to) = insert {
                    self.workspace.detach(id, self.workspace.tabs().len());
                    self.reorder_title_tab(&TitleTab::Session(id), to, cx);
                    self.panes.motion = None;
                } else if let Some((target, edge)) = over {
                    self.workspace.place(id, target, edge);
                    self.begin_pane_motion(before, cx);
                }
            }
            (DragSource::Pane(_), _, Some(to)) => {
                let tabs = self.strip_tabs(cx);
                let session_index = tabs
                    .get(to)
                    .and_then(TitleTab::session)
                    .and_then(|next| self.workspace.tabs().iter().position(|id| *id == next))
                    .unwrap_or(self.workspace.tabs().len());
                self.workspace.detach(id, session_index);
                self.reorder_title_tab(&TitleTab::Session(id), to, cx);
                self.panes.motion = None;
            }
            (DragSource::Tab(tab), Some((target, edge)), _) => {
                self.workspace.place_tab(tab, target, edge);
                self.begin_pane_motion(before, cx);
            }
            (DragSource::Pane(_) | DragSource::Session(_), Some((target, edge)), _) => {
                self.workspace.place(id, target, edge);
                self.begin_pane_motion(before, cx);
            }
            _ => return,
        }
        self.history
            .prune(&self.workspace.open_sessions(), self.workspace.active);
        self.fit_sidebar(cx);
        // A Mono pulled out of its split onto the strip is its tab again.
        self.settle_mono_panes(window, cx);
        if let (Some(mono), Some(to)) = (mono, drag.insert)
            && self.workspace.title_order().contains(&mono)
        {
            self.reorder_title_tab(&mono, to, cx);
        }
        if self.mono_active(cx) {
            self.reconcile_navigation(cx);
            return;
        }
        if let Some(active) = self.workspace.active {
            self.open(active, window, cx);
        }
    }
    pub(super) fn drag_sash(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(sash) = self.panes.sash.as_ref() else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.release_resizes(cx);
            return;
        }
        let Some(bounds) = self.panes.bounds.get() else {
            return;
        };
        let g = sash.group;
        let (at, origin, span) = if sash.dir == SplitDir::Right {
            let width = bounds.size.width.as_f32();
            (
                event.position.x.as_f32(),
                bounds.left().as_f32() + g.x * width,
                g.w * width,
            )
        } else {
            let height = bounds.size.height.as_f32();
            (
                event.position.y.as_f32(),
                bounds.top().as_f32() + g.y * height,
                g.h * height,
            )
        };
        let target = ResizeTarget::Sash {
            tab: sash.tab,
            path: sash.path.clone(),
            index: sash.index,
        };
        self.drag_resize(target, (at - origin) / span.max(1.), cx);
    }
    /// The dragged session's title, following the pointer.
    pub(super) fn drag_ghost(&self, cx: &App) -> Option<AnyElement> {
        let drag = self.pane_drag.as_ref().filter(|d| d.active)?;
        if let Some(title) = self.dragged_terminal_title(drag.source, cx) {
            return Some(terminal_drag_ghost(drag.position, title));
        }
        let id = drag.source.session()?;
        let review = (matches!(drag.source, DragSource::Review(_))
            || self.workspace.is_review_pane(id))
        .then(|| self.review_state(id, cx))
        .flatten()
        .and_then(|r| r.tabs.get(r.active));
        let owner = self.workspace.session_for_pane(id);
        let session = self.session_metadata(owner, cx)?;
        let title = if let Some(tab) = review {
            tab.label()
        } else if self.workspace.is_review_pane(id) {
            self.tab_copy(id, cx).headline
        } else {
            session.display_title()
        };
        Some(
            div()
                .absolute()
                .left(drag.position.x + px(14.))
                .top(drag.position.y + px(10.))
                .max_w(px(240.))
                .h(px(28.))
                .px_2()
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded_md()
                .border_1()
                .border_color(content(0.1))
                .bg(pane_fill())
                .shadow_md()
                .text_size(px(12.))
                .text_color(content(1.))
                .child(if let Some(tab) = review {
                    if matches!(tab, crate::review::ReviewTab::File { .. }) {
                        crate::file_icons::file_type_icon(&tab.label(), false, false, 14.)
                    } else {
                        icon("git-compare", 14.).into_any_element()
                    }
                } else {
                    provider_icon(&session.summary.provider, 14.).into_any_element()
                })
                .child(div().min_w_0().truncate().child(title))
                .into_any_element(),
        )
    }
    /// The card's workspace: the active tab's pane tree, or its one session.
    pub(super) fn workspace_body(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(view) = self.app_view_body() {
            return view;
        }
        let Some(id) = self.workspace.active else {
            return div().size_full().into_any_element();
        };
        let tab = self.workspace.tab_of(id).unwrap_or(id);
        let layout = self.workspace.layout(tab);
        if layout.is_split() || self.panes.motion.as_ref().is_some_and(|m| m.tab == tab) {
            let leaves = layout.leaves();
            drop(layout);
            return self.pane_tree(tab, leaves, window, cx);
        }
        drop(layout);
        let hint = self.drop_hint(PaneTarget::Pane(id), cx);
        div()
            .size_full()
            .relative()
            .child(self.panes.bounds.layout_probe())
            .child(self.session_surface(id, None, window, cx))
            .children(hint)
            .into_any_element()
    }
}

#[cfg(test)]
mod focus_tests {
    use crate::pane_layout::Edge;
    use crate::shell::tests::same_project_window;
    use gpui::{TestAppContext, VisualTestContext, point, px};

    #[gpui::test]
    fn clicking_inactive_split_pane_body_or_header_focuses_its_composer(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, a, b) = same_project_window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.workspace.place(b, a, Edge::Right);
                shell.open(a, w, cx);
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        // Click the inactive split pane's header.
        let header_b = visual
            .debug_bounds(Box::leak(format!("split-header-{b}").into_boxed_str()))
            .expect("split header for pane b");
        visual.simulate_click(header_b.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert_eq!(shell.workspace.active, Some(b));
                assert!(
                    shell.sessions[&b]
                        .read(cx)
                        .composer_focus(cx)
                        .is_focused(w),
                    "clicking an inactive split header must keep focus in its composer"
                );
            })
            .unwrap();

        // Click the inactive split pane's body below the header (above composer).
        let header_a = visual
            .debug_bounds(Box::leak(format!("split-header-{a}").into_boxed_str()))
            .expect("split header for pane a");
        let body_a = point(header_a.center().x, header_a.bottom() + px(40.));
        visual.simulate_click(body_a, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert_eq!(shell.workspace.active, Some(a));
                assert!(
                    shell.sessions[&a]
                        .read(cx)
                        .composer_focus(cx)
                        .is_focused(w),
                    "clicking an inactive split pane body must not lose composer focus to root"
                );
            })
            .unwrap();
    }
}
