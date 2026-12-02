// The dock beside the workspace, its tab strip (ProjectTerminalDock.tsx over
// SurfaceTabs.tsx) as the panel's Terminal tab also shows it, and the
// footer's terminal controls (UsageFooter.tsx's Terminal button and
// RunningTerminalChip).
use super::{CLOSE_ANYWAY, Placement, Running};
use crate::motion::reorder::Reorder;
use crate::schedule::{self, Next, Rule};
use crate::shell::{DragSource, MenuTarget, PaneDrag, ResizeTarget, Shell, resize_border};
use crate::ui::{icon, icon_button};
use crate::{
    popover::{Anchor, MenuAction, MenuItem, MenuStyle},
    terminal::Terminal,
    theme::*,
    workspace::{DockSide, TerminalDock},
};
use gpui::{
    AnyElement, App, Context, CursorStyle, Entity, EntityId, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels, Point, Role, SharedString, StyleRefinement, Window, div, point,
    prelude::*, px, rgb,
};
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

/// useAnimatedReorder's drag of one dock tab along the strip.
pub(super) struct DockTabDrag {
    /// Where the press landed; pulling far enough off the strip turns the
    /// drag into a pane drag that can drop the terminal in a split or on
    /// the title strip.
    start: Point<Pixels>,
    reorder: Reorder<EntityId>,
}

/// How far off the dock's strip a tab must be pulled before it can leave
/// the dock.
const DOCK_PULL: Pixels = px(24.);

/// TerminalLiveMark: three bars that light in turn over 3.2s. A step paints
/// the bars again and renders no view; while the footer leaves the mark
/// off screen its steps paint nothing.
pub(super) struct LiveMark {
    epoch: Instant,
    /// Set by each paint of the bars, and taken by the step after it.
    painted: Rc<Cell<bool>>,
    #[cfg(test)]
    steps: usize,
}
const LIVE_CYCLE: f32 = 3.2;
const LIVE_COLOR: u32 = 0xe39b4a;
impl LiveMark {
    fn new(cx: &mut Context<Self>) -> Self {
        schedule::every(
            cx,
            Duration::from_secs_f32(LIVE_CYCLE / 4.),
            Rule::Visible,
            |mark: &mut Self, _, cx| {
                if !cx.reduce_motion() && mark.painted.take() {
                    #[cfg(test)]
                    {
                        mark.steps += 1;
                    }
                    cx.notify_live();
                }
                Next::Every
            },
        );
        Self {
            epoch: Instant::now(),
            painted: Rc::default(),
            #[cfg(test)]
            steps: 0,
        }
    }
}
impl Render for LiveMark {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (epoch, painted) = (self.epoch, self.painted.clone());
        gpui::canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| {
                window.paint_live(
                    bounds,
                    move |bounds, window, cx| {
                        painted.set(true);
                        let phase = (epoch.elapsed().as_secs_f32() / LIVE_CYCLE).fract();
                        for bar in 1..=3 {
                            let opacity = if cx.reduce_motion() {
                                0.7
                            } else if phase >= bar as f32 * 0.25 {
                                0.85
                            } else {
                                0.4
                            };
                            let mut color: gpui::Hsla = rgb(LIVE_COLOR).into();
                            color.a *= opacity;
                            let origin = bounds.origin + point(px(6. * (bar - 1) as f32), px(2.));
                            window.paint_quad(gpui::fill(
                                gpui::Bounds::new(origin, gpui::size(px(4.), px(8.))),
                                color,
                            ));
                        }
                    },
                    cx,
                );
            },
        )
        .w(px(16.))
        .h(px(10.))
    }
}

/// runningTerminalChipLabel: `vite`, or `vite · jest`, or `vite ×2`.
fn chip_label<'a>(processes: impl IntoIterator<Item = &'a str>) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for process in processes {
        match counts.iter_mut().find(|(name, _)| *name == process) {
            Some((_, n)) => *n += 1,
            None => counts.push((process, 1)),
        }
    }
    counts
        .into_iter()
        .map(|(name, n)| {
            if n > 1 {
                format!("{name} ×{n}")
            } else {
                name.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

impl Shell {
    fn running_terminals(&self, cx: &App) -> Vec<Running> {
        self.live_terminals()
            .iter()
            .enumerate()
            .filter_map(|(ix, terminal)| Running::of(ix, terminal.read(cx)))
            .collect()
    }
    fn dock_open(&self, cx: &App) -> bool {
        if self.terminal_placement(cx) == Placement::Panel {
            return self.panel_terminal_shown(cx);
        }
        self.workspace
            .dock(&self.workspace.project)
            .is_some_and(|d| d.open && !d.is_empty())
    }
    /// The panel's Terminal tab: the dock's header and its active terminal.
    pub(in crate::shell) fn panel_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let project = self.workspace.project.clone();
        let Some(dock) = self.workspace.dock(&project).cloned() else {
            return div().into_any_element();
        };
        // The boxy frame's title bar sits over the panel; clear it as the
        // other tabs do.
        let top_inset = self
            .right_panel
            .as_ref()
            .map_or(0., |p| p.read(cx).top_inset());
        let active = self.active_dock_terminal(&project);
        div()
            .id("panel-terminal")
            .debug_selector(|| "panel-terminal".into())
            .role(Role::Region)
            .aria_label("Terminal")
            .size_full()
            .flex()
            .flex_col()
            .when(top_inset > 0., |d| {
                d.child(
                    div()
                        .h(px(top_inset))
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(crate::ui::stroke()),
                )
            })
            .child(self.dock_header(&dock, true, window, cx))
            .child(
                div().flex_1().min_h_0().min_w_0().children(
                    active
                        // The grid shapes every line; redraw it only when the
                        // terminal itself changes.
                        .map(|t| t.cached(StyleRefinement::default().size_full())),
                ),
            )
            .into_any_element()
    }
    pub(in crate::shell) fn drag_dock(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some((start, size)) = self.terminals.resize else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.release_resizes(cx);
            return;
        }
        let Some(dock) = self.workspace.dock(&self.workspace.project) else {
            return;
        };
        let at = if dock.side.vertical() {
            event.position.y.as_f32()
        } else {
            event.position.x.as_f32()
        };
        let delta = at - start;
        let signed = if matches!(dock.side, DockSide::Bottom | DockSide::Right) {
            -delta
        } else {
            delta
        };
        let target = ResizeTarget::Dock(self.workspace.project.clone());
        self.drag_resize(target, size + signed, cx);
    }
    /// App.tsx's dock grid: the project's terminal dock on its side of the
    /// workspace. Opening or closing slides the track while the terminal
    /// keeps its full size and rides the moving edge, so it fits once.
    pub(in crate::shell) fn with_dock(
        &mut self,
        body: AnyElement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let project = self.workspace.project.clone();
        // The right panel's Terminal tab hosts the shells instead.
        if self.terminal_placement(cx) == Placement::Panel {
            return body;
        }
        let Some(dock) = self.workspace.dock(&project).cloned() else {
            return body;
        };
        let progress = match self.terminals.slide.as_ref().filter(|(p, _)| *p == project) {
            Some((_, slide)) => {
                let (t, done) = slide.at(crate::motion::now(cx));
                if done {
                    self.terminals.slide = None;
                    None
                } else {
                    window.request_animation_frame();
                    Some(t)
                }
            }
            None => None,
        };
        let shown = (dock.open || progress.is_some()) && !self.app_view_open();
        if !shown {
            return body;
        }
        let size = dock.size();
        let track = size * progress.unwrap_or(1.);
        let vertical = dock.side.vertical();
        let leading = matches!(dock.side, DockSide::Top | DockSide::Left);
        let active_terminal = self.active_dock_terminal(&project);
        let surface = div()
            .absolute()
            .flex()
            .flex_col()
            .map(|d| {
                if vertical {
                    d.left_0().w_full().h(px(size))
                } else {
                    d.top_0().h_full().w(px(size))
                }
            })
            .map(|d| match dock.side {
                DockSide::Top => d.bottom_0(),
                DockSide::Left => d.right_0(),
                DockSide::Bottom => d.top_0(),
                DockSide::Right => d.left_0(),
            })
            .child(self.dock_header(&dock, false, window, cx))
            .child(
                div().flex_1().min_h_0().min_w_0().children(
                    active_terminal
                        // The grid shapes every line; redraw it only when the
                        // terminal itself changes.
                        .map(|t| t.cached(StyleRefinement::default().size_full())),
                ),
            );
        let sash = div()
            .id("terminal-dock-sash")
            .debug_selector(|| "terminal-dock-sash".into())
            .group("resize-handle")
            .role(Role::Splitter)
            .aria_label("Resize terminal")
            .absolute()
            .child(resize_border(!vertical, self.terminals.resize.is_some()))
            .map(|d| match dock.side {
                DockSide::Bottom => d.bottom(px(track - 3.5)).left_0().right_0().h(px(6.)),
                DockSide::Top => d.top(px(track - 3.5)).left_0().right_0().h(px(6.)),
                DockSide::Left => d.left(px(track - 3.5)).top_0().bottom_0().w(px(6.)),
                DockSide::Right => d.right(px(track - 3.5)).top_0().bottom_0().w(px(6.)),
            })
            .cursor(if vertical {
                CursorStyle::ResizeUpDown
            } else {
                CursorStyle::ResizeLeftRight
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    // A double click restores the side's default size.
                    if event.click_count == 2 {
                        let project = this.workspace.project.clone();
                        this.workspace.dock_reset_size(&project);
                        this.save(cx);
                        cx.notify();
                        return;
                    }
                    let at = if vertical {
                        event.position.y.as_f32()
                    } else {
                        event.position.x.as_f32()
                    };
                    this.terminals.resize = Some((at, size));
                }),
            );
        let frame = div()
            .id("terminal-dock")
            .debug_selector(|| "terminal-dock".into())
            .role(Role::Region)
            .aria_label("Terminal")
            .relative()
            .flex_shrink_0()
            .overflow_hidden()
            .border_color(crate::ui::stroke())
            .map(|d| match dock.side {
                DockSide::Bottom => d.border_t_1(),
                DockSide::Top => d.border_b_1(),
                DockSide::Left => d.border_r_1(),
                DockSide::Right => d.border_l_1(),
            })
            .map(|d| {
                if vertical {
                    d.w_full().h(px(track))
                } else {
                    d.h_full().w(px(track))
                }
            })
            .child(surface);
        let main = div().flex_1().min_w_0().min_h_0().child(body);
        div()
            .size_full()
            .relative()
            .flex()
            .when(vertical, |d| d.flex_col())
            .map(|d| {
                if leading {
                    d.child(frame).child(main)
                } else {
                    d.child(main).child(frame)
                }
            })
            // Paint the full hit area above both surfaces, outside the dock's clip.
            .when(progress.is_none(), |d| d.child(sash))
            .into_any_element()
    }
    /// onToggleRunningTerminal: hide the open dock, else show it on `ix`.
    fn toggle_running_terminal(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dock_open(cx)
            && let Some(active) = self
                .workspace
                .dock_set_active_index(&self.workspace.project.clone(), ix)
        {
            self.terminals.tab_scroll.scroll_to_item(active);
        }
        self.toggle_dock(window, cx);
    }
    fn running_terminals_menu(&self, cx: &App) -> Vec<MenuItem> {
        self.running_terminals(cx)
            .into_iter()
            .map(|r| {
                MenuAction::new(SharedString::from(r.ix.to_string()), r.process)
                    .value(r.label)
                    .into()
            })
            .collect()
    }
    pub(in crate::shell) fn run_running_terminals_menu(
        &mut self,
        action: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(ix) = action.parse() {
            self.toggle_running_terminal(ix, window, cx);
        }
    }
    fn terminal_tab_menu(&self, ix: usize) -> Vec<MenuItem> {
        let count = self
            .workspace
            .dock(&self.workspace.project)
            .map_or(0, |d| d.entries().len());
        vec![
            MenuAction::new("close", "Close").into(),
            MenuAction::new("close-others", "Close Others")
                .disabled(count < 2 || ix >= count)
                .into(),
        ]
    }
    pub(in crate::shell) fn run_terminal_tab_menu(
        &mut self,
        ix: usize,
        action: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            "close" => self.close_terminal(ix, window, cx),
            "close-others" => self.close_other_terminals(ix, window, cx),
            _ => {}
        }
    }
    /// Close Others keeps the terminal at `keep`; the others that still run
    /// something ask first.
    pub(super) fn close_other_terminals(
        &mut self,
        keep: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.workspace.project.clone();
        let mut others = self.live_terminals();
        if keep >= others.len() {
            return;
        }
        let kept = others.remove(keep);
        self.confirm_close_terminals(others, CLOSE_ANYWAY, window, cx, move |this, window, cx| {
            this.keep_terminal(&project, &kept, window, cx)
        });
    }
    fn keep_terminal(
        &mut self,
        project: &str,
        kept: &Entity<Terminal>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(keep_id) = self.workspace.dock(project).and_then(|dock| {
            dock.entries()
                .iter()
                .find(|entry| self.terminals.dock.get(&entry.id) == Some(kept))
                .map(|entry| entry.id)
        }) else {
            return;
        };
        let had_focus = self.dock_focused(window, cx).is_some();
        for id in self.workspace.dock_keep_only(project, keep_id) {
            self.terminals.dock.remove(&id);
        }
        self.terminals.shifts.clear();
        if had_focus {
            self.focus_terminal(window, cx);
        }
        self.save(cx);
        cx.notify();
    }
    /// SurfaceTabs selects a tab as it is pressed, then lets it be dragged.
    fn start_dock_drag(
        &mut self,
        ix: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminals.skip_click = false;
        self.select_terminal(ix, window, cx);
        let ids = self.live_terminal_ids();
        let bounds: Vec<_> = (0..ids.len())
            .filter_map(|ix| self.terminals.tab_scroll.bounds_for_item(ix))
            .collect();
        let Some(reorder) = Reorder::start(ids, bounds, ix, event.position.x) else {
            return;
        };
        self.terminals.drag = Some(DockTabDrag {
            start: event.position,
            reorder,
        });
    }
    pub(in crate::shell) fn move_dock_drag(
        &mut self,
        event: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        if self.terminals.drag.is_none() {
            return;
        }
        // A terminal closed or added since the press leaves the drag's slots
        // describing another strip.
        let ids = self.live_terminal_ids();
        let drag = self.terminals.drag.as_mut().expect("checked above");
        if event.pressed_button != Some(MouseButton::Left) || !drag.reorder.matches(&ids) {
            self.terminals.drag = None;
            cx.notify();
            return;
        }
        if (event.position.y - drag.start.y).abs() > DOCK_PULL {
            let (source, start) = (DragSource::DockTerminal(drag.reorder.from), drag.start);
            self.terminals.drag = None;
            self.terminals.skip_click = true;
            self.tabs.cancel_drag();
            self.pane_drag = Some(PaneDrag {
                source,
                start,
                position: event.position,
                active: false,
                over: None,
                insert: None,
            });
            cx.notify();
            return;
        }
        if drag.reorder.moved(event.position.x, false).is_none() {
            return;
        }
        self.terminals.skip_click = true;
        cx.notify();
    }
    pub(in crate::shell) fn finish_dock_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.terminals.drag.take() else {
            return;
        };
        let reorder = drag.reorder;
        if !reorder.active || reorder.from == reorder.to {
            cx.notify();
            return;
        }
        // The strip may have changed since the press; its indices then mean
        // other terminals, and the order stays as it is.
        if !reorder.matches(&self.live_terminal_ids()) {
            self.terminals.shifts.clear();
            cx.notify();
            return;
        }
        let project = self.workspace.project.clone();
        self.workspace
            .dock_reorder(&project, reorder.from, reorder.to);
        // Each tab glides from where it is drawn into its new slot.
        let now = crate::motion::now(cx);
        let settling = reorder.settling(&self.terminals.shifts, &self.live_terminal_ids(), now);
        self.terminals
            .shifts
            .settle(settling, cx.reduce_motion(), now);
        self.save(cx);
        cx.notify();
    }
    fn dock_tab_shift(&self, ix: usize) -> Pixels {
        self.terminals
            .drag
            .as_ref()
            .map_or(px(0.), |d| d.reorder.shift(ix))
    }
    /// SurfaceTabs for the dock's terminals, then New, Move and Hide.
    /// `in_panel` drops the controls that only make sense for the dock.
    fn dock_header(
        &mut self,
        dock: &TerminalDock,
        in_panel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let live = self.live_terminals();
        let hide = match dock.side {
            DockSide::Bottom => "chevron-down",
            DockSide::Top => "chevron-up",
            DockSide::Left => "chevron-left",
            DockSide::Right => "chevron-right",
        };
        let side = match dock.side {
            DockSide::Bottom => "panel-bottom",
            DockSide::Top => "panel-top",
            DockSide::Left => "panel-left",
            DockSide::Right => "panel-right",
        };
        let reduced = cx.reduce_motion();
        let dragged = self
            .terminals
            .drag
            .as_ref()
            .filter(|d| d.reorder.active)
            .map(|d| d.reorder.from);
        let now = crate::motion::now(cx);
        let mut moving = false;
        let shifts: Vec<f32> = live
            .iter()
            .enumerate()
            .map(|(ix, terminal)| {
                let target = self.dock_tab_shift(ix).as_f32();
                let (value, active) = self.terminals.shifts.ease(
                    terminal.entity_id(),
                    target,
                    dragged == Some(ix),
                    reduced,
                    now,
                );
                moving |= active;
                value
            })
            .collect();
        let animate = self.workspace.preferences.tab_animations && !reduced && dragged.is_none();
        let keyed = live
            .iter()
            .map(|t| (t.entity_id(), SharedString::from(t.read(cx).title.clone())))
            .collect();
        let (slots, opening) = self.terminals.tab_motion.sync(keyed, animate, now);
        if moving || opening {
            window.request_animation_frame();
        }
        let move_anchor = self.terminals.move_anchor.clone();
        div()
            .h(px(PANE_HEADER_HEIGHT))
            .flex_shrink_0()
            .min_w_0()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(crate::ui::stroke())
            .child(
                div()
                    .id("terminal-tabs")
                    .role(Role::TabList)
                    .aria_label("Terminals")
                    .track_scroll(&self.terminals.tab_scroll)
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .pl(px(6.))
                    .pr(px(10.))
                    // Every tab fits, sharing the strip however many there are.
                    .overflow_hidden()
                    .children({
                        let mut tabs: Vec<Option<AnyElement>> = live
                            .iter()
                            .enumerate()
                            .map(|(ix, terminal)| {
                                let t = terminal.read(cx);
                                let label: SharedString = t.title.clone().into();
                                let agent = t.agent();
                                let description =
                                    SharedString::from(format!("{} — {}", t.title, t.cwd));
                                let active = ix == dock.active_index();
                                let held = dragged == Some(ix);
                                let hovered = self.terminals.hover == Some(ix) && dragged.is_none();
                                div()
                                    .id(("terminal-tab", ix))
                                    .debug_selector(move || format!("terminal-tab-{ix}"))
                                    .relative()
                                    .left(px(shifts[ix]))
                                    .when(held, |d| d.cursor_grabbing())
                                    .h_full()
                                    .w(px(224.))
                                    .min_w_0()
                                    .flex_shrink(1.)
                                    .flex()
                                    .items_center()
                                    .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                                        let next = if *hovering {
                                            Some(ix)
                                        } else if this.terminals.hover == Some(ix) {
                                            None
                                        } else {
                                            this.terminals.hover
                                        };
                                        if next != this.terminals.hover {
                                            this.terminals.hover = next;
                                            cx.notify();
                                        }
                                    }))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(
                                            move |this, event: &MouseDownEvent, window, cx| {
                                                this.start_dock_drag(ix, event, window, cx)
                                            },
                                        ),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Middle,
                                        cx.listener(move |this, _, window, cx| {
                                            this.close_terminal(ix, window, cx)
                                        }),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(
                                            move |this, event: &MouseDownEvent, window, cx| {
                                                cx.stop_propagation();
                                                this.select_terminal(ix, window, cx);
                                                this.open_menu(
                                                    MenuTarget::TerminalTab(ix),
                                                    Anchor::Point(event.position),
                                                    window,
                                                    cx,
                                                );
                                            },
                                        ),
                                    )
                                    .child(
                                        div()
                                            .id(("terminal-tab-button", ix))
                                            .role(Role::Tab)
                                            .aria_label(label.clone())
                                            .aria_description(description)
                                            .aria_selected(active)
                                            .h(px(TAB_PLATE_HEIGHT))
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .items_center()
                                            .gap(px(crate::tab_tile::TAB_TILE_GAP))
                                            .pl(px(crate::tab_tile::tab_tile_inset()))
                                            .pr(px(28.))
                                            .rounded_md()
                                            .text_size(px(13.))
                                            .map(|d| {
                                                if active {
                                                    d.bg(crate::ui::selection())
                                                        .text_color(content(1.))
                                                } else if hovered {
                                                    d.bg(content(0.05)).text_color(content(1.))
                                                } else {
                                                    d.text_color(content(0.5))
                                                }
                                            })
                                            .child(crate::tab_tile::terminal_tile(agent))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .child(label.clone()),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if std::mem::take(&mut this.terminals.skip_click) {
                                                    return;
                                                }
                                                this.focus_terminal(window, cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id(("terminal-tab-close", ix))
                                            .role(Role::Button)
                                            .aria_label(SharedString::from(format!(
                                                "Close {label}"
                                            )))
                                            .group("terminal-tab-close")
                                            .absolute()
                                            .right_1()
                                            .top(px(8.))
                                            .size(px(20.))
                                            .rounded(px(4.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .opacity(if (active || hovered) && !held {
                                                1.
                                            } else {
                                                0.
                                            })
                                            .hover(|s| s.bg(content(0.1)))
                                            .child(
                                                icon("x", 12.)
                                                    .text_color(content(0.5))
                                                    .group_hover("terminal-tab-close", |s| {
                                                        s.text_color(content(1.))
                                                    }),
                                            )
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.close_terminal(ix, window, cx);
                                            })),
                                    )
                                    .into_any_element()
                            })
                            .map(Some)
                            .collect();
                        let ids: Vec<_> = live.iter().map(|t| t.entity_id()).collect();
                        // TabWidthMotion: `w-56` eases in from nothing, or out to it.
                        let slot = |open: f32| {
                            div()
                                .h_full()
                                .w(px(224. * open))
                                .min_w_0()
                                .flex_shrink(1.)
                                .mr(px(-crate::motion::tab_strip::GAP * (1. - open)))
                                .overflow_hidden()
                                .flex()
                        };
                        slots
                            .into_iter()
                            .filter_map(move |s| match s {
                                crate::motion::tab_strip::Slot::Live { key, open } => {
                                    let ix = ids.iter().position(|id| *id == key)?;
                                    let tab = tabs.get_mut(ix)?.take()?;
                                    Some(if open >= 1. {
                                        tab
                                    } else {
                                        slot(open).child(tab).into_any_element()
                                    })
                                }
                                crate::motion::tab_strip::Slot::Closing { ghost, open, .. } => {
                                    Some(
                                        slot(open)
                                            .child(
                                                div()
                                                    .w(px(224.))
                                                    .h_full()
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .h(px(TAB_PLATE_HEIGHT))
                                                            .w_full()
                                                            .flex()
                                                            .items_center()
                                                            .gap(px(crate::tab_tile::TAB_TILE_GAP))
                                                            .pl(px(
                                                                crate::tab_tile::tab_tile_inset(),
                                                            ))
                                                            .pr_2()
                                                            .rounded_md()
                                                            .text_size(px(13.))
                                                            .text_color(content(0.5))
                                                            .child(crate::tab_tile::terminal_tile(
                                                                crate::terminal::agent_cli(&ghost),
                                                            ))
                                                            .child(
                                                                div()
                                                                    .min_w_0()
                                                                    .truncate()
                                                                    .child(ghost),
                                                            ),
                                                    ),
                                            )
                                            .into_any_element(),
                                    )
                                }
                            })
                            .collect::<Vec<_>>()
                    })
                    // In the panel, New follows the tabs as the title bar's does.
                    .when(in_panel, |d| {
                        d.child(
                            div()
                                .id("new-terminal")
                                .debug_selector(|| "new-terminal".into())
                                .group("new-terminal")
                                .role(Role::Button)
                                .aria_label(NEW_TERMINAL_LABEL)
                                .cursor_pointer()
                                .size(px(TAB_PLATE_HEIGHT))
                                .flex_shrink_0()
                                .ml(px(2.))
                                .rounded_md()
                                .bg(content(0.04))
                                .opacity(0.65)
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.opacity(1.).bg(content(0.07)))
                                .child(
                                    icon("plus", 14.)
                                        .group_hover("new-terminal", |s| s.text_color(content(1.))),
                                )
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.new_terminal(window, cx)
                                    }),
                                ),
                        )
                    }),
            )
            .when(!in_panel, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(2.))
                        .pr(px(6.))
                        .child(
                            icon_button("new-terminal", NEW_TERMINAL_LABEL, "plus").on_click(
                                cx.listener(|this, _, window, cx| this.new_terminal(window, cx)),
                            ),
                        )
                        .child(
                            icon_button("move-terminal", "Move Terminal", side)
                                .child(move_anchor.probe())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    // ExplorerMenu hangs from the button's bottom-left corner.
                                    let at = this
                                        .terminals
                                        .move_anchor
                                        .get()
                                        .map(|b| point(b.left(), b.bottom() + px(4.)))
                                        .unwrap_or_default();
                                    this.open_menu(
                                        MenuTarget::TerminalDock,
                                        Anchor::Point(at),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            icon_button("hide-terminal", HIDE_TERMINAL_LABEL, hide).on_click(
                                cx.listener(|this, _, window, cx| this.toggle_dock(window, cx)),
                            ),
                        ),
                )
            })
            .into_any_element()
    }
    /// UsageFooter's right side: the running-terminal chip, else the
    /// Terminal button.
    pub(in crate::shell) fn terminal_footer(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.app_view_open() || self.workspace.project.is_empty() {
            self.terminals.live_mark = None;
            return None;
        }
        let running = self.running_terminals(cx);
        let open = self.dock_open(cx);
        let squared = self.layout_mode().squared();
        let actions = self.actions_button(cx);
        let has_actions = actions.is_some();
        // The classic footer's own `px-3` and border hold these in place.
        let group = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(FOOTER_GAP))
            .when(!squared, |d| d.mr(px(6.)).pb(px(2.)))
            .text_size(px(11.))
            .children(actions);
        // The right panel's Terminal tab, or title bar terminal tabs, take
        // over the footer's terminal controls.
        if self.terminal_placement(cx) != Placement::Dock {
            self.terminals.live_mark = None;
            return Some(group.into_any_element());
        }
        if running.is_empty() {
            self.terminals.live_mark = None;
            let has_terminals = self
                .workspace
                .dock(&self.workspace.project)
                .is_some_and(|d| !d.is_empty());
            let label: SharedString = if has_terminals {
                "Terminal".into()
            } else {
                NEW_TERMINAL_LABEL.into()
            };
            return Some(
                group
                    .when(has_actions, |d| d.child(footer_separator()))
                    .child(
                        div()
                            .id("footer-terminal")
                            .debug_selector(|| "footer-terminal".into())
                            .role(Role::Button)
                            .aria_label(label)
                            .aria_toggled(if open {
                                gpui::Toggled::True
                            } else {
                                gpui::Toggled::False
                            })
                            .h(px(20.))
                            .map(|d| {
                                if squared {
                                    d.px(px(6.)).rounded_md()
                                } else {
                                    d.px_2().rounded_full()
                                }
                            })
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(6.))
                            .whitespace_nowrap()
                            .map(|d| {
                                if open {
                                    d.text_color(accent_color()).hover(|s| s.bg(content(0.1)))
                                } else {
                                    d.text_color(content(0.4))
                                        .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                                }
                            })
                            .child(icon("terminal", 14.))
                            .child("Terminal")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_dock(window, cx)),
                            ),
                    )
                    .into_any_element(),
            );
        }
        let mark = self
            .terminals
            .live_mark
            .get_or_insert_with(|| cx.new(LiveMark::new))
            .clone();
        let many = running.len() > 1;
        let aria = match (running.as_slice(), open) {
            ([one], true) => format!("Hide {}", one.process),
            ([one], false) => format!("Show {}", one.process),
            (_, true) => "Hide running terminals".into(),
            (all, false) => format!("{} terminals are running processes", all.len()),
        };
        let description = running
            .iter()
            .map(|r| format!("\"{}\" in {}", r.process, r.label))
            .collect::<Vec<_>>()
            .join("\n");
        let first = running[0].ix;
        let label = chip_label(running.iter().map(|r| r.process.as_str()));
        let anchor = self.terminals.chip_anchor.clone();
        Some(
            group
                .when(has_actions, |d| d.child(footer_separator()))
                .child(
                    div()
                        .id("footer-running-terminals")
                        .role(Role::Button)
                        .aria_label(aria)
                        .aria_description(description)
                        .aria_toggled(if open { gpui::Toggled::True } else { gpui::Toggled::False })
                        .when(many && !open, |d| {
                            d.aria_expanded(
                                matches!(&self.menu, Some(m) if m.target == MenuTarget::RunningTerminals),
                            )
                        })
                        .relative()
                        .map(|d| {
                            // `-mx-1` pulls the hover wash to the footer's edge;
                            // the left pull would close the gap after Actions.
                            if squared {
                                d.mr(px(-4.)).px(px(4.)).rounded_md()
                            } else {
                                d.h(px(20.)).px_2().rounded_full()
                            }
                        })
                        .max_w(px(256.))
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .whitespace_nowrap()
                        .text_color(content(0.55))
                        .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                        .child(anchor.probe())
                        .child(
                            mark.cached(StyleRefinement::default().w(px(16.)).h(px(10.)).flex_shrink_0()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(crate::fonts::mono())
                                .text_size(px(10.))
                                .child(label),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.dock_open(cx) || !many {
                                this.toggle_running_terminal(first, window, cx);
                            } else if matches!(&this.menu, Some(m) if m.target == MenuTarget::RunningTerminals) {
                                this.close_menu(cx);
                            } else {
                                let anchor = Anchor::Slot(this.terminals.chip_anchor.clone());
                                this.open_menu(MenuTarget::RunningTerminals, anchor, window, cx);
                            }
                        })),
                )
                .into_any_element(),
        )
    }
    pub(in crate::shell) fn terminal_menu_items(
        &self,
        target: &MenuTarget,
        cx: &App,
    ) -> Option<(SharedString, Vec<MenuItem>, f32, MenuStyle)> {
        match target {
            MenuTarget::TerminalTab(ix) => Some((
                "Terminal tab actions".into(),
                self.terminal_tab_menu(*ix),
                160.,
                MenuStyle::Explorer,
            )),
            MenuTarget::RunningTerminals => Some((
                "Running terminals".into(),
                self.running_terminals_menu(cx),
                192.,
                MenuStyle::Explorer,
            )),
            _ => None,
        }
    }
}

/// The space between the footer's right-hand buttons: the resource chip,
/// Actions, and Terminal or the running-terminals chip.
pub(in crate::shell) const FOOTER_GAP: f32 = 4.;

/// A short hairline between footer controls: High usage, actions, Terminal.
pub(in crate::shell) fn footer_separator() -> gpui::Div {
    div()
        .debug_selector(|| "footer-separator".into())
        .flex_shrink_0()
        .w(px(1.))
        .h(px(12.))
        .mx(px(3.))
        .rounded_full()
        .bg(content(0.12))
}
const NEW_TERMINAL_LABEL: &str = if cfg!(target_os = "macos") {
    "New Terminal (⌘`)"
} else {
    "New Terminal (Ctrl+`)"
};
const HIDE_TERMINAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Hide Terminal (⌘J)"
} else {
    "Hide Terminal (Ctrl+J)"
};

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn the_live_mark_steps_without_rendering_a_view(cx: &mut gpui::TestAppContext) {
        struct Footer {
            mark: Entity<LiveMark>,
            renders: usize,
        }
        impl Render for Footer {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders += 1;
                div().size_full().child(
                    gpui::AnyView::from(self.mark.clone())
                        .cached(StyleRefinement::default().w(px(16.)).h(px(10.))),
                )
            }
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        let (footer, cx) = cx.add_window_view(|_, cx| Footer {
            mark: cx.new(LiveMark::new),
            renders: 0,
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let (renders, mark) = footer.read_with(cx, |f, _| (f.renders, f.mark.clone()));
        let painted = mark.read_with(cx, |m, _| m.painted.clone());
        for _ in 0..3 {
            assert!(painted.get());
            cx.executor()
                .advance_clock(Duration::from_secs_f32(LIVE_CYCLE / 4.));
            cx.run_until_parked();
        }
        assert_eq!(mark.read_with(cx, |m, _| m.steps), 3);
        assert!(painted.get(), "each step painted the bars again");
        assert_eq!(footer.read_with(cx, |f, _| f.renders), renders);
    }

    #[gpui::test]
    fn the_new_layout_can_host_the_terminal_as_a_right_panel_tab(cx: &mut gpui::TestAppContext) {
        use crate::right_panel::RightTab;
        let (window, _, _) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, window, cx| {
                cx.set_reduce_motion(true);
                shell.workspace.set_classic_layout(false);
                shell.workspace.set_boxy_frame(true);
                shell.layout_changed(cx);
                shell.workspace.preferences.set_terminal_placement("panel");
                shell.toggle_terminal(window, cx);
                assert!(shell.workspace.right_panel_open);
                assert_eq!(shell.live_terminals().len(), 1);
                let panel = shell.right_panel.clone().unwrap();
                assert_eq!(panel.read(cx).tab(cx), RightTab::Terminal);
                assert_eq!(
                    panel.read(cx).tabs.read(cx).tabs(),
                    [RightTab::Files, RightTab::Terminal, RightTab::Graph]
                );
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        // In the boxy frame the terminal starts below the title bar's tabs.
        let tabs = visual.debug_bounds("right-panel-terminal").unwrap();
        let header = visual.debug_bounds("terminal-tab-0").unwrap();
        assert!(header.top() >= tabs.bottom(), "{header:?} under {tabs:?}");
        assert!(visual.debug_bounds("terminal-dock").is_none());
        assert!(visual.debug_bounds("footer-terminal").is_none());
        window
            .update(cx, |shell, window, cx| {
                // Closing the last tab hides the panel and keeps the shell.
                let project = shell.workspace.project.clone();
                let terminal = shell.live_terminals()[0].clone();
                shell.close_terminal(0, window, cx);
                assert!(!shell.workspace.right_panel_open);
                assert_eq!(shell.live_terminals(), [terminal]);
                assert_eq!(shell.workspace.dock(&project).unwrap().entries().len(), 1);
                // The footer button closes the panel it opened.
                shell.toggle_terminal(window, cx);
                assert!(shell.workspace.right_panel_open);
                shell.toggle_terminal(window, cx);
                assert!(!shell.workspace.right_panel_open);
                // Turned off, the tab goes and the dock is back.
                shell.update_preferences(cx, |p| p.set_terminal_placement("bottom"));
                let panel = shell.right_panel.clone().unwrap();
                assert_eq!(panel.read(cx).tab(cx), RightTab::Files);
                assert!(
                    !panel
                        .read(cx)
                        .tabs
                        .read(cx)
                        .tabs()
                        .contains(&RightTab::Terminal)
                );
                shell.toggle_terminal(window, cx);
                assert!(shell.workspace.dock(&shell.workspace.project).unwrap().open);
                shell.toggle_terminal(window, cx);
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("footer-terminal").is_some());
    }

    #[gpui::test]
    fn closing_a_terminal_mid_drag_leaves_the_order_alone(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, MouseButton};
        let (window, _, _) = crate::shell::tests::window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        window
            .update(cx, |shell, window, cx| {
                for _ in 0..3 {
                    shell.new_terminal(window, cx);
                }
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let ids = |visual: &mut gpui::VisualTestContext| {
            window
                .read_with(visual, |shell, _| shell.live_terminal_ids())
                .unwrap()
        };
        let before = ids(visual);
        assert_eq!(before.len(), 3);
        let first = visual.debug_bounds("terminal-tab-0").unwrap().center();
        let last = visual.debug_bounds("terminal-tab-2").unwrap().center();
        visual.simulate_mouse_down(first, MouseButton::Left, Modifiers::default());
        visual.simulate_mouse_move(last, MouseButton::Left, Modifiers::default());
        window
            .read_with(visual, |shell, _| {
                let drag = shell
                    .terminals
                    .drag
                    .as_ref()
                    .expect("the press started a drag");
                assert_eq!((drag.reorder.from, drag.reorder.to), (0, 2));
            })
            .unwrap();
        window
            .update(visual, |shell, window, cx| {
                shell.close_terminal(2, window, cx)
            })
            .unwrap();
        // The release lands on a strip with one terminal fewer.
        visual.simulate_mouse_up(last, MouseButton::Left, Modifiers::default());
        visual.run_until_parked();
        assert_eq!(ids(visual), before[..2]);
    }

    #[gpui::test]
    fn the_close_others_prompt_names_the_folder_not_the_process(cx: &mut gpui::TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let folder = window
            .update(cx, |shell, window, cx| {
                shell.new_terminal(window, cx);
                shell.new_terminal(window, cx);
                let busy = shell.live_terminals()[1].clone();
                // A running command is also the terminal's title.
                busy.update(cx, |t, _| {
                    t.foreground = Some("vite".into());
                    t.title = "vite".into();
                });
                shell.close_other_terminals(0, window, cx);
                monocode_core::util::paths::basename(&busy.read(cx).cwd)
            })
            .unwrap();
        assert_ne!(folder, "vite");
        let (message, _) = cx.pending_prompt().unwrap();
        assert_eq!(
            message,
            format!("\"vite\" is still running in {folder}. Close this terminal anyway?")
        );
    }

    #[gpui::test]
    fn the_terminal_tab_menu_is_labelled_as_a_terminal_menu(cx: &mut gpui::TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                let (label, _, _, _) = shell
                    .terminal_menu_items(&MenuTarget::TerminalTab(0), cx)
                    .unwrap();
                assert_eq!(label, "Terminal tab actions");
            })
            .unwrap();
    }

    #[test]
    fn chip_labels_count_repeated_processes_in_order() {
        assert_eq!(chip_label(["vite"]), "vite");
        assert_eq!(chip_label(["vite", "jest"]), "vite · jest");
        assert_eq!(chip_label(["vite", "jest", "vite"]), "vite ×2 · jest");
    }
}
