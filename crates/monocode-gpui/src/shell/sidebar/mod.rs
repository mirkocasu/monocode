//! The sidebar: the session list with its groups, folders, filters and
//! previews, the rails, the classic layout's project rail and sidebar tabs,
//! the Focused layout's project spaces and its peek.
pub(super) mod classic_sidebar;
pub(super) mod project_rail;
pub(super) mod rails;
pub(super) mod session_filters;
pub(super) mod session_folders;
pub(super) mod session_groups;
pub(super) mod session_preview;
pub(super) mod sidebar_list;
pub(super) mod sidebar_peek;
pub(super) mod space_reorder;

use super::{
    MenuTarget, Shell, adjacent,
    panes::{DragSource, PaneDrag},
    session_loading,
};
use crate::theme::*;
use crate::{
    commands,
    popover::{Align, Anchor, Side, popover},
    store::locked,
    ui::{AnchorSlot, icon, icon_button, provider_icon},
};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, CursorStyle, FontWeight, MouseButton, MouseDownEvent, Role,
    SharedString, StyleRefinement, Window, div, px, rgb,
};
use monocode_core::{provider::Kind, util::paths::basename};
use session_groups::local_reminder_label;
use std::collections::HashSet;

/// The sidebar's own state: the session list and rails, the classic
/// project rail and sidebar tabs, the spaces bar, the hover preview's timers
/// and the anchors its rows and folders leave for menus.
pub(super) struct Sidebar {
    list: sidebar_list::SidebarList,
    /// The sidebar rails under orchestrators and /operator threads.
    rails: rails::Rails,
    project_rail_list: project_rail::ProjectRailList,
    project_rail_drag: Option<project_rail::ProjectRailDrag>,
    project_rail_stats: project_rail::ProjectRailStats,
    /// Sessions with work running in the background, by their project, so
    /// the project's rail mascot can move.
    background_work: std::collections::HashMap<i64, String>,
    classic_tabs: classic_sidebar::WorkspaceTabs,
    classic_session_search: gpui::Entity<crate::input::Input>,
    classic_worktree_picker: Option<classic_sidebar::WorktreePicker>,
    session_row_bounds: std::collections::HashMap<i64, AnchorSlot>,
    folder_bounds: std::collections::HashMap<String, AnchorSlot>,
    skip_folder_click: bool,
    filter_anchor: AnchorSlot,
    spaces_start: usize,
    /// The spaces bar's short nudge after a chevron pages it.
    spaces_nudge: Option<(f32, crate::motion::Tween)>,
    /// The space under the pointer, whose name and shortcuts show above it.
    hovered_space: Option<String>,
    space_anchor: AnchorSlot,
    space_reorder: space_reorder::SpaceReorder,
    session_hover: Option<i64>,
    preview_open: Option<gpui::Task<()>>,
    preview_close: Option<gpui::Task<()>>,
    last_scroll: Option<std::time::Instant>,
    peek_close: Option<gpui::Task<()>>,
}

impl Sidebar {
    pub(super) fn new(
        classic_session_search: gpui::Entity<crate::input::Input>,
        cx: &mut Context<Shell>,
    ) -> Self {
        Self {
            list: sidebar_list::SidebarList::new(cx),
            rails: Default::default(),
            project_rail_list: project_rail::ProjectRailList::new(cx),
            project_rail_drag: None,
            project_rail_stats: Default::default(),
            background_work: Default::default(),
            classic_tabs: Default::default(),
            classic_session_search,
            classic_worktree_picker: None,
            session_row_bounds: std::collections::HashMap::new(),
            folder_bounds: std::collections::HashMap::new(),
            skip_folder_click: false,
            filter_anchor: AnchorSlot::default(),
            spaces_start: 0,
            spaces_nudge: None,
            hovered_space: None,
            space_anchor: AnchorSlot::default(),
            space_reorder: Default::default(),
            session_hover: None,
            preview_open: None,
            preview_close: None,
            last_scroll: None,
            peek_close: None,
        }
    }
    /// The rows are rebuilt from the sessions before the next draw.
    pub(super) fn invalidate_structure(&self) {
        self.list.invalidate_structure();
    }
    pub(super) fn classic_tabs_animating(&self, now: std::time::Instant) -> bool {
        self.classic_tabs.animating(now)
    }
    pub(super) fn worktree_picker_open(&self) -> bool {
        self.classic_worktree_picker.is_some()
    }
    pub(super) fn clear_classic_search(&self, cx: &mut App) {
        self.classic_session_search
            .update(cx, |input, cx| input.set_text(String::new(), cx));
    }
    #[cfg(test)]
    pub(super) fn set_spaces_nudge(&mut self, nudge: Option<(f32, crate::motion::Tween)>) {
        self.spaces_nudge = nudge;
    }
    #[cfg(test)]
    pub(super) fn spaces_nudging(&self) -> bool {
        self.spaces_nudge.is_some()
    }
    #[cfg(test)]
    pub(super) fn preview_closing(&self) -> bool {
        self.preview_close.is_some()
    }
}

/// Spaces shown at once by the project spaces bar.
pub(super) const VISIBLE_SPACES: usize = 5;
pub(super) const SPACES_NUDGE: std::time::Duration = crate::motion::MOTION;

pub(super) struct SessionPreview {
    pub(super) id: i64,
    pub(super) data: Option<monocode_core::store::SessionPreviewData>,
    pub(super) anchor: AnchorSlot,
    pub(super) surface: AnchorSlot,
}

impl Shell {
    pub(super) fn close_preview(&mut self, cx: &mut Context<Self>) {
        self.sidebar.preview_open = None;
        self.sidebar.preview_close = None;
        if self.session_preview.take().is_some() {
            self.sidebar_frame.update(cx, |_, cx| cx.notify());
        }
    }
    pub(super) fn sidebar_scrolled(&mut self, cx: &mut Context<Self>) {
        self.sidebar.last_scroll = Some(std::time::Instant::now());
        self.close_preview(cx);
        if let Some(id) = self.sidebar.session_hover
            && let Some(anchor) = self.sidebar.session_row_bounds.get(&id).cloned()
        {
            self.schedule_preview(id, anchor, cx);
        }
    }
    pub(super) fn schedule_preview(&mut self, id: i64, anchor: AnchorSlot, cx: &mut Context<Self>) {
        if self.menu.is_some() || self.sidebar.classic_worktree_picker.is_some() {
            return;
        }
        let settle = std::time::Duration::from_millis(180);
        let delay = self
            .sidebar
            .last_scroll
            .map(|last| settle.saturating_sub(last.elapsed()))
            .unwrap_or_default()
            + std::time::Duration::from_millis(120);
        self.sidebar.preview_open = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let Ok(Some(store)) = this.update_in(cx, |this, window, cx| {
                if this.sidebar.session_hover != Some(id)
                    || this.menu.is_some()
                    || !this.sessions.contains(id)
                    || !anchor
                        .get()
                        .is_some_and(|bounds| bounds.contains(&window.mouse_position()))
                {
                    return None;
                }
                this.session_preview = Some(SessionPreview {
                    id,
                    data: None,
                    anchor,
                    surface: AnchorSlot::default(),
                });
                this.sidebar_frame.update(cx, |_, cx| cx.notify());
                // An already-open conversation has its own live metadata.
                (!this.sessions.is_live(id)).then(|| this.store.clone())
            }) else {
                return;
            };
            let data = cx
                .background_executor()
                .spawn(async move { locked(&store).and_then(|store| store.session_preview(id)) })
                .await
                .ok();
            let _ = this.update(cx, |this, cx| {
                if let Some(preview) = this
                    .session_preview
                    .as_mut()
                    .filter(|preview| preview.id == id)
                {
                    preview.data = data;
                    this.sidebar_frame.update(cx, |_, cx| cx.notify());
                }
            });
        }));
    }
    pub(super) fn hover_session(
        &mut self,
        id: i64,
        anchor: AnchorSlot,
        hovered: bool,
        compact: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.deleting.contains(&id) {
            return;
        }
        let previous = self.sidebar.session_hover;
        if hovered {
            self.sidebar.session_hover = Some(id);
        } else if self.sidebar.session_hover == Some(id) {
            self.sidebar.session_hover = None;
        }
        if previous != self.sidebar.session_hover {
            self.sidebar_frame.update(cx, |_, cx| cx.notify());
        }
        if hovered && compact {
            self.sidebar.preview_close = None;
            if self
                .session_preview
                .as_ref()
                .is_none_or(|preview| preview.id != id)
            {
                self.close_preview(cx);
                self.schedule_preview(id, anchor, cx);
            }
        } else {
            // A row's leave can arrive after the next row's enter. Do not
            // cancel that newer hover, or metadata loading for an open card.
            if self.sidebar.session_hover.is_none()
                && self
                    .session_preview
                    .as_ref()
                    .is_none_or(|preview| preview.id != id)
            {
                self.sidebar.preview_open = None;
            }
            if self
                .session_preview
                .as_ref()
                .is_some_and(|preview| preview.id == id)
            {
                self.schedule_preview_close(window, cx);
            }
        }
    }
    pub(super) fn schedule_preview_close(&mut self, window: &Window, cx: &mut Context<Self>) {
        // During the entrance the card can already cover the gap beside its
        // row. The row's leave event must not undo the card's enter event.
        if self.session_preview.as_ref().is_some_and(|preview| {
            preview
                .surface
                .get()
                .is_some_and(|bounds| bounds.contains(&window.mouse_position()))
        }) {
            self.sidebar.preview_close = None;
            return;
        }
        self.sidebar.preview_close = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(120))
                .await;
            let _ = this.update(cx, |this, cx| this.close_preview(cx));
        }));
    }
    /// A dense session card: `nested` for a session on another's rail; `rail`
    /// for a thread with one under it, and whether it is open.
    pub(super) fn session_row_with(
        &self,
        id: i64,
        nested: bool,
        rail: Option<(&rails::Rail<'_>, bool)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(row) = self.rename_row(&session_groups::RenameTarget::Session(id), cx) {
            return row;
        }
        // A collapsed thread shows a chevron in its mark's place on hover:
        // selecting it opens the rail below.
        let expandable = rail.is_some_and(|(_, open)| !open);
        let mode = rail.map(|(rail, _)| match rail {
            rails::Rail::Agents(summary) => (
                "share",
                // fuchsia-200/90
                gpui::Hsla::from(rgb(0xf5d0fe)).opacity(0.9),
                format!(
                    "Orchestrator, {} {}",
                    summary.tasks.len(),
                    if summary.tasks.len() == 1 {
                        "agent"
                    } else {
                        "agents"
                    }
                ),
            ),
            rails::Rail::Started(children) => (
                "cursor-magic",
                // sky-200/90
                gpui::Hsla::from(rgb(0xbae6fd)).opacity(0.9),
                format!(
                    "Operator, started {} {}",
                    children.len(),
                    if children.len() == 1 {
                        "session"
                    } else {
                        "sessions"
                    }
                ),
            ),
        });
        // One of its sessions is the one in view or chosen, so the thread keeps
        // its hover fill as the group's head.
        let started_in_view = match rail {
            Some((rails::Rail::Started(children), _)) => children.iter().any(|c| {
                self.selected_sessions.contains(c)
                    || (self.workspace.active == Some(*c)
                        && !self.mono_active(cx)
                        && !self.app_view_open())
            }),
            _ => false,
        };
        let compact = nested || self.workspace.compact_session_cards;
        let side = if nested || !compact { 14. } else { 16. };
        if let Some(mark) = self.sessions.sidebar_mark(id) {
            mark.update(cx, |mark, cx| mark.set_size(side, cx));
        }
        let work_item = self.work_item_badge(id, compact, cx);
        let has_badges = work_item.is_some()
            || mode.is_some()
            || self.automation_state.session_automations.contains_key(&id);
        let Some(session) = self.session_metadata(id, cx) else {
            return div().into_any_element();
        };
        let active = self.selected_sessions.contains(&id)
            || (self.workspace.active == Some(id)
                && !self.mono_active(cx)
                && !self.app_view_open());
        let anchor = self
            .sidebar
            .session_row_bounds
            .get(&id)
            .cloned()
            .unwrap_or_default();
        self.sidebar.list.track_anchor(anchor.clone());
        let draft = session.shows_draft();
        let (model, branch, workspace_label) = if compact {
            (SharedString::default(), None, String::new())
        } else {
            let saved = self.sessions.details(id);
            let live = self
                .sessions
                .view(id)
                .and_then(|view| view.read(cx).sidebar_details());
            let (model, branch) = live.unwrap_or_else(|| {
                (
                    crate::pickers::cached_model_name(
                        Kind::from_id(&session.summary.provider),
                        saved.and_then(|data| data.model.as_deref()),
                    ),
                    None,
                )
            });
            let cwd = self
                .sessions
                .worktree(id)
                .flatten()
                .unwrap_or(&session.summary.cwd);
            let branch = branch
                .or_else(|| saved.and_then(|data| data.branch.clone()))
                .or_else(|| {
                    let git = self.git.read(cx);
                    (git.project() == cwd)
                        .then(|| git.index.as_ref().and_then(|index| index.branch.clone()))
                        .flatten()
                });
            let workspace_label = branch.clone().unwrap_or_else(|| basename(cwd));
            (model, branch, workspace_label)
        };
        let pinned = session.summary.pinned;
        let unseen = self.sessions.is_unseen_finished(id);
        let mark = {
            let mark = match self.sessions.sidebar_mark(id) {
                Some(mark) if self.sidebar_uncached() => div()
                    .size(px(side))
                    .flex_shrink_0()
                    .child(mark.clone())
                    .into_any_element(),
                Some(mark) => mark
                    .clone()
                    .cached(StyleRefinement::default().size(px(side)).flex_shrink_0())
                    .into_any_element(),
                None if unseen => div()
                    .id(("session-done", id as usize))
                    .role(Role::Image)
                    .aria_label("Done")
                    .child(icon("check-circle-2", 14.).text_color(rgb(crate::ui::DONE)))
                    .into_any_element(),
                None => provider_icon(&session.summary.provider, side).into_any_element(),
            };
            div()
                .relative()
                .size(px(side))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .when(nested, |d| d.overflow_hidden())
                .child(
                    div()
                        .size_full()
                        .when(expandable, |d| {
                            d.group_hover("session-row", |s| s.opacity(0.))
                        })
                        .child(mark),
                )
                .when(expandable, |d| {
                    d.child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.)
                            .group_hover("session-row", |s| s.opacity(1.))
                            .child(icon("chevron-down", 14.).text_color(content(0.6))),
                    )
                })
        };
        let title = div()
            .debug_selector(move || format!("session-title-{id}"))
            .flex_1()
            .min_w_0()
            .h(px(20.))
            .when(nested, |d| {
                d.text_size(px(13.))
                    .text_color(content(if active { 1. } else { 0.55 }))
                    .when(!active, |d| {
                        d.group_hover("session-row", |s| s.text_color(content(0.8)))
                    })
            })
            .when(!nested && compact, |d| {
                d.text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(content(1.))
            })
            .when(!compact, |d| {
                d.text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(content(1.))
            })
            .child(crate::particle_text::particle_text(session.display_title()));
        let badges = div()
            .flex()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .children(work_item)
            .when(
                self.automation_state.session_automations.contains_key(&id),
                |row| row.child(icon("zap", 12.).text_color(content(0.35))),
            )
            // Marked on the right like a linked issue or PR, in its mode's colour.
            .when_some(mode, |d, (glyph, color, label)| {
                d.child(
                    div()
                        .id(("session-mode", id as usize))
                        .role(Role::Image)
                        .aria_label(label)
                        .size(px(16.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(glyph, 12.).text_color(color)),
                )
            });
        let suffix = self.session_suffix(id, &session, compact, cx);
        let body = if compact {
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(if nested { 6. } else { 8. }))
                .child(mark)
                .child(title)
                .when(has_badges, |d| d.child(badges))
                .child(suffix)
                .into_any_element()
        } else {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .h(px(20.))
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(pinned, |d| {
                            d.child(icon("pin", 12.).text_color(content(0.45)))
                        })
                        .child(title)
                        .child(suffix),
                )
                .child(
                    div()
                        .h(px(20.))
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_size(px(11.))
                                .text_color(content(0.45))
                                .child(icon(
                                    if branch.is_some() {
                                        "git-branch"
                                    } else {
                                        "folder"
                                    },
                                    12.,
                                ))
                                .child(
                                    div()
                                        .debug_selector(move || format!("session-workspace-{id}"))
                                        .min_w_0()
                                        .truncate()
                                        .child(workspace_label),
                                ),
                        )
                        .when(has_badges, |d| d.child(badges))
                        .child(
                            div()
                                .flex_shrink_0()
                                .min_w_0()
                                .max_w(gpui::relative(0.5))
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .text_size(px(11.))
                                .text_color(content(0.5))
                                .child(
                                    div()
                                        .debug_selector(move || format!("session-model-{id}"))
                                        .min_w_0()
                                        .truncate()
                                        .child(model),
                                )
                                .child(provider_icon(&session.summary.provider, 14.)),
                        ),
                )
                .into_any_element()
        };
        div()
            .id(("sidebar-session", id as usize))
            .debug_selector(move || format!("sidebar-session-{id}"))
            .group("session-row")
            .role(Role::Button)
            .aria_label(session.display_title())
            .aria_description(format!(
                "{} conversation",
                Kind::from_id(&session.summary.provider).label()
            ))
            .cursor_pointer()
            // A nested row's 20px line and 6px padding, inside the card border.
            .h(px(if compact {
                if nested { 28. } else { 32. }
            } else if nested {
                56.
            } else {
                60.
            }))
            .px(px(if nested { 7. } else { 9. }))
            .rounded_md()
            // The border is dashed for a saved draft. It overlays the row, so
            // the hover anchor still spans the whole card.
            .when(draft, |d| {
                d.child(
                    div()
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
            .flex()
            .items_center()
            .when(active, |d| d.bg(content(0.1)))
            .when(started_in_view && !active, |d| d.bg(content(0.05)))
            .hover(|s| s.bg(content(if active { 0.1 } else { 0.05 })))
            .when(
                self.sidebar_drop == Some(session_groups::ListDrop::Session(id)),
                |d| d.bg(content(0.14)),
            )
            .when(self.deleting.contains(&id), |d| d.opacity(0.5))
            .child(body)
            .child(anchor.probe())
            .relative()
            .on_hover(cx.listener(move |this, hovered, window, cx| {
                this.hover_session(id, anchor.clone(), *hovered, compact, window, cx);
            }))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if std::mem::take(&mut this.skip_session_click) {
                        return;
                    }
                    this.select_sidebar_session(id, event.modifiers(), window, cx)
                }),
            )
            // A session card dragged onto a pane edge opens there.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, _| {
                    this.skip_session_click = false;
                    this.tabs.cancel_drag();
                    this.pane_drag = Some(PaneDrag {
                        source: DragSource::Session(id),
                        start: event.position,
                        position: event.position,
                        active: false,
                        over: None,
                        insert: None,
                    });
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    let anchor = Anchor::Point(event.position);
                    this.select_for_context(id);
                    this.open_menu(MenuTarget::Session(id), anchor, window, cx);
                }),
            )
            .into_any()
    }

    pub(super) fn session_archive_button(
        &self,
        id: i64,
        session: &session_loading::Metadata<'_>,
        cx: &Context<Self>,
    ) -> AnyElement {
        div()
            .id(("archive-session", id as usize))
            .debug_selector(move || format!("archive-session-{id}"))
            .role(Role::Button)
            .aria_label(format!(
                "{} {}",
                if session.summary.archived {
                    "Unarchive"
                } else {
                    "Archive"
                },
                session.display_title()
            ))
            .group("session-archive")
            .size(px(20.))
            .mr(px(-3.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .opacity(if self.archiving.contains(&id) {
                0.4
            } else {
                1.
            })
            .hover(|s| s.bg(content(0.1)))
            .child(
                icon("archive", 12.).group_hover("session-archive", |s| s.text_color(content(1.))),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_archive(id, cx);
            }))
            .into_any()
    }

    pub(super) fn session_suffix(
        &self,
        id: i64,
        session: &session_loading::Metadata<'_>,
        compact: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let detailed = !compact;
        if !session.needs_approval()
            && !session.responding()
            && let Some(limit) = session.usage_limit()
        {
            return crate::usage_limit::sidebar_status(
                id,
                limit,
                self.workspace.sidebar_width() < 250.,
            );
        }
        if self.sidebar.session_hover == Some(id) {
            return self.session_archive_button(id, session, cx);
        }
        div()
            .flex_shrink_0()
            .text_size(px(11.))
            .line_height(px(16.))
            .font_weight(FontWeight::NORMAL)
            .text_color(content(0.4))
            .child(if session.needs_approval() {
                div()
                    .id(("session-approval", id as usize))
                    .role(Role::Image)
                    .aria_label("Needs approval")
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_color(rgb(crate::ui::WARNING))
                    .child(icon("circle-alert", 14.))
                    .when(detailed, |d| d.child("Needs approval"))
                    .into_any()
            } else if detailed && session.responding() {
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_color(content(0.5))
                    .children(self.sessions.sidebar_mark(id).cloned())
                    .child("Working…")
                    .into_any()
            } else if detailed && self.sessions.is_unseen_finished(id) {
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_color(rgb(crate::ui::DONE))
                    .child(icon("check-circle-2", 14.).text_color(rgb(crate::ui::DONE)))
                    .child("Done")
                    .into_any()
            } else if session.shows_draft() {
                div()
                    .id(("session-draft", id as usize))
                    .role(Role::Image)
                    .aria_label("Draft")
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(icon("circle-dashed-hi", 14.).text_color(content(0.4)))
                    .when(detailed, |d| d.child("Draft"))
                    .into_any()
            } else if let Some(reminder) = self.reminders.iter().find(|r| r.session_id == id) {
                div()
                    .id(("session-reminder", id as usize))
                    .aria_label(local_reminder_label(reminder.due_at))
                    .text_color(rgb(crate::ui::WARNING))
                    .child(session_groups::reminder_caption(reminder.due_at))
                    .into_any()
            } else {
                div()
                    .child(monocode_core::time::relative(
                        session.summary.updated_at,
                        monocode_core::time::now_ms(),
                    ))
                    .into_any()
            })
            .into_any()
    }

    /// The project's sessions as the sidebar lists them, top to bottom.
    pub(super) fn sidebar_session_ids(&self, cx: &App) -> Vec<i64> {
        let start = self
            .workspace
            .session_filters
            .time
            .start(monocode_core::time::now_ms());
        let monos = self.monos.as_ref().map(|m| m.read(cx));
        let workers: HashSet<i64> = self
            .sessions
            .orchestration_summaries()
            .flat_map(|(_, summary)| summary.tasks.iter().filter_map(|task| task.session))
            .collect();
        // No selected worktree means the whole project, as in the desktop
        // sidebar. Tab restoration still uses the stricter execution scope.
        // The project's own sessions are few next to the whole history, so
        // they are found before anything that scans Monos.
        let listed: Vec<(u64, i64)> = self
            .order
            .iter()
            .filter_map(|&id| {
                #[cfg(test)]
                self.sidebar.list.count_listable_check();
                let meta = self.session_metadata(id, cx)?;
                let summary = meta.summary;
                (summary.cwd == self.workspace.project
                    && (summary.has_messages || meta.has_composer_draft())
                    && !workers.contains(&id)
                    && !monos.is_some_and(|m| m.hidden_session(id))
                    && self.in_sidebar_worktree_scope(id, cx))
                .then_some((summary.updated_at, id))
            })
            .collect();
        let shown: HashSet<_> = listed
            .iter()
            .map(|&(_, id)| id)
            .filter(|id| !self.sessions.is_sidebar_hidden(*id))
            .collect();
        let mut ids: Vec<_> = listed
            .into_iter()
            .filter(|&(_, id)| {
                (shown.contains(&id)
                    || self
                        .sessions
                        .started_by(id)
                        .is_some_and(|caller| shown.contains(&caller)))
                    && self.filter_session(id, start, cx)
                    && (self.query.is_empty()
                        || if self.layout_mode().is_classic() {
                            self.classic_session_matches_query(id, cx)
                        } else if let Some(meta) = self.session_metadata(id, cx) {
                            let s = meta.summary;
                            format!("{} {}", s.title, s.provider)
                                .to_lowercase()
                                .contains(&self.query)
                        } else {
                            false
                        })
            })
            .collect();
        ids.sort_by_key(|&(updated_at, id)| std::cmp::Reverse((updated_at, id)));
        ids.into_iter().map(|(_, id)| id).collect()
    }
    /// `Session: Previous/Next` opens the sidebar's neighbour of the active
    /// session; `in_tab` swaps it into the current tab instead.
    pub(super) fn step_session(
        &mut self,
        step: isize,
        in_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.menu.is_some() {
            return;
        }
        let ids = self.sidebar_navigation_ids(cx);
        let current = self.workspace.active;
        let Some(next) = adjacent(&ids, current.as_ref(), step) else {
            return;
        };
        if Some(next) == current {
            return;
        }
        if in_tab
            && self.workspace.tab_of(next).is_none()
            && let Some(active) = current
        {
            let previous_tab = self.workspace.tab_of(active);
            self.workspace.swap_session(active, next);
            if let Some((from, to)) = previous_tab.zip(self.workspace.tab_of(next)) {
                self.replace_title_tab_key(from, to);
            }
        }
        self.open(next, window, cx);
    }
    /// `Project: Move Back/Forward` moves the current project one place.
    pub(super) fn sidebar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(nav) = &self.settings_nav {
            return nav.clone().into_any_element();
        }
        if self.layout_mode().is_classic() {
            return self.classic_sidebar(cx);
        }
        self.refresh_sidebar_structure(cx);
        let live_agents = self.live_agents_preview(cx);
        div()
            .id("monocode-sidebar")
            .debug_selector(|| "sidebar-content".into())
            .track_focus(&self.sidebar_focus)
            .key_context("SessionSidebar")
            .on_action(
                cx.listener(|this, _: &session_groups::RenameSidebarItem, window, cx| {
                    this.rename_sidebar_item(window, cx)
                }),
            )
            .on_action(cx.listener(
                |this, _: &session_groups::DeleteSidebarSelection, window, cx| {
                    this.delete_sidebar_selection(window, cx)
                },
            ))
            .w(px(self.workspace.sidebar_width()))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .child(
                div().flex_1().min_h_0().child(
                    div()
                        .relative()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .h(px(39.))
                                .flex_shrink_0()
                                .px_3()
                                .pb_px()
                                .relative()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div().flex_1().min_w_0().flex().items_center().child(
                                        div()
                                            .id("workspace-project")
                                            .debug_selector(|| "sidebar-project-button".into())
                                            .relative()
                                            .role(Role::Button)
                                            .aria_label(format!(
                                                "Switch project, {}",
                                                self.project_label(&self.workspace.project, cx)
                                            ))
                                            .aria_description(self.workspace.project.clone())
                                            .aria_expanded(self.menu_open(&MenuTarget::Header))
                                            .cursor_pointer()
                                            .h(px(28.))
                                            // The whole picker shares Search's left edge.
                                            .px_1p5()
                                            .ml(px(-4.))
                                            .rounded_md()
                                            .max_w_full()
                                            .hover(|s| s.bg(content(0.08)))
                                            .when(self.menu_open(&MenuTarget::Header), |d| {
                                                d.bg(content(0.08))
                                            })
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(crate::project_settings::header_project_icon(
                                                &self.appearance(&self.workspace.project, cx),
                                                &self.workspace.project,
                                            ))
                                            .child(div().min_w_0().truncate().child(
                                                self.project_label(&self.workspace.project, cx),
                                            ))
                                            .when_some(
                                                self.worktree_focus.get(&self.workspace.project),
                                                |d, focus| {
                                                    d.child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .font_weight(FontWeight::NORMAL)
                                                            .text_color(content(0.45))
                                                            .child(
                                                                focus
                                                                    .branch
                                                                    .clone()
                                                                    .unwrap_or_else(|| {
                                                                        "detached".into()
                                                                    }),
                                                            ),
                                                    )
                                                },
                                            )
                                            .child(icon("chevron-down", 14.))
                                            .child(self.project_anchor.probe())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if this.menu_open(&MenuTarget::Header) {
                                                    this.close_menu(cx);
                                                } else {
                                                    let anchor =
                                                        Anchor::Slot(this.project_anchor.clone());
                                                    this.open_menu(
                                                        MenuTarget::Header,
                                                        anchor,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            })),
                                    ),
                                )
                                .when(self.workspace.sidebar_search_visible, |d| {
                                    d.child(
                                        icon_button("sidebar-search", "Search", "search")
                                            .debug_selector(|| "sidebar-search-button".into())
                                            .when(self.app_search.is_some(), |d| d.bg(content(0.1)))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if this.app_search.is_some() {
                                                    this.close_app_search(window, cx)
                                                } else {
                                                    this.open_app_search(window, cx)
                                                }
                                            })),
                                    )
                                })
                                .child(
                                    icon_button(
                                        "sidebar-options",
                                        "Sidebar options",
                                        "more-horizontal",
                                    )
                                    .debug_selector(|| "sidebar-options".into())
                                    .aria_expanded(self.menu_open(&MenuTarget::SidebarOptions))
                                    .relative()
                                    .child(self.sidebar_options_anchor.probe())
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            if this.menu_open(&MenuTarget::SidebarOptions) {
                                                this.close_menu(cx);
                                            } else {
                                                this.open_menu(
                                                    MenuTarget::SidebarOptions,
                                                    Anchor::Slot(
                                                        this.sidebar_options_anchor.clone(),
                                                    ),
                                                    window,
                                                    cx,
                                                );
                                            }
                                        },
                                    )),
                                ),
                        )
                        .child(self.virtual_sidebar(cx))
                        .children(live_agents)
                        .child(self.app_update_footer(cx))
                        // The Focused layout has no project rail footer to hold it.
                        .when(!self.layout_mode().is_classic(), |d| {
                            d.children(
                                self.github_star_prompt(cx)
                                    .map(|prompt| div().mx_2().my_2().child(prompt)),
                            )
                        }),
                ),
            )
            .when(!self.layout_mode().is_classic(), |d| {
                d.child(self.project_spaces(cx))
            })
            .children(self.session_preview_popover(cx))
            .into_any()
    }

    /// Pages the spaces bar just far enough to show `path`.
    pub(super) fn reveal_space(&mut self, path: &str) {
        if let Some(ix) = self.workspace.projects().iter().position(|p| p == path) {
            if ix < self.sidebar.spaces_start {
                self.sidebar.spaces_start = ix;
            } else if ix >= self.sidebar.spaces_start + VISIBLE_SPACES {
                self.sidebar.spaces_start = ix + 1 - VISIBLE_SPACES;
            }
        }
    }

    /// True while the spaces bar is sliding; an expired nudge is dropped here,
    /// so a sidebar that no longer draws the bar cannot keep asking for frames.
    pub(super) fn spaces_nudging(&mut self, now: std::time::Instant) -> bool {
        if self
            .sidebar
            .spaces_nudge
            .is_some_and(|(_, nudge)| nudge.done(now))
        {
            self.sidebar.spaces_nudge = None;
        }
        self.sidebar.spaces_nudge.is_some()
    }

    pub(super) fn project_spaces(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // Five equal spaces, paged by chevrons.
        let shown = self.workspace.projects().len().min(VISIBLE_SPACES);
        let last = self.workspace.projects().len().saturating_sub(shown);
        self.sidebar.spaces_start = self.sidebar.spaces_start.min(last);
        let first = self.sidebar.spaces_start;
        let projects: Vec<_> = self
            .sidebar
            .space_reorder
            .order(self.workspace.projects())
            .into_iter()
            .enumerate()
            .skip(first)
            .take(shown)
            .collect();
        if self
            .sidebar
            .hovered_space
            .as_ref()
            .is_some_and(|hovered| !projects.iter().any(|(_, path)| path == hovered))
        {
            self.sidebar.hovered_space = None;
        }
        let prefs = &self.workspace.preferences;
        let shortcuts = [&commands::PREVIOUS_PROJECT, &commands::NEXT_PROJECT]
            .into_iter()
            .filter_map(|command| command.label(&prefs.keybindings))
            .collect::<Vec<_>>()
            .join(" / ");
        // A short slide in from the side the new spaces come from.
        let now = crate::motion::now(cx);
        let (nudge_x, nudge_opacity) = match self
            .sidebar
            .spaces_nudge
            .filter(|_| self.spaces_nudging(now))
        {
            Some((direction, nudge)) => {
                let eased = nudge.at(now).0;
                (direction * 12. * (1. - eased), 0.4 + 0.6 * eased)
            }
            None => (0., 1.),
        };
        let tooltip = self.sidebar.hovered_space.clone().map(|path| {
            popover(
                "project-space-tooltip",
                Anchor::Slot(self.sidebar.space_anchor.clone()),
            )
            .side(Side::Top)
            .align(Align::Center)
            .gap(8.)
            .padding(8.)
            .without_animation()
            .allow_outside_press()
            .child(
                div()
                    .id("project-space-tip")
                    .role(Role::Tooltip)
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .whitespace_nowrap()
                    .text_size(px(12.))
                    .line_height(px(15.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(content(1.))
                            .child(self.project_label(&path, cx)),
                    )
                    .when(!shortcuts.is_empty(), |d| {
                        d.child(div().text_color(content(0.55)).child(shortcuts.clone()))
                    }),
            )
        });
        div()
            .h(px(30.))
            .flex_shrink_0()
            .px_2()
            .pb_0p5()
            .flex()
            .items_center()
            .gap_1()
            .child(
                icon_button("previous-projects", "Previous projects", "chevron-left")
                    .size(px(20.))
                    .opacity(if first == 0 { 0.3 } else { 1. })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.sidebar.spaces_start > 0 {
                            this.sidebar.spaces_start -= 1;
                            this.nudge_spaces(-1., cx);
                        }
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .left(px(nudge_x))
                    .opacity(nudge_opacity)
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(self.sidebar.space_reorder.strip.probe())
                    .children(projects.into_iter().map(|(ix, path)| {
                        let active = path == self.workspace.project;
                        let hovered = self.sidebar.hovered_space.as_ref() == Some(&path);
                        let dragging = self.sidebar.space_reorder.dragging(&path);
                        let offset = self.sidebar.space_reorder.offset(&path, ix, first);
                        div()
                            .id(("project-space", ix))
                            .debug_selector(move || format!("project-space-{ix}"))
                            .group("project-space")
                            .role(Role::Tab)
                            .aria_label(format!("Project {}", self.project_label(&path, cx)))
                            .aria_description(path.clone())
                            .aria_selected(active)
                            .cursor_pointer()
                            .flex_1()
                            .min_w_0()
                            .h(px(20.))
                            .rounded_md()
                            .flex()
                            .items_center()
                            .justify_center()
                            .relative()
                            .left(px(offset))
                            .opacity(if active || dragging { 1. } else { 0.45 })
                            .when(active || dragging, |d| d.bg(content(0.1)))
                            .when(dragging, |d| d.cursor(CursorStyle::ClosedHand))
                            .hover(|s| s.opacity(1.).bg(content(if active { 0.1 } else { 0.05 })))
                            .child(self.project_mark(&path, 12., cx))
                            .when(hovered, |d| d.child(self.sidebar.space_anchor.probe()))
                            .on_hover({
                                let path = path.clone();
                                cx.listener(move |this, hovered: &bool, _, cx| {
                                    if *hovered {
                                        this.sidebar.hovered_space = Some(path.clone());
                                    } else if this.sidebar.hovered_space.as_ref() == Some(&path) {
                                        this.sidebar.hovered_space = None;
                                    } else {
                                        return;
                                    }
                                    this.repaint_sidebar(cx);
                                })
                            })
                            .on_mouse_down(MouseButton::Left, {
                                let path = path.clone();
                                cx.listener(move |this, event: &MouseDownEvent, _, _| {
                                    this.start_space_drag(&path, event);
                                })
                            })
                            .on_mouse_down(MouseButton::Right, {
                                let path = path.clone();
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    let anchor = Anchor::Point(event.position);
                                    // Spaces have no pins or groups to offer.
                                    let target = MenuTarget::Project {
                                        path: path.clone(),
                                        rail: false,
                                    };
                                    this.open_menu(target, anchor, window, cx);
                                })
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.sidebar.space_reorder.take_click() {
                                    return;
                                }
                                // The tip steps aside once a space is clicked.
                                this.sidebar.hovered_space = None;
                                this.select_project(path.clone(), window, cx)
                            }))
                    })),
            )
            .child(
                icon_button("more-projects", "More projects", "chevron-right")
                    .size(px(20.))
                    .opacity(if first >= last { 0.3 } else { 1. })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.sidebar.spaces_start < last {
                            this.sidebar.spaces_start += 1;
                            this.nudge_spaces(1., cx);
                        }
                    })),
            )
            .children(tooltip)
            .into_any()
    }

    pub(super) fn nudge_spaces(&mut self, direction: f32, cx: &mut Context<Self>) {
        fn nudge_curve(t: f32) -> f32 {
            crate::motion::bezier(t, 0.32, 0.72, 0., 1.)
        }
        if !cx.reduce_motion() {
            self.sidebar.spaces_nudge = Some((
                direction,
                crate::motion::Tween::eased(
                    0.,
                    1.,
                    crate::motion::now(cx),
                    SPACES_NUDGE,
                    nudge_curve,
                ),
            ));
        }
        self.repaint_sidebar(cx);
    }
}
