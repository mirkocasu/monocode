//! Panes of a tab: what each pane id shows, dispatched once on its kind.
use super::{PaneMark, Shell};
use crate::workspace::PaneKind;
use gpui::{App, Context, Window};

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
            _ => self.side_pane_title(id, cx),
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
}
