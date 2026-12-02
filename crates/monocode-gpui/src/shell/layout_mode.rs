//! The layout mode, how it changes, and the navigation that each mode does
//! its own way: the classic layout's project rail beside the session
//! sidebar, or the Focused layout's single sidebar.
use super::{NO_TRAFFIC_LIGHTS, Shell, TRAFFIC_LIGHTS};
use crate::workspace::{LayoutMode, TitleTab};
use gpui::{App, Context, Window};

impl Shell {
    pub(super) fn layout_mode(&self) -> LayoutMode {
        self.workspace.layout_mode()
    }
    /// Switch navigation layouts without changing the Focused frame style.
    pub(super) fn toggle_layout(&mut self, cx: &mut Context<Self>) {
        self.workspace.toggle_classic_layout();
        self.project_resize = None;
        self.layout_changed(cx);
        self.sync_settings(cx);
    }
    /// Flip the Focused layout between its rounded card and boxy frame.
    /// Classic has no frame choice, so the shortcut does nothing there.
    pub(super) fn toggle_workspace_style(&mut self, cx: &mut Context<Self>) {
        if self.layout_mode().is_classic() {
            return;
        }
        self.workspace.set_boxy_frame(!self.workspace.boxy_frame());
        self.layout_changed(cx);
        self.sync_settings(cx);
    }
    pub(super) fn sync_footer_layout(&mut self, cx: &mut Context<Self>) {
        let squared = self.layout_mode().squared();
        self.usage_footer
            .update(cx, |footer, cx| footer.set_classic(squared, cx));
        self.resources
            .update(cx, |monitor, cx| monitor.set_classic(squared, cx));
    }
    pub(super) fn layout_changed(&mut self, cx: &mut Context<Self>) {
        let layout = self.layout_mode();
        if !layout.is_classic() {
            // The Focused layout shows app views and Monos as title tabs.
            if let Some(view) = self.active_app_view {
                self.remember_title_tab(TitleTab::App(view));
            }
            if let Some(id) = self
                .monos
                .as_ref()
                .and_then(|m| m.read(cx).active_id().map(str::to_owned))
            {
                self.remember_title_tab(self.mono_tab(id));
                self.reveal_active_tab(cx);
            }
        }
        if let Some(search) = &self.app_search {
            search
                .view
                .update(cx, |v, cx| v.set_classic(layout.squared(), cx));
        }
        self.sync_footer_layout(cx);
        self.invalidate_chrome(cx);
        self.drop_peek();
        if !layout.is_classic() && !self.query.is_empty() {
            self.query.clear();
            self.sidebar.clear_classic_search(cx);
        }
        self.sync_right_panel(cx);
        self.fit_sidebar(cx);
        self.sync_classic_sidebar_tab();
        self.save(cx);
        cx.notify();
    }

    /// Toggle Sidebar: the classic layout's project rail, or the Focused
    /// layout's sidebar.
    pub(super) fn toggle_primary_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.layout_mode() {
            // The classic layout's settings stand in for the project rail
            // and can't be hidden.
            LayoutMode::Classic if self.settings.is_some() => {}
            LayoutMode::Classic => {
                self.workspace.project_rail_open = !self.workspace.project_rail_open;
                self.project_resize = None;
                self.fit_sidebar(cx);
                self.save(cx);
                self.invalidate_chrome(cx);
                cx.notify();
            }
            LayoutMode::Rounded | LayoutMode::Boxy => self.toggle_sidebar(window, cx),
        }
    }
    /// Toggle Right Sidebar: the classic layout's tools live in the session
    /// sidebar, the Focused layout's in the right panel.
    pub(super) fn toggle_secondary_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.layout_mode() {
            LayoutMode::Classic => self.toggle_sidebar(window, cx),
            LayoutMode::Rounded | LayoutMode::Boxy => self.toggle_right_panel(window, cx),
        }
    }
    /// The title bar's Back: the classic rail steps out of Settings and
    /// Monos before it walks the visit history.
    pub(super) fn visit_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.layout_mode() {
            LayoutMode::Classic => self.classic_rail_back(window, cx),
            LayoutMode::Rounded | LayoutMode::Boxy => self.visit(-1, window, cx),
        }
    }
    pub(super) fn project_rail_drawn_width(&self) -> f32 {
        match self.layout_mode() {
            LayoutMode::Classic if self.workspace.project_rail_open || self.settings.is_some() => {
                self.workspace.project_rail_width()
            }
            LayoutMode::Classic => super::project_rail::ICON_RAIL_WIDTH,
            LayoutMode::Rounded | LayoutMode::Boxy => 0.,
        }
    }
    pub(super) fn traffic_lights(&self) -> f32 {
        if self.fullscreen {
            NO_TRAFFIC_LIGHTS
        } else {
            TRAFFIC_LIGHTS
        }
    }
    /// The title bar's navigation (traffic lights, sidebar toggle and visit
    /// arrows) spans the open project rail, or the sidebar as it slides.
    pub(super) fn navigation_width(&self) -> f32 {
        let closed = self.traffic_lights() + 3. * 24.;
        match self.layout_mode() {
            LayoutMode::Classic if self.workspace.project_rail_open || self.settings.is_some() => {
                self.project_rail_drawn_width().max(closed + 6.)
            }
            LayoutMode::Classic => closed,
            LayoutMode::Rounded | LayoutMode::Boxy => {
                closed
                    + (self.workspace.sidebar_width().max(closed + 6.) - closed)
                        * self.sidebar_fraction
            }
        }
    }
    /// Whether the title bar draws the navigation before the tab strip. The
    /// squared layouts float it over the sidebar's header instead
    /// (classic_body), unless the classic title bar spans the window.
    pub(super) fn titlebar_holds_navigation(&self, cx: &App) -> bool {
        match self.layout_mode() {
            LayoutMode::Rounded => true,
            LayoutMode::Classic => self.classic_titlebar_spans_window(cx),
            LayoutMode::Boxy => false,
        }
    }
    /// Whether the title bar draws the right panel toggle after the tab
    /// strip. The squared layouts keep it in the window's corner
    /// (classic_body).
    pub(super) fn titlebar_holds_panel_toggle(&self) -> bool {
        match self.layout_mode() {
            LayoutMode::Rounded => true,
            LayoutMode::Classic | LayoutMode::Boxy => false,
        }
    }
    /// `pr-1.5` only beside the open sidebar; closed, the tab strip's own
    /// inset is gap enough after the arrows.
    pub(super) fn navigation_pad(&self) -> f32 {
        match self.layout_mode() {
            LayoutMode::Classic if self.workspace.project_rail_open || self.settings.is_some() => {
                6.
            }
            LayoutMode::Classic => 0.,
            LayoutMode::Rounded | LayoutMode::Boxy => 6. * self.sidebar_fraction,
        }
    }
}
