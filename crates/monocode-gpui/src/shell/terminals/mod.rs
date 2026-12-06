//! Terminals: the project's dock, the right panel's Terminal tab and the
//! terminal panes of the title bar. Where a new shell opens follows the
//! placement preference; closing a shell that runs something asks first,
//! wherever it lives.
mod dock;
mod panes;

pub(super) use dock::{FOOTER_GAP, footer_separator};
pub(super) use panes::terminal_drag_ghost;

use super::Shell;
use crate::{
    motion::tab_strip::TabMotion,
    settings::TerminalPlacement,
    workspace::{DockSide, DockTerminalId},
};
use crate::{
    motion::{reorder::Shifts, slide::PaneSlide},
    terminal::{Terminal, TerminalEvent},
    ui::AnchorSlot,
};
use gpui::EntityId;
use gpui::prelude::*;
use gpui::{App, Context, Entity, Focusable, ScrollHandle, SharedString, Window};
use monocode_core::util::paths::{basename, is_remote_path};
use std::collections::HashMap;

/// Where the current project's terminals open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Placement {
    /// The project's dock on a side of the workspace.
    Dock,
    /// The right panel's Terminal tab, which shows the dock's shells.
    Panel,
    /// Title bar tabs and panes beside the chats; the dock stays for actions.
    Title,
}

#[derive(PartialEq, Eq)]
struct Shown {
    project: String,
    app_view: bool,
    dock: Vec<EntityId>,
    on_screen: Option<EntityId>,
    panes: Vec<EntityId>,
    panes_on_screen: Vec<EntityId>,
}

#[derive(Default)]
pub(super) struct Terminals {
    /// Live terminals of each project's dock.
    dock: HashMap<DockTerminalId, Entity<Terminal>>,
    /// The project, app view, terminals and drawn terminals last synced, see
    /// `sync_terminals`.
    shown: Option<Shown>,
    /// Live shells of `workspace.terminal_panes`, spawned when first shown.
    panes: HashMap<i64, Entity<Terminal>>,
    /// A project's dock sliding open (toward 1) or shut (toward 0).
    slide: Option<(String, PaneSlide)>,
    resize: Option<(f32, f32)>,
    hover: Option<usize>,
    /// Tab animations for the dock's terminals, with each tab's last title.
    tab_motion: TabMotion<EntityId, SharedString>,
    drag: Option<dock::DockTabDrag>,
    shifts: Shifts<EntityId>,
    skip_click: bool,
    tab_scroll: ScrollHandle,
    move_anchor: AnchorSlot,
    chip_anchor: AnchorSlot,
    live_mark: Option<Entity<dock::LiveMark>>,
}

impl Terminals {
    pub(super) fn resizing(&self) -> bool {
        self.resize.is_some()
    }
    pub(super) fn end_resize(&mut self) -> bool {
        self.resize.take().is_some()
    }
}

/// A terminal whose foreground process is not the shell.
struct Running {
    ix: usize,
    process: String,
    label: String,
}
impl Running {
    fn of(ix: usize, terminal: &Terminal) -> Option<Self> {
        let process = terminal.foreground.as_deref()?.trim();
        (!process.is_empty()).then(|| Self {
            ix,
            process: process.to_owned(),
            label: basename(&terminal.cwd),
        })
    }
}

/// What closing asks about one running terminal, and the button that agrees.
#[derive(Clone, Copy)]
pub(super) struct CloseAsk {
    question: &'static str,
    button: &'static str,
}
pub(super) const CLOSE_ANYWAY: CloseAsk = CloseAsk {
    question: "Close this terminal anyway?",
    button: "Close",
};
/// The panel's last terminal is never closed: closing it hides the panel.
const STOP_AND_HIDE: CloseAsk = CloseAsk {
    question: "Stop it and close the panel?",
    button: "Stop",
};

/// The prompt before closing terminals that still run something.
fn close_message(running: &[Running], ask: CloseAsk) -> Option<String> {
    match running {
        [] => None,
        [one] => Some(format!(
            "\"{}\" is still running in {}. {}",
            one.process, one.label, ask.question
        )),
        many => Some(format!(
            "These terminals are still running:\n{}\n\nClose them anyway?",
            many.iter()
                .map(|r| format!("• {} ({})", r.label, r.process))
                .collect::<Vec<_>>()
                .join("\n")
        )),
    }
}

impl Shell {
    pub(super) fn terminal_placement(&self, cx: &App) -> Placement {
        if is_remote_path(&self.workspace.project) {
            return Placement::Dock;
        }
        match self.workspace.preferences.terminal_placement_kind() {
            // The panel placement belongs to the new layout, wherever its
            // right panel can open.
            TerminalPlacement::Panel
                if !self.layout_mode().is_classic()
                    && !self.mono_active(cx)
                    && self.git.read(cx).available() =>
            {
                Placement::Panel
            }
            TerminalPlacement::Title => Placement::Title,
            _ => Placement::Dock,
        }
    }
    /// The focused session's worktree, else its folder, else the project.
    pub(super) fn terminal_cwd(&self, cx: &App) -> String {
        self.active_session()
            .and_then(|id| self.sessions.view(id))
            .map(|view| view.read(cx).working_copy().to_owned())
            .unwrap_or_else(|| self.working_copy().to_owned())
    }
    fn spawn_terminal(&mut self, cwd: String, cx: &mut Context<Self>) -> Entity<Terminal> {
        let terminal = cx.new(|cx| Terminal::new(cwd, cx));
        cx.subscribe(&terminal, |_, terminal, event: &TerminalEvent, cx| {
            if matches!(event, TerminalEvent::ExitedCleanly) {
                // `exit` closes its tab, as in other terminals.
                cx.spawn(async move |this, cx| {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.close_exited_terminal(&terminal, window, cx)
                    });
                })
                .detach();
            }
            cx.notify();
        })
        .detach();
        terminal
    }
    fn close_exited_terminal(
        &mut self,
        terminal: &Entity<Terminal>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dock_hit = self.workspace.docks_iter().find_map(|(project, dock)| {
            let ix = dock
                .entries()
                .iter()
                .position(|entry| self.terminals.dock.get(&entry.id) == Some(terminal))?;
            Some((project.to_owned(), ix, dock.entries().len() == 1))
        });
        if let Some((project, ix, last)) = dock_hit {
            let panel = project == self.workspace.project
                && self.terminal_placement(cx) == Placement::Panel
                && self.panel_terminal_shown(cx);
            self.remove_terminal(&project, ix, window, cx);
            // The panel makes a fresh shell when it opens again.
            if panel && last {
                self.set_right_panel_open(false, window, cx);
            }
            return;
        }
        if let Some(pane) = self
            .terminals
            .panes
            .iter()
            .find_map(|(&pane, t)| (t == terminal).then_some(pane))
        {
            self.close_pane(pane, window, cx);
        }
    }
    /// A fresh shell in `cwd` as the last tab of `project`'s dock, which
    /// `open` shows.
    pub(super) fn add_dock_terminal(
        &mut self,
        project: &str,
        cwd: String,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Entity<Terminal> {
        let viewport = (self.viewport_width, self.viewport_height);
        let id = self
            .workspace
            .dock_add_terminal(project, cwd.clone(), viewport, open);
        let terminal = self.spawn_terminal(cwd, cx);
        self.terminals.dock.insert(id, terminal.clone());
        terminal
    }
    /// A restored dock reopens its tabs as fresh shells once it is shown.
    pub(super) fn ensure_terminals(&mut self, project: &str, cx: &mut Context<Self>) {
        if is_remote_path(project) {
            return;
        }
        let Some(entries) = self
            .workspace
            .dock(project)
            .map(|dock| dock.entries().to_vec())
        else {
            return;
        };
        for entry in entries {
            if !self.terminals.dock.contains_key(&entry.id) {
                let terminal = self.spawn_terminal(entry.cwd, cx);
                self.terminals.dock.insert(entry.id, terminal);
            }
        }
    }
    pub(super) fn live_terminals_for(&self, project: &str) -> Vec<Entity<Terminal>> {
        self.workspace
            .dock(project)
            .map(|dock| {
                dock.entries()
                    .iter()
                    .filter_map(|entry| self.terminals.dock.get(&entry.id).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }
    pub(super) fn live_terminals(&self) -> Vec<Entity<Terminal>> {
        self.live_terminals_for(&self.workspace.project)
    }
    fn live_terminal_ids(&self) -> Vec<EntityId> {
        self.live_terminals()
            .iter()
            .map(Entity::entity_id)
            .collect()
    }
    fn dock_terminal_at(
        &self,
        project: &str,
        ix: usize,
    ) -> Option<(DockTerminalId, Entity<Terminal>)> {
        let id = self.workspace.dock(project)?.entries().get(ix)?.id;
        let terminal = self.terminals.dock.get(&id)?.clone();
        Some((id, terminal))
    }
    fn dock_index_of(&self, project: &str, terminal: &Entity<Terminal>) -> Option<usize> {
        self.workspace
            .dock(project)?
            .entries()
            .iter()
            .position(|entry| self.terminals.dock.get(&entry.id) == Some(terminal))
    }
    fn active_dock_terminal(&self, project: &str) -> Option<Entity<Terminal>> {
        let id = self.workspace.dock(project)?.active_id()?;
        self.terminals.dock.get(&id).cloned()
    }
    /// The focused terminal of the current project's dock.
    pub(super) fn dock_focused(&self, window: &Window, cx: &App) -> Option<usize> {
        self.workspace
            .dock(&self.workspace.project)?
            .entries()
            .iter()
            .position(|entry| {
                self.terminals
                    .dock
                    .get(&entry.id)
                    .is_some_and(|t| t.focus_handle(cx).contains_focused(window, cx))
            })
    }
    pub(super) fn dock_terminal_visible(&self, cx: &App) -> bool {
        let project = &self.workspace.project;
        if self.active_dock_terminal(project).is_none() {
            return false;
        }
        match self.terminal_placement(cx) {
            Placement::Panel => self.panel_terminal_shown(cx),
            Placement::Dock => self
                .workspace
                .dock(project)
                .is_some_and(|dock| dock.open && !dock.is_empty()),
            Placement::Title => false,
        }
    }
    pub(super) fn focus_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(terminal) = self.active_dock_terminal(&self.workspace.project) {
            if let Some(id) = self.active_session() {
                self.session_focus.insert(id, super::SessionFocus::Terminal);
            }
            let focus = terminal.focus_handle(cx);
            window.focus(&focus, cx);
        }
    }
    /// Scrolls the dock's strip to its active tab.
    pub(super) fn reveal_dock_tab(&self, project: &str) {
        if let Some(dock) = self.workspace.dock(project) {
            self.terminals
                .tab_scroll
                .scroll_to_item(dock.active_index());
        }
    }
    pub(super) fn slide_dock(&mut self, open: bool, cx: &mut Context<Self>) {
        let project = self.workspace.project.clone();
        let Some(size) = self.workspace.dock(&project).map(|d| d.size()) else {
            return;
        };
        if cx.reduce_motion() {
            self.terminals.slide = None;
            return;
        }
        let to = if open { 1. } else { 0. };
        let previous = self
            .terminals
            .slide
            .take()
            .filter(|(p, _)| *p == project)
            .map(|(_, slide)| slide);
        self.terminals.slide = Some((
            project.clone(),
            PaneSlide::toward(previous, 1. - to, to, size, crate::motion::now(cx)),
        ));
    }
    fn panel_terminal_shown(&self, cx: &App) -> bool {
        self.workspace.right_panel_open
            && !self.app_view_open()
            && self
                .right_panel
                .as_ref()
                .is_some_and(|p| p.read(cx).tab(cx) == crate::right_panel::RightTab::Terminal)
    }
    /// The panel's Terminal tab always has a shell to show.
    pub(super) fn ensure_panel_terminal(&mut self, cx: &mut Context<Self>) {
        let project = self.workspace.project.clone();
        self.ensure_terminals(&project, cx);
        if self.workspace.dock(&project).is_some_and(|d| !d.is_empty()) {
            return;
        }
        let cwd = self.terminal_cwd(cx);
        self.add_dock_terminal(&project, cwd, false, cx);
        self.save(cx);
    }
    /// Opens the right panel on its Terminal tab and focuses the shell.
    pub(super) fn show_panel_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_right_panel(window, cx);
        self.ensure_panel_terminal(cx);
        if let Some(panel) = self.right_panel.clone() {
            panel.update(cx, |p, cx| {
                p.set_terminal_tab(true, cx);
                p.select(crate::right_panel::RightTab::Terminal, cx);
            });
        }
        self.set_right_panel_open(true, window, cx);
        self.focus_terminal(window, cx);
        self.invalidate_chrome(cx);
        cx.notify();
    }
    /// Terminal: New (cmd-`): another terminal in the project's dock, which
    /// opens if it was hidden, or in the panel's Terminal tab.
    pub(super) fn new_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if is_remote_path(&self.workspace.project) {
            self.error = Some("Terminals are not available on remote projects.".into());
            cx.notify();
            return;
        }
        if self.app_view_open() {
            return;
        }
        let project = self.workspace.project.clone();
        let cwd = self.terminal_cwd(cx);
        let was_open = self
            .workspace
            .dock(&project)
            .is_some_and(|d| d.open && !d.is_empty());
        self.ensure_terminals(&project, cx);
        let in_panel = self.terminal_placement(cx) == Placement::Panel;
        self.add_dock_terminal(&project, cwd, !in_panel, cx);
        self.reveal_dock_tab(&project);
        if in_panel {
            self.show_panel_terminal(window, cx);
            self.save(cx);
            return;
        }
        if !was_open {
            self.slide_dock(true, cx);
        }
        self.focus_terminal(window, cx);
        self.fit_sidebar(cx);
        self.save(cx);
        cx.notify();
    }
    /// Toggle Terminal. Title bar terminals open a new tab each time.
    pub(super) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if is_remote_path(&self.workspace.project) {
            self.error = Some("Terminals are not available on remote projects.".into());
            cx.notify();
            return;
        }
        match self.terminal_placement(cx) {
            Placement::Title => self.new_title_terminal(window, cx),
            Placement::Panel if self.panel_terminal_shown(cx) => {
                if let Some(id) = self.active_session() {
                    self.clear_session_terminal_focus(id);
                }
                self.set_right_panel_open(false, window, cx)
            }
            Placement::Panel => self.show_panel_terminal(window, cx),
            Placement::Dock => self.toggle_dock(window, cx),
        }
    }
    /// Terminal: Split (cmd-shift-j). Title bar terminals split beside the
    /// focused pane; the dock and the panel have no pane to split, so they
    /// add a tab.
    pub(super) fn split_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_placement(cx) == Placement::Title {
            self.split_title_terminal(window, cx)
        } else {
            self.new_terminal(window, cx)
        }
    }
    /// The footer's Terminal button and the dock's Hide: show or hide the
    /// dock, or the panel's Terminal tab where the panel hosts the shells.
    fn toggle_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_placement(cx) == Placement::Panel {
            self.toggle_terminal(window, cx);
            return;
        }
        let project = self.workspace.project.clone();
        let Some(open) = self
            .workspace
            .dock(&project)
            .filter(|d| !d.is_empty())
            .map(|d| !d.open)
        else {
            self.new_terminal(window, cx);
            return;
        };
        self.workspace.dock_set_open(&project, open);
        self.slide_dock(open, cx);
        if open {
            self.ensure_terminals(&project, cx);
            self.focus_terminal(window, cx);
        } else if self.dock_focused(window, cx).is_some() {
            if let Some(id) = self.active_session() {
                self.clear_session_terminal_focus(id);
            }
            self.focus_active(window, cx);
        }
        self.fit_sidebar(cx);
        self.save(cx);
        cx.notify();
    }
    fn select_terminal(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.workspace.project.clone();
        if let Some(active) = self.workspace.dock_set_active_index(&project, ix) {
            self.terminals.tab_scroll.scroll_to_item(active);
        }
        self.focus_terminal(window, cx);
        self.save(cx);
        cx.notify();
    }
    fn owns_terminal(&self, terminal: &Entity<Terminal>) -> bool {
        self.terminals.dock.values().any(|t| t == terminal)
            || self.terminals.panes.values().any(|t| t == terminal)
    }
    /// Closing terminals that still run something asks first, then `close`
    /// runs; with nothing running it runs at once.
    fn confirm_close_terminals(
        &mut self,
        terminals: Vec<Entity<Terminal>>,
        ask: CloseAsk,
        window: &mut Window,
        cx: &mut Context<Self>,
        close: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let pending = terminals
            .iter()
            .filter_map(|terminal| {
                let group = terminal.update(cx, |t, cx| t.probe_hidden_foreground(cx))?;
                Some((terminal.downgrade(), group))
            })
            .collect::<Vec<_>>();
        if pending.is_empty() {
            self.prompt_close_terminals(&terminals, ask, window, cx, close);
            return;
        }
        let tracked = terminals
            .into_iter()
            .map(|terminal| terminal.downgrade())
            .collect::<Vec<_>>();
        let groups = pending.iter().map(|(_, group)| *group).collect::<Vec<_>>();
        let work = cx.background_executor().spawn(async move {
            groups
                .into_iter()
                .map(crate::terminal::foreground_label)
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let resolved = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                for ((terminal, group), label) in pending.into_iter().zip(resolved) {
                    if let Some(terminal) = terminal.upgrade().filter(|t| this.owns_terminal(t)) {
                        terminal.update(cx, |t, cx| t.apply_probed_foreground(group, label, cx));
                    }
                }
                let live = tracked
                    .into_iter()
                    .filter_map(|t| t.upgrade().filter(|t| this.owns_terminal(t)))
                    .collect::<Vec<_>>();
                this.prompt_close_terminals(&live, ask, window, cx, close);
            });
        })
        .detach();
    }
    fn prompt_close_terminals(
        &mut self,
        terminals: &[Entity<Terminal>],
        ask: CloseAsk,
        window: &mut Window,
        cx: &mut Context<Self>,
        close: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let running = terminals
            .iter()
            .enumerate()
            .filter_map(|(ix, terminal)| Running::of(ix, terminal.read(cx)))
            .collect::<Vec<_>>();
        let Some(message) = close_message(&running, ask) else {
            close(self, window, cx);
            return;
        };
        let answer = window.prompt(
            gpui::PromptLevel::Critical,
            &message,
            None,
            &[ask.button, "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if matches!(answer.await, Ok(0)) {
                let _ = this.update_in(cx, close);
            }
        })
        .detach();
    }
    /// Closes the dock's terminal at `ix`. The panel's last terminal stays:
    /// closing it hides the panel, and stops whatever it was running.
    pub(super) fn close_terminal(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.workspace.project.clone();
        let Some((_, terminal)) = self.dock_terminal_at(&project, ix) else {
            return;
        };
        let last_in_panel = self.terminal_placement(cx) == Placement::Panel
            && self
                .workspace
                .dock(&project)
                .is_some_and(|d| d.entries().len() == 1);
        if last_in_panel {
            self.confirm_close_terminals(
                vec![terminal.clone()],
                STOP_AND_HIDE,
                window,
                cx,
                move |this, window, cx| {
                    if terminal.read(cx).foreground.is_some() {
                        terminal.update(cx, |t, cx| t.stop_foreground(cx));
                    }
                    this.set_right_panel_open(false, window, cx);
                },
            );
            return;
        }
        self.confirm_close_terminals(
            vec![terminal.clone()],
            CLOSE_ANYWAY,
            window,
            cx,
            move |this, window, cx| {
                if let Some(ix) = this.dock_index_of(&project, &terminal) {
                    this.remove_terminal(&project, ix, window, cx);
                }
            },
        );
    }
    fn remove_terminal(
        &mut self,
        project: &str,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_project = project == self.workspace.project;
        let had_focus = active_project && self.dock_focused(window, cx).is_some();
        let Some(term_id) = self
            .workspace
            .dock(project)
            .and_then(|d| d.entries().get(ix))
            .map(|e| e.id)
        else {
            return;
        };
        self.terminals.dock.remove(&term_id);
        let Some(has_more) = self.workspace.dock_close_terminal(project, term_id) else {
            return;
        };
        if !has_more {
            if active_project {
                // The last terminal closes the dock; it slides shut empty.
                self.slide_dock(false, cx);
                if had_focus {
                    if let Some(id) = self.active_session() {
                        self.clear_session_terminal_focus(id);
                    }
                    self.focus_active(window, cx);
                }
                self.fit_sidebar(cx);
            }
        } else if had_focus {
            self.focus_terminal(window, cx);
        }
        self.save(cx);
        cx.notify();
    }
    pub(super) fn set_dock_side(&mut self, side: DockSide, cx: &mut Context<Self>) {
        let viewport = (self.viewport_width, self.viewport_height);
        let project = self.workspace.project.clone();
        self.workspace.dock_set_side(&project, side, viewport);
        self.terminals.slide = None;
        self.fit_sidebar(cx);
        self.save(cx);
        cx.notify();
    }
    /// Dock, pane and title bar terminals all keep a shell in their folder,
    /// so a worktree that holds one is still in use.
    pub(super) fn terminal_inside(&self, path: &str, cx: &App) -> bool {
        use monocode_core::files::is_equal_or_inside;
        self.terminals
            .dock
            .values()
            .chain(self.terminals.panes.values())
            .any(|t| is_equal_or_inside(&t.read(cx).cwd, path))
            || self
                .workspace
                .terminal_panes()
                .any(|(_, pane)| is_equal_or_inside(&pane.cwd, path))
    }
    /// The dock terminal the window draws, if any: the active tab of an open
    /// or sliding dock, or of the panel's Terminal tab while the panel shows
    /// or slides.
    fn terminal_on_screen(&self, cx: &App) -> Option<EntityId> {
        if self.workspace_covered(cx) {
            return None;
        }
        let project = &self.workspace.project;
        let shown = if self.terminal_placement(cx) == Placement::Panel {
            self.right_panel_shown(cx)
                && self
                    .right_panel
                    .as_ref()
                    .is_some_and(|p| p.read(cx).tab(cx) == crate::right_panel::RightTab::Terminal)
        } else {
            self.terminals
                .slide
                .as_ref()
                .is_some_and(|(slid, _)| slid == project)
                || self.workspace.dock(project).is_some_and(|dock| dock.open)
        };
        shown
            .then(|| self.active_dock_terminal(project))
            .flatten()
            .map(|terminal| terminal.entity_id())
    }
    /// Terminals show while their project's dock does, and terminal panes
    /// while drawn; the dock's tabs of a restored project start their shells
    /// once it is shown.
    pub(super) fn sync_terminals(&mut self, cx: &mut Context<Self>) {
        self.start_shown_terminals(cx);
        let project = self.workspace.project.clone();
        // Touching a terminal redraws the window on its output, so they are
        // only touched when what they show changes.
        let on_screen = self.terminal_on_screen(cx);
        let mut dock: Vec<EntityId> = self
            .terminals
            .dock
            .values()
            .map(|terminal| terminal.entity_id())
            .collect();
        dock.sort_unstable();
        let mut panes: Vec<EntityId> = self
            .terminals
            .panes
            .values()
            .map(|terminal| terminal.entity_id())
            .collect();
        panes.sort_unstable();
        let mut panes_on_screen: Vec<EntityId> = if self.terminals.panes.is_empty() {
            Vec::new()
        } else {
            let now = crate::motion::now(cx);
            self.session_surfaces(now, cx)
                .into_iter()
                .filter_map(|id| self.terminals.panes.get(&id).map(Entity::entity_id))
                .collect()
        };
        panes_on_screen.sort_unstable();
        panes_on_screen.dedup();
        let shown = Shown {
            project: project.clone(),
            app_view: self.app_view_open(),
            dock,
            on_screen,
            panes,
            panes_on_screen,
        };
        if self.terminals.shown.as_ref() == Some(&shown) {
            return;
        }
        for (path, dock) in self.workspace.docks_iter() {
            let visible = path == project && !self.app_view_open();
            for entry in dock.entries() {
                if let Some(terminal) = self.terminals.dock.get(&entry.id) {
                    let drawn = on_screen == Some(terminal.entity_id());
                    terminal.update(cx, |t, cx| {
                        t.set_visible(visible, cx);
                        t.set_on_screen(drawn, cx);
                    });
                }
            }
        }
        for terminal in self.terminals.panes.values() {
            let drawn = shown.panes_on_screen.contains(&terminal.entity_id());
            terminal.update(cx, |t, cx| {
                t.set_visible(drawn, cx);
                t.set_on_screen(drawn, cx);
            });
        }
        self.terminals.shown = Some(shown);
    }
    /// Shells start only once their dock or panel tab shows, not while a
    /// page or a Mono covers the workspace.
    fn start_shown_terminals(&mut self, cx: &mut Context<Self>) {
        if self.workspace_covered(cx) {
            return;
        }
        if self.terminal_placement(cx) == Placement::Panel {
            if self.right_panel_shown(cx) && self.panel_terminal_shown(cx) {
                self.ensure_panel_terminal(cx);
            }
            return;
        }
        let project = self.workspace.project.clone();
        let sliding = self
            .terminals
            .slide
            .as_ref()
            .is_some_and(|(slid, _)| *slid == project);
        if self
            .workspace
            .dock(&project)
            .is_some_and(|dock| dock.open || sliding)
        {
            self.ensure_terminals(&project, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Section;
    use crate::shell::tests::window;
    use crate::{
        shell::{Shell, bind_keys},
        store::Database,
        terminal::Terminal,
        workspace::{TitleTab, Workspace},
    };
    use gpui::TestAppContext;
    use gpui::{App, Entity, px};
    use monocode_core::util::paths::basename;

    fn frames(cx: &mut TestAppContext, count: usize) {
        for _ in 0..count {
            cx.refresh().unwrap();
            cx.run_until_parked();
        }
    }

    fn run(terminal: &Entity<Terminal>, process: &str, cx: &mut App) {
        terminal.update(cx, |t, _| t.foreground = Some(process.into()));
    }

    #[gpui::test]
    fn every_close_path_asks_the_same_question_about_a_running_shell(cx: &mut TestAppContext) {
        let (window, _, owner) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let folder = window
            .update(cx, |shell, w, cx| {
                shell.open(owner, w, cx);
                shell.new_terminal(w, cx);
                shell.new_terminal(w, cx);
                let busy = shell.live_terminals()[1].clone();
                run(&busy, "vite", cx);
                basename(&busy.read(cx).cwd)
            })
            .unwrap();
        let expected =
            format!("\"vite\" is still running in {folder}. Close this terminal anyway?");
        // The dock's own close, then Close Others from the idle tab.
        window
            .update(cx, |shell, w, cx| shell.close_terminal(1, w, cx))
            .unwrap();
        assert_eq!(cx.pending_prompt().unwrap().0, expected);
        cx.simulate_prompt_answer("Cancel");
        window
            .update(cx, |shell, w, cx| shell.close_other_terminals(0, w, cx))
            .unwrap();
        assert_eq!(cx.pending_prompt().unwrap().0, expected);
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        // A title bar terminal running the same thing asks the same.
        let pane = window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.live_terminals().len(), 2);
                shell.workspace.preferences.set_terminal_placement("title");
                shell.new_title_terminal(w, cx);
                let pane = shell.workspace.active.unwrap();
                run(&shell.terminals.panes[&pane].clone(), "vite", cx);
                shell.confirm_close_terminal_panes(&[pane], w, cx, |_, _, _| {});
                pane
            })
            .unwrap();
        assert_eq!(cx.pending_prompt().unwrap().0, expected);
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.terminals.panes.contains_key(&pane))
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_running_dock_terminal_closes_only_once_confirmed(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let busy = window
            .update(cx, |shell, w, cx| {
                shell.new_terminal(w, cx);
                shell.new_terminal(w, cx);
                let busy = shell.live_terminals()[0].clone();
                run(&busy, "sleep", cx);
                shell.close_terminal(0, w, cx);
                busy
            })
            .unwrap();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.live_terminals().len(), 2);
                shell.close_terminal(0, w, cx);
            })
            .unwrap();
        cx.simulate_prompt_answer("Close");
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.live_terminals().len(), 1);
                assert!(!shell.live_terminals().contains(&busy));
                // An idle shell closes without asking.
                shell.close_terminal(0, w, cx);
                assert!(shell.live_terminals().is_empty());
            })
            .unwrap();
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    fn the_panels_last_running_terminal_asks_to_stop_and_hide(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let terminal = window
            .update(cx, |shell, w, cx| {
                cx.set_reduce_motion(true);
                shell.workspace.set_classic_layout(false);
                shell.layout_changed(cx);
                shell.workspace.preferences.set_terminal_placement("panel");
                shell.toggle_terminal(w, cx);
                assert!(shell.workspace.right_panel_open);
                let terminal = shell.live_terminals()[0].clone();
                run(&terminal, "vite", cx);
                shell.close_terminal(0, w, cx);
                terminal
            })
            .unwrap();
        let folder = window
            .update(cx, |_, _, cx| basename(&terminal.read(cx).cwd))
            .unwrap();
        assert_eq!(
            cx.pending_prompt().unwrap().0,
            format!("\"vite\" is still running in {folder}. Stop it and close the panel?")
        );
        cx.simulate_prompt_answer("Stop");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.workspace.right_panel_open);
                assert_eq!(shell.live_terminals(), std::slice::from_ref(&terminal));
                assert!(terminal.read(cx).foreground.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_panels_terminal_is_on_screen_only_while_its_tab_shows(cx: &mut TestAppContext) {
        use crate::right_panel::RightTab;
        let (window, _, _) = window(cx);
        let terminal = window
            .update(cx, |shell, w, cx| {
                cx.set_reduce_motion(true);
                shell.workspace.set_classic_layout(false);
                shell.layout_changed(cx);
                shell.workspace.preferences.set_terminal_placement("panel");
                shell.toggle_terminal(w, cx);
                shell.live_terminals()[0].clone()
            })
            .unwrap();
        cx.run_until_parked();
        let on_screen = |cx: &mut TestAppContext| terminal.read_with(cx, |t, _| t.is_on_screen());
        assert!(on_screen(cx));
        let select = |tab: RightTab, cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, cx| {
                    let panel = shell.right_panel.clone().unwrap();
                    panel.update(cx, |panel, cx| panel.select(tab, cx));
                })
                .unwrap();
            cx.run_until_parked();
        };
        select(RightTab::Files, cx);
        assert!(!on_screen(cx), "another tab hides the shell");
        select(RightTab::Terminal, cx);
        assert!(on_screen(cx), "its own tab shows it again");
    }

    #[gpui::test]
    fn a_worktree_is_in_use_by_a_shell_in_any_placement(cx: &mut TestAppContext) {
        let (window, _, owner) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let tree = "/work/monocode-trees/feature";
        let other = "/work/monocode-trees/other";
        window
            .update(cx, |shell, w, cx| {
                shell.open(owner, w, cx);
                let project = shell.workspace.project.clone();
                // Dock.
                shell.add_dock_terminal(&project, format!("{tree}/src"), true, cx);
                assert!(shell.terminal_inside(tree, cx));
                assert!(!shell.terminal_inside(other, cx));
                shell.close_terminal(0, w, cx);
                assert!(!shell.terminal_inside(tree, cx));
            })
            .unwrap();
        for split in [false, true] {
            window
                .update(cx, |shell, w, cx| {
                    shell.workspace.preferences.set_terminal_placement("title");
                    shell.open(owner, w, cx);
                    let cwd = shell.terminal_cwd(cx);
                    if split {
                        shell.split_terminal(w, cx);
                    } else {
                        shell.toggle_terminal(w, cx);
                    }
                    let pane = shell.workspace.active.unwrap();
                    assert!(shell.workspace.is_terminal_pane(pane));
                    assert!(shell.terminal_inside(&cwd, cx));
                    assert!(!shell.terminal_inside(other, cx));
                    if split {
                        shell.close_pane(pane, w, cx);
                    } else {
                        shell.close_title_tabs(&[TitleTab::Session(pane)], None, w, cx);
                    }
                    assert!(!shell.workspace.is_terminal_pane(pane));
                    assert!(!shell.terminal_inside(&cwd, cx));
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn the_terminal_dock_toggles_adds_closes_and_moves(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        cx.update(|cx| {
            bind_keys(cx);
            crate::terminal::bind(cx);
            cx.set_reduce_motion(true);
        });
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.focus_active(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        assert!(cx.debug_bounds("terminal-dock").is_none());
        cx.simulate_keystrokes("cmd-j");
        cx.run_until_parked();
        let project = window
            .update(cx, |shell, w, cx| {
                let project = shell.workspace.project.clone();
                let dock = shell.workspace.dock(&project).unwrap();
                assert!(dock.open);
                assert_eq!(dock.cwds(), vec![project.as_str()]);
                assert_eq!(shell.live_terminals().len(), 1);
                // The new terminal has the keys.
                assert_eq!(shell.dock_focused(w, cx), Some(0));
                project
            })
            .unwrap();
        let dock = cx.debug_bounds("terminal-dock").unwrap();
        assert!((dock.size.height - px(220.)).abs() < px(2.));
        // ⌘T in the dock opens another terminal, not a session tab.
        let tabs = window
            .update(cx, |s, _, _| s.workspace.tabs().len())
            .unwrap();
        cx.simulate_keystrokes("cmd-t");
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.workspace.tabs().len(), tabs);
                let dock = shell.workspace.dock(&project).unwrap();
                assert_eq!(dock.entries().len(), 2);
                assert_eq!(dock.active_index(), 1);
                assert_eq!(shell.dock_focused(w, cx), Some(1));
            })
            .unwrap();
        assert!(cx.debug_bounds("terminal-tab-1").is_some());
        // ⌘W closes the focused terminal; the session tab stays.
        cx.simulate_keystrokes("cmd-w");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.tabs().len(), tabs);
                assert_eq!(shell.workspace.dock(&project).unwrap().entries().len(), 1);
                assert_eq!(shell.live_terminals().len(), 1);
            })
            .unwrap();
        // Docked right, it takes width: a narrow window gives up its sidebar.
        cx.simulate_resize(gpui::size(px(1000.), px(800.)));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.dock_set_size(&project, 360.);
                shell.set_dock_side(DockSide::Right, cx);
                assert!(!shell.workspace.sidebar_visible);
            })
            .unwrap();
        cx.run_until_parked();
        let dock = cx.debug_bounds("terminal-dock").unwrap();
        assert!((dock.size.width - px(360.)).abs() < px(2.), "{dock:?}");
        // ⌘J hides it and the composer takes the keys back.
        window
            .update(cx, |shell, w, cx| shell.focus_terminal(w, cx))
            .unwrap();
        cx.simulate_keystrokes("cmd-j");
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert!(!shell.workspace.dock(&project).unwrap().open);
                assert_eq!(shell.dock_focused(w, cx), None);
                assert!(shell.workspace.sidebar_visible);
            })
            .unwrap();
        assert!(cx.debug_bounds("terminal-dock").is_none());
    }
    #[gpui::test]
    fn closed_terminals_leave_no_subscriptions_behind(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let cycle = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, w, cx| {
                    shell.new_terminal(w, cx);
                    let terminal = shell.live_terminals()[0].downgrade();
                    shell.close_terminal(0, w, cx);
                    terminal
                })
                .unwrap()
        };
        cycle(cx);
        cx.run_until_parked();
        let baseline = window
            .update(cx, |shell, _, _| shell.observations.len())
            .unwrap();
        let closed = (0..10).map(|_| cycle(cx)).collect::<Vec<_>>();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.observations.len(), baseline);
            })
            .unwrap();
        assert!(closed.iter().all(|t| t.upgrade().is_none()));
    }

    #[gpui::test]
    fn output_in_a_collapsed_dock_renders_no_frame_until_it_is_shown(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let terminal = window
            .update(cx, |shell, w, cx| {
                shell.new_terminal(w, cx);
                let project = shell.workspace.project.clone();
                shell.workspace.dock_set_open(&project, false);
                cx.notify();
                shell.live_terminals()[0].clone()
            })
            .unwrap();
        frames(cx, 2);
        let passes = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |shell, _| shell.render_passes)
                .unwrap()
        };
        cx.update(|_| {});
        let before = passes(cx);
        assert!(!terminal.read_with(cx, |t, _| t.is_on_screen()));
        terminal.update(cx, |t, cx| t.output_arrived(cx));
        cx.run_until_parked();
        assert_eq!(passes(cx), before, "output nobody sees draws nothing");
        window
            .update(cx, |shell, w, cx| shell.toggle_dock(w, cx))
            .unwrap();
        frames(cx, 2);
        cx.update(|_| {});
        let shown = passes(cx);
        assert!(shown > before, "showing the dock draws the latest output");
        terminal.update(cx, |t, cx| t.output_arrived(cx));
        cx.run_until_parked();
        assert!(passes(cx) > shown, "a shown terminal still redraws");
    }

    #[gpui::test]
    fn a_dock_that_slid_shut_stops_drawing_its_terminal(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let terminal = window
            .update(cx, |shell, w, cx| {
                shell.new_terminal(w, cx);
                shell.live_terminals()[0].clone()
            })
            .unwrap();
        frames(cx, 2);
        cx.update(|cx| cx.set_reduce_motion(false));
        let on_screen = |cx: &mut TestAppContext| terminal.read_with(cx, |t, _| t.is_on_screen());
        window
            .update(cx, |shell, w, cx| {
                shell.toggle_dock(w, cx);
                let (_, slide) = shell.terminals.slide.as_ref().unwrap();
                slide.freeze_elapsed(std::time::Duration::from_millis(50));
            })
            .unwrap();
        frames(cx, 2);
        assert!(on_screen(cx), "the closing slide still draws it");
        window
            .update(cx, |shell, _, _| {
                let (_, slide) = shell.terminals.slide.as_ref().unwrap();
                slide.elapsed(std::time::Duration::from_secs(5));
            })
            .unwrap();
        frames(cx, 2);
        window
            .update(cx, |shell, _, _| assert!(shell.terminals.slide.is_none()))
            .unwrap();
        assert!(!on_screen(cx));
    }

    #[gpui::test]
    fn the_panels_terminal_stays_on_screen_while_the_panel_slides_shut(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let terminal = window
            .update(cx, |shell, w, cx| {
                cx.set_reduce_motion(true);
                shell.workspace.set_classic_layout(false);
                shell.layout_changed(cx);
                shell.workspace.preferences.set_terminal_placement("panel");
                shell.toggle_terminal(w, cx);
                shell.live_terminals()[0].clone()
            })
            .unwrap();
        frames(cx, 2);
        cx.update(|cx| cx.set_reduce_motion(false));
        let on_screen = |cx: &mut TestAppContext| terminal.read_with(cx, |t, _| t.is_on_screen());
        window
            .update(cx, |shell, w, cx| {
                shell.toggle_terminal(w, cx);
                shell
                    .right_slide
                    .as_ref()
                    .unwrap()
                    .freeze_elapsed(std::time::Duration::from_millis(50));
            })
            .unwrap();
        frames(cx, 2);
        assert!(on_screen(cx), "the closing slide still draws it");
        window
            .update(cx, |shell, _, _| {
                assert!(!shell.workspace.right_panel_open);
                shell
                    .right_slide
                    .as_ref()
                    .unwrap()
                    .elapsed(std::time::Duration::from_secs(5));
            })
            .unwrap();
        frames(cx, 2);
        window
            .update(cx, |shell, _, _| assert!(shell.right_slide.is_none()))
            .unwrap();
        assert!(!on_screen(cx));
    }

    #[gpui::test]
    fn another_projects_terminal_output_does_not_redraw_the_window(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let (term_id, terminal) = window
            .update(cx, |shell, _, cx| {
                let term_id = shell.workspace.dock_add_terminal(
                    "/work/another-project",
                    "/tmp".into(),
                    (shell.viewport_width, shell.viewport_height),
                    true,
                );
                let terminal = cx.new(|cx| crate::terminal::Terminal::new("/tmp".into(), cx));
                shell.terminals.dock.insert(term_id, terminal.clone());
                cx.notify();
                (term_id, terminal)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.terminals.dock[&term_id].read(cx).is_visible());
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        let passes = window
            .read_with(cx, |shell, _| shell.render_passes)
            .unwrap();
        terminal.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(
            window
                .read_with(cx, |shell, _| shell.render_passes)
                .unwrap(),
            passes
        );
    }

    #[gpui::test]
    fn a_restored_dock_starts_its_terminals_outside_frames(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/work/monocode").unwrap();
        let mut state = Workspace::default();
        state.add_project("/work/monocode");
        state.open(summary.id);
        for _ in 0..4 {
            state.dock_add_terminal(
                "/work/monocode",
                "/work/monocode".into(),
                (1200., 800.),
                true,
            );
        }
        let saved = serde_json::to_string(&state).unwrap();
        let store = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(
                        store,
                        vec![summary],
                        "/work/monocode".into(),
                        Some(saved),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        let started = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, _| {
                    shell.live_terminals_for("/work/monocode").len()
                })
                .unwrap()
        };
        assert_eq!(started(cx), 4, "the shells start with the window");
        frames(cx, 3);
        window
            .update(cx, |shell, _, _| {
                shell.terminals.dock.clear();
                shell.terminals.shown = None;
            })
            .unwrap();
        frames(cx, 2);
        assert_eq!(started(cx), 0, "a frame starts none");
        window
            .update(cx, |shell, window, cx| {
                shell.open_settings(Section::General, window, cx)
            })
            .unwrap();
        assert_eq!(started(cx), 0, "nor does a dock Settings covers");
        window
            .update(cx, |shell, window, cx| shell.close_settings(window, cx))
            .unwrap();
        assert_eq!(started(cx), 4, "showing the dock again does");
        let drawn = window
            .update(cx, |shell, _, cx| {
                shell
                    .live_terminals_for("/work/monocode")
                    .iter()
                    .filter(|t| t.read(cx).is_on_screen())
                    .count()
            })
            .unwrap();
        assert_eq!(
            drawn, 1,
            "of the shells it starts, only the active tab is drawn"
        );
    }

    #[gpui::test]
    fn hidden_terminal_panes_stop_polling_and_redrawing_until_shown(cx: &mut TestAppContext) {
        use std::time::Duration;
        let (window, _, owner) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let passes = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |shell, _| shell.render_passes)
                .unwrap()
        };
        let state = |terminal: &Entity<Terminal>, cx: &mut TestAppContext| {
            terminal.read_with(cx, |t, _| (t.is_visible(), t.is_on_screen()))
        };
        let polls = |terminal: &Entity<Terminal>, cx: &mut TestAppContext| {
            terminal.read_with(cx, |t, _| t.foreground_polls())
        };

        // Title-bar terminal tab stays in the strip when another tab is active.
        let (title_pane, title_term) = window
            .update(cx, |shell, w, cx| {
                shell.workspace.preferences.set_terminal_placement("title");
                shell.open(owner, w, cx);
                shell.new_title_terminal(w, cx);
                let pane = shell.workspace.active.unwrap();
                (pane, shell.terminals.panes[&pane].clone())
            })
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&title_term, cx), (true, true));
        let initial_polls = polls(&title_term, cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(
            polls(&title_term, cx) > initial_polls,
            "a shown terminal pane polls its foreground process"
        );

        // Switching to another tab keeps the pane listed in tabs_frame, yet
        // hides it: output draws nothing and 1 Hz polling parks idle.
        window
            .update(cx, |shell, w, cx| shell.open(owner, w, cx))
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&title_term, cx), (false, false));
        cx.update(|_| {});
        let before = passes(cx);
        title_term.update(cx, |t, cx| t.output_arrived(cx));
        cx.run_until_parked();
        assert_eq!(
            passes(cx),
            before,
            "hidden title-bar terminal output draws nothing"
        );
        // One beat lets poll_foreground observe !visible and park Next::Idle.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let after_idle = polls(&title_term, cx);
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        assert_eq!(
            polls(&title_term, cx),
            after_idle,
            "hidden terminal pane stops 1 Hz foreground polling"
        );

        // Returning to the terminal tab repaints once and wakes polling.
        window
            .update(cx, |shell, w, cx| {
                shell.open_terminal_pane(title_pane, w, cx)
            })
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&title_term, cx), (true, true));
        assert!(
            polls(&title_term, cx) > after_idle,
            "showing the terminal pane wakes foreground polling"
        );
        cx.update(|_| {});
        let shown = passes(cx);
        assert!(shown > before);
        title_term.update(cx, |t, cx| t.output_arrived(cx));
        cx.run_until_parked();
        assert!(passes(cx) > shown, "a shown terminal pane still redraws");

        // Split terminal pane stays live when sibling chat focuses, pauses
        // under Inbox, Settings, and Mono, and resumes when uncovered.
        let split_term = window
            .update(cx, |shell, w, cx| {
                shell.open(owner, w, cx);
                shell.split_title_terminal(w, cx);
                let pane = shell.workspace.active.unwrap();
                shell.terminals.panes[&pane].clone()
            })
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&split_term, cx), (true, true));
        assert_eq!(state(&title_term, cx), (false, false));

        window
            .update(cx, |shell, w, cx| shell.focus_pane(owner, w, cx))
            .unwrap();
        frames(cx, 2);
        assert_eq!(
            state(&split_term, cx),
            (true, true),
            "a split terminal pane stays on screen while its sibling chat has focus"
        );

        window
            .update(cx, |shell, w, cx| shell.open_inbox(w, cx))
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&split_term, cx), (false, false));
        cx.update(|_| {});
        let under_inbox = passes(cx);
        split_term.update(cx, |t, cx| t.output_arrived(cx));
        cx.run_until_parked();
        assert_eq!(
            passes(cx),
            under_inbox,
            "terminal pane covered by Inbox draws nothing"
        );

        window
            .update(cx, |shell, w, cx| {
                shell.close_app_view(w, cx);
                shell.open_settings(Section::General, w, cx);
            })
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&split_term, cx), (false, false));

        window
            .update(cx, |shell, w, cx| {
                shell.close_settings(w, cx);
                shell.update_preferences(cx, |p| p.monos = true);
                let project = shell.workspace.project.clone();
                shell.mono_manager().update(cx, |monos, cx| {
                    let id = monos.create_test_mono(vec![project]).id.clone();
                    monos.open(&id, w, cx);
                });
            })
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&split_term, cx), (false, false));
        cx.update(|_| {});
        let under_mono = passes(cx);
        split_term.update(cx, |t, cx| t.output_arrived(cx));
        cx.run_until_parked();
        assert_eq!(
            passes(cx),
            under_mono,
            "terminal pane covered by a Mono draws nothing"
        );

        // Leaving the Mono brings the split terminal back on screen.
        window
            .update(cx, |shell, w, cx| shell.open(owner, w, cx))
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&split_term, cx), (true, true));

        // A dock terminal moved into a pane is also synced when hidden.
        let moved_term = window
            .update(cx, |shell, w, cx| {
                let project = shell.workspace.project.clone();
                let term = shell.add_dock_terminal(&project, project.clone(), true, cx);
                let pos = shell.visible_tabs(cx).len();
                shell.drop_dock_terminal(0, None, Some(pos), w, cx);
                term
            })
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&moved_term, cx), (true, true));
        assert_eq!(state(&split_term, cx), (false, false));
        window
            .update(cx, |shell, w, cx| shell.open(owner, w, cx))
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&moved_term, cx), (false, false));

        // A restored pane spawned during render also pauses once hidden or
        // when switching projects.
        window
            .update(cx, |shell, w, cx| {
                shell.open_terminal_pane(title_pane, w, cx);
                shell.terminals.panes.remove(&title_pane);
            })
            .unwrap();
        frames(cx, 2);
        let restored_term = window
            .read_with(cx, |shell, _| shell.terminals.panes[&title_pane].clone())
            .unwrap();
        assert_eq!(state(&restored_term, cx), (true, true));
        window
            .update(cx, |shell, w, cx| {
                shell.workspace.add_project("/work/other-project");
                shell.select_project("/work/other-project".into(), w, cx);
            })
            .unwrap();
        frames(cx, 2);
        assert_eq!(state(&restored_term, cx), (false, false));
        assert_eq!(state(&split_term, cx), (false, false));
        assert_eq!(state(&moved_term, cx), (false, false));
    }

    #[cfg(unix)]
    struct TestPty {
        master: i32,
        slave: i32,
        child: std::process::Child,
    }

    #[cfg(unix)]
    impl TestPty {
        fn spawn_sleep() -> Self {
            use std::os::unix::process::CommandExt;
            use std::process::{Command, Stdio};

            let mut master = -1;
            let mut slave = -1;
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0, "openpty failed");
            let mut cmd = Command::new("/bin/sleep");
            cmd.arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::ioctl(slave, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::tcsetpgrp(slave, libc::getpgrp()) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::close(master);
                    libc::close(slave);
                    Ok(())
                });
            }
            let child = cmd.spawn().expect("spawn /bin/sleep");
            Self {
                master,
                slave,
                child,
            }
        }

        fn pid(&self) -> u32 {
            self.child.id()
        }
    }

    #[cfg(unix)]
    impl Drop for TestPty {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            unsafe {
                libc::close(self.master);
                libc::close(self.slave);
            }
        }
    }

    #[cfg(unix)]
    #[gpui::test]
    fn closing_hidden_terminal_panes_probes_live_foreground_state(cx: &mut TestAppContext) {
        use std::time::Duration;

        let busy_pty = TestPty::spawn_sleep();
        let idle_pty = TestPty::spawn_sleep();
        let (window, _, owner) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));

        // Scenario 1: hidden title-bar terminal with unpolled foreground command
        // must probe the live PTY and prompt instead of silently killing it,
        // while keeping 1 Hz polling parked.
        let (title_pane, title_term) = window
            .update(cx, |shell, w, cx| {
                shell.workspace.preferences.set_terminal_placement("title");
                shell.open(owner, w, cx);
                shell.new_title_terminal(w, cx);
                let pane = shell.workspace.active.unwrap();
                let term = shell.terminals.panes[&pane].clone();
                shell.open(owner, w, cx);
                (pane, term)
            })
            .unwrap();
        frames(cx, 2);
        title_term.read_with(cx, |t, _| {
            assert!(!t.is_visible() && !t.is_on_screen());
            assert!(t.foreground.is_none());
        });
        // Park poll_foreground before attaching the busy PTY.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let parked_polls = title_term.read_with(cx, |t, _| t.foreground_polls());
        title_term.update(cx, |t, _| t.set_test_pty(busy_pty.master, 0));

        window
            .update(cx, |shell, w, cx| {
                shell.close_title_tabs(&[TitleTab::Session(title_pane)], None, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            cx.has_pending_prompt(),
            "closing a hidden terminal with a running job must prompt"
        );
        assert!(
            cx.pending_prompt().unwrap().0.contains("\"sleep\""),
            "prompt should name the live foreground command"
        );
        window
            .update(cx, |shell, _, _| {
                assert!(shell.workspace.is_terminal_pane(title_pane));
                assert!(shell.terminals.panes.contains_key(&title_pane));
            })
            .unwrap();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        title_term.read_with(cx, |t, _| {
            assert_eq!(t.foreground.as_deref(), Some("sleep"));
        });
        // Polling must stay parked while the pane remains hidden.
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        assert_eq!(
            title_term.read_with(cx, |t, _| t.foreground_polls()),
            parked_polls
        );

        // Second close hits foreground_cache synchronously and closes on confirm.
        window
            .update(cx, |shell, w, cx| {
                shell.close_title_tabs(&[TitleTab::Session(title_pane)], None, w, cx);
            })
            .unwrap();
        assert!(cx.pending_prompt().unwrap().0.contains("\"sleep\""));
        cx.simulate_prompt_answer("Close");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(!shell.workspace.is_terminal_pane(title_pane));
                assert!(!shell.terminals.panes.contains_key(&title_pane));
            })
            .unwrap();

        // Scenario 2: hidden split terminal with stale cached foreground whose
        // live PTY is back on the shell closes immediately without false prompt.
        let (owner_tab, split_pane, split_term, other_pane, other_term) = window
            .update(cx, |shell, w, cx| {
                shell.open(owner, w, cx);
                shell.split_title_terminal(w, cx);
                let split_pane = shell.workspace.active.unwrap();
                let split_term = shell.terminals.panes[&split_pane].clone();
                let owner_tab = shell.workspace.tab_of(split_pane).unwrap();
                run(&split_term, "cargo", cx);
                shell.new_title_terminal(w, cx);
                let other_pane = shell.workspace.active.unwrap();
                let other_term = shell.terminals.panes[&other_pane].clone();
                (owner_tab, split_pane, split_term, other_pane, other_term)
            })
            .unwrap();
        frames(cx, 2);
        split_term.read_with(cx, |t, _| {
            assert!(!t.is_visible() && !t.is_on_screen());
            assert_eq!(t.foreground.as_deref(), Some("cargo"));
        });
        // tcgetpgrp == shell_pid means foreground_group returns None (shell idle).
        split_term.update(cx, |t, _| t.set_test_pty(idle_pty.master, idle_pty.pid()));

        window
            .update(cx, |shell, w, cx| {
                shell.close_title_tabs(&[TitleTab::Session(owner_tab)], None, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            !cx.has_pending_prompt(),
            "closing a hidden idle terminal with stale foreground must not prompt"
        );
        window
            .update(cx, |shell, _, _| {
                assert!(!shell.workspace.is_terminal_pane(split_pane));
                assert!(!shell.terminals.panes.contains_key(&split_pane));
            })
            .unwrap();

        // Scenario 3: hidden terminal with master_fd < 0 keeps cached fallback.
        window
            .update(cx, |shell, w, cx| {
                run(&other_term, "vite", cx);
                shell.new_title_terminal(w, cx);
            })
            .unwrap();
        frames(cx, 2);
        other_term.read_with(cx, |t, _| assert!(!t.is_visible()));
        window
            .update(cx, |shell, w, cx| {
                shell.close_title_tabs(&[TitleTab::Session(other_pane)], None, w, cx);
            })
            .unwrap();
        assert!(cx.pending_prompt().unwrap().0.contains("\"vite\""));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
    }

    #[cfg(unix)]
    #[gpui::test]
    fn a_clean_shell_exit_closes_its_terminal_and_a_failure_keeps_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        let (project, first, second) = window
            .update(cx, |shell, window, cx| {
                cx.set_reduce_motion(true);
                shell.new_terminal(window, cx);
                shell.new_terminal(window, cx);
                let project = shell.workspace.project.clone();
                let live = shell.live_terminals_for(&project);
                (project, live[0].clone(), live[1].clone())
            })
            .unwrap();
        // A non-zero status stays on screen.
        second.update(cx, |t, cx| t.simulate_exit(1, cx));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(
                    shell.live_terminals_for(&project),
                    [first.clone(), second.clone()]
                );
                assert_eq!(shell.workspace.dock(&project).unwrap().entries().len(), 2);
            })
            .unwrap();
        first.update(cx, |t, cx| t.simulate_exit(0, cx));
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                assert_eq!(
                    shell.live_terminals_for(&project),
                    std::slice::from_ref(&second)
                );
                assert_eq!(shell.workspace.dock(&project).unwrap().entries().len(), 1);
                assert!(shell.workspace.dock(&project).unwrap().open);
                // The panel's only shell exiting hides the panel.
                shell.remove_terminal(&project, 0, window, cx);
                shell.workspace.set_classic_layout(false);
                shell.layout_changed(cx);
                shell.workspace.preferences.set_terminal_placement("panel");
                shell.toggle_terminal(window, cx);
                assert!(shell.workspace.right_panel_open);
            })
            .unwrap();
        let panel = window
            .update(cx, |shell, _, _| {
                shell.live_terminals_for(&project)[0].clone()
            })
            .unwrap();
        panel.update(cx, |t, cx| t.simulate_exit(0, cx));
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                assert!(shell.live_terminals_for(&project).is_empty());
                assert!(!shell.workspace.right_panel_open);
                // A title-bar terminal pane also closes on clean exit.
                shell.workspace.preferences.set_terminal_placement("title");
                shell.new_title_terminal(window, cx);
            })
            .unwrap();
        let (pane, pane_term) = window
            .update(cx, |shell, _, _| {
                let pane = shell.workspace.active.unwrap();
                (pane, shell.terminals.panes[&pane].clone())
            })
            .unwrap();
        pane_term.update(cx, |t, cx| t.simulate_exit(0, cx));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(!shell.workspace.is_terminal_pane(pane));
                assert!(!shell.terminals.panes.contains_key(&pane));
            })
            .unwrap();
    }

    #[gpui::test]
    fn switching_sessions_remembers_composer_versus_docked_terminal_focus(cx: &mut TestAppContext) {
        cx.update(|cx| {
            bind_keys(cx);
            crate::terminal::bind(cx);
            cx.set_reduce_motion(true);
        });
        let (window, a, b) = crate::shell::tests::same_project_window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(a, w, cx);
                assert!(shell.sessions[&a].read(cx).composer_focus(cx).is_focused(w));
                // Open and focus the docked terminal while on session a.
                shell.toggle_terminal(w, cx);
                assert_eq!(shell.dock_focused(w, cx), Some(0));

                // Switching to session b focuses b's composer (its default).
                shell.open(b, w, cx);
                assert_eq!(shell.dock_focused(w, cx), None);
                assert!(
                    shell.sessions[&b].read(cx).composer_focus(cx).is_focused(w),
                    "session b starts with composer focus"
                );

                // Switching back to session a restores focus to the open docked terminal.
                shell.open(a, w, cx);
                assert_eq!(
                    shell.dock_focused(w, cx),
                    Some(0),
                    "returning to session a restores its remembered docked terminal focus"
                );

                // Switching to b restores b's composer focus.
                shell.open(b, w, cx);
                assert!(shell.sessions[&b].read(cx).composer_focus(cx).is_focused(w));

                // Closing the dock while on b means returning to a falls back to a's composer.
                shell.toggle_terminal(w, cx);
                shell.open(a, w, cx);
                assert_eq!(shell.dock_focused(w, cx), None);
                assert!(
                    shell.sessions[&a].read(cx).composer_focus(cx).is_focused(w),
                    "when the dock is closed, returning to session a focuses its composer"
                );
            })
            .unwrap();
    }
}
