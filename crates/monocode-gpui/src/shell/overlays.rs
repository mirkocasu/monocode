//! What covers the session workspace: a page drawn in its place, a Mono, or
//! an overlay that holds the keyboard above it.
use super::Shell;
use gpui::App;

impl Shell {
    /// An app view, Settings or the search page replaces the whole
    /// workspace, right panel included.
    pub(super) fn page_open(&self) -> bool {
        self.app_view_open() || self.settings.is_some() || self.search_page()
    }
    /// A page or a Mono is drawn in place of the session panes.
    pub(super) fn workspace_covered(&self, cx: &App) -> bool {
        self.page_open() || self.mono_active(cx)
    }
    /// A modal, dialog, menu or picker over the workspace has the keyboard,
    /// so workspace shortcuts leave what is underneath alone.
    pub(super) fn overlay_open(&self, cx: &App) -> bool {
        self.quick_open.is_some()
            || self.app_search.is_some()
            || self.remote_project_picker.is_some()
            || self.image_lightbox.is_some()
            || self.menu.is_some()
            || self.renaming.is_some()
            || self.link_dialog.is_some()
            || self.action_dialog.is_some()
            || self.background_dialog.is_some()
            || self.folder_picker.is_some()
            || self.classic_worktree_picker.is_some()
            || self.notification_state.whats_new.is_some()
            || self.resources.read(cx).is_open()
    }
}
