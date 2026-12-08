//! Original project navigation. Its list and shared image cache stay independent
//! from streamed conversations; Git counters use one visible-project batch.
use super::{classic_sidebar, sidebar_list};
use crate::motion::reorder::{self, Shifts};
use crate::theme::*;
use crate::ui::{icon, icon_button};
use crate::{
    commands,
    popover::Anchor,
    shell::{MenuTarget, Shell, resize_border},
    ui::{AnchorSlot, titlebar_drag_area},
};
use crate::{
    ui::{format_integer, tabular},
    workspace,
};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, BoxShadow, Context, CursorStyle, Entity, FontWeight, MouseButton,
    MouseDownEvent, MouseMoveEvent, Pixels, Point, Role, SharedString, StyleRefinement,
    Subscription, Window, div, px, rgba,
};
use gpui::{ListAlignment, ListState, list};
use monocode_core::scm::DiffStats;
use monocode_core::util::paths::basename;
use monocode_core::util::paths::is_remote_path;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

pub(in crate::shell) const ICON_RAIL_WIDTH: f32 = 48.;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProjectRailRow {
    Monos,
    Heading(&'static str),
    Group(String),
    Project { path: String, grouped: bool },
    Gap,
    Empty,
}
pub(in crate::shell) struct ProjectRailList {
    state: ListState,
    rows: Vec<ProjectRailRow>,
    /// The workspace revision and Monos setting the rows were built from.
    built_for: Option<(u64, bool)>,
    monos: usize,
    #[cfg(test)]
    builds: usize,
    bounds: HashMap<String, AnchorSlot>,
    group_bounds: HashMap<String, AnchorSlot>,
    shifts: Shifts<String>,
    settling: Option<String>,
    skip_click: bool,
}
impl ProjectRailList {
    pub(in crate::shell) fn new(cx: &mut Context<Shell>) -> Self {
        let state = ListState::new(0, ListAlignment::Top, px(96.));
        let owner = cx.weak_entity();
        state.set_scroll_handler(move |_, _, cx| {
            let _ = owner.update(cx, |this, cx| {
                for bounds in this
                    .sidebar
                    .project_rail_list
                    .bounds
                    .values()
                    .chain(this.sidebar.project_rail_list.group_bounds.values())
                {
                    bounds.set(None);
                }
                this.projects_frame.update(cx, |_, cx| cx.notify());
            });
        });
        Self {
            state,
            rows: Vec::new(),
            built_for: None,
            monos: 0,
            #[cfg(test)]
            builds: 0,
            bounds: HashMap::new(),
            group_bounds: HashMap::new(),
            shifts: Shifts::default(),
            settling: None,
            skip_click: false,
        }
    }
    /// Drops the slots of projects and groups that left the rail.
    fn prune_bounds(&mut self) {
        let mut projects = HashSet::new();
        let mut groups = HashSet::new();
        for row in &self.rows {
            match row {
                ProjectRailRow::Project { path, .. } => projects.insert(path.as_str()),
                ProjectRailRow::Group(name) => groups.insert(name.as_str()),
                _ => continue,
            };
        }
        self.bounds
            .retain(|path, _| projects.contains(path.as_str()));
        self.group_bounds
            .retain(|name, _| groups.contains(name.as_str()));
    }
    fn set_rows(&mut self, rows: Vec<ProjectRailRow>, built_for: (u64, bool)) {
        self.built_for = Some(built_for);
        #[cfg(test)]
        {
            self.builds += 1;
        }
        if self.rows != rows {
            let prefix = self
                .rows
                .iter()
                .zip(&rows)
                .take_while(|(a, b)| a == b)
                .count();
            let suffix = self.rows[prefix..]
                .iter()
                .rev()
                .zip(rows[prefix..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            self.state.splice(
                prefix..self.rows.len() - suffix,
                rows.len() - prefix - suffix,
            );
            self.rows = rows;
            self.prune_bounds();
        }
    }
    fn set_monos(&mut self, monos: usize) {
        // The global Mono roster is one naturally sized item, not a project
        // card. Its row count can change without the project list changing.
        if std::mem::replace(&mut self.monos, monos) != monos
            && self.rows.first() == Some(&ProjectRailRow::Monos)
        {
            self.state.remeasure_items(0..1);
        }
    }
}
#[derive(Default)]
pub(in crate::shell) struct ProjectRailStats {
    values: HashMap<String, Option<DiffStats>>,
    queued: HashSet<String>,
    loading: bool,
    deferred: bool,
}
pub(in crate::shell) struct ProjectRailDrag {
    path: String,
    group: bool,
    order: Vec<String>,
    bounds: Vec<Bounds<Pixels>>,
    from: usize,
    to: usize,
    origin: Point<Pixels>,
    offset: Pixels,
    active: bool,
}
impl ProjectRailDrag {
    /// Variable-height groups keep their full measured block when they move.
    fn layout(&self, to: usize) -> Vec<Pixels> {
        let mut order: Vec<_> = (0..self.order.len()).collect();
        let moved = order.remove(self.from);
        order.insert(to, moved);
        let gap = self
            .bounds
            .get(1)
            .map_or(px(0.), |b| b.top() - self.bounds[0].bottom());
        let mut top = self.bounds[0].top();
        let mut starts = vec![px(0.); self.order.len()];
        for ix in order {
            starts[ix] = top;
            top += self.bounds[ix].size.height + gap;
        }
        starts
    }
}
fn rail_shift_key(id: &str, group: bool) -> String {
    format!("{}:{id}", if group { "group" } else { "project" })
}
struct ProjectTooltip(String);
impl Render for ProjectTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(pane_fill())
            .border_1()
            .border_color(content(0.15))
            .text_size(px(12.))
            .text_color(content(1.))
            .child(self.0.clone())
    }
}
impl Shell {
    pub(in crate::shell) fn left_sidebar_width(&self, cx: &App) -> f32 {
        self.project_rail_drawn_width()
            + if !self.session_sidebar_available(cx) {
                0.
            } else {
                self.workspace.sidebar_width() * self.sidebar_fraction
            }
    }
    pub(in crate::shell) fn project_rail_frame(&self, cx: &mut Context<Self>) -> AnyElement {
        let width = self.project_rail_drawn_width();
        let frame = div()
            .id("project-rail-frame")
            .debug_selector(|| "project-rail-frame".into())
            .relative()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(content(0.07))
            .child(
                self.projects_frame
                    .clone()
                    .cached(StyleRefinement::default().w(px(width - 1.)).h_full()),
            )
            .when(
                self.workspace.project_rail_open && self.settings.is_none(),
                |d| {
                    d.child(
                        div()
                            .id("project-rail-resize")
                            .debug_selector(|| "project-rail-resize".into())
                            .group("resize-handle")
                            .role(Role::Splitter)
                            .aria_label("Resize project sidebar")
                            .absolute()
                            .right(px(-3.5))
                            .top_0()
                            .bottom_0()
                            .w(px(6.))
                            .cursor(CursorStyle::ResizeLeftRight)
                            .child(resize_border(true, self.project_resize.is_some()))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, e: &MouseDownEvent, _, cx| {
                                    this.project_resize =
                                        Some((e.position.x, this.workspace.project_rail_width()));
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                                if event.click_count() == 2 {
                                    this.workspace.reset_project_rail_width();
                                    this.fit_sidebar(cx);
                                    this.save(cx);
                                    this.invalidate_chrome(cx);
                                    cx.notify();
                                }
                            })),
                    )
                },
            )
            .into_any_element();
        if cfg!(target_os = "macos")
            && !self.workspace.project_rail_open
            && self.settings.is_none()
            && self.classic_surface_open(cx)
        {
            // Destination headers live beside the rail. Keep its divider below
            // the traffic lights, at the same height as the sessions view.
            div()
                .w(px(width))
                .h_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .child(
                    titlebar_drag_area()
                        .w_full()
                        .h(px(TITLE_BAR_HEIGHT))
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(content(0.07)),
                )
                .child(div().flex_1().min_h_0().child(frame))
                .into_any_element()
        } else {
            frame
        }
    }
    pub(in crate::shell) fn project_rail(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let compact = !self.workspace.project_rail_open && self.settings.is_none();
        let header = titlebar_drag_area().h(px(TITLE_BAR_HEIGHT)).flex_shrink_0();
        if self.settings.is_some() {
            let nav = self.sidebar(cx);
            return div()
                .size_full()
                .flex()
                .flex_col()
                .child(header)
                .child(nav)
                .into_any();
        }
        if compact {
            return div()
                .id("project-rail")
                .debug_selector(|| "project-rail".into())
                .role(Role::Navigation)
                .aria_label("Project shortcuts")
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .overflow_hidden()
                .when(!cfg!(target_os = "macos"), |d| d.child(header))
                .child(self.project_rail_compact_actions(cx))
                .child(div().min_h(px(8.)).flex_1())
                .child(
                    div().w_full().py(px(6.)).flex().justify_center().child(
                        icon_button("rail-settings", "Settings", "settings")
                            .size(px(32.))
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.open_settings(crate::settings::Section::General, w, cx)
                            })),
                    ),
                )
                .into_any();
        }
        self.prepare_project_rail(cx);
        let owner = cx.weak_entity();
        let rows = list(
            self.sidebar.project_rail_list.state.clone(),
            move |ix, _, cx| {
                owner
                    .update(cx, |this, cx| this.project_rail_list_row(ix, cx))
                    .unwrap_or_else(|_| div().into_any())
            },
        )
        .size_full();
        div()
            .id("project-rail")
            .debug_selector(|| "project-rail".into())
            .role(Role::Navigation)
            .aria_label("Projects")
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .when(!self.classic_titlebar_spans_window(cx), |d| d.child(header))
            .child(self.original_rail_navigation(cx))
            .child(
                div()
                    .id("project-rail-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(rows),
            )
            .children(self.live_agents_preview(cx))
            .child(self.app_update_footer(cx))
            .child(self.project_rail_footer(cx))
            .into_any_element()
    }
    fn prepare_project_rail(&mut self, cx: &App) {
        let built_for = (
            self.workspace.rail_revision(),
            self.workspace.preferences.monos,
        );
        if self.sidebar.project_rail_list.built_for != Some(built_for) {
            let rows = self.project_rail_rows();
            self.sidebar.project_rail_list.set_rows(rows, built_for);
        }
        let monos = self
            .monos
            .as_ref()
            .map_or(0, |monos| monos.read(cx).count());
        self.sidebar.project_rail_list.set_monos(monos);
    }
    fn project_rail_rows(&self) -> Vec<ProjectRailRow> {
        let mut rows = Vec::new();
        if self.workspace.preferences.monos {
            rows.push(ProjectRailRow::Monos);
        }
        let projects = self.workspace.projects();
        let pinned: Vec<_> = projects
            .iter()
            .filter(|p| self.workspace.project_rail_pinned().contains(*p))
            .cloned()
            .collect();
        if !pinned.is_empty() {
            rows.push(ProjectRailRow::Heading("Pinned"));
            rows.extend(pinned.into_iter().map(|path| ProjectRailRow::Project {
                path,
                grouped: false,
            }));
            rows.push(ProjectRailRow::Gap);
        }
        if !self.workspace.project_rail_groups().is_empty() {
            rows.push(ProjectRailRow::Heading("Groups"));
            for group in self.workspace.project_rail_groups() {
                let items: Vec<_> = projects
                    .iter()
                    .filter(|p| {
                        !self.workspace.project_rail_pinned().contains(*p)
                            && self.workspace.project_rail_assignments().get(*p) == Some(&group.id)
                    })
                    .cloned()
                    .collect();
                rows.push(ProjectRailRow::Group(group.id.clone()));
                if !group.collapsed {
                    rows.extend(items.into_iter().map(|path| ProjectRailRow::Project {
                        path,
                        grouped: true,
                    }));
                }
            }
            rows.push(ProjectRailRow::Gap);
        }
        rows.push(ProjectRailRow::Heading("Projects"));
        let mut count = 0;
        for path in projects {
            let grouped = self
                .workspace
                .project_rail_assignments()
                .get(path)
                .is_some_and(|id| {
                    self.workspace
                        .project_rail_groups()
                        .iter()
                        .any(|g| &g.id == id)
                });
            if !self.workspace.project_rail_pinned().contains(path) && !grouped {
                count += 1;
                rows.push(ProjectRailRow::Project {
                    path: path.clone(),
                    grouped: false,
                });
            }
        }
        if count == 0 && self.workspace.project_rail_groups().is_empty() {
            rows.push(ProjectRailRow::Empty);
        }
        rows.push(ProjectRailRow::Gap);
        rows
    }
    fn project_rail_list_row(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.sidebar.project_rail_list.rows.get(ix).cloned() else {
            return div().into_any();
        };
        let row_gap = matches!(
            self.sidebar.project_rail_list.rows.get(ix + 1),
            Some(ProjectRailRow::Project { .. })
        );
        match row {
            ProjectRailRow::Monos => self
                .monos
                .clone()
                .map(|m| m.update(cx, |m, cx| m.project_navigation_rail(false, cx)))
                .unwrap_or_else(|| div().into_any()),
            ProjectRailRow::Heading(label) => self.project_rail_heading(label, cx),
            ProjectRailRow::Project { path, grouped } => {
                self.project_rail_row(ix, path, grouped, row_gap, cx)
            }
            ProjectRailRow::Group(id) => self.project_rail_group_header(id, cx),
            ProjectRailRow::Gap => div().h(px(8.)).into_any(),
            ProjectRailRow::Empty => div()
                .px_4()
                .pb_1()
                .text_size(px(11.))
                .line_height(px(13.75))
                .text_color(content(0.4))
                .child("No projects yet")
                .into_any(),
        }
    }
    fn project_rail_heading(&self, label: &'static str, cx: &mut Context<Self>) -> AnyElement {
        div()
            .debug_selector(move || format!("rail-heading-{}", label.to_lowercase()))
            .w_full()
            .h(px(30.))
            .pl(px(10.))
            .pr_3()
            .pt_1()
            .pb(px(6.))
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_1()
                    .text_size(px(12.))
                    .line_height(px(20.))
                    .text_color(content(0.5))
                    .child(label),
            )
            .when(label == "Groups", |d| {
                d.child(
                    icon_button("rail-new-project-group", "New project group", "folder-tree")
                        .size(px(20.))
                        .on_click(cx.listener(|this, e: &gpui::ClickEvent, w, cx| {
                            let id = this.create_project_rail_group(None, cx);
                            this.open_menu(
                                MenuTarget::ProjectRailGroup(id),
                                Anchor::Point(e.position()),
                                w,
                                cx,
                            );
                        })),
                )
            })
            .when(label == "Projects", |d| {
                let anchor = AnchorSlot::default();
                d.child(
                    icon_button("rail-open-project", "Open project", "plus")
                        .debug_selector(|| "rail-open-project".into())
                        .child(anchor.probe())
                        .aria_expanded(self.menu_open(&MenuTarget::ProjectRailAdd))
                        .size(px(20.))
                        .when(self.menu_open(&MenuTarget::ProjectRailAdd), |d| {
                            d.bg(content(0.08)).text_color(content(1.))
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.menu_open(&MenuTarget::ProjectRailAdd) {
                                this.close_menu(cx);
                            } else {
                                this.open_menu(
                                    MenuTarget::ProjectRailAdd,
                                    Anchor::Slot(anchor.clone()),
                                    window,
                                    cx,
                                );
                            }
                        })),
                )
            })
            .into_any()
    }
    fn project_rail_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .py_2()
            .pl(px(6.))
            .pr_2()
            .flex_shrink_0()
            .children(
                self.github_star_prompt(cx)
                    .map(|prompt| div().mb_1().child(prompt)),
            )
            .child(
                div()
                    .id("rail-settings")
                    .debug_selector(|| "rail-settings".into())
                    .role(Role::Button)
                    .aria_label("Settings")
                    .cursor_pointer()
                    .h(px(32.))
                    .px_2()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(content(0.5))
                    .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                    .child(icon("settings", 16.).text_color(content(0.35)))
                    .child(div().flex_1().child("Settings"))
                    .child(
                        div()
                            .font_weight(FontWeight::NORMAL)
                            .text_size(px(11.))
                            .text_color(content(0.4))
                            .children(
                                commands::SETTINGS.label(&self.workspace.preferences.keybindings),
                            ),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_settings(crate::settings::Section::General, window, cx)
                    })),
            )
            .into_any()
    }
    fn original_rail_navigation(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .pl(px(6.))
            .pr_2()
            .pt(px(2.))
            .pb_2()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_px()
            .when(self.workspace.sidebar_search_visible, |d| {
                d.child(
                    div()
                        .id("rail-search")
                        .debug_selector(|| "sidebar-search-field".into())
                        .group("rail-search")
                        .role(Role::Button)
                        .aria_label("Search")
                        .cursor_pointer()
                        .h(px(32.))
                        .mb(px(2.))
                        .px(px(6.))
                        .rounded_md()
                        .border_1()
                        .border_color(content(0.08))
                        .shadow(vec![
                            BoxShadow::new(px(0.), px(1.), rgba(0x0000001a).into())
                                .blur_radius(px(3.)),
                            BoxShadow::new(px(0.), px(1.), rgba(0x0000001a).into())
                                .blur_radius(px(2.))
                                .spread_radius(px(-1.)),
                        ])
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(content(0.5))
                        .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                        .child(icon("search", 16.).text_color(content(0.35)))
                        .child(div().flex_1().min_w_0().child("Search"))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(content(0.4))
                                .children(
                                    commands::SEARCH.label(&self.workspace.preferences.keybindings),
                                ),
                        )
                        .on_click(cx.listener(|this, _, w, cx| this.open_app_search(w, cx))),
                )
            })
            .children(
                [
                    ("Inbox", "inbox"),
                    ("Notes", "file"),
                    ("Automations", "zap"),
                ]
                .into_iter()
                .filter(|(label, _)| match *label {
                    "Inbox" => self.workspace.sidebar_inbox_visible,
                    "Notes" => {
                        self.workspace.preferences.notes && self.workspace.sidebar_notes_visible
                    }
                    "Automations" => self.workspace.sidebar_automations_visible,
                    _ => true,
                })
                .map(|(label, glyph)| {
                    let selected = self.app_view_label() == Some(label);
                    let unread = label == "Inbox"
                        && self
                            .inbox
                            .as_ref()
                            .is_some_and(|inbox| inbox.read(cx).unread_count() > 0);
                    sidebar_list::navigation_row(label, glyph, selected, unread)
                        .when(unread, |d| {
                            d.child(div().size(px(8.)).rounded_full().bg(accent_color()))
                        })
                        .on_click(cx.listener(move |this, _, w, cx| match label {
                            "Inbox" => this.open_inbox(w, cx),
                            "Notes" => this.open_notes(w, cx),
                            "Automations" => this.open_automations(w, cx),
                            _ => (),
                        }))
                }),
            )
            .into_any()
    }
    fn project_rail_compact_actions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        use classic_sidebar::ClassicSidebarTab;
        let workspace_active = self.session_nav_current(cx);
        let inbox_unread = self
            .inbox
            .as_ref()
            .is_some_and(|v| v.read(cx).unread_count() > 0);
        let tabs = ClassicSidebarTab::normalize(&self.workspace.classic_sidebar_tab_order);
        let mono_rail =
            if self.workspace.preferences.rail_monos_pinned && self.workspace.preferences.monos {
                self.monos
                    .clone()
                    .filter(|m| m.read(cx).has_monos())
                    .map(|m| m.update(cx, |m, cx| m.project_navigation_rail(true, cx)))
            } else {
                None
            };
        let active_mono = self
            .monos
            .as_ref()
            .filter(|_| self.workspace.preferences.monos)
            .and_then(|manager| manager.read(cx).active_rail_badge(cx))
            .map(|(label, mascot, color, status)| {
                (
                    label,
                    crate::monos::avatar::avatar(&mascot, color, &status, 16., true),
                )
            });
        let (picker_label, picker_mark) = active_mono.map_or_else(
            || {
                (
                    format!(
                        "Switch project, {}",
                        self.project_label(&self.workspace.project, cx)
                    ),
                    self.project_mark(&self.workspace.project, 16., cx),
                )
            },
            |(name, mark)| (format!("Switch project, current mono {name}"), mark),
        );
        div()
            .w_full()
            .py(px(6.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.))
            .when_some(mono_rail, |d, monos| {
                d.child(monos)
                    .child(div().w(px(24.)).h(px(1.)).bg(content(0.07)))
            })
            .child(
                div()
                    .id("rail-current-project")
                    .debug_selector(|| "rail-current-project".into())
                    .role(Role::Button)
                    .aria_label(picker_label)
                    .aria_expanded(self.menu_open(&MenuTarget::CompactProjectPicker))
                    .size(px(32.))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(content(0.1)))
                    .child(picker_mark)
                    .on_click(cx.listener(|this, e: &gpui::ClickEvent, w, cx| {
                        if this.menu_open(&MenuTarget::CompactProjectPicker) {
                            this.close_menu(cx);
                        } else {
                            this.open_menu(
                                MenuTarget::CompactProjectPicker,
                                Anchor::Point(e.position()),
                                w,
                                cx,
                            )
                        }
                    })),
            )
            .children(tabs.into_iter().map(|tab| {
                let glyph = match tab {
                    ClassicSidebarTab::Sessions => "chatting",
                    ClassicSidebarTab::Files => "file-script",
                    ClassicSidebarTab::Changes => "git-branch",
                };
                let selected = workspace_active
                    && self.workspace.sidebar_visible
                    && self.classic_sidebar_tab == tab;
                let changed = tab == ClassicSidebarTab::Changes
                    && self
                        .git
                        .read(cx)
                        .stats()
                        .is_some_and(|s| s.files > 0 || s.additions > 0 || s.deletions > 0);
                icon_button(
                    match tab {
                        ClassicSidebarTab::Sessions => "rail-workspace-sessions",
                        ClassicSidebarTab::Files => "rail-workspace-files",
                        ClassicSidebarTab::Changes => "rail-workspace-changes",
                    },
                    tab.label(),
                    glyph,
                )
                .debug_selector(move || format!("rail-workspace-{}", tab.id()))
                .role(Role::Tab)
                .aria_selected(selected)
                .size(px(32.))
                .relative()
                .when(selected, |d| d.bg(content(0.1)))
                .when(changed, |d| {
                    d.child(
                        div()
                            .absolute()
                            .right(px(6.))
                            .top(px(6.))
                            .size(px(6.))
                            .rounded_full()
                            .bg(accent_color()),
                    )
                })
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.leave_app_views(cx);
                    this.leave_app_search(cx);
                    if let Some(m) = &this.monos {
                        m.update(cx, |m, cx| m.close(cx));
                    }
                    this.select_classic_sidebar_tab(tab, w, cx);
                    this.projects_frame.update(cx, |_, cx| cx.notify());
                }))
            }))
            .child(
                icon_button("rail-global-search", "Search", "search")
                    .size(px(32.))
                    .when(self.app_search.is_some(), |d| d.bg(content(0.1)))
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.app_search.is_some() {
                            this.close_app_search(w, cx)
                        } else {
                            this.open_app_search(w, cx)
                        }
                    })),
            )
            .children(
                [
                    (
                        workspace::AppView::Inbox,
                        self.workspace.sidebar_inbox_visible,
                    ),
                    (
                        workspace::AppView::Notes,
                        self.workspace.preferences.notes && self.workspace.sidebar_notes_visible,
                    ),
                    (
                        workspace::AppView::Automations,
                        self.workspace.sidebar_automations_visible,
                    ),
                ]
                .into_iter()
                .filter(|(_, v)| *v)
                .map(|(view, _)| {
                    let selected = self.app_view_label() == Some(view.label());
                    let glyph = if view == workspace::AppView::Notes {
                        "sticky-note"
                    } else {
                        view.icon()
                    };
                    icon_button(
                        match view {
                            workspace::AppView::Inbox => "rail-inbox",
                            workspace::AppView::Notes => "rail-notes",
                            workspace::AppView::Automations => "rail-automations",
                        },
                        view.label(),
                        glyph,
                    )
                    .size(px(32.))
                    .relative()
                    .when(selected, |d| d.bg(content(0.1)))
                    .when(view == workspace::AppView::Inbox && inbox_unread, |d| {
                        d.child(
                            div()
                                .absolute()
                                .right(px(6.))
                                .top(px(6.))
                                .size(px(6.))
                                .rounded_full()
                                .bg(accent_color()),
                        )
                    })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if this.app_view_label() == Some(view.label()) {
                            this.close_app_view(w, cx);
                        } else {
                            match view {
                                workspace::AppView::Inbox => this.open_inbox(w, cx),
                                workspace::AppView::Notes => this.open_notes(w, cx),
                                workspace::AppView::Automations => this.open_automations(w, cx),
                            }
                        }
                    }))
                }),
            )
            .into_any()
    }
    fn project_rail_group_header(&mut self, id: String, cx: &mut Context<Self>) -> AnyElement {
        let Some(group) = self
            .workspace
            .project_rail_groups()
            .iter()
            .find(|g| g.id == id)
        else {
            return div().into_any();
        };
        let name = group.name.clone();
        let collapsed = group.collapsed;
        let context = id.clone();
        let options = id.clone();
        let drag_id = id.clone();
        let bounds = self
            .sidebar
            .project_rail_list
            .group_bounds
            .entry(id.clone())
            .or_default()
            .clone();
        let now = crate::motion::now(cx);
        let offset = self.project_rail_item_offset(&id, true, now);
        let dragging = self.project_rail_item_raised(&id, true, now);
        let color = group
            .custom_color
            .as_ref()
            .and_then(|c| crate::theme::parse_hex(c))
            .or_else(|| {
                group
                    .color_index
                    .and_then(|i| monocode_core::project_appearance::COLORS.get(i).copied())
            });
        let appearance = monocode_core::project_appearance::ProjectAppearance {
            color,
            mascot: group.mascot.clone(),
            ..Default::default()
        };
        let row = div()
            .w_full()
            .px_2()
            .child(
                div()
                    .id(SharedString::from(format!("rail-group-{id}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("rail-group-{id}")
                    })
                    .group("project-rail-group")
                    .role(Role::Button)
                    .aria_label(name.clone())
                    .aria_expanded(!collapsed)
                    .h(px(32.))
                    .px_2()
                    .rounded_md()
                    .relative()
                    .top(px(offset))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(content(1.))
                    .opacity(0.65)
                    .when(!collapsed, |d| d.bg(content(0.05)))
                    .hover(|s| s.bg(content(0.08)).opacity(1.))
                    .child(
                        div()
                            .size(px(16.))
                            .flex_shrink_0()
                            .relative()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(collapsed, |d| {
                                d.child(
                                    div()
                                        .group_hover("project-rail-group", |s| s.invisible())
                                        .child(crate::project_settings::project_icon(
                                            &appearance,
                                            &id,
                                            12.,
                                        )),
                                )
                            })
                            .child(
                                icon(
                                    if collapsed {
                                        "chevron-right"
                                    } else {
                                        "chevron-down"
                                    },
                                    14.,
                                )
                                .when(collapsed, |d| {
                                    d.invisible()
                                        .group_hover("project-rail-group", |s| s.visible())
                                })
                                .absolute()
                                .left(px(1.))
                                .top(px(1.)),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .group_hover("project-rail-group", |s| s.pr(px(24.)))
                            .child(name),
                    )
                    .child(
                        div()
                            .absolute()
                            .right_1()
                            .top(px(4.))
                            .invisible()
                            .group_hover("project-rail-group", |s| s.visible())
                            .child(
                                icon_button(
                                    "rail-group-options",
                                    "Group options",
                                    "more-horizontal",
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(
                                    move |this, e: &gpui::ClickEvent, w, cx| {
                                        cx.stop_propagation();
                                        this.open_menu(
                                            MenuTarget::ProjectRailGroup(options.clone()),
                                            Anchor::Point(e.position()),
                                            w,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(bounds.probe())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.start_project_rail_drag(drag_id.clone(), true, event, window, cx)
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, e: &MouseDownEvent, w, cx| {
                            cx.stop_propagation();
                            this.open_menu(
                                MenuTarget::ProjectRailGroup(context.clone()),
                                Anchor::Point(e.position),
                                w,
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if std::mem::take(&mut this.sidebar.project_rail_list.skip_click) {
                            return;
                        }
                        this.workspace.toggle_project_rail_group_collapsed(&id);
                        this.save(cx);
                        this.projects_frame.update(cx, |_, cx| cx.notify());
                    })),
            )
            .into_any();
        if dragging {
            gpui::deferred(row).with_priority(1).into_any()
        } else {
            row
        }
    }
    pub(in crate::shell) fn project_rail_group_controls(
        &self,
        id: &str,
        events: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::project_settings::AppearanceControls> {
        use crate::project_settings::{AppearanceControls, Event};
        let group = self
            .workspace
            .project_rail_groups()
            .iter()
            .find(|g| g.id == id)
            .cloned()
            .unwrap_or_default();
        let color = group
            .custom_color
            .as_ref()
            .and_then(|c| crate::theme::parse_hex(c))
            .or_else(|| {
                group
                    .color_index
                    .and_then(|i| monocode_core::project_appearance::COLORS.get(i).copied())
            });
        let appearance = monocode_core::project_appearance::ProjectAppearance {
            name: group.name,
            color,
            mascot: group.mascot,
            ..Default::default()
        };
        let controls =
            cx.new(|cx| AppearanceControls::new(id.into(), appearance, cx).for_project_group());
        let id = id.to_owned();
        events.push(cx.subscribe_in(
            &controls,
            window,
            move |this, _, event: &Event, window, cx| match event {
                Event::Changed(appearance) => {
                    this.workspace.update_project_rail_group(&id, |group| {
                        if !appearance.name.trim().is_empty() {
                            group.name = appearance.name.trim().into();
                        }
                        group.mascot = appearance.mascot.clone();
                        group.color_index = appearance.color.and_then(|c| {
                            monocode_core::project_appearance::COLORS
                                .iter()
                                .position(|v| *v == c)
                        });
                        group.custom_color = appearance
                            .color
                            .filter(|_| group.color_index.is_none())
                            .map(|c| format!("#{c:06x}"));
                    });
                    this.save(cx);
                    this.projects_frame.update(cx, |_, cx| cx.notify());
                }
                Event::Close => {
                    this.close_menu(cx);
                    this.focus_workspace(window, cx);
                }
            },
        ));
        controls
    }
    fn project_rail_row(
        &mut self,
        ix: usize,
        path: String,
        grouped: bool,
        row_gap: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ix = self
            .workspace
            .projects()
            .iter()
            .position(|p| p == &path)
            .unwrap_or(ix);
        let selected = self.workspace.project == path && self.session_nav_current(cx);
        let label = self.project_label(&path, cx);
        let tooltip = label.clone();
        let menu_path = path.clone();
        let options_path = path.clone();
        let pin_path = path.clone();
        let drag_path = path.clone();
        let pinned = self.workspace.project_rail_pinned().contains(&path);
        let now = crate::motion::now(cx);
        let offset = self.project_rail_project_offset(&path, now);
        let raised = self.project_rail_project_raised(&path, now);
        let reordering = self.project_rail_reordering();
        let bounds = self
            .sidebar
            .project_rail_list
            .bounds
            .entry(path.clone())
            .or_default()
            .clone();
        self.queue_project_rail_stats(&path, cx);
        let stats = self
            .sidebar
            .project_rail_stats
            .values
            .get(&path)
            .and_then(Option::as_ref)
            .cloned();
        let appearance = self.appearance(&path, cx);
        let seed = basename(&path);
        let mark = if appearance.logo.is_some() {
            self.project_mark(&path, 16., cx)
        } else {
            crate::project_settings::project_icon_moving(
                &appearance,
                &seed,
                12.,
                self.project_has_background_work(&path),
            )
        };
        let row = div()
            .id(("rail-project", ix))
            .debug_selector(move || format!("rail-project-{ix}"))
            .h(px(if row_gap { 33. } else { 32. }))
            .pl(px(6.))
            .pr_2()
            .when(row_gap, |d| d.pb_px())
            .when(grouped, |d| d.px_3())
            .child(
                div()
                    .id(("rail-project-button", ix))
                    .debug_selector(move || format!("rail-project-button-{ix}"))
                    .group("project-rail-row")
                    .role(Role::Button)
                    .aria_label(format!("Switch project, {label}"))
                    .aria_description(path.clone())
                    .aria_selected(selected)
                    .cursor_pointer()
                    .size_full()
                    .relative()
                    .top(px(offset))
                    .px_2()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(content(1.))
                    .opacity(if selected { 1. } else { 0.65 })
                    .when(selected, |d| d.bg(content(0.1)))
                    .hover(|s| s.bg(content(0.08)).opacity(1.))
                    .child(
                        div()
                            .size(px(16.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!reordering, |d| {
                                d.group_hover("project-rail-row", |s| s.invisible())
                            })
                            .child(mark),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(!reordering, |d| {
                                d.group_hover("project-rail-row", |s| s.pr(px(24.)))
                            })
                            .child(label),
                    )
                    .when_some(stats, |d, stats| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .gap_1()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_features(tabular())
                                .when(!reordering, |d| {
                                    d.group_hover("project-rail-row", |s| s.invisible())
                                })
                                .when(stats.additions > 0, |d| {
                                    d.child(
                                        div()
                                            .text_color(crate::theme::diff_foreground(true))
                                            .child(format!("+{}", format_integer(stats.additions))),
                                    )
                                })
                                .when(stats.deletions > 0, |d| {
                                    d.child(
                                        div()
                                            .text_color(crate::theme::diff_foreground(false))
                                            .child(format!("-{}", format_integer(stats.deletions))),
                                    )
                                }),
                        )
                    })
                    .when(!reordering, |d| {
                        d.child(
                            div()
                                .absolute()
                                .left_2()
                                .top(px(8.))
                                .invisible()
                                .group_hover("project-rail-row", |s| s.visible())
                                .child(
                                    icon_button(
                                        "rail-pin-project",
                                        if pinned {
                                            "Unpin project"
                                        } else {
                                            "Pin project"
                                        },
                                        if pinned { "pin-off" } else { "pin" },
                                    )
                                    .size(px(16.))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_project_rail_pin(&pin_path, cx);
                                        },
                                    )),
                                ),
                        )
                        .child(
                            div()
                                .absolute()
                                .right_1()
                                .top(px(4.))
                                .invisible()
                                .group_hover("project-rail-row", |s| s.visible())
                                .child(
                                    icon_button(
                                        "rail-project-options",
                                        "Project options",
                                        "more-horizontal",
                                    )
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        move |this, e: &gpui::ClickEvent, window, cx| {
                                            cx.stop_propagation();
                                            this.open_menu(
                                                MenuTarget::Project {
                                                    path: options_path.clone(),
                                                    rail: true,
                                                },
                                                Anchor::Point(e.position()),
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                                ),
                        )
                    })
                    .child(bounds.probe())
                    .tooltip(move |_, cx| cx.new(|_| ProjectTooltip(tooltip.clone())).into())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if std::mem::take(&mut this.sidebar.project_rail_list.skip_click) {
                            return;
                        }
                        this.select_project(path.clone(), window, cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                            this.start_project_rail_drag(drag_path.clone(), false, e, window, cx);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                            this.open_menu(
                                MenuTarget::Project {
                                    path: menu_path.clone(),
                                    rail: true,
                                },
                                Anchor::Point(e.position),
                                window,
                                cx,
                            );
                            cx.stop_propagation();
                        }),
                    ),
            )
            .into_any_element();
        if raised {
            gpui::deferred(row).with_priority(1).into_any()
        } else {
            row
        }
    }
    pub(in crate::shell) fn reveal_active_project_rail(&self) {
        if let Some(ix) = self.sidebar.project_rail_list.rows.iter().position(
            |row| matches!(row,ProjectRailRow::Project {path,..} if path==&self.workspace.project),
        ) {
            self.sidebar
                .project_rail_list
                .state
                .scroll_to_reveal_item(ix);
        }
    }
    pub(in crate::shell) fn toggle_project_rail_pin(&mut self, path: &str, cx: &mut Context<Self>) {
        self.workspace.toggle_project_rail_pin(path);
        self.save(cx);
        self.projects_frame.update(cx, |_, cx| cx.notify());
    }
    pub(in crate::shell) fn assign_project_rail_group(
        &mut self,
        path: &str,
        group: &str,
        cx: &mut Context<Self>,
    ) {
        self.workspace
            .assign_project_rail_group(path, (!group.is_empty()).then_some(group));
        self.save(cx);
        self.projects_frame.update(cx, |_, cx| cx.notify());
    }
    pub(in crate::shell) fn create_project_rail_group(
        &mut self,
        path: Option<&str>,
        cx: &mut Context<Self>,
    ) -> String {
        let id = format!(
            "group-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        self.workspace.create_project_rail_group(
            path,
            workspace::ProjectRailGroup {
                id: id.clone(),
                name: "New group".into(),
                ..Default::default()
            },
        );
        self.save(cx);
        self.projects_frame.update(cx, |_, cx| cx.notify());
        id
    }
    fn project_rail_item_offset(&self, id: &str, group: bool, now: Instant) -> f32 {
        if let Some(drag) = &self.sidebar.project_rail_drag
            && drag.group == group
            && drag.path == id
            && drag.active
        {
            return drag.offset.as_f32();
        }
        self.sidebar
            .project_rail_list
            .shifts
            .at(&rail_shift_key(id, group), now)
    }
    fn project_rail_project_offset(&self, path: &str, now: Instant) -> f32 {
        let project = self.project_rail_item_offset(path, false, now);
        if self.workspace.project_rail_pinned().contains(path) {
            return project;
        }
        project
            + self
                .workspace
                .project_rail_assignments()
                .get(path)
                .map_or(0., |group| self.project_rail_item_offset(group, true, now))
    }
    fn project_rail_item_raised(&self, id: &str, group: bool, now: Instant) -> bool {
        let key = rail_shift_key(id, group);
        self.sidebar
            .project_rail_drag
            .as_ref()
            .is_some_and(|drag| drag.active && drag.group == group && drag.path == id)
            || self.sidebar.project_rail_list.settling.as_ref() == Some(&key)
                && self
                    .sidebar
                    .project_rail_list
                    .shifts
                    .get(&key)
                    .is_some_and(|shift| !shift.done(now))
    }
    fn project_rail_project_raised(&self, path: &str, now: Instant) -> bool {
        self.project_rail_item_raised(path, false, now)
            || !self.workspace.project_rail_pinned().contains(path)
                && self
                    .workspace
                    .project_rail_assignments()
                    .get(path)
                    .is_some_and(|id| self.project_rail_item_raised(id, true, now))
    }
    fn project_rail_reordering(&self) -> bool {
        self.sidebar
            .project_rail_drag
            .as_ref()
            .is_some_and(|drag| drag.active)
    }
    pub(in crate::shell) fn project_rail_animating(&self, now: Instant) -> bool {
        self.layout_mode().is_classic()
            && self.workspace.project_rail_open
            && self.sidebar.project_rail_list.shifts.moving(now)
    }
    fn start_project_rail_drag(
        &mut self,
        id: String,
        group: bool,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Keep Escape on the workspace while a div row is being dragged, as it
        // is for the rail's buttons.
        window.focus(&self.focus, cx);
        let now = crate::motion::now(cx);
        let items: Vec<(String, Bounds<Pixels>)> = if group {
            self.workspace
                .project_rail_groups()
                .iter()
                .filter_map(|candidate| {
                    let mut bounds = self
                        .sidebar
                        .project_rail_list
                        .group_bounds
                        .get(&candidate.id)?
                        .get()?;
                    if !candidate.collapsed {
                        for path in self.workspace.projects() {
                            if !self.workspace.project_rail_pinned().contains(path)
                                && self.workspace.project_rail_assignments().get(path)
                                    == Some(&candidate.id)
                                && let Some(row) = self
                                    .sidebar
                                    .project_rail_list
                                    .bounds
                                    .get(path)
                                    .and_then(AnchorSlot::get)
                            {
                                bounds.size.height =
                                    bounds.size.height.max(row.bottom() - bounds.top());
                            }
                        }
                    }
                    let offset = self.project_rail_item_offset(&candidate.id, true, now);
                    bounds.origin.y -= px(offset);
                    Some((candidate.id.clone(), bounds))
                })
                .collect()
        } else {
            self.workspace
                .projects()
                .iter()
                .filter(|path| self.workspace.project_rail_peers(path, &id))
                .filter_map(|path| {
                    let mut bounds = self.sidebar.project_rail_list.bounds.get(path)?.get()?;
                    bounds.origin.y -= px(self.project_rail_project_offset(path, now));
                    Some((path.clone(), bounds))
                })
                .collect()
        };
        let Some(from) = items.iter().position(|(path, _)| *path == id) else {
            return;
        };
        // A new press finishes any previous settling.
        self.sidebar.project_rail_list.shifts.clear();
        self.sidebar.project_rail_list.settling = None;
        self.sidebar.project_rail_list.skip_click = false;
        self.sidebar.project_rail_drag = Some(ProjectRailDrag {
            path: id,
            group,
            order: items.iter().map(|(id, _)| id.clone()).collect(),
            bounds: items.into_iter().map(|(_, bounds)| bounds).collect(),
            from,
            to: from,
            origin: event.position,
            offset: px(0.),
            active: false,
        });
    }
    pub(in crate::shell) fn move_project_rail_drag(
        &mut self,
        event: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.cancel_project_rail_drag(cx);
            return;
        }
        let Some(drag) = &mut self.sidebar.project_rail_drag else {
            return;
        };
        let offset = event.position.y - drag.origin.y;
        if !drag.active && offset.abs() < reorder::THRESHOLD {
            return;
        }
        drag.active = true;
        self.sidebar.project_rail_list.skip_click = true;
        let slots: Vec<_> = (0..drag.order.len())
            .map(|to| drag.layout(to)[drag.from] - drag.bounds[drag.from].top())
            .collect();
        let (offset, to) = reorder::locate(&slots, offset);
        drag.offset = offset;
        if drag.to != to {
            drag.to = to;
            let starts = drag.layout(to);
            let now = crate::motion::now(cx);
            for (ix, id) in drag.order.iter().enumerate() {
                if ix == drag.from {
                    continue;
                }
                let target = (starts[ix] - drag.bounds[ix].top()).as_f32();
                self.sidebar.project_rail_list.shifts.retarget(
                    rail_shift_key(id, drag.group),
                    target,
                    cx.reduce_motion(),
                    now,
                );
            }
        }
        self.projects_frame.update(cx, |_, cx| cx.notify());
    }
    /// Notes whether session `id` has work running in the background, and
    /// redraws the rail when that changes.
    pub(in crate::shell) fn track_background_work(&mut self, id: i64, cx: &mut Context<Self>) {
        let work = self.sessions.view(id).and_then(|view| {
            let chat = view.read(cx);
            chat.has_background_work()
                .then(|| chat.summary().cwd.clone())
        });
        let changed = match work {
            Some(project) => {
                self.sidebar.background_work.insert(id, project.clone()) != Some(project)
            }
            None => self.sidebar.background_work.remove(&id).is_some(),
        };
        if changed {
            self.projects_frame.update(cx, |_, cx| cx.notify());
        }
    }
    fn project_has_background_work(&self, project: &str) -> bool {
        self.sidebar
            .background_work
            .iter()
            .any(|(id, path)| path == project && self.sessions.is_live(*id))
    }
    pub(in crate::shell) fn finish_project_rail_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.sidebar.project_rail_drag.take() else {
            return;
        };
        if !drag.active {
            return;
        }
        let mut reordered = drag.order.clone();
        let moved = reordered.remove(drag.from);
        reordered.insert(drag.to, moved);
        let starts = drag.layout(drag.to);
        let now = crate::motion::now(cx);
        let settling = drag.order.iter().enumerate().map(|(ix, id)| {
            let key = rail_shift_key(id, drag.group);
            let shown = if ix == drag.from {
                drag.offset.as_f32()
            } else {
                self.sidebar.project_rail_list.shifts.at(&key, now)
            };
            (key, (drag.bounds[ix].top() - starts[ix]).as_f32() + shown)
        });
        self.sidebar.project_rail_list.shifts.settle(
            settling.collect::<Vec<_>>(),
            cx.reduce_motion(),
            now,
        );
        self.sidebar.project_rail_list.settling = Some(rail_shift_key(&drag.path, drag.group));
        let subset: HashSet<String> = drag.order.iter().cloned().collect();
        if drag.group {
            self.workspace
                .reorder_project_rail_group_subset(&subset, reordered);
        } else {
            self.workspace.reorder_project_subset(&subset, reordered);
        }
        self.sidebar.project_rail_list.skip_click = true;
        self.save(cx);
        self.projects_frame.update(cx, |_, cx| cx.notify());
    }
    pub(in crate::shell) fn cancel_project_rail_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(drag) = self.sidebar.project_rail_drag.take() else {
            return false;
        };
        if drag.active {
            self.sidebar.project_rail_list.settling = Some(rail_shift_key(&drag.path, drag.group));
            let now = crate::motion::now(cx);
            let settling: Vec<_> = drag
                .order
                .iter()
                .enumerate()
                .map(|(ix, id)| {
                    let key = rail_shift_key(id, drag.group);
                    let shown = if ix == drag.from {
                        drag.offset.as_f32()
                    } else {
                        self.sidebar.project_rail_list.shifts.at(&key, now)
                    };
                    (key, shown)
                })
                .collect();
            self.sidebar
                .project_rail_list
                .shifts
                .settle(settling, cx.reduce_motion(), now);
            self.sidebar.project_rail_list.skip_click = true;
            self.projects_frame.update(cx, |_, cx| cx.notify());
        }
        true
    }
    fn queue_project_rail_stats(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.sidebar.project_rail_stats.values.contains_key(path)
            || path == "~"
            || is_remote_path(path)
        {
            return;
        }
        self.sidebar.project_rail_stats.queued.insert(path.into());
        if self.sidebar.project_rail_stats.deferred || self.sidebar.project_rail_stats.loading {
            return;
        }
        self.sidebar.project_rail_stats.deferred = true;
        let owner = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = owner.update(cx, |this, cx| {
                this.sidebar.project_rail_stats.deferred = false;
                this.load_project_rail_stats(cx);
            });
        });
    }
    fn load_project_rail_stats(&mut self, cx: &mut Context<Self>) {
        if self.sidebar.project_rail_stats.loading
            || self.sidebar.project_rail_stats.queued.is_empty()
        {
            return;
        }
        let paths: Vec<_> = self.sidebar.project_rail_stats.queued.drain().collect();
        self.sidebar.project_rail_stats.loading = true;
        let work = cx.background_executor().spawn(async move {
            paths
                .into_iter()
                .map(|path| {
                    let stats = monocode_core::scm::diff_stats(std::path::Path::new(&path)).ok();
                    (path, stats)
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let values = work.await;
            let _ = this.update(cx, |this, cx| {
                this.sidebar.project_rail_stats.loading = false;
                let mut changed = false;
                for (path, stats) in values {
                    let old = this
                        .sidebar
                        .project_rail_stats
                        .values
                        .insert(path, stats.clone());
                    changed |= old != Some(stats);
                }
                if changed {
                    this.projects_frame.update(cx, |_, cx| cx.notify());
                }
                this.load_project_rail_stats(cx);
            });
        })
        .detach();
    }
    pub(in crate::shell) fn sync_project_rail_git_stats(&mut self, cx: &mut Context<Self>) {
        let git = self.git.read(cx);
        if let Some(stats) = git.stats() {
            let followed = git.project().to_owned();
            self.sidebar
                .project_rail_stats
                .values
                .insert(followed, Some(stats));
            if self.layout_mode().is_classic() {
                self.projects_frame.update(cx, |_, cx| cx.notify());
            }
        }
    }

    /// Only the checkout the git observer follows gets change events; the
    /// other rows are reread from here, and rows of removed projects dropped.
    pub(in crate::shell) fn refresh_project_rail_stats(&mut self, cx: &mut Context<Self>) {
        let projects = self.workspace.projects();
        self.sidebar
            .project_rail_stats
            .values
            .retain(|path, _| projects.contains(path));
        if !self.window_active
            || !self.layout_mode().is_classic()
            || !self.workspace.project_rail_open
            || self.settings.is_some()
        {
            return;
        }
        let followed = self.git.read(cx).project();
        let stale: Vec<_> = self
            .sidebar
            .project_rail_stats
            .values
            .keys()
            .filter(|path| path.as_str() != followed)
            .cloned()
            .collect();
        self.sidebar.project_rail_stats.queued.extend(stale);
        self.load_project_rail_stats(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::locked;
    use gpui::{EntityInputHandler, TestAppContext, VisualTestContext, size};
    use gpui::{MouseButton, px};
    use monocode_core::transcript::Role as RowRole;

    /// A project's rail mascot moves while one of its sessions has work
    /// running in the background, and stops when that work ends.
    #[gpui::test]
    fn a_project_with_background_work_is_marked_until_it_ends(cx: &mut TestAppContext) {
        use crate::runtime::Update;
        use monocode_core::provider::BackgroundTask;

        let (window, a, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let apply = |visual: &mut VisualTestContext, tasks: Vec<BackgroundTask>| {
            window
                .update(visual, |shell, _, cx| {
                    shell.sessions[&a].update(cx, |chat, cx| {
                        let mut update = Update::status("Waiting for background tasks…");
                        update.background = Some(tasks);
                        chat.apply_background_update_for_test(update, cx)
                    });
                })
                .unwrap();
            visual.run_until_parked();
        };
        let marked = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |shell, cx| {
                    let project = shell.sessions[&a].read(cx).summary().cwd.clone();
                    shell.project_has_background_work(&project)
                })
                .unwrap()
        };
        assert!(!marked(visual));
        apply(
            visual,
            vec![BackgroundTask {
                id: "watcher".into(),
                description: "Watch the build".into(),
                agent: false,
                command: Some("npm run dev".into()),
                started_at: monocode_core::time::now_ms(),
            }],
        );
        assert!(marked(visual));
        apply(visual, Vec::new());
        assert!(!marked(visual));
    }

    fn git_command(root: &std::path::Path, args: &[&str]) -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .current_dir(root);
        command
    }

    #[test]
    fn project_rail_git_tests_isolate_git_config() {
        let command = git_command(std::path::Path::new("."), &["init", "-q"]);
        let envs: std::collections::HashMap<_, _> = command
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        assert_eq!(envs.get("GIT_CONFIG_GLOBAL"), Some(&"/dev/null"));
        assert_eq!(envs.get("GIT_CONFIG_NOSYSTEM"), Some(&"1"));
    }

    #[gpui::test]
    fn rail_counts_of_other_projects_follow_their_changes(cx: &mut TestAppContext) {
        let root = crate::shell::scratch_dir::ScratchDir::new("rail-stats");
        let init = git_command(&root, &["init", "-q"]).status().unwrap();
        assert!(init.success());
        let other = root.to_string_lossy().to_string();
        let (window, _, _) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.project_rail_open = true;
                shell.workspace.add_project(&other);
                shell.queue_project_rail_stats(&other, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let additions = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |shell, _| {
                    shell.sidebar.project_rail_stats.values[&other]
                        .as_ref()
                        .map(|stats| stats.additions)
                })
                .unwrap()
        };
        assert_eq!(additions(cx), Some(0));
        let frame = window
            .read_with(cx, |shell, _| shell.projects_frame.clone())
            .unwrap();
        let notified = std::rc::Rc::new(std::cell::Cell::new(0));
        let _watch = cx.update({
            let notified = notified.clone();
            |cx| cx.observe(&frame, move |_, _| notified.set(notified.get() + 1))
        });
        let refresh = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, cx| {
                    assert!(!shell.sidebar.project_rail_stats.loading);
                    shell.refresh_project_rail_stats(cx);
                    shell.sidebar.project_rail_stats.loading
                })
                .unwrap()
        };
        std::fs::write(root.join("new.txt"), "one\ntwo\n").unwrap();
        window
            .update(cx, |shell, _, _| shell.window_active = false)
            .unwrap();
        assert!(!refresh(cx), "an inactive window reads no stats");
        cx.run_until_parked();
        assert_eq!(additions(cx), Some(0));
        window
            .update(cx, |shell, _, _| shell.window_active = true)
            .unwrap();
        assert!(refresh(cx));
        cx.run_until_parked();
        assert_eq!(additions(cx), Some(2));
        let after_change = notified.get();
        assert!(after_change > 0);
        assert!(refresh(cx));
        cx.run_until_parked();
        assert_eq!(
            notified.get(),
            after_change,
            "unchanged counts leave the rail alone"
        );
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.retain_projects(|path| path != &other);
                shell.refresh_project_rail_stats(cx);
                assert!(!shell.sidebar.project_rail_stats.values.contains_key(&other));
            })
            .unwrap();
    }

    #[gpui::test]
    fn rail_slots_of_removed_projects_are_dropped(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.prepare_project_rail(cx);
                for path in ["/work/another-project", "/work/monocode"] {
                    shell
                        .sidebar
                        .project_rail_list
                        .bounds
                        .insert(path.into(), Default::default());
                }
                shell
                    .workspace
                    .retain_projects(|p| p != "/work/another-project");
                shell.prepare_project_rail(cx);
                let kept: Vec<_> = shell.sidebar.project_rail_list.bounds.keys().collect();
                assert_eq!(kept, ["/work/monocode"]);
            })
            .unwrap();
    }

    #[gpui::test]
    fn original_layout_keeps_project_icons_when_sessions_are_hidden(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(1500.), px(900.)));
        window
            .update(visual, |shell, _, cx| shell.toggle_layout(cx))
            .unwrap();
        visual.run_until_parked();
        let projects = visual.debug_bounds("project-rail-frame").unwrap();
        let sessions = visual.debug_bounds("sidebar-frame").unwrap();
        let main = visual.debug_bounds("main-pane-frame").unwrap();
        assert_eq!(projects.left(), px(0.));
        assert_eq!(sessions.left(), projects.right());
        assert_eq!(main.left(), sessions.right());
        let grip = visual.debug_bounds("project-rail-resize").unwrap().center();
        let end = grip + gpui::point(px(28.), px(0.));
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        visual.run_until_parked();
        assert_eq!(
            visual
                .debug_bounds("project-rail-frame")
                .unwrap()
                .size
                .width,
            projects.size.width + px(28.)
        );
        assert_eq!(
            visual.debug_bounds("sidebar-frame").unwrap().size.width,
            sessions.size.width
        );
        let toggle = visual.debug_bounds("toggle-sidebar").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        assert_eq!(
            visual
                .debug_bounds("project-rail-frame")
                .unwrap()
                .size
                .width,
            px(48.)
        );
        assert!(visual.debug_bounds("sidebar-frame").is_some());
        window
            .update(visual, |shell, w, cx| shell.toggle_sidebar(w, cx))
            .unwrap();
        visual.run_until_parked();
        assert!(visual.debug_bounds("sidebar-frame").is_none());
        assert_eq!(
            visual
                .debug_bounds("project-rail-frame")
                .unwrap()
                .size
                .width,
            px(48.)
        );
        assert_eq!(
            visual.debug_bounds("main-pane-frame").unwrap().left(),
            px(48.)
        );
        window
            .update(visual, |shell, w, cx| {
                shell.open_settings(crate::settings::Section::Appearance, w, cx);
            })
            .unwrap();
        visual.run_until_parked();
        assert!(visual.debug_bounds("sidebar-frame").is_none());
        assert!(visual.debug_bounds("settings-nav-appearance").is_some());
        window
            .update(visual, |shell, w, cx| shell.close_settings(w, cx))
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            visual
                .debug_bounds("project-rail-frame")
                .unwrap()
                .size
                .width,
            px(48.)
        );
    }

    #[gpui::test]
    fn original_project_rail_reorders_groups_and_projects(cx: &mut TestAppContext) {
        cx.update(crate::shell::bind_keys);
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(1500.), px(900.)));
        window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.project_rail_open = true;
                shell.workspace.preferences.monos = false;
                shell.workspace.project = "/rail/a".into();
                shell.workspace.set_projects(
                    ["/rail/a", "/rail/b", "/rail/c", "/rail/d"]
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                );
                shell.workspace.set_project_rail_groups(
                    [("first", "First"), ("second", "Second")]
                        .into_iter()
                        .map(|(id, name)| workspace::ProjectRailGroup {
                            id: id.into(),
                            name: name.into(),
                            ..Default::default()
                        })
                        .collect(),
                );
                shell.workspace.set_project_rail_assignments(
                    [
                        ("/rail/a", "first"),
                        ("/rail/b", "first"),
                        ("/rail/c", "second"),
                        ("/rail/d", "second"),
                    ]
                    .into_iter()
                    .map(|(p, g)| (p.into(), g.into()))
                    .collect(),
                );
                shell.invalidate_chrome(cx);
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        let first = visual.debug_bounds("rail-group-first").unwrap();
        let second = visual.debug_bounds("rail-group-second").unwrap();
        let member = visual.debug_bounds("rail-project-button-0").unwrap();
        let delta = second.top() - first.top();
        visual.simulate_mouse_down(first.center(), MouseButton::Left, Default::default());
        window
            .update(visual, |shell, _, _| {
                let drag = shell
                    .sidebar
                    .project_rail_drag
                    .as_ref()
                    .expect("pressing a group header starts its reorder");
                assert_eq!(drag.path, "first");
                assert_eq!(drag.order, vec!["first", "second"]);
            })
            .unwrap();
        visual.simulate_mouse_move(second.center(), MouseButton::Left, Default::default());
        window
            .update(visual, |shell, _, _| {
                let drag = shell
                    .sidebar
                    .project_rail_drag
                    .as_ref()
                    .expect("drag survives pointer movement");
                assert!(drag.active);
                assert_eq!(drag.offset, delta);
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            visual.debug_bounds("rail-group-first").unwrap().top(),
            first.top() + delta
        );
        let moved = visual.debug_bounds("rail-project-button-0").unwrap();
        assert_eq!(
            moved.top(),
            member.top() + delta,
            "the group's members must travel with its header"
        );
        visual.simulate_mouse_up(second.center(), MouseButton::Left, Default::default());
        visual.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert_eq!(
                    shell
                        .workspace
                        .project_rail_groups()
                        .iter()
                        .map(|g| g.id.as_str())
                        .collect::<Vec<_>>(),
                    vec!["second", "first"]
                );
                assert!(
                    !shell.project_rail_animating(crate::motion::now(cx)),
                    "reduced motion must settle immediately"
                );
                assert!(shell.sidebar.project_rail_drag.is_none());
                assert_eq!(
                    shell.workspace.project_rail_assignments()["/rail/a"],
                    "first"
                );
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                let restored = workspace::Workspace::restore(Some(&saved), &[], "/rail/a");
                assert_eq!(restored.project_rail_groups()[0].id, "second");
                shell.focus_workspace(w, cx);
            })
            .unwrap();
        let a = visual.debug_bounds("rail-project-button-0").unwrap();
        let b = visual.debug_bounds("rail-project-button-1").unwrap();
        visual.simulate_mouse_down(a.center(), MouseButton::Left, Default::default());
        visual.simulate_mouse_move(b.center(), MouseButton::Left, Default::default());
        visual.simulate_mouse_up(b.center(), MouseButton::Left, Default::default());
        visual.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(
                    shell.workspace.projects(),
                    vec!["/rail/b", "/rail/a", "/rail/c", "/rail/d"]
                );
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                let restored = workspace::Workspace::restore(Some(&saved), &[], "/rail/a");
                assert_eq!(restored.projects(), shell.workspace.projects());
            })
            .unwrap();
        let second = visual.debug_bounds("rail-group-second").unwrap();
        let first = visual.debug_bounds("rail-group-first").unwrap();
        visual.simulate_mouse_down(second.center(), MouseButton::Left, Default::default());
        visual.simulate_mouse_move(first.center(), MouseButton::Left, Default::default());
        visual.simulate_keystrokes("escape");
        visual.simulate_mouse_up(first.center(), MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(
                    shell
                        .workspace
                        .project_rail_groups()
                        .iter()
                        .map(|g| g.id.as_str())
                        .collect::<Vec<_>>(),
                    vec!["second", "first"]
                );
                assert!(shell.sidebar.project_rail_drag.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn project_rail_virtualizes_projects_without_loading_their_sessions(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = crate::shell::tests::window(cx);
        let count = window
            .update(cx, |shell, _, cx| {
                for i in 0..1000 {
                    shell
                        .workspace
                        .add_project(&format!("/projects/project-{i}"));
                }
                shell.toggle_layout(cx);
                shell.sessions.live_count()
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("rail-project-0").is_some());
        assert!(visual.debug_bounds("rail-project-999").is_none());
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.sessions.live_count(), count)
            })
            .unwrap();
    }

    #[gpui::test]
    fn project_rail_and_transcript_stay_cached_during_independent_updates(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, active) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(1500.), px(900.)));
        window
            .update(visual, |shell, _, cx| shell.toggle_layout(cx))
            .unwrap();
        visual.run_until_parked();
        for compact in [false, true] {
            window
                .update(visual, |shell, _, cx| {
                    shell.workspace.project_rail_open = !compact;
                    shell.invalidate_chrome(cx);
                    cx.notify();
                })
                .unwrap();
            visual.run_until_parked();
            let (projects, sidebar, tabs, transcript) = window
                .update(visual, |shell, _, cx| {
                    (
                        shell.projects_frame.clone(),
                        shell.sidebar_frame.clone(),
                        shell.tabs_frame.clone(),
                        shell.sessions[&active].read(cx).transcript().clone(),
                    )
                })
                .unwrap();
            let before = [
                projects.read_with(visual, |v, _| v.renders),
                sidebar.read_with(visual, |v, _| v.renders),
                tabs.read_with(visual, |v, _| v.renders),
            ];
            assert!(before.iter().all(|count| *count > 0));
            window
                .update(visual, |shell, w, cx| {
                    shell.sessions[&active].update(cx, |view, cx| {
                        view.input().update(cx, |input, cx| {
                            input.replace_text_in_range(None, "typing", w, cx)
                        });
                        view.transcript().update(cx, |t, cx| {
                            t.patch(
                                0,
                                vec![monocode_core::transcript::Row {
                                    role: RowRole::Assistant,
                                    text: "Streaming output".into(),
                                    first: true,
                                    sent_at: None,
                                    action: None,
                                }],
                                cx,
                            )
                        });
                        cx.notify();
                    });
                })
                .unwrap();
            visual.refresh().unwrap();
            visual.run_until_parked();
            assert_eq!(
                projects.read_with(visual, |v, _| v.renders),
                before[0],
                "streaming must reuse the project rail"
            );
            assert_eq!(sidebar.read_with(visual, |v, _| v.renders), before[1]);
            assert_eq!(tabs.read_with(visual, |v, _| v.renders), before[2]);
            let before = transcript.read_with(visual, |v, _| v.render_passes());
            if !compact {
                let inbox = visual.debug_bounds("sidebar-navigation-Inbox").unwrap();
                visual.simulate_mouse_move(inbox.center(), None, Default::default());
                visual.run_until_parked();
                let notes = visual.debug_bounds("sidebar-navigation-Notes").unwrap();
                visual.simulate_mouse_move(notes.center(), None, Default::default());
                visual.run_until_parked();
                assert_eq!(
                    transcript.read_with(visual, |v, _| v.render_passes()),
                    before,
                    "rail hover must not rebuild the chat"
                );
            }
        }
    }

    #[gpui::test]
    fn new_boxy_style_is_independent_of_the_navigation_layout(cx: &mut TestAppContext) {
        let (window, _, active) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(crate::settings::Section::Appearance, w, cx);
                shell.settings.clone().unwrap().update(cx, |_, cx| {
                    cx.emit(crate::settings::SettingsEvent::NewLayoutBoxy(true))
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.layout_mode().is_classic());
                assert!(shell.workspace.boxy_frame());
                shell.toggle_layout(cx);
                assert!(shell.layout_mode().is_classic());
                shell.toggle_layout(cx);
                assert!(!shell.layout_mode().is_classic() && shell.workspace.boxy_frame());
                assert!(shell.sessions.is_live(active));
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_collapsed_rail_shows_the_monos_while_the_pin_setting_is_on(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(1500.), px(900.)));
        let id = window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.project_rail_open = false;
                shell.layout_changed(cx);
                shell.mono_manager().update(cx, |monos, cx| {
                    let id = monos
                        .create_test_mono(vec![shell.workspace.project.clone()])
                        .id
                        .clone();
                    cx.notify();
                    id
                })
            })
            .unwrap();
        let selector: &'static str = Box::leak(format!("mono-rail-{id}").into_boxed_str());
        for pinned in [false, true, false] {
            window
                .update(visual, |shell, _, cx| {
                    shell.update_preferences(cx, |prefs| {
                        prefs.monos = true;
                        prefs.rail_monos_pinned = pinned;
                    });
                })
                .unwrap();
            visual.run_until_parked();
            visual.refresh().unwrap();
            assert!(visual.debug_bounds("rail-current-project").is_some());
            assert_eq!(visual.debug_bounds(selector).is_some(), pinned);
        }
    }

    #[gpui::test]
    fn the_rail_rebuilds_its_rows_only_when_the_projects_change(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(1500.), px(900.)));
        window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.project_rail_open = true;
                shell.layout_changed(cx);
            })
            .unwrap();
        visual.run_until_parked();
        let rerender = |visual: &mut VisualTestContext| {
            window
                .update(visual, |shell, _, cx| {
                    shell.projects_frame.update(cx, |_, cx| cx.notify())
                })
                .unwrap();
            visual.run_until_parked();
            visual.refresh().unwrap();
        };
        let builds = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |shell, _| shell.sidebar.project_rail_list.builds)
                .unwrap()
        };
        let first = builds(visual);
        assert!(first > 0, "the open rail built its rows");
        rerender(visual);
        rerender(visual);
        assert_eq!(builds(visual), first);
        window
            .update(visual, |shell, _, _| {
                shell.workspace.add_project("/rail/new")
            })
            .unwrap();
        rerender(visual);
        assert_eq!(builds(visual), first + 1);
        window
            .update(visual, |shell, _, cx| {
                shell.toggle_project_rail_pin("/rail/new", cx)
            })
            .unwrap();
        rerender(visual);
        assert_eq!(builds(visual), first + 2);
    }
}
