//! The title bar's tab strip: tabs for sessions, app views, search and
//! Monos, the pinned deck at its left edge, and dragging tabs along it or
//! down onto a pane.
mod pinned;
pub(super) use pinned::{PinDeck, PinFan};
mod title_tabs;

use super::{
    MenuTarget, Shell,
    panes::{DragSource, PANE_DROP_PULL, PaneDrag},
    terminals::Placement,
};
use crate::motion::tab_strip::TabMotion;
use crate::theme::*;
use crate::{
    motion::reorder::{Reorder, Shifts},
    popover::Anchor,
    tab_tile::{Face, NARROW_TAB, TAB_TILE, TAB_TILE_GAP, provider_glyph, title_tab_plate},
    ui::{AnchorSlot, client_controls_width, icon, provider_icon, titlebar_drag_area},
    workspace::{PaneKind, TitleTab},
};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Role,
    ScrollHandle, SharedString, StyleRefinement, Window, div, px,
};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

// The tab strip's padding; the trailing side also has the 2px gap before the
// strip's drag area.
pub(super) const STRIP_LEAD: f32 = 6.;
pub(super) const STRIP_TRAIL: f32 = 6.;
pub(super) const STRIP_PAD: f32 = STRIP_LEAD + STRIP_TRAIL;
/// The selected title tab shrinks with the others only down to this.
pub(super) const SELECTED_TAB_MIN_WIDTH: f32 = 112.;
/// Narrower tabs drop their close button.
pub(super) const TAB_CLOSE_MIN_WIDTH: f32 = 72.;
/// The new-tab button and its leading margin.
pub(super) const STRIP_NEW_TAB: f32 = TAB_PLATE_HEIGHT + 2.;

/// A dragged tab draws after the strip, above the neighbours it passes.
fn lift_while_dragged(tab: impl IntoElement, dragged: bool) -> AnyElement {
    if dragged {
        gpui::deferred(tab).with_priority(1).into_any_element()
    } else {
        tab.into_any_element()
    }
}

/// The tab strip's own state; the strip's tabs come from the workspace.
pub(super) struct Tabs {
    hover: Option<i64>,
    /// The pinned deck at the strip's left edge: how far it has fanned out,
    /// and the card under the pointer.
    pin_fan: PinFan,
    pin_deck: PinDeck,
    pin_card_hover: Option<TitleTab>,
    /// Opening and closing title tabs, with each tab's last label.
    motion: TabMotion<TitleTab, ()>,
    /// The selected tab before the last switch, the one now selected and
    /// when it changed, so one eases down as the other widens.
    selection: (Option<TitleTab>, Option<TitleTab>, Instant),
    drag: Option<TabDrag>,
    /// Tabs sliding between slots: neighbours making room for a drag and,
    /// after a drop, every tab gliding from where it was drawn into place.
    shifts: Shifts<TitleTab>,
    pane_ticks: HashMap<i64, PaneTick>,
    skip_click: bool,
    scroll: ScrollHandle,
    new_tab_anchor: AnchorSlot,
}

impl Tabs {
    pub(super) fn new() -> Self {
        Self {
            hover: None,
            pin_fan: PinFan::default(),
            pin_deck: PinDeck::default(),
            pin_card_hover: None,
            motion: TabMotion::default(),
            selection: (None, None, Instant::now()),
            drag: None,
            shifts: Shifts::default(),
            pane_ticks: HashMap::new(),
            skip_click: false,
            scroll: ScrollHandle::new(),
            new_tab_anchor: AnchorSlot::default(),
        }
    }
    /// Another drag (a pane, a session, the dock) takes the pointer.
    pub(super) fn cancel_drag(&mut self) {
        self.drag = None;
    }
    /// A press that started a drag must not also click the tab.
    pub(super) fn take_skip_click(&mut self) -> bool {
        std::mem::take(&mut self.skip_click)
    }
    pub(super) fn forget_pane(&mut self, pane: i64) {
        self.pane_ticks.remove(&pane);
    }
    pub(super) fn reveal(&self, ix: usize) {
        self.scroll.scroll_to_item(ix);
    }
    #[cfg(test)]
    pub(super) fn scroll(&self) -> &ScrollHandle {
        &self.scroll
    }
    #[cfg(test)]
    pub(super) fn dragging(&self) -> bool {
        self.drag.is_some()
    }
    #[cfg(test)]
    pub(super) fn drag(&self) -> Option<&TabDrag> {
        self.drag.as_ref()
    }
    #[cfg(test)]
    pub(super) fn shift(&self, tab: &TitleTab) -> Option<&crate::motion::Tween> {
        self.shifts.get(tab)
    }
    #[cfg(test)]
    pub(super) fn motion_mut(&mut self) -> &mut TabMotion<TitleTab, ()> {
        &mut self.motion
    }
    #[cfg(test)]
    pub(super) fn selection(&self) -> &(Option<TitleTab>, Option<TitleTab>, Instant) {
        &self.selection
    }
}

pub(super) struct TabDrag {
    pub(super) reorder: Reorder<TitleTab>,
    /// Pulled far enough below the strip to drop on a pane.
    pub(super) armed: bool,
}

pub(super) struct TabCopy {
    pub(super) headline: String,
    /// Every pane in layout order; the tab shows one line at a time.
    pub(super) panes: Vec<TabPane>,
    /// The pane in `panes` that has focus.
    pub(super) focus: usize,
}
/// One line of a tab's headline: a chat, or the file beside it.
pub(super) struct TabPane {
    /// The pane's leaf, and whether this is its file side.
    pub(super) key: (i64, bool),
    pub(super) title: String,
    mark: PaneMark,
}
pub(super) enum PaneMark {
    /// The provider, with the session id when its mark is lit.
    Session(String, Option<i64>),
    /// A file's name, or `None` for changes and commits.
    File(Option<String>),
    /// A Mono's mascot and colour.
    Mono(String, u32),
    /// A terminal pulled out of its dock.
    Terminal,
}
/// A split tab's headline rolling to the newly focused pane: the next pane
/// rises from below, the previous one drops from above.
pub(super) struct PaneTick {
    shown: (i64, bool),
    from: Option<(i64, bool)>,
    /// 1 when the new line rises, -1 when it drops.
    dir: f32,
    start: std::time::Instant,
}
pub(super) const PANE_TICK_DURATION: f32 = 0.24;
/// The tab tiles' deck shuffle on the same focus change.
pub(super) const TILE_SHUFFLE_DURATION: f32 = 0.34;

impl Shell {
    /// App.tsx's toTitleTab with TitleBar's tabCopy: a split tab, or a chat
    /// with a file beside it, heads with the focused pane and names the rest
    /// on a second line.
    pub(super) fn tab_copy(&self, tab: i64, cx: &App) -> TabCopy {
        let focus = self.workspace.tab_focus(tab);
        let review = |id: &i64| self.non_empty_review_state(*id, cx);
        let mut leaves = self.workspace.layout(tab).leaf_ids();
        // Focused first, as harnesses and files are ordered.
        if let Some(ix) = leaves.iter().position(|id| *id == focus) {
            let id = leaves.remove(ix);
            leaves.insert(0, id);
        }
        // A chat closed beside its file leaves only the file pane.
        let sessions: Vec<i64> = leaves
            .iter()
            .copied()
            .filter(|id| !review(id).is_some_and(|r| r.chat_hidden))
            .filter(|id| self.sessions.contains(*id))
            .collect();
        let mut files = Vec::new();
        for id in &leaves {
            if let Some(r) = review(id) {
                let mut labels = r.tabs.iter().map(|t| t.label());
                let active = r.tabs.get(r.active).map(|t| t.label());
                for label in active.into_iter().chain(&mut labels) {
                    if !files.contains(&label) {
                        files.push(label);
                    }
                }
            }
        }
        let file_panes = leaves.iter().filter(|id| review(id).is_some()).count();
        let mono_panes = leaves
            .iter()
            .filter(|id| {
                matches!(
                    self.workspace.pane_kind(**id),
                    PaneKind::Mono | PaneKind::Terminal
                )
            })
            .count();
        let multi_pane = sessions.len() + file_panes + mono_panes > 1;
        let session_focused = sessions.first() == Some(&focus);
        let file_focused =
            !session_focused || (self.tab_review_focused(tab, cx) && review(&focus).is_some());
        let title = |id: &i64| {
            let title = self
                .session_metadata(*id, cx)
                .map(|m| m.display_title())
                .unwrap_or_default();
            if title == "New session" {
                String::new()
            } else {
                title
            }
        };
        let conversation = sessions.first().map(title).unwrap_or_default();
        let file = files.first().cloned().unwrap_or_default();
        let untitled = "New session".to_owned();
        let mono = self.side_pane_title(focus, cx);
        let headline = if let Some(mono) = mono {
            mono
        } else if multi_pane && file_focused && !file.is_empty() {
            file
        } else {
            [conversation, file]
                .into_iter()
                .find(|t| !t.is_empty())
                .unwrap_or_else(|| untitled.clone())
        };
        // Layout order, a chat before the file beside it, so moving focus
        // right or down rolls the headline up.
        let mut panes = Vec::new();
        for id in self.workspace.iter_tab_leaf_ids(tab) {
            if let (Some(title), Some(mark)) =
                (self.side_pane_title(id, cx), self.side_pane_mark(id, cx))
            {
                panes.push(TabPane {
                    key: (id, false),
                    title,
                    mark,
                });
            }
            if let Some(session) = sessions
                .contains(&id)
                .then(|| self.session_metadata(id, cx))
                .flatten()
            {
                let lit = session.responding()
                    || session.needs_approval()
                    || self.sessions.is_unseen_finished(id);
                let title = title(&id);
                panes.push(TabPane {
                    key: (id, false),
                    title: if title.is_empty() {
                        untitled.clone()
                    } else {
                        title
                    },
                    mark: PaneMark::Session(session.summary.provider.clone(), lit.then_some(id)),
                });
            }
            if let Some(r) = review(&id)
                && let Some(t) = r.tabs.get(r.active)
            {
                panes.push(TabPane {
                    key: (id, true),
                    title: t.label(),
                    mark: PaneMark::File(
                        matches!(t, crate::review::ReviewTab::File { .. }).then(|| t.label()),
                    ),
                });
            }
        }
        let focused = (focus, file_focused && review(&focus).is_some());
        let focus = panes.iter().position(|p| p.key == focused).unwrap_or(0);
        TabCopy {
            headline,
            panes,
            focus,
        }
    }
    /// A pane's mark: its provider, spinning while it works and checked when
    /// it finished unseen, or the file's icon.
    fn pane_mark(&self, mark: &PaneMark, active: bool) -> AnyElement {
        let ink = content(if active { 1. } else { 0.5 });
        let mark = match mark {
            PaneMark::Session(provider, lit) => {
                match lit.and_then(|id| self.sessions.tab_mark(id)) {
                    Some(mark) => mark
                        .clone()
                        .cached(StyleRefinement::default().size(px(14.)))
                        .into_any_element(),
                    None => provider_icon(provider, 14.)
                        .opacity(if active { 1. } else { 0.55 })
                        .into_any_element(),
                }
            }
            PaneMark::File(Some(name)) => {
                crate::file_icons::file_type_icon(name, false, false, 14.)
            }
            PaneMark::File(None) => icon("git-compare", 14.).text_color(ink).into_any_element(),
            PaneMark::Terminal => icon("terminal", 14.).text_color(ink).into_any_element(),
            PaneMark::Mono(mascot, color) => div()
                .opacity(if active { 1. } else { 0.55 })
                .child(crate::monos::avatar::avatar(
                    mascot, *color, "idle", 14., true,
                ))
                .into_any_element(),
        };
        div()
            .size(px(14.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(mark)
            .into_any_element()
    }
    /// The focused pane's mark and title on one line; while focus moves,
    /// the line leaving rolls out as the new one rolls in behind it.
    fn pane_headline(
        &self,
        copy: &TabCopy,
        (leaving, dir, progress): (Option<usize>, f32, f32),
        active: bool,
        hovered: bool,
    ) -> AnyElement {
        const LINE: f32 = 20.;
        let line = |pane: &TabPane, top: f32, opacity: f32| {
            div()
                .absolute()
                .left_0()
                .top(px(top))
                .w_full()
                .h(px(LINE))
                .opacity(opacity)
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(crate::tab_label::tab_label(pane.title.clone())),
                )
        };
        div()
            .flex_1()
            .min_w_0()
            .h(px(LINE))
            .relative()
            .overflow_hidden()
            .text_size(px(TITLE_TAB_TEXT_SIZE))
            .text_color(content(if active || hovered { 1. } else { 0.5 }))
            .group_hover("title-tab", |s| s.text_color(content(1.)))
            .when_some(copy.panes.get(copy.focus), |d, pane| {
                d.child(line(pane, dir * (1. - progress) * LINE, progress.max(0.2)))
            })
            .when_some(leaving.and_then(|ix| copy.panes.get(ix)), |d, pane| {
                d.child(line(pane, -dir * progress * LINE, 1. - progress))
            })
            .into_any_element()
    }
    /// Where tab `tab`'s headline is in its roll to the focused pane: the
    /// pane leaving, its direction, and the eased progress.
    /// Also the tiles' shuffle, linear: it runs longer than the title's
    /// roll so the card being put back can be seen lifting over the stack.
    fn pane_tick(
        &mut self,
        tab: i64,
        copy: &TabCopy,
        animate: bool,
        now: std::time::Instant,
    ) -> ((Option<usize>, f32, f32), f32) {
        let Some(shown) = copy.panes.get(copy.focus).map(|p| p.key) else {
            self.tabs.pane_ticks.remove(&tab);
            return ((None, 0., 1.), 1.);
        };
        let position = |key: (i64, bool)| copy.panes.iter().position(|p| p.key == key);
        let tick = self.tabs.pane_ticks.entry(tab).or_insert(PaneTick {
            shown,
            from: None,
            dir: 0.,
            start: now,
        });
        if tick.shown != shown {
            let from = position(tick.shown).filter(|_| animate);
            tick.dir = if from.is_some_and(|ix| ix > copy.focus) {
                -1.
            } else {
                1.
            };
            tick.from = from.map(|_| tick.shown);
            tick.shown = shown;
            tick.start = now;
        }
        if !animate {
            tick.from = None;
        }
        let elapsed = now.saturating_duration_since(tick.start).as_secs_f32();
        let t = (elapsed / PANE_TICK_DURATION).min(1.);
        let shuffle = elapsed / TILE_SHUFFLE_DURATION;
        let from = tick.from.and_then(position).filter(|_| shuffle < 1.);
        if from.is_none() {
            tick.from = None;
            return ((None, 0., 1.), 1.);
        }
        ((from, tick.dir, crate::motion::ease_out(t)), shuffle)
    }
    /// The focused pane's mark on a frosted tile, with the tab's other panes
    /// tucked behind it.
    /// `leaving` is the pane that had focus while `shuffle` (linear) runs
    /// the deck shuffle that deals the focused pane's tile to the front.
    fn pane_tile_stack(&self, copy: &TabCopy, leaving: Option<usize>, shuffle: f32) -> AnyElement {
        // The focused pane in front, the rest behind in layout order.
        // A tab with no panes yet (still loading, or closing) has no focus
        // to put in front, so an index past the end is skipped, never used.
        let depths = |focus: usize| {
            let count = copy.panes.len();
            let mut depth = vec![0; count];
            for (d, ix) in std::iter::once(focus)
                .filter(|ix| *ix < count)
                .chain((0..count).filter(|ix| *ix != focus))
                .enumerate()
            {
                depth[ix] = d;
            }
            depth
        };
        let to = depths(copy.focus);
        let from = leaving.map(depths).unwrap_or_else(|| to.clone());
        let tiles = copy
            .panes
            .iter()
            .enumerate()
            .map(|(ix, pane)| {
                // Only the front tile borrows a lit session's live mark: the
                // view can draw in one place at a time.
                let (face, mark) = self.pane_tile(&pane.mark, to[ix] == 0);
                crate::tab_tile::StackTile {
                    face,
                    mark,
                    from: from[ix],
                    to: to[ix],
                }
            })
            .collect();
        crate::tab_tile::tile_stack(
            &TAB_TILE,
            tiles,
            if leaving.is_some() { shuffle } else { 1. },
        )
        .debug_selector(|| "title-tab-tile-stack".into())
        .into_any_element()
    }
    /// A pane's tile: a session on its provider's colour with a white mark,
    /// or, while it works or waits to be seen, its live mark on a neutral
    /// tile; files and Monos neutral.
    fn pane_tile(&self, mark: &PaneMark, live: bool) -> (Face, AnyElement) {
        match mark {
            PaneMark::Session(provider, lit) => {
                match lit
                    .filter(|_| live)
                    .and_then(|id| self.sessions.tab_mark(id))
                {
                    Some(view) => (
                        Face::Neutral,
                        view.clone()
                            .cached(StyleRefinement::default().size(px(14.)))
                            .into_any_element(),
                    ),
                    None => (Face::provider(provider), provider_glyph(provider, 14.)),
                }
            }
            PaneMark::File(Some(name)) => (
                Face::Neutral,
                crate::file_icons::file_type_glyph(name, 14., crate::tab_tile::tile_ink()),
            ),
            PaneMark::File(None) => (
                Face::Neutral,
                icon("git-compare", 14.)
                    .text_color(crate::tab_tile::tile_ink())
                    .into_any_element(),
            ),
            PaneMark::Terminal => (
                Face::Neutral,
                icon("terminal", 14.)
                    .text_color(crate::tab_tile::tile_ink())
                    .into_any_element(),
            ),
            // A Mono keeps its mascot's own colours.
            mark => (Face::Neutral, self.pane_mark(mark, true)),
        }
    }
    pub(super) fn tab_can_close(&self, id: i64, cx: &App) -> bool {
        let Some(tab) = self.workspace.tab_of(id) else {
            return false;
        };
        // Beside the pins, the strip's last tab counts as the only one.
        let tabs = if self.tab_pinned(&TitleTab::Session(tab)) {
            self.visible_tabs(cx)
        } else {
            self.strip_tabs(cx)
        };
        self.tab_closes_beside(id, tabs.len(), cx)
    }
    /// [`Self::tab_can_close`] for a tab drawn with `tabs` tabs in its part
    /// of the strip, the pins or the rest.
    fn tab_closes_beside(&self, id: i64, tabs: usize, cx: &App) -> bool {
        let Some(tab) = self.workspace.tab_of(id) else {
            return false;
        };
        tabs > 1
            || self.workspace.is_split(tab)
            || self.workspace.iter_tab_leaf_ids(tab).any(|id| {
                if self.sessions.contains(id) {
                    !self.is_blank_session(id, cx)
                } else {
                    self.review_state(id, cx)
                        .is_some_and(|r| !r.tabs.is_empty())
                }
            })
    }
    pub(super) fn start_tab_drag(
        &mut self,
        id: TitleTab,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        self.tabs.skip_click = false;
        self.close_menu(cx);
        let tabs = self.strip_tabs(cx);
        let Some(from) = tabs.iter().position(|tab| *tab == id) else {
            return;
        };
        if tabs.len() < 2 {
            return;
        }
        let bounds: Vec<_> = (0..tabs.len())
            .filter_map(|ix| self.tabs.scroll.bounds_for_item(ix))
            .collect();
        let Some(reorder) = Reorder::start(tabs, bounds, from, event.position.x) else {
            return;
        };
        self.tabs.drag = Some(TabDrag {
            reorder,
            armed: false,
        });
        self.tabs_frame.update(cx, |_, cx| cx.notify());
    }
    pub(super) fn move_tab_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.tabs.drag.is_none() {
            return;
        }
        // A press whose release never reached the shell (the title bar can
        // swallow it) must not wake up on the next drag elsewhere. A strip
        // that gained or lost a tab since the press no longer matches the
        // slots the drag measured.
        if event.pressed_button != Some(MouseButton::Left)
            || !self
                .tabs
                .drag
                .as_ref()
                .is_some_and(|drag| drag.reorder.matches(&self.strip_tabs(cx)))
        {
            self.tabs.drag = None;
            self.cancel_pane_drag(cx);
            self.tabs_frame.update(cx, |_, cx| cx.notify());
            return;
        }
        let drag = self.tabs.drag.as_mut().expect("checked above");
        let pulled = event.position.y.as_f32() - TITLE_BAR_HEIGHT;
        if drag.reorder.moved(event.position.x, pulled >= 4.).is_none() {
            return;
        }
        self.tabs.skip_click = true;
        // Once armed it stays armed until the pointer is back over the tabs.
        if pulled <= 0. {
            drag.armed = false;
        } else if pulled >= PANE_DROP_PULL {
            drag.armed = true;
        }
        if drag.armed {
            // Pulled out of the strip: the tab settles back into its slot
            // and the strip holds still while the drag targets a pane.
            drag.reorder.rest();
        }
        let (id, armed) = (drag.reorder.key().clone(), drag.armed);
        // The active tab has no other pane to land on, but its title still
        // follows the pointer.
        let own = self.active_title_tab(cx).as_ref() == Some(&id);
        let source = match &id {
            TitleTab::Session(tab) => Some(DragSource::Tab(*tab)),
            TitleTab::Mono { .. } => Some(DragSource::MonoTab),
            TitleTab::Search | TitleTab::App(_) => None,
        };
        let was = self.pane_drag.is_some();
        self.pane_drag = source.filter(|_| armed).map(|source| PaneDrag {
            source,
            start: event.position,
            position: event.position,
            active: true,
            over: if own {
                None
            } else {
                self.pane_hit(event.position, cx)
            },
            insert: None,
        });
        if armed || was {
            cx.notify();
        }
        self.tabs_frame.update(cx, |_, cx| cx.notify());
    }
    pub(super) fn finish_tab_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(drag) = self.tabs.drag.take() {
            let id = drag.reorder.key().clone();
            let onto_pane = self.pane_drag.as_ref().is_some_and(|d| {
                d.over.is_some()
                    && match d.source {
                        DragSource::Tab(tab) => id.session() == Some(tab),
                        DragSource::MonoTab => matches!(id, TitleTab::Mono { .. }),
                        _ => false,
                    }
            });
            if onto_pane {
                self.tabs.skip_click = true;
                if matches!(id, TitleTab::Mono { .. }) {
                    self.drop_mono_tab(id, window, cx);
                } else {
                    self.finish_pane_drag(window, cx);
                }
            } else if drag.reorder.active {
                self.cancel_pane_drag(cx);
                // The strip may have changed since the press; its slots then
                // mean nothing, and the tabs stay where they are.
                if drag.reorder.matches(&self.strip_tabs(cx)) {
                    self.reorder_title_tab(&id, drag.reorder.to, cx);
                    // Each tab glides from where it is drawn into its new slot.
                    let now = crate::motion::now(cx);
                    let settling =
                        drag.reorder
                            .settling(&self.tabs.shifts, &self.strip_tabs(cx), now);
                    self.tabs.shifts.settle(settling, cx.reduce_motion(), now);
                } else {
                    self.tabs.shifts.clear();
                }
                self.tabs.skip_click = true;
                self.reconcile_navigation(cx);
            }
            self.tabs_frame.update(cx, |_, cx| cx.notify());
        }
    }
    fn tab_shift(&self, ix: usize) -> Pixels {
        self.tabs
            .drag
            .as_ref()
            .map_or(px(0.), |d| d.reorder.shift(ix))
    }
    /// The tab strip's width: between the navigation and TitleBar.tsx's right
    /// panel toggle, `pl-1.5 pr-3` clear of the edge.
    pub(super) fn tabs_width(&self, window: &Window, cx: &App) -> f32 {
        let trailing = if self.layout_mode().squared() {
            self.right_drawn + self.strip_trail(cx)
        } else {
            self.toggle_room(cx)
        };
        // The classic strip starts beside the sidebar, after whatever the
        // navigation leaves uncovered.
        let lead = if self.layout_mode().squared() && !self.classic_titlebar_spans_window(cx) {
            self.left_sidebar_width(cx) + self.strip_lead(cx)
        } else {
            self.navigation_width()
        };
        (window.viewport_size().width.as_f32()
            - lead
            - trailing
            - (client_controls_width(window) - self.window_controls))
            .max(0.)
    }
    pub(super) fn tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let strip_width = self.tabs_width(window, cx);
        let tabs = self.strip_tabs(cx);
        let count = tabs.len();
        let visible = self.visible_tabs(cx).len();
        let insert = self.pane_drag.as_ref().and_then(|d| d.insert);
        let reduced = cx.reduce_motion();
        let pane_motion = !reduced && !self.tabs.drag.as_ref().is_some_and(|d| d.reorder.active);
        let animate = self.workspace.preferences.tab_animations && pane_motion;
        let (slots, opening) = self.tabs.motion.sync(
            tabs.iter().map(|tab| (tab.clone(), ())).collect(),
            animate,
            crate::motion::now(cx),
        );
        // Pinned tabs leave the strip for the deck at its left edge; as it
        // fans out it takes more of the strip and the tabs give way.
        let closing: HashSet<TitleTab> = slots
            .iter()
            .filter_map(|s| match s {
                crate::motion::tab_strip::Slot::Closing { key, .. } => Some(key.clone()),
                crate::motion::tab_strip::Slot::Live { .. } => None,
            })
            .collect();
        let (dock, dock_width) = self
            .pinned_dock(&closing, window, cx)
            .map_or((None, 0.), |(dock, w)| (Some(dock), w));
        let viewport = (strip_width - dock_width).max(0.);
        // Every tab fits: they share the strip, however many there are. A tab
        // easing in or out holds its share of a slot, so the others give way
        // to it gradually, as flex-shrink does in TitleBar.tsx.
        let share: f32 = slots
            .iter()
            .map(|s| match s {
                crate::motion::tab_strip::Slot::Live { open, .. }
                | crate::motion::tab_strip::Slot::Closing { open, .. } => *open,
            })
            .sum();
        let avail = viewport - STRIP_PAD - STRIP_NEW_TAB - share * 2.;
        let width = if share <= 0. {
            TITLE_TAB_MAX_WIDTH
        } else {
            (avail / share).clamp(0., TITLE_TAB_MAX_WIDTH)
        };
        // The selected tab keeps a wider share; the others split the rest.
        let selected = self.active_title_tab(cx);
        let now = crate::motion::now(cx);
        let selection_changed = self.tabs.selection.1 != selected;
        if selection_changed {
            let previous = self.tabs.selection.1.take();
            self.tabs.selection = (previous.filter(|_| animate), selected.clone(), now);
        }
        let switch = crate::motion::tab_strip::progress(self.tabs.selection.2, now);
        if switch >= 1. {
            self.tabs.selection.0 = None;
        }
        let leaving = self.tabs.selection.0.clone();
        let switching = leaving.is_some();
        // How much of the selected tab's wider share each tab holds: the new
        // one eases in while the previous one eases out.
        let weight = |tab: &TitleTab| {
            if Some(tab) == selected.as_ref() {
                if switching { switch } else { 1. }
            } else if leaving.as_ref() == Some(tab) {
                1. - switch
            } else {
                0.
            }
        };
        let held: f32 = slots
            .iter()
            .map(|s| match s {
                crate::motion::tab_strip::Slot::Live { key, open } => weight(key) * open,
                crate::motion::tab_strip::Slot::Closing { .. } => 0.,
            })
            .sum();
        // The selected tab shrinks with the rest down to a floor, then holds
        // there while the others keep giving way.
        let (width, floor) = if width < SELECTED_TAB_MIN_WIDTH && held > 0. && share - held > 0. {
            let floor = SELECTED_TAB_MIN_WIDTH.min(avail.max(0.));
            (((avail - floor * held) / (share - held)).max(0.), floor)
        } else {
            (width, width)
        };
        // Fractional widths round differently from tab to tab and the error
        // adds up along the strip, so a full strip's new-tab button would
        // wander as tabs come and go. Every slot snaps to device pixels and
        // the button's margin takes what is left, keeping it still.
        let scale = window.scale_factor();
        let snap = |x: f32| (x * scale).floor() / scale;
        let crowded = width < TITLE_TAB_MAX_WIDTH;
        let base_width = |tab: &TitleTab| snap(width + (floor - width) * weight(tab));
        let slot_size = |tab: &TitleTab, open: f32| {
            (
                snap(base_width(tab) * open),
                snap(crate::motion::tab_strip::GAP * (1. - open)),
            )
        };
        let used: f32 = slots
            .iter()
            .map(|s| match s {
                crate::motion::tab_strip::Slot::Live { key, open }
                | crate::motion::tab_strip::Slot::Closing { key, open, .. } => {
                    if *open >= 1. {
                        base_width(key) + 2.
                    } else {
                        let (w, give) = slot_size(key, *open);
                        w + 2. - give
                    }
                }
            })
            .sum();
        // The settled tabs take back what snapping left over, a device pixel
        // each from the left, so the new-tab button keeps its usual 2px gap.
        let mut extra: HashMap<TitleTab, f32> = HashMap::new();
        let mut new_tab_lead = 2.;
        if crowded {
            let leftover = (viewport - STRIP_PAD - STRIP_NEW_TAB - used).max(0.);
            let settled: Vec<&TitleTab> = slots
                .iter()
                .filter_map(|s| match s {
                    crate::motion::tab_strip::Slot::Live { key, open } if *open >= 1. => Some(key),
                    _ => None,
                })
                .collect();
            let units = (leftover * scale).floor() as usize;
            if !settled.is_empty() {
                for i in 0..units {
                    *extra.entry(settled[i % settled.len()].clone()).or_default() += 1. / scale;
                }
                new_tab_lead += leftover - units as f32 / scale;
            } else {
                new_tab_lead += leftover;
            }
        }
        let tab_width = |tab: &TitleTab| base_width(tab) + extra.get(tab).copied().unwrap_or(0.);
        let dragged = self
            .tabs
            .drag
            .as_ref()
            .filter(|d| d.reorder.active && !d.armed)
            .map(|d| d.reorder.key().clone());
        let mut moving = false;
        let shifts: Vec<Pixels> = tabs
            .clone()
            .into_iter()
            .enumerate()
            .map(|(ix, id)| {
                let target = self.tab_shift(ix).as_f32();
                let (value, active) = self.tabs.shifts.ease(
                    id.clone(),
                    target,
                    dragged.as_ref() == Some(&id),
                    reduced,
                    now,
                );
                moving |= active;
                px(value)
            })
            .collect();
        // Keep inactive headlines on their last pane. Only an in-tab focus
        // change rolls the title; selecting a tab settles it in the same frame.
        self.tabs
            .pane_ticks
            .retain(|id, _| self.workspace.tabs().contains(id));
        let mut copies = HashMap::new();
        for id in tabs.iter().filter_map(|tab| tab.session()) {
            if self.sessions.contains(self.workspace.session_for_pane(id)) {
                let copy = self.tab_copy(id, cx);
                // Moving focus inside a tab rolls its title and shuffles its
                // tiles whatever the open/close Tab animations setting says;
                // only Reduce Motion or a drag holds them still.
                let tick = self.pane_tick(
                    id,
                    &copy,
                    pane_motion && !selection_changed && selected == Some(TitleTab::Session(id)),
                    now,
                );
                moving |= tick.0.0.is_some();
                copies.insert(id, (copy, tick));
            }
        }
        let mut session_elements: HashMap<i64, AnyElement> = tabs
            .iter()
            .enumerate()
            .filter_map(|(ix, tab)| {
                tab.session().and_then(|id| {
                    self.sessions
                        .contains(self.workspace.session_for_pane(id))
                        .then_some((ix, id))
                })
            })
            .filter_map(|(ix, id)| {
                let (copy, ((leaving, dir, progress), shuffle)) = copies.remove(&id)?;
                let active = self.workspace.active_tab() == Some(id)
                    && !self.app_view_open()
                    && !self.mono_active(cx)
                    && !self.search_page();
                // The press itself redraws the strip to arm tab dragging.
                // Keep its ink stable until that press is released, even if
                // hover hitboxes are being replaced during that redraw.
                let hovered = self.tabs.hover == Some(id)
                    || self.tabs.drag.as_ref().is_some_and(|drag| {
                        *drag.reorder.key() == TitleTab::Session(id) && !drag.reorder.active
                    });
                // A collapsed tab drops its close button, so a click anywhere
                // on it selects it; selected, it is wide enough to show it again.
                let beside = if self.tab_pinned(&TitleTab::Session(id)) {
                    visible
                } else {
                    count
                };
                let close = self.tab_closes_beside(id, beside, cx)
                    && (active || tab_width(&TitleTab::Session(id)) >= TAB_CLOSE_MIN_WIDTH);
                let dragging =
                    self.tabs.drag.as_ref().is_some_and(|d| {
                        *d.reorder.key() == TitleTab::Session(id) && d.reorder.active
                    });
                // Any chat in the tab with a saved draft dashes its plate, as
                // the sidebar card does.
                let draft = self
                    .workspace
                    .iter_tab_leaf_ids(id)
                    .filter_map(|pane| self.session_metadata(pane, cx))
                    .any(|meta| meta.has_saved_draft());
                let tab = div()
                    .id(("tab", id as usize))
                    .debug_selector(move || format!("title-tab-{id}"))
                    .group("title-tab")
                    .role(Role::Tab)
                    .aria_label(copy.headline.clone())
                    .aria_selected(active)
                    .cursor_pointer()
                    .w(px(tab_width(&TitleTab::Session(id))))
                    .flex_shrink_0()
                    .h(px(TITLE_BAR_HEIGHT))
                    .relative()
                    .left(shifts[ix])
                    .flex()
                    .items_center()
                    .child(
                        title_tab_plate(active, hovered)
                            .id(("tab-plate", id as usize))
                            .w_full()
                            .min_w_0()
                            // A narrow tab keeps its mark; the close button
                            // overlays it on hover instead of taking room.
                            .when(
                                close && tab_width(&TitleTab::Session(id)) >= TAB_CLOSE_MIN_WIDTH,
                                |d| d.pr_7(),
                            )
                            // Too narrow for the plate's padding: the mark sits centred.
                            .when(tab_width(&TitleTab::Session(id)) < NARROW_TAB, |d| {
                                d.px(px(
                                    ((tab_width(&TitleTab::Session(id)) - TAB_TILE.w) / 2.).max(0.)
                                ))
                            })
                            .gap(px(TAB_TILE_GAP))
                            .group_hover("title-tab", |s| s.bg(title_tab_fill(active, true)))
                            // Overlaid so the dashes take no room from the content.
                            .when(draft, |d| {
                                d.relative().child(
                                    div()
                                        .debug_selector(move || format!("title-tab-draft-{id}"))
                                        .absolute()
                                        .top_0()
                                        .left_0()
                                        .size_full()
                                        .rounded_md()
                                        .border_1()
                                        .border_dashed()
                                        .border_color(content(if active { 0.3 } else { 0.25 })),
                                )
                            })
                            .child(self.pane_tile_stack(&copy, leaving, shuffle))
                            .child(self.pane_headline(
                                &copy,
                                (leaving, dir, progress),
                                active,
                                hovered,
                            )),
                    )
                    .when(close, |d| {
                        d.child(
                            div()
                                .id(("close-tab", id as usize))
                                .debug_selector(move || format!("close-title-tab-{id}"))
                                .group("tab-close")
                                .role(Role::Button)
                                .aria_label(format!("Close tab {}", copy.headline))
                                .absolute()
                                .right_1()
                                .top(px(10.))
                                .size(px(20.))
                                .rounded_sm()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(content(0.1)))
                                .when(copy.panes.len() > 1, |d| {
                                    d.child(
                                        div()
                                            .debug_selector(move || {
                                                format!("title-tab-pane-count-{id}")
                                            })
                                            .text_size(px(11.))
                                            .line_height(px(20.))
                                            .text_color(content(0.4))
                                            .group_hover("title-tab", |s| s.opacity(0.))
                                            .child(copy.panes.len().to_string()),
                                    )
                                })
                                .child(
                                    div()
                                        .absolute()
                                        .top_1()
                                        .left_1()
                                        .size(px(12.))
                                        .opacity(0.)
                                        .group_hover("title-tab", |s| s.opacity(1.))
                                        .child(icon("close", 12.).group_hover("tab-close", |s| {
                                            s.text_color(content(1.))
                                        })),
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.close(id, window, cx);
                                })),
                        )
                    })
                    .map(|d| {
                        let bar = || {
                            div()
                                .absolute()
                                .top(px(9.))
                                .h(px(22.))
                                .w(px(2.))
                                .rounded_full()
                                .bg(accent_color())
                        };
                        d.when(insert == Some(ix), |d| d.child(bar().left(px(-2.))))
                            .when(insert == Some(count) && ix + 1 == count, |d| {
                                d.child(bar().right(px(-2.)))
                            })
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event, _, cx| {
                            this.start_tab_drag(TitleTab::Session(id), event, cx)
                        }),
                    )
                    .on_hover(cx.listener(move |this, hovered, _, cx| {
                        if *hovered {
                            this.tabs.hover = Some(id);
                        } else if this.tabs.hover == Some(id) {
                            this.tabs.hover = None;
                        }
                        this.tabs_frame.update(cx, |_, cx| cx.notify());
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.open_menu(
                                MenuTarget::Tab(id),
                                Anchor::Point(event.position),
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close(id, window, cx);
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if std::mem::take(&mut this.tabs.skip_click) {
                            return;
                        }
                        this.open_title_tab(&TitleTab::Session(id), window, cx);
                    }));
                Some((id, lift_while_dragged(tab, dragging)))
            })
            .collect();
        let elements: Vec<AnyElement> = tabs
            .iter()
            .enumerate()
            .filter_map(|(ix, tab)| match tab {
                TitleTab::Session(id) => session_elements.remove(id),
                TitleTab::App(view) => {
                    let element = self
                        .app_title_tab(*view, tab_width(tab), cx)
                        .left(shifts[ix]);
                    Some(lift_while_dragged(element, dragged.as_ref() == Some(tab)))
                }
                TitleTab::Search => {
                    let element = self.search_title_tab(tab_width(tab), cx).left(shifts[ix]);
                    Some(lift_while_dragged(element, dragged.as_ref() == Some(tab)))
                }
                TitleTab::Mono { id, .. } => {
                    let manager = self.monos.clone()?;
                    let w = tab_width(tab);
                    let element = manager.update(cx, |m, cx| m.title_tab(id, w, cx))?;
                    let drag_id = tab.clone();
                    let menu_id = id.clone();
                    let dragging = dragged.as_ref() == Some(tab);
                    let element = div()
                        .id(SharedString::from(format!("mono-tab-slot-{id}")))
                        .h(px(TITLE_BAR_HEIGHT))
                        .w(px(w))
                        .flex_shrink_0()
                        .relative()
                        .left(shifts[ix])
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event, _, cx| {
                                this.start_tab_drag(drag_id.clone(), event, cx);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                this.open_menu(
                                    MenuTarget::MonoTab(menu_id.clone()),
                                    Anchor::Point(event.position),
                                    window,
                                    cx,
                                );
                            }),
                        )
                        .child(element);
                    Some(lift_while_dragged(element, dragging))
                }
            })
            .collect();
        if moving || opening || switching {
            window.request_animation_frame();
        }
        let mut live: HashMap<TitleTab, AnyElement> = tabs.iter().cloned().zip(elements).collect();
        // TabWidthMotion: the slot's width eases while the tab keeps its own.
        let slot = |tab: &TitleTab, open: f32| {
            let (w, give) = slot_size(tab, open);
            div()
                .flex_shrink_0()
                .h(px(TITLE_BAR_HEIGHT))
                .w(px(w))
                .mr(px(-give))
                .overflow_hidden()
        };
        let elements: Vec<AnyElement> = slots
            .into_iter()
            .filter_map(|s| match s {
                crate::motion::tab_strip::Slot::Live { key, open } => {
                    let element = live.remove(&key)?;
                    Some(if open >= 1. {
                        element
                    } else {
                        slot(&key, open)
                            // In a full strip the tab opens out of the new-tab
                            // button: its right edge shows first, so it grows
                            // leftward instead of sliding under the button.
                            .when(crowded, |d| d.flex().justify_end())
                            .child(element)
                            .into_any_element()
                    })
                }
                crate::motion::tab_strip::Slot::Closing { key, open, .. } => {
                    let w = tab_width(&key);
                    // A closed conversation stays loaded, so its copy still reads.
                    let headline = key
                        .session()
                        .filter(|id| self.sessions.contains(self.workspace.session_for_pane(*id)))
                        .map(|id| {
                            let copy = self.tab_copy(id, cx);
                            [
                                self.pane_tile_stack(&copy, None, 1.),
                                self.pane_headline(&copy, (None, 0., 1.), false, false),
                            ]
                        })
                        .into_iter()
                        .flatten();
                    Some(
                        slot(&key, open)
                            .child(
                                div()
                                    .w(px(w))
                                    .h(px(TITLE_BAR_HEIGHT))
                                    .flex()
                                    .items_center()
                                    .child(
                                        title_tab_plate(false, false)
                                            .w_full()
                                            .min_w_0()
                                            .gap(px(TAB_TILE_GAP))
                                            .children(headline),
                                    ),
                            )
                            .into_any_element(),
                    )
                }
            })
            .collect();
        div()
            .id("title-tab-strip")
            .debug_selector(|| "title-tab-strip".into())
            .w(px(strip_width))
            .min_w_0()
            .h(px(TITLE_BAR_HEIGHT))
            .relative()
            .flex()
            .items_center()
            .overflow_hidden()
            .children(dock)
            .child(
                div()
                    .id("session-tabs")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .track_scroll(&self.tabs.scroll)
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .pl(px(STRIP_LEAD))
                    .pr(px(STRIP_TRAIL - 2.))
                    .children(elements)
                    .child(
                        div()
                            .id("new-tab")
                            .debug_selector(|| "new-tab".into())
                            .group("new-tab")
                            .role(Role::Button)
                            .aria_label("New session tab")
                            .cursor_pointer()
                            .size(px(TAB_PLATE_HEIGHT))
                            .flex_shrink_0()
                            .ml(px(new_tab_lead))
                            .rounded_md()
                            .bg(content(0.04))
                            .opacity(0.65)
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.opacity(1.).bg(content(0.07)))
                            .relative()
                            .when(self.menu_open(&MenuTarget::NewTab), |d| {
                                d.opacity(1.).bg(content(0.07))
                            })
                            .child(self.tabs.new_tab_anchor.probe())
                            .child(
                                icon("plus", 14.)
                                    .group_hover("new-tab", |s| s.text_color(content(1.))),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                // Title bar terminals: pick a session or a terminal.
                                if this.terminal_placement(cx) != Placement::Title {
                                    this.new_chat(cx);
                                } else if this.menu_open(&MenuTarget::NewTab) {
                                    this.close_menu(cx);
                                } else {
                                    let anchor = Anchor::Slot(this.tabs.new_tab_anchor.clone());
                                    this.open_menu(MenuTarget::NewTab, anchor, window, cx);
                                }
                            })),
                    )
                    .child(titlebar_drag_area().flex_1().min_w_0()),
            )
            .into_any()
    }
    /// titleTabDropFromPoint: the strip slot nearest the pointer.
    pub(super) fn tab_insert_at(&self, position: Point<Pixels>, cx: &App) -> Option<usize> {
        let strip = self.tabs.scroll.bounds();
        if !strip.contains(&position) {
            return None;
        }
        let count = self.strip_tabs(cx).len();
        let bounds: Vec<_> = (0..count)
            .filter_map(|ix| self.tabs.scroll.bounds_for_item(ix))
            .collect();
        if bounds.len() != count {
            return Some(count);
        }
        Some(
            bounds
                .iter()
                .position(|b| position.x < b.center().x)
                .unwrap_or(count),
        )
    }
}
