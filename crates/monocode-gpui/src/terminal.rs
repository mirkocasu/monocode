//! A login shell on a PTY, emulated by alacritty_terminal and painted as a grid
//! of cell-snapped text runs.
mod shell;
use shell::default_shell;

use crate::schedule::{self, Next, Rule};
use crate::theme::*;
use alacritty_terminal::{
    event::{Event as TermEvent, EventListener, WindowSize},
    event_loop::{EventLoop, EventLoopSender, Msg},
    grid::{Dimensions, Scroll},
    index::{Boundary, Column, Direction, Point as GridPoint, Side},
    selection::{Selection, SelectionType},
    sync::FairMutex,
    term::{
        Config, Term, TermMode,
        cell::Flags,
        color::Colors,
        point_to_viewport,
        search::{RegexIter, RegexSearch},
        viewport_to_point,
    },
    tty,
    vte::ansi::{Color as AnsiColor, CursorShape, CursorStyle as TermCursorStyle, NamedColor, Rgb},
};
use gpui::{
    App, Bounds, ClipboardItem, Context, Element, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, FontStyle, FontWeight, GlobalElementId, Hsla, InspectorElementId, KeyBinding,
    KeyDownEvent, Keystroke, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, ScrollDelta,
    ScrollWheelEvent, ShapedLine, SharedString, Size, StrikethroughStyle, Style, Task, TextAlign,
    TextRun, UnderlineStyle, Window, actions, div, point, prelude::*, px, rgb, size,
};
use std::{
    borrow::Cow, cell::Cell, collections::HashMap, ops::RangeInclusive, rc::Rc, sync::Arc,
    time::Duration,
};

mod context_menu;

actions!(
    terminal,
    [SendTab, SendBackTab, SendEscape, Copy, Paste, SelectAll]
);

pub(crate) fn bind(cx: &mut App) {
    let m = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl-shift"
    };
    let c = Some("Terminal");
    // The shell owns these keys while a terminal has focus.
    cx.bind_keys([
        KeyBinding::new("tab", SendTab, c),
        KeyBinding::new("shift-tab", SendBackTab, c),
        KeyBinding::new("escape", SendEscape, c),
        KeyBinding::new(&format!("{m}-c"), Copy, c),
        KeyBinding::new(&format!("{m}-v"), Paste, c),
        KeyBinding::new(&format!("{m}-a"), SelectAll, c),
    ]);
}

const FONT_SIZE: f32 = 13.;
/// Lines of scrollback retained for every open terminal.
const SCROLLBACK: usize = 2000;
const PADDING: f32 = 8.;
/// What counts as a URL in terminal output.
const URL_PATTERN: &str = r#"(https?|HTTPS?)://[^\s"'!*(){}|\\^<>`]*[^\s"':,.!?{}|\\^~\[\]`()<>]"#;

/// Wakeups, titles and replies from the PTY thread.
#[derive(Clone)]
struct Listener(async_channel::Sender<TermEvent>);
impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        let _ = self.0.try_send(event);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct GridSize {
    columns: usize,
    lines: usize,
}
const INITIAL_SIZE: GridSize = GridSize {
    columns: 80,
    lines: 24,
};
impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

pub(crate) enum TerminalEvent {
    /// Title, foreground process or running state changed.
    Changed,
    /// The shell exited with status 0, so its tab can close.
    ExitedCleanly,
}

/// Where the grid was painted, for mapping the pointer to cells.
#[derive(Clone, Copy, Default)]
struct Geometry {
    origin: gpui::Point<gpui::Pixels>,
    cell: Size<gpui::Pixels>,
}

/// An HTTP(S) link in the grid: an OSC 8 hyperlink or a plain URL.
#[derive(Clone, PartialEq, Debug)]
struct Link {
    range: RangeInclusive<GridPoint>,
    uri: String,
}

pub(crate) struct Terminal {
    context_menu: Option<context_menu::EditingMenu>,
    term: Arc<FairMutex<Term<Listener>>>,
    sender: Option<EventLoopSender>,
    focus: FocusHandle,
    pub cwd: String,
    /// The tab label: the foreground command, else the directory.
    pub title: String,
    /// A command other than the shell holds the terminal.
    pub foreground: Option<String>,
    pub exited: bool,
    size: GridSize,
    /// The cell size the PTY was last told about.
    cell: Size<gpui::Pixels>,
    geometry: Rc<Cell<Option<Geometry>>>,
    master_fd: i32,
    shell_pid: u32,
    /// The PTY is still being started off the UI thread; what is written to
    /// it meanwhile waits in `pending_input`.
    starting: bool,
    pending_input: Vec<u8>,
    selecting: bool,
    selection_pointer: Option<gpui::Point<gpui::Pixels>>,
    selection_scroll: Option<Task<()>>,
    scroll_remainder: f32,
    url_regex: Option<RegexSearch>,
    /// The pointer over the grid, for underlining the link beneath it.
    hover: Option<gpui::Point<gpui::Pixels>>,
    /// The link under `hover`, found when the pointer moves or the grid changes.
    hover_link: Option<Link>,
    hover_link_stale: bool,
    /// The link a plain click pressed; releasing on it opens it.
    pressed_link: Option<Link>,
    visible: bool,
    /// Drawn this frame; output that nobody sees leaves the window alone.
    on_screen: bool,
    _events: Task<()>,
    poll: schedule::JobId,
    /// A foreground lookup is still running.
    looking: bool,
    foreground_cache: ForegroundCache,
    #[cfg(test)]
    foreground_polls: usize,
}
impl EventEmitter<TerminalEvent> for Terminal {}
impl Focusable for Terminal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// What the PTY thread needs to reach the shell once it runs.
struct Started {
    sender: Option<EventLoopSender>,
    master_fd: i32,
    shell_pid: u32,
}
impl Drop for Started {
    fn drop(&mut self) {
        hang_up(self.sender.take(), self.shell_pid);
    }
}
/// What a closing terminal does to its shell: stop the event loop and send
/// the hangup the shell and its job expect.
fn hang_up(sender: Option<EventLoopSender>, shell_pid: u32) {
    if let Some(sender) = sender {
        let _ = sender.send(Msg::Shutdown);
    }
    #[cfg(unix)]
    if shell_pid > 1 {
        let pid = shell_pid as i32;
        unsafe {
            libc::kill(pid, libc::SIGHUP);
            libc::kill(-pid, libc::SIGHUP);
        }
    }
    #[cfg(not(unix))]
    let _ = shell_pid;
}

fn fresh_term(
    size: GridSize,
) -> (
    Arc<FairMutex<Term<Listener>>>,
    Listener,
    async_channel::Receiver<TermEvent>,
) {
    let (tx, rx) = async_channel::unbounded();
    let listener = Listener(tx);
    let config = Config {
        scrolling_history: SCROLLBACK,
        default_cursor_style: TermCursorStyle {
            shape: CursorShape::Beam,
            blinking: true,
        },
        ..Config::default()
    };
    let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
    (term, listener, rx)
}

/// Start the login shell on a PTY. A failure is written into the grid.
/// Resolving the login shell's PATH and forking can block, so this runs off the
/// UI thread; the theme's lightness is read by the caller because the tokens
/// live there.
fn start(
    term: &Arc<FairMutex<Term<Listener>>>,
    listener: Listener,
    cwd: &str,
    size: GridSize,
    id: u64,
    light: bool,
) -> Started {
    let workdir = working_dir(cwd);
    let search_path = monocode_core::util::env::gui_search_path();
    let (program, args) = default_shell(&search_path);
    let mut env = HashMap::new();
    for (key, value) in [
        ("TERM", "xterm-256color".to_owned()),
        ("COLORTERM", "truecolor".to_owned()),
        ("COLORFGBG", color_fg_bg(light).to_owned()),
        ("TERM_PROGRAM", "MonoCode".to_owned()),
        ("PATH", search_path),
        ("PWD", workdir.to_string_lossy().into_owned()),
    ] {
        env.insert(key.to_owned(), value);
    }
    let options = tty::Options {
        shell: Some(tty::Shell::new(shell::pty_program(&program), args)),
        working_directory: Some(workdir),
        drain_on_exit: false,
        env,
        #[cfg(target_os = "windows")]
        escape_args: true,
    };
    let window = WindowSize {
        num_lines: size.lines as u16,
        num_cols: size.columns as u16,
        cell_width: 8,
        cell_height: 16,
    };
    let mut master_fd = -1;
    let mut shell_pid = 0;
    let sender = match tty::new(&options, window, id) {
        Ok(pty) => {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                master_fd = pty.file().as_raw_fd();
                shell_pid = pty.child().id();
            }
            match EventLoop::new(term.clone(), listener, pty, false, false) {
                Ok(event_loop) => {
                    let sender = event_loop.channel();
                    event_loop.spawn();
                    Some(sender)
                }
                Err(error) => {
                    write_note(term, &format!("\x1b[31m{error}\x1b[0m"));
                    None
                }
            }
        }
        Err(error) => {
            write_note(
                term,
                &format!("\x1b[31mCould not start the shell ({program}): {error}\x1b[0m"),
            );
            None
        }
    };
    Started {
        sender,
        master_fd,
        shell_pid,
    }
}

impl Terminal {
    pub(crate) fn new(cwd: String, cx: &mut Context<Self>) -> Self {
        let size = INITIAL_SIZE;
        let (term, listener, rx) = fresh_term(size);
        let id = cx.entity_id().as_u64();
        let starting = crate::outside::live(cx);
        if starting {
            let (term, light) = (term.clone(), is_light());
            let cwd = cwd.clone();
            let started = cx
                .background_executor()
                .spawn(async move { start(&term, listener, &cwd, size, id, light) });
            cx.spawn(async move |this, cx| {
                let started = started.await;
                let _ = this.update(cx, |this, cx| this.attach(started, cx));
            })
            .detach();
        }
        let events = cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                // Output arrives in bursts; one repaint covers the burst.
                let mut batch = vec![event];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                if this
                    .update(cx, |this, cx| {
                        for event in batch {
                            this.on_event(event, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        // Polls the foreground process each second; a hidden dock has no title
        // to paint.
        let poll = schedule::every(
            cx,
            Duration::from_secs(1),
            Rule::Visible,
            Self::poll_foreground,
        );
        Self {
            context_menu: None,
            term,
            sender: None,
            focus: cx.focus_handle(),
            title: default_title(&cwd),
            cwd,
            foreground: None,
            exited: false,
            size,
            cell: gpui::size(px(8.), px(16.)),
            geometry: Rc::default(),
            master_fd: -1,
            shell_pid: 0,
            starting,
            pending_input: Vec::new(),
            selecting: false,
            selection_pointer: None,
            selection_scroll: None,
            scroll_remainder: 0.,
            url_regex: RegexSearch::new(URL_PATTERN).ok(),
            hover: None,
            hover_link: None,
            hover_link_stale: false,
            pressed_link: None,
            visible: true,
            on_screen: true,
            _events: events,
            poll,
            looking: false,
            foreground_cache: ForegroundCache::default(),
            #[cfg(test)]
            foreground_polls: 0,
        }
    }

    fn on_event(&mut self, event: TermEvent, cx: &mut Context<Self>) {
        match event {
            TermEvent::Wakeup | TermEvent::MouseCursorDirty | TermEvent::CursorBlinkingChange => {
                self.hover_link_stale = true;
                if self.on_screen {
                    cx.notify()
                }
            }
            TermEvent::PtyWrite(text) => self.write(text.into_bytes()),
            TermEvent::ColorRequest(index, format) => {
                let colors = *self.term.lock().colors();
                self.write(format(color_rgb(index, &colors)).into_bytes());
            }
            TermEvent::TextAreaSizeRequest(format) => {
                let cell = self
                    .geometry
                    .get()
                    .map_or(size(px(8.), px(16.)), |g| g.cell);
                let reply = format(WindowSize {
                    num_lines: self.size.lines as u16,
                    num_cols: self.size.columns as u16,
                    cell_width: cell.width.as_f32() as u16,
                    cell_height: cell.height.as_f32() as u16,
                });
                self.write(reply.into_bytes());
            }
            TermEvent::ClipboardStore(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text))
            }
            TermEvent::ClipboardLoad(_, format) => {
                let text = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .unwrap_or_default();
                self.write(format(&text).into_bytes());
            }
            TermEvent::ChildExit(status) => {
                let code = status.code().map(|c| format!(" ({c})")).unwrap_or_default();
                write_note(&self.term, &format!("\r\n[process exited{code}]"));
                let clean = !self.exited && status.success();
                self.finish(cx);
                // A failed shell keeps its tab so the status stays readable.
                if clean {
                    cx.emit(TerminalEvent::ExitedCleanly);
                }
            }
            TermEvent::Exit => self.finish(cx),
            TermEvent::Title(_) | TermEvent::ResetTitle | TermEvent::Bell => {}
        }
    }
    #[cfg(all(test, unix))]
    pub(crate) fn simulate_exit(&mut self, code: i32, cx: &mut Context<Self>) {
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(code << 8);
        self.on_event(TermEvent::ChildExit(status), cx);
    }
    fn finish(&mut self, cx: &mut Context<Self>) {
        if !self.exited {
            self.exited = true;
            self.sender = None;
            self.set_foreground(None, cx);
            cx.emit(TerminalEvent::Changed);
        }
        cx.notify();
    }
    /// A terminal shows while its project's dock does. Hidden, it neither
    /// polls its foreground command nor follows the pointer.
    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            schedule::wake(self.poll, cx);
        }
    }
    /// Whether the terminal is drawn. The grid keeps taking output while it
    /// is not, and showing it again repaints once.
    pub(crate) fn set_on_screen(&mut self, on_screen: bool, cx: &mut Context<Self>) {
        if self.on_screen == on_screen {
            return;
        }
        self.on_screen = on_screen;
        if on_screen {
            cx.notify();
        }
    }
    #[cfg(test)]
    pub(crate) fn output_arrived(&mut self, cx: &mut Context<Self>) {
        self.on_event(TermEvent::Wakeup, cx);
    }
    #[cfg(test)]
    pub(crate) fn is_on_screen(&self) -> bool {
        self.on_screen
    }
    #[cfg(test)]
    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }
    #[cfg(test)]
    pub(crate) fn foreground_polls(&self) -> usize {
        self.foreground_polls
    }
    #[cfg(test)]
    pub(crate) fn set_test_pty(&mut self, master_fd: i32, shell_pid: u32) {
        self.master_fd = master_fd;
        self.shell_pid = shell_pid;
    }
    fn check_foreground(&mut self, cx: &mut Context<Self>) -> Option<i32> {
        match foreground_group(self.master_fd, self.shell_pid) {
            None => {
                self.foreground_cache = ForegroundCache::default();
                self.set_foreground(None, cx);
                None
            }
            Some(group) => match self.foreground_cache.get(group) {
                Some(label) => {
                    self.set_foreground(label, cx);
                    None
                }
                None => Some(group),
            },
        }
    }
    /// Hidden terminals park `poll_foreground`, so close confirmation probes
    /// the live PTY on demand; returns `Some(group)` only when `foreground_label`
    /// must be resolved off the UI thread.
    pub(crate) fn probe_hidden_foreground(&mut self, cx: &mut Context<Self>) -> Option<i32> {
        if self.visible || self.exited || self.master_fd < 0 {
            return None;
        }
        self.check_foreground(cx)
    }
    pub(crate) fn apply_probed_foreground(
        &mut self,
        group: i32,
        label: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.exited || self.master_fd < 0 {
            return;
        }
        match foreground_group(self.master_fd, self.shell_pid) {
            None => {
                self.foreground_cache = ForegroundCache::default();
                self.set_foreground(None, cx);
            }
            Some(current) if current == group => {
                self.foreground_cache.set(group, label.clone());
                self.set_foreground(label, cx);
            }
            Some(current) => {
                if let Some(cached) = self.foreground_cache.get(current) {
                    self.set_foreground(cached, cx);
                } else if label.is_some() {
                    self.set_foreground(label, cx);
                }
            }
        }
    }
    fn poll_foreground(&mut self, _: schedule::Tick, cx: &mut Context<Self>) -> Next {
        #[cfg(test)]
        {
            self.foreground_polls += 1;
        }
        if self.exited {
            return Next::Done;
        }
        if !self.visible {
            return Next::Idle;
        }
        if self.looking {
            return Next::Every;
        }
        if let Some(group) = self.check_foreground(cx) {
            self.looking = true;
            let work = cx
                .background_executor()
                .spawn(async move { foreground_label(group) });
            cx.spawn(async move |this, cx| {
                let label = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.looking = false;
                    this.foreground_cache.set(group, label.clone());
                    this.set_foreground(label, cx);
                });
            })
            .detach();
        }
        Next::Every
    }
    fn set_foreground(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        if label == self.foreground {
            return;
        }
        self.title = label.clone().unwrap_or_else(|| default_title(&self.cwd));
        self.foreground = label;
        cx.emit(TerminalEvent::Changed);
    }
    /// Hangs up the job holding the terminal, leaving the shell at its prompt.
    pub(crate) fn stop_foreground(&mut self, cx: &mut Context<Self>) {
        #[cfg(unix)]
        if self.master_fd >= 0 && !self.exited {
            let pgrp = unsafe { libc::tcgetpgrp(self.master_fd) };
            if pgrp > 1 && pgrp != self.shell_pid as i32 {
                unsafe {
                    libc::kill(-pgrp, libc::SIGHUP);
                }
            }
        }
        self.set_foreground(None, cx);
    }
    /// Until the shell is attached, what would reach it waits, including
    /// the replies the grid gives to the shell's first queries.
    fn write(&mut self, bytes: impl Into<Cow<'static, [u8]>>) {
        if self.starting {
            self.pending_input.extend_from_slice(&bytes.into());
        } else if let Some(sender) = &self.sender {
            let _ = sender.send(Msg::Input(bytes.into()));
        }
    }
    /// Typing returns a scrolled-back view to the prompt.
    fn input(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        self.stop_selection();
        {
            let mut term = self.term.lock();
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
        }
        self.hover_link_stale = true;
        self.write(bytes);
        cx.notify();
    }
    /// The shell is up: it learns the grid size the view settled on while it
    /// started, then receives whatever was typed meanwhile.
    fn attach(&mut self, mut started: Started, cx: &mut Context<Self>) {
        self.starting = false;
        self.sender = started.sender.take();
        self.master_fd = started.master_fd;
        self.shell_pid = std::mem::take(&mut started.shell_pid);
        if self.size != INITIAL_SIZE {
            self.send_size();
        }
        if !self.pending_input.is_empty() {
            let bytes = std::mem::take(&mut self.pending_input);
            self.write(bytes);
        }
        cx.notify();
    }
    /// Types `command` at the prompt and runs it. The footer names it at
    /// once; the foreground poll corrects the label within a second.
    pub(crate) fn run(&mut self, command: &str, cx: &mut Context<Self>) {
        let mut line = command.trim().replace("\r\n", "\r").replace('\n', "\r");
        line.push('\r');
        self.input(line.into_bytes(), cx);
        if let Some(label) = command_label(command.trim()) {
            self.set_foreground(Some(label), cx);
        }
    }
    /// Fit the grid to the painted area; the PTY learns its new size.
    fn resize(&mut self, columns: usize, lines: usize, cell: Size<gpui::Pixels>) {
        let next = GridSize { columns, lines };
        if next == self.size {
            return;
        }
        self.size = next;
        self.cell = cell;
        self.hover_link_stale = true;
        self.term.lock().resize(next);
        self.send_size();
    }
    fn send_size(&self) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(Msg::Resize(WindowSize {
                num_lines: self.size.lines as u16,
                num_cols: self.size.columns as u16,
                cell_width: self.cell.width.as_f32() as u16,
                cell_height: self.cell.height.as_f32() as u16,
            }));
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let mode = *self.term.lock().mode();
        if let Some(bytes) = key_bytes(&event.keystroke, mode) {
            cx.stop_propagation();
            self.input(bytes, cx);
        }
    }
    fn copy(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self
            .term
            .lock()
            .selection_to_string()
            .filter(|t| !t.is_empty())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }
    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        let bytes = if bracketed {
            // A pasted end marker must not end the paste early.
            let text = text.replace("\x1b[201~", "");
            format!("\x1b[200~{text}\x1b[201~").into_bytes()
        } else {
            text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
        };
        self.input(bytes, cx);
    }
    fn select_all(&mut self, cx: &mut Context<Self>) {
        let mut term = self.term.lock();
        let mut selection = Selection::new(
            SelectionType::Simple,
            GridPoint::new(term.topmost_line(), Column(0)),
            Side::Left,
        );
        selection.update(
            GridPoint::new(term.bottommost_line(), term.last_column()),
            Side::Right,
        );
        term.selection = Some(selection);
        drop(term);
        cx.notify();
    }

    /// The cell under a window position, and which half of it.
    /// The zero-based viewport line and column under a pointer.
    fn viewport_cell(&self, position: gpui::Point<gpui::Pixels>) -> (usize, usize) {
        let Some(g) = self.geometry.get() else {
            return (0, 0);
        };
        let x = ((position.x - g.origin.x) / g.cell.width).max(0.);
        let y = ((position.y - g.origin.y) / g.cell.height).max(0.);
        (
            (y as usize).min(self.size.lines.saturating_sub(1)),
            (x as usize).min(self.size.columns.saturating_sub(1)),
        )
    }
    fn grid_point(&self, position: gpui::Point<gpui::Pixels>) -> Option<(GridPoint, Side)> {
        let g = self.geometry.get()?;
        let x = ((position.x - g.origin.x) / g.cell.width).max(0.);
        let y = ((position.y - g.origin.y) / g.cell.height).max(0.);
        let column = (x as usize).min(self.size.columns.saturating_sub(1));
        let line = (y as usize).min(self.size.lines.saturating_sub(1));
        let side = if x.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        let offset = self.term.lock().grid().display_offset();
        Some((
            viewport_to_point(offset, GridPoint::new(line, Column(column))),
            side,
        ))
    }
    /// The HTTP(S) link under a window position, if the pointer is on a cell.
    fn link_at(&mut self, position: gpui::Point<gpui::Pixels>) -> Option<Link> {
        let g = self.geometry.get()?;
        let x = (position.x - g.origin.x) / g.cell.width;
        let y = (position.y - g.origin.y) / g.cell.height;
        if x < 0. || y < 0. || x >= self.size.columns as f32 || y >= self.size.lines as f32 {
            return None;
        }
        let term = self.term.lock();
        let at = viewport_to_point(
            term.grid().display_offset(),
            GridPoint::new(y as usize, Column(x as usize)),
        );
        link_at(&term, self.url_regex.as_mut()?, at)
    }
    /// Only the link underline depends on the pointer, so the view repaints
    /// when the link under it changes, not on every move.
    fn hover_to(&mut self, position: Option<gpui::Point<gpui::Pixels>>, cx: &mut Context<Self>) {
        self.hover = position;
        let link = position.and_then(|position| self.link_at(position));
        self.hover_link_stale = false;
        if link != self.hover_link {
            self.hover_link = link;
            cx.notify();
        }
    }
    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.pressed_link = (event.click_count == 1 && !event.modifiers.shift)
            .then(|| self.link_at(event.position))
            .flatten();
        let Some((at, side)) = self.grid_point(event.position) else {
            return;
        };
        let mut term = self.term.lock();
        match term.selection.as_mut() {
            Some(selection) if event.modifiers.shift => selection.update(at, side),
            _ => {
                let ty = match event.click_count {
                    2 => SelectionType::Semantic,
                    3.. => SelectionType::Lines,
                    _ => SelectionType::Simple,
                };
                term.selection = Some(Selection::new(ty, at, side));
            }
        }
        drop(term);
        self.selecting = true;
        self.selection_pointer = None;
        self.selection_scroll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                if !this
                    .update_in(cx, |this, window, cx| {
                        if !window.is_window_active() || !this.focus.is_focused(window) {
                            this.selecting = false;
                            this.selection_pointer = None;
                            return false;
                        }
                        this.scroll_selection(cx)
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
        }));
        cx.notify();
    }
    /// A click that pressed and released on the same link, without
    /// dragging out a selection, opens it as the web build's xterm does.
    fn mouse_up(&mut self, event: &gpui::MouseUpEvent, cx: &mut Context<Self>) {
        self.stop_selection();
        let Some(link) = self.pressed_link.take() else {
            return;
        };
        let selected = self
            .term
            .lock()
            .selection
            .as_ref()
            .is_some_and(|selection| !selection.is_empty());
        if !selected && self.link_at(event.position).as_ref() == Some(&link) {
            cx.open_url(&link.uri);
        }
    }
    fn stop_selection(&mut self) {
        self.selecting = false;
        self.selection_pointer = None;
        self.selection_scroll = None;
    }
    /// Keep extending the same selection through scrollback at either edge,
    /// even when the pointer is held still outside the terminal.
    fn scroll_selection(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.selecting || !self.visible {
            self.selecting = false;
            self.selection_pointer = None;
            return false;
        }
        let Some(position) = self.selection_pointer else {
            // A press without a drag must not scroll a first/last-row click.
            return true;
        };
        let Some(geometry) = self.geometry.get() else {
            return true;
        };
        let y = (position.y - geometry.origin.y) / geometry.cell.height;
        let delta = if y < 0.5 {
            (0.5 - y).ceil().clamp(1., 10.) as i32
        } else if y > self.size.lines as f32 - 0.5 {
            -((y - self.size.lines as f32 + 0.5).ceil().clamp(1., 10.) as i32)
        } else {
            return true;
        };
        let changed = {
            let mut term = self.term.lock();
            if term.selection.is_none() {
                return false;
            }
            let before = term.grid().display_offset();
            term.scroll_display(Scroll::Delta(delta));
            term.grid().display_offset() != before
        };
        if changed {
            self.hover_link_stale = true;
            if let Some((at, side)) = self.grid_point(position)
                && let Some(selection) = self.term.lock().selection.as_mut()
            {
                selection.update(at, side);
            }
            cx.notify();
        }
        true
    }
    fn mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.stop_selection();
            return;
        }
        self.selection_pointer = Some(event.position);
        if let Some((at, side)) = self.grid_point(event.position) {
            if let Some(selection) = self.term.lock().selection.as_mut() {
                selection.update(at, side);
            }
            cx.notify();
        }
    }
    fn scroll(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let line = self.geometry.get().map_or(16., |g| g.cell.height.as_f32());
        let delta = match event.delta {
            ScrollDelta::Lines(lines) => lines.y,
            ScrollDelta::Pixels(pixels) => pixels.y.as_f32() / line,
        } + self.scroll_remainder;
        let lines = delta.trunc() as i32;
        self.scroll_remainder = delta.fract();
        if lines == 0 {
            return;
        }
        let mode = *self.term.lock().mode();
        // A program tracking the mouse gets the wheel itself.
        if mode.intersects(TermMode::MOUSE_MODE) {
            let (line, column) = self.viewport_cell(event.position);
            let report = wheel_report(lines > 0, line, column, mode);
            self.write(report.repeat(lines.unsigned_abs() as usize));
        // A full-screen program scrolls itself; the shell scrolls history.
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let key: &[u8] = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.write(key.repeat(lines.unsigned_abs() as usize));
        } else {
            self.term.lock().scroll_display(Scroll::Delta(lines));
            self.hover_link_stale = true;
            cx.notify();
        }
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        hang_up(
            self.sender.take(),
            if self.exited { 0 } else { self.shell_pid },
        );
    }
}

impl Render for Terminal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        div()
            .id("terminal")
            .key_context("Terminal")
            .track_focus(&self.focus)
            .size_full()
            .cursor(gpui::CursorStyle::IBeam)
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.hover_to(Some(event.position), cx)
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !hovered {
                    this.hover_to(None, cx)
                }
            }))
            .on_key_down(cx.listener(|this, event, _, cx| this.key_down(event, cx)))
            .on_action(cx.listener(|this, _: &SendTab, _, cx| this.input(b"\t".to_vec(), cx)))
            .on_action(
                cx.listener(|this, _: &SendBackTab, _, cx| this.input(b"\x1b[Z".to_vec(), cx)),
            )
            .on_action(cx.listener(|this, _: &SendEscape, _, cx| this.input(b"\x1b".to_vec(), cx)))
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if cfg!(target_os = "macos") && event.modifiers.control {
                        this.open_context_menu(event, window, cx);
                    } else {
                        this.mouse_down(event, window, cx);
                    }
                }),
            )
            .on_mouse_down(MouseButton::Right, cx.listener(Self::open_context_menu))
            .on_scroll_wheel(cx.listener(|this, event, _, cx| this.scroll(event, cx)))
            .child(Grid {
                terminal: cx.entity(),
                focused,
            })
            .children(self.editing_menu(cx))
    }
}

/// One shaped run at a column, or a filled cell span.
struct Painted {
    lines: Vec<(gpui::Point<gpui::Pixels>, ShapedLine)>,
    rects: Vec<(Bounds<gpui::Pixels>, Hsla)>,
    cursor: Option<(Bounds<gpui::Pixels>, Hsla, bool)>,
    line_height: gpui::Pixels,
    /// Set while the pointer is over a link, for the pointing hand.
    link_hitbox: Option<gpui::Hitbox>,
}

struct Grid {
    terminal: Entity<Terminal>,
    focused: bool,
}
impl IntoElement for Grid {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
/// A cell to paint: column, glyph, pen, fill and whether it is wide.
type Painting = (usize, char, Pen, Option<Hsla>, bool);
#[derive(Clone, PartialEq)]
struct Pen {
    fg: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
}
impl Element for Grid {
    type RequestLayoutState = ();
    type PrepaintState = Painted;
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = gpui::relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<gpui::Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Painted {
        let font_size = px(FONT_SIZE);
        let base = crate::fonts::terminal(cx);
        let text_system = window.text_system().clone();
        let font_id = text_system.resolve_font(&base);
        let cell_width = text_system
            .advance(font_id, font_size, 'm')
            .map_or(px(7.8), |size| size.width);
        let line_height = (text_system.ascent(font_id, font_size)
            + text_system.descent(font_id, font_size).abs())
        .ceil()
        .max(px(14.));
        let origin = point(bounds.left() + px(PADDING), bounds.top() + px(PADDING / 2.));
        let columns =
            (((bounds.size.width - px(PADDING * 2.)) / cell_width).floor() as usize).max(2);
        let lines = (((bounds.size.height - px(PADDING)) / line_height).floor() as usize).max(1);
        let cell = size(cell_width, line_height);
        let (term, link) = self.terminal.update(cx, |t, _| {
            t.resize(columns, lines, cell);
            t.geometry.set(Some(Geometry { origin, cell }));
            if t.hover_link_stale {
                t.hover_link_stale = false;
                t.hover_link = t.hover.and_then(|position| t.link_at(position));
            }
            (t.term.clone(), t.hover_link.clone())
        });

        let term = term.lock();
        let content = term.renderable_content();
        let colors = content.colors;
        let offset = content.display_offset;
        let selection = content.selection;
        let mut rows: Vec<Vec<Painting>> = vec![Vec::new(); lines];
        for indexed in content.display_iter {
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let Some(at) = point_to_viewport(offset, indexed.point) else {
                continue;
            };
            if at.line >= lines {
                continue;
            }
            let mut fg = color(cell.fg, colors, true);
            let mut bg = match cell.bg {
                AnsiColor::Named(NamedColor::Background) => None,
                other => Some(color(other, colors, false)),
            };
            if cell.flags.contains(Flags::INVERSE) {
                let back = bg.unwrap_or_else(surface);
                bg = Some(fg);
                fg = back;
            }
            if cell.flags.intersects(Flags::DIM) {
                fg.a *= 0.66;
            }
            if selection.is_some_and(|s| s.contains(indexed.point)) {
                bg = Some(selection_fill());
            }
            let c = if cell.flags.contains(Flags::HIDDEN) {
                ' '
            } else {
                cell.c
            };
            rows[at.line].push((
                at.column.0,
                c,
                Pen {
                    fg,
                    bold: cell.flags.contains(Flags::BOLD),
                    italic: cell.flags.contains(Flags::ITALIC),
                    underline: cell.flags.intersects(Flags::ALL_UNDERLINES)
                        || link
                            .as_ref()
                            .is_some_and(|link| link.range.contains(&indexed.point)),
                    strike: cell.flags.contains(Flags::STRIKEOUT),
                },
                bg,
                cell.flags.contains(Flags::WIDE_CHAR),
            ));
        }
        let cursor_point = content.cursor.point;
        let cursor_shape = content.cursor.shape;
        let show_cursor = content.mode.contains(TermMode::SHOW_CURSOR);
        drop(term);

        let mut painted = Painted {
            lines: Vec::new(),
            rects: Vec::new(),
            cursor: None,
            line_height,
            link_hitbox: link.map(|_| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal)),
        };
        for (line, cells) in rows.iter().enumerate() {
            let y = origin.y + line_height * line as f32;
            // Backgrounds merge across equal neighbours.
            let mut span: Option<(usize, usize, Hsla)> = None;
            for (column, _, _, bg, wide) in cells {
                let width = if *wide { 2 } else { 1 };
                match (span, bg) {
                    (Some((start, end, fill)), Some(bg)) if end == *column && fill == *bg => {
                        span = Some((start, end + width, fill));
                    }
                    (_, bg) => {
                        if let Some((start, end, fill)) = span.take() {
                            painted
                                .rects
                                .push((cell_rect(origin, cell, line, start, end), fill));
                        }
                        span = bg.map(|bg| (*column, column + width, bg));
                    }
                }
            }
            if let Some((start, end, fill)) = span {
                painted
                    .rects
                    .push((cell_rect(origin, cell, line, start, end), fill));
            }
            // Text runs break where the pen changes, and around wide glyphs
            // so each one spans its two cells.
            let mut ix = 0;
            while ix < cells.len() {
                let (column, _, pen, _, wide) = &cells[ix];
                let mut text = String::new();
                let mut end = ix;
                while end < cells.len()
                    && cells[end].2 == *pen
                    && !cells[end].4
                    && (end == ix || !wide)
                    && cells[end].0 == column + (end - ix)
                {
                    text.push(cells[end].1);
                    end += 1;
                }
                if end == ix {
                    text.push(cells[ix].1);
                    end = ix + 1;
                }
                if !text.trim().is_empty() {
                    let mut font = base.clone();
                    if pen.bold {
                        font.weight = FontWeight::BOLD;
                    }
                    if pen.italic {
                        font.style = FontStyle::Italic;
                    }
                    let run = TextRun {
                        len: text.len(),
                        font,
                        color: pen.fg,
                        background_color: None,
                        underline: pen.underline.then_some(UnderlineStyle {
                            thickness: px(1.),
                            color: Some(pen.fg),
                            wavy: false,
                        }),
                        strikethrough: pen.strike.then_some(StrikethroughStyle {
                            thickness: px(1.),
                            color: Some(pen.fg),
                        }),
                    };
                    let width = if *wide { cell_width * 2. } else { cell_width };
                    let shaped = text_system.shape_line(
                        SharedString::from(text),
                        font_size,
                        &[run],
                        Some(width),
                    );
                    painted
                        .lines
                        .push((point(origin.x + cell_width * *column as f32, y), shaped));
                }
                ix = end;
            }
        }
        if show_cursor
            && cursor_shape != CursorShape::Hidden
            && let Some(at) = point_to_viewport(offset, cursor_point)
            && at.line < lines
        {
            let x = origin.x + cell_width * at.column.0 as f32;
            let y = origin.y + line_height * at.line as f32;
            let accent: Hsla = accent_color();
            let (bounds, hollow) = match (cursor_shape, self.focused) {
                (CursorShape::Beam, _) => {
                    (Bounds::new(point(x, y), size(px(2.), line_height)), false)
                }
                (CursorShape::Underline, _) => (
                    Bounds::new(point(x, y + line_height - px(2.)), size(cell_width, px(2.))),
                    false,
                ),
                (CursorShape::Block, true) => (Bounds::new(point(x, y), cell), false),
                _ => (Bounds::new(point(x, y), cell), true),
            };
            let mut fill = accent;
            if !self.focused {
                fill.a = 0.5;
            } else if cursor_shape == CursorShape::Block {
                fill.a = 0.6;
            }
            painted.cursor = Some((bounds, fill, hollow));
        }
        painted
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<gpui::Pixels>,
        _: &mut (),
        painted: &mut Painted,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Element mouse handlers only receive hovered events. An active drag
        // must keep tracking movement and release anywhere in the window.
        let terminal = self.terminal.downgrade();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if phase == gpui::DispatchPhase::Capture {
                let _ = terminal.update(cx, |terminal, cx| terminal.mouse_move(event, cx));
            }
        });
        let terminal = self.terminal.downgrade();
        window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, _, cx| {
            if phase == gpui::DispatchPhase::Capture && event.button == MouseButton::Left {
                let _ = terminal.update(cx, |terminal, cx| terminal.mouse_up(event, cx));
            }
        });
        if let Some(hitbox) = &painted.link_hitbox {
            window.set_cursor_style(gpui::CursorStyle::PointingHand, hitbox);
        }
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            for (rect, fill) in &painted.rects {
                window.paint_quad(gpui::fill(*rect, *fill));
            }
            for (origin, line) in &painted.lines {
                let _ = line.paint(
                    *origin,
                    painted.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            if let Some((rect, fill, hollow)) = painted.cursor {
                if hollow {
                    window.paint_quad(gpui::outline(rect, fill, gpui::BorderStyle::Solid));
                } else {
                    window.paint_quad(gpui::fill(rect, fill));
                }
            }
        });
    }
}

fn cell_rect(
    origin: gpui::Point<gpui::Pixels>,
    cell: Size<gpui::Pixels>,
    line: usize,
    start: usize,
    end: usize,
) -> Bounds<gpui::Pixels> {
    Bounds::new(
        point(
            origin.x + cell.width * start as f32,
            origin.y + cell.height * line as f32,
        ),
        size(cell.width * (end - start) as f32, cell.height),
    )
}

/// The HTTP(S) link covering `at`: the OSC 8 hyperlink on its cells, else
/// a plain URL on its logical line.
fn link_at<T>(term: &Term<T>, regex: &mut RegexSearch, at: GridPoint) -> Option<Link> {
    let start = term.line_search_left(at);
    let end = term.line_search_right(at);
    if let Some(hyperlink) = term.grid()[at].hyperlink() {
        let same = |point: GridPoint| term.grid()[point].hyperlink().as_ref() == Some(&hyperlink);
        let mut first = at;
        while first > start && same(first.sub(term, Boundary::None, 1)) {
            first = first.sub(term, Boundary::None, 1);
        }
        let mut last = at;
        while last < end && same(last.add(term, Boundary::None, 1)) {
            last = last.add(term, Boundary::None, 1);
        }
        let uri = hyperlink.uri();
        return is_web_link(uri).then(|| Link {
            range: first..=last,
            uri: uri.to_owned(),
        });
    }
    RegexIter::new(start, end, Direction::Right, term, regex)
        .find(|found| found.contains(&at))
        .map(|range| {
            let mut uri = String::new();
            let mut point = *range.start();
            loop {
                let cell = &term.grid()[point];
                if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    uri.push(cell.c);
                }
                if point >= *range.end() {
                    break;
                }
                point = point.add(term, Boundary::None, 1);
            }
            Link { range, uri }
        })
        .filter(|link| is_web_link(&link.uri))
}
/// Only HTTP(S) links open.
fn is_web_link(uri: &str) -> bool {
    let lower = uri.get(..8).unwrap_or(uri).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}
fn selection_fill() -> Hsla {
    crate::theme::text_selection()
}
fn write_note(term: &Arc<FairMutex<Term<Listener>>>, text: &str) {
    let mut parser = alacritty_terminal::vte::ansi::Processor::<
        alacritty_terminal::vte::ansi::StdSyncHandler,
    >::new();
    parser.advance(&mut *term.lock(), text.as_bytes());
}

/// The ANSI palette for dark themes.
const ANSI_DARK: [u32; 16] = [
    0x1d2428, 0xf87171, 0x4ade80, 0xfbbf24, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xe8eef2, 0x64748b,
    0xfca5a5, 0x86efac, 0xfde68a, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xf8fafc,
];
/// The same hues darkened to stay readable on the light theme's pale surface,
/// where white and bright white must be ink-like greys.
const ANSI_LIGHT: [u32; 16] = [
    0x1d2428, 0xdc2626, 0x16a34a, 0xb45309, 0x2563eb, 0x9333ea, 0x0e7490, 0x6b7280, 0x475569,
    0xb91c1c, 0x15803d, 0x92400e, 0x1d4ed8, 0x7e22ce, 0x155e75, 0x1f2937,
];
fn ansi(light: bool) -> &'static [u32; 16] {
    if light { &ANSI_LIGHT } else { &ANSI_DARK }
}
fn rgb_value(color: Hsla) -> u32 {
    let color = color.to_rgb();
    let channel = |value: f32| (value.clamp(0., 1.) * 255.).round() as u32;
    (channel(color.r) << 16) | (channel(color.g) << 8) | channel(color.b)
}
/// What a CLI asking for colours (OSC 10/11) is told, from the theme: the dark
/// values are fixed and the light ones are the theme's own ink and opaque
/// surface.
fn osc_foreground() -> u32 {
    if is_light() {
        rgb_value(content(1.))
    } else {
        TEXT
    }
}
fn osc_background() -> u32 {
    if is_light() {
        rgb_value(background_base())
    } else {
        0x171717
    }
}
/// The surface colour a cell shows where it has no background of its own.
fn surface() -> Hsla {
    if is_light() {
        background_base()
    } else {
        rgb(CHAT).into()
    }
}

/// xterm's hint for CLIs that read the background from the environment.
fn color_fg_bg(light: bool) -> &'static str {
    if light { "0;15" } else { "15;0" }
}

fn indexed_rgb(index: u8, light: bool) -> u32 {
    match index {
        0..=15 => ansi(light)[index as usize],
        16..=231 => {
            let i = index - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v as u32 * 40 };
            (level(i / 36) << 16) | (level((i / 6) % 6) << 8) | level(i % 6)
        }
        _ => {
            let v = 8 + (index as u32 - 232) * 10;
            (v << 16) | (v << 8) | v
        }
    }
}
fn hex(rgb: Rgb) -> u32 {
    ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | rgb.b as u32
}
fn to_rgb(value: u32) -> Rgb {
    Rgb {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
    }
}
/// Reply colour for an OSC 4/10/11/12 query: an app-set colour wins.
fn color_rgb(index: usize, colors: &Colors) -> Rgb {
    if let Some(rgb) = colors[index] {
        return rgb;
    }
    to_rgb(match index {
        0..=255 => indexed_rgb(index as u8, is_light()),
        257 => osc_background(),
        258 => ACCENT,
        _ => osc_foreground(),
    })
}
fn color(value: AnsiColor, colors: &Colors, foreground: bool) -> Hsla {
    let palette = ansi(is_light());
    let dim = |c: u32| {
        let mut h: Hsla = rgb(c).into();
        h.a *= 0.66;
        h
    };
    match value {
        AnsiColor::Spec(spec) => rgb(hex(spec)).into(),
        AnsiColor::Indexed(index) => colors[index as usize].map_or_else(
            || rgb(indexed_rgb(index, is_light())).into(),
            |c| rgb(hex(c)).into(),
        ),
        AnsiColor::Named(name) => {
            if let Some(c) = colors[name] {
                return rgb(hex(c)).into();
            }
            match name {
                NamedColor::Foreground | NamedColor::BrightForeground => content(1.),
                NamedColor::DimForeground => content(0.66),
                NamedColor::Background => {
                    if foreground {
                        surface()
                    } else {
                        gpui::transparent_black()
                    }
                }
                NamedColor::Cursor => accent_color(),
                NamedColor::DimBlack => dim(palette[0]),
                NamedColor::DimRed => dim(palette[1]),
                NamedColor::DimGreen => dim(palette[2]),
                NamedColor::DimYellow => dim(palette[3]),
                NamedColor::DimBlue => dim(palette[4]),
                NamedColor::DimMagenta => dim(palette[5]),
                NamedColor::DimCyan => dim(palette[6]),
                NamedColor::DimWhite => dim(palette[7]),
                other => rgb(palette[(other as usize).min(15)]).into(),
            }
        }
    }
}

/// Bytes a keystroke sends, or None to leave it to the app's bindings. Includes
/// the macOS editing shortcuts: command moves to the line's start or end and
/// deletes the line, option moves by word.
pub(crate) fn key_bytes(keystroke: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let m = &keystroke.modifiers;
    let key = keystroke.key.as_str();
    if m.platform {
        if m.control || m.shift || m.alt {
            return None;
        }
        return match key {
            "left" => Some(b"\x01".to_vec()),
            "right" => Some(b"\x05".to_vec()),
            "backspace" => Some(b"\x15".to_vec()),
            _ => None,
        };
    }
    if m.alt && !m.control && !m.shift {
        match key {
            "left" => return Some(b"\x1bb".to_vec()),
            "right" => return Some(b"\x1bf".to_vec()),
            _ => {}
        }
    }
    let modifier = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.control as u8;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let cursor = |final_byte: char| {
        Some(if modifier > 1 {
            format!("\x1b[1;{modifier}{final_byte}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{final_byte}").into_bytes()
        } else {
            format!("\x1b[{final_byte}").into_bytes()
        })
    };
    let tilde = |code: u8| {
        Some(if modifier > 1 {
            format!("\x1b[{code};{modifier}~").into_bytes()
        } else {
            format!("\x1b[{code}~").into_bytes()
        })
    };
    let function = |final_byte: char| {
        Some(if modifier > 1 {
            format!("\x1b[1;{modifier}{final_byte}").into_bytes()
        } else {
            format!("\x1bO{final_byte}").into_bytes()
        })
    };
    let meta = |bytes: &[u8]| {
        let mut out = Vec::with_capacity(bytes.len() + 1);
        if m.alt {
            out.push(0x1b);
        }
        out.extend_from_slice(bytes);
        Some(out)
    };
    match key {
        "up" => return cursor('A'),
        "down" => return cursor('B'),
        "right" => return cursor('C'),
        "left" => return cursor('D'),
        "home" => return cursor('H'),
        "end" => return cursor('F'),
        "insert" => return tilde(2),
        "delete" => return tilde(3),
        "pageup" => return tilde(5),
        "pagedown" => return tilde(6),
        "f1" => return function('P'),
        "f2" => return function('Q'),
        "f3" => return function('R'),
        "f4" => return function('S'),
        "f5" => return tilde(15),
        "f6" => return tilde(17),
        "f7" => return tilde(18),
        "f8" => return tilde(19),
        "f9" => return tilde(20),
        "f10" => return tilde(21),
        "f11" => return tilde(23),
        "f12" => return tilde(24),
        "enter" => return meta(b"\r"),
        "escape" => return meta(b"\x1b"),
        "tab" if m.shift => return Some(b"\x1b[Z".to_vec()),
        "tab" => return meta(b"\t"),
        "backspace" if m.control => return meta(b"\x08"),
        "backspace" => return meta(b"\x7f"),
        _ => {}
    }
    if m.control {
        let ch = if key == "space" {
            ' '
        } else {
            let mut chars = key.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            ch
        };
        let code = match ch.to_ascii_lowercase() {
            c @ 'a'..='z' => c as u8 - b'a' + 1,
            ' ' | '@' | '2' => 0,
            '[' | '3' => 27,
            '\\' | '4' => 28,
            ']' | '5' => 29,
            '^' | '6' => 30,
            '_' | '-' | '/' | '7' => 31,
            '8' => 127,
            _ => return None,
        };
        return meta(&[code]);
    }
    // Option is Meta: the key itself, after ESC.
    if m.alt {
        let text = if key == "space" {
            " ".to_owned()
        } else if m.shift {
            key.to_uppercase()
        } else {
            key.to_owned()
        };
        if text.chars().count() == 1 {
            return meta(text.as_bytes());
        }
    }
    let text = keystroke.key_char.as_deref().or(match key {
        "space" => Some(" "),
        _ => None,
    })?;
    Some(text.as_bytes().to_vec())
}

fn default_title(cwd: &str) -> String {
    let name = std::path::Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.is_empty() || name == "/" {
        "Terminal".into()
    } else {
        name
    }
}
fn working_dir(cwd: &str) -> std::path::PathBuf {
    let path = monocode_core::util::env::expand_home(cwd);
    if path.is_dir() {
        path
    } else {
        monocode_core::util::env::home().unwrap_or(path)
    }
}
/// The process group holding the terminal, unless it is the shell's own.
#[cfg(unix)]
fn foreground_group(master_fd: i32, shell_pid: u32) -> Option<i32> {
    if master_fd < 0 {
        return None;
    }
    let group = unsafe { libc::tcgetpgrp(master_fd) };
    (group > 0 && group != shell_pid as i32).then_some(group)
}
#[cfg(not(unix))]
fn foreground_group(_: i32, _: u32) -> Option<i32> {
    None
}

/// pty.rs's foreground_label: the command running in a process group, unless
/// it is a shell.
#[cfg(unix)]
pub(crate) fn foreground_label(group: i32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-p", &group.to_string(), "-o", "args="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let label = command_label(String::from_utf8_lossy(&output.stdout).trim())?;
    (!is_shell_name(&label)).then_some(label)
}
#[cfg(not(unix))]
pub(crate) fn foreground_label(_: i32) -> Option<String> {
    None
}

/// The label of the process group last looked up: a command that runs for
/// hours is named once, not by a process spawned every second.
#[derive(Default)]
struct ForegroundCache(Option<(i32, Option<String>)>);
impl ForegroundCache {
    /// The label of `group` if it was looked up, `Some(None)` for a group
    /// that has no label.
    fn get(&self, group: i32) -> Option<Option<String>> {
        match &self.0 {
            Some((cached, label)) if *cached == group => Some(label.clone()),
            _ => None,
        }
    }
    fn set(&mut self, group: i32, label: Option<String>) {
        self.0 = Some((group, label));
    }
}
/// Interpreters name the script they run: `node vite.js` reads `vite.js`.
pub(crate) fn command_label(args: &str) -> Option<String> {
    let mut parts = args.split_whitespace();
    let exe = parts.next()?;
    let base = std::path::Path::new(exe).file_name()?.to_str()?.to_owned();
    let base = base.trim_start_matches('-').to_owned();
    if matches!(
        base.as_str(),
        "node" | "nodejs" | "python" | "python3" | "ruby" | "deno" | "bun"
    ) {
        for part in parts {
            if part.starts_with('-') {
                continue;
            }
            let name = std::path::Path::new(part).file_name()?.to_str()?;
            if !name.starts_with('-') {
                return Some(name.to_owned());
            }
        }
    }
    Some(base)
}
/// The supported agent CLI a foreground label names, as a provider id, so
/// its tab can show the provider's mark instead of the terminal icon.
pub(crate) fn agent_cli(label: &str) -> Option<&'static str> {
    // Script launchers report the script: `codex.js` is Codex.
    let name = label.split('.').next()?;
    monocode_core::provider::Kind::from_cli(name).map(|kind| kind.id())
}
impl Terminal {
    /// The agent CLI holding this terminal, if any.
    pub(crate) fn agent(&self) -> Option<&'static str> {
        agent_cli(self.foreground.as_deref()?)
    }
}
fn is_shell_name(name: &str) -> bool {
    matches!(
        name,
        "zsh" | "bash" | "sh" | "fish" | "nu" | "dash" | "ksh" | "tcsh" | "zsh5"
    )
}

/// One wheel notch as a mouse report, SGR when asked for, else the legacy
/// X10 encoding (which cannot address past column or line 223).
fn wheel_report(up: bool, line: usize, column: usize, mode: TermMode) -> Vec<u8> {
    let button = if up { 64 } else { 65 };
    if mode.contains(TermMode::SGR_MOUSE) {
        format!("\x1b[<{button};{};{}M", column + 1, line + 1).into_bytes()
    } else {
        let cell = |n: usize| (n.min(222) + 33) as u8;
        vec![0x1b, b'[', b'M', button + 32, cell(column), cell(line)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::Line;
    use gpui::{AppContext, Modifiers};

    #[test]
    fn wheel_reports_match_the_requested_encoding() {
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(wheel_report(true, 4, 9, sgr), b"\x1b[<64;10;5M");
        assert_eq!(wheel_report(false, 0, 0, sgr), b"\x1b[<65;1;1M");
        assert_eq!(
            wheel_report(true, 4, 9, TermMode::MOUSE_REPORT_CLICK),
            [0x1b, b'[', b'M', 96, 42, 37]
        );
    }

    fn key(spec: &str) -> Keystroke {
        Keystroke::parse(spec).unwrap()
    }
    fn bytes(spec: &str) -> Option<Vec<u8>> {
        key_bytes(&key(spec), TermMode::empty())
    }

    #[gpui::test]
    fn links_cover_plain_urls_and_osc8_hyperlinks(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|cx| Terminal::new("/tmp".into(), cx));
        view.update(cx, |terminal, _| {
            let cell = size(px(8.), px(16.));
            terminal.resize(20, 4, cell);
            terminal.geometry.set(Some(Geometry {
                origin: point(px(0.), px(0.)),
                cell,
            }));
            // A URL wrapping onto the next row, trailing punctuation
            // excluded; then an OSC 8 link and a file:// one.
            write_note(
                &terminal.term,
                "see https://example.com/a/b. ok\r\n\x1b]8;;https://x.dev\x1b\\docs\x1b]8;;\x1b\\ \
                 \x1b]8;;file:///tmp\x1b\\tmp\x1b]8;;\x1b\\ ftp://a.b",
            );
            let at = |line: usize, column: usize| {
                point(px(column as f32 * 8. + 1.), px(line as f32 * 16. + 1.))
            };
            let url = terminal.link_at(at(1, 2)).expect("wrapped URL");
            assert_eq!(url.uri, "https://example.com/a/b");
            assert_eq!(
                url.range,
                GridPoint::new(Line(0), Column(4))..=GridPoint::new(Line(1), Column(6))
            );
            assert_eq!(terminal.link_at(at(0, 4)), Some(url));
            assert_eq!(terminal.link_at(at(0, 1)), None);
            assert_eq!(terminal.link_at(at(1, 7)), None);

            let docs = terminal.link_at(at(2, 1)).expect("OSC 8 link");
            assert_eq!(docs.uri, "https://x.dev");
            assert_eq!(
                docs.range,
                GridPoint::new(Line(2), Column(0))..=GridPoint::new(Line(2), Column(3))
            );
            assert_eq!(terminal.link_at(at(2, 6)), None, "file:// stays inert");
            assert_eq!(terminal.link_at(at(2, 10)), None, "ftp:// stays inert");
            assert_eq!(terminal.link_at(point(px(-4.), px(1.))), None);
        });
    }

    #[gpui::test]
    fn dragging_at_edges_extends_selection_through_history(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|cx| Terminal::new("/tmp".into(), cx));
        view.update(cx, |terminal, cx| {
            let cell = size(px(8.), px(16.));
            terminal.resize(40, 4, cell);
            terminal.geometry.set(Some(Geometry {
                origin: point(px(0.), px(0.)),
                cell,
            }));
            let output = (0..30)
                .map(|n| format!("line-{n:02}"))
                .collect::<Vec<_>>()
                .join("\r\n");
            write_note(&terminal.term, &output);
            terminal.term.lock().selection = Some(Selection::new(
                SelectionType::Simple,
                GridPoint::new(Line(3), Column(6)),
                Side::Right,
            ));
            terminal.selecting = true;
            // Holding a click alone must not scroll.
            assert!(terminal.scroll_selection(cx));
            assert_eq!(terminal.term.lock().grid().display_offset(), 0);
            terminal.selection_pointer = Some(point(px(0.), px(0.)));
            assert!(terminal.scroll_selection(cx));
            assert_eq!(terminal.term.lock().grid().display_offset(), 1);
            let text = terminal.term.lock().selection_to_string().unwrap();
            assert!(text.contains("line-25"), "{text}");
            assert!(text.contains("line-29"), "{text}");
            // A second tick at the same pointer position must keep extending.
            assert!(terminal.scroll_selection(cx));
            assert!(
                terminal
                    .term
                    .lock()
                    .selection_to_string()
                    .unwrap()
                    .contains("line-24")
            );
            terminal.selection_pointer = Some(point(px(0.), px(32.)));
            terminal.scroll_selection(cx);
            assert_eq!(terminal.term.lock().grid().display_offset(), 2);
            // Dragging past the bottom returns toward the live screen.
            terminal.selection_pointer = Some(point(px(0.), px(80.)));
            terminal.scroll_selection(cx);
            assert_eq!(terminal.term.lock().grid().display_offset(), 0);
            terminal.stop_selection();
            assert!(!terminal.scroll_selection(cx));
        });
    }

    #[test]
    fn keys_encode_like_xterm_with_the_macos_editing_shortcuts() {
        assert_eq!(bytes("enter"), Some(b"\r".to_vec()));
        assert_eq!(bytes("backspace"), Some(b"\x7f".to_vec()));
        assert_eq!(bytes("up"), Some(b"\x1b[A".to_vec()));
        assert_eq!(
            key_bytes(&key("up"), TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(bytes("shift-right"), Some(b"\x1b[1;2C".to_vec()));
        assert_eq!(bytes("ctrl-c"), Some(vec![3]));
        assert_eq!(bytes("ctrl-["), Some(vec![27]));
        assert_eq!(bytes("pagedown"), Some(b"\x1b[6~".to_vec()));
        assert_eq!(bytes("f5"), Some(b"\x1b[15~".to_vec()));
        assert_eq!(bytes("shift-tab"), Some(b"\x1b[Z".to_vec()));
        // macOS editing shortcuts
        assert_eq!(bytes("alt-left"), Some(b"\x1bb".to_vec()));
        assert_eq!(bytes("alt-right"), Some(b"\x1bf".to_vec()));
        assert_eq!(bytes("cmd-left"), Some(b"\x01".to_vec()));
        assert_eq!(bytes("cmd-right"), Some(b"\x05".to_vec()));
        assert_eq!(bytes("cmd-backspace"), Some(b"\x15".to_vec()));
        // Option is Meta.
        assert_eq!(bytes("alt-b"), Some(b"\x1bb".to_vec()));
        // App shortcuts stay with the app.
        assert_eq!(bytes("cmd-j"), None);
        assert_eq!(bytes("cmd-shift-d"), None);
        let typed = Keystroke {
            modifiers: Modifiers::default(),
            key: "a".into(),
            key_char: Some("a".into()),
        };
        assert_eq!(key_bytes(&typed, TermMode::empty()), Some(b"a".to_vec()));
    }

    #[test]
    fn agent_clis_map_to_their_provider() {
        assert_eq!(agent_cli("claude"), Some("claude"));
        assert_eq!(agent_cli("codex.js"), Some("codex"));
        assert_eq!(agent_cli("cursor-agent"), Some("cursor"));
        assert_eq!(agent_cli("pi-coding-agent"), Some("pi"));
        assert_eq!(agent_cli("vim"), None);
    }
    #[test]
    fn a_command_that_keeps_running_is_looked_up_once() {
        let mut cache = ForegroundCache::default();
        let lookups = std::cell::Cell::new(0);
        let label = |cache: &mut ForegroundCache, group| {
            cache.get(group).unwrap_or_else(|| {
                lookups.set(lookups.get() + 1);
                let label = Some(format!("job-{group}"));
                cache.set(group, label.clone());
                label
            })
        };
        for _ in 0..30 {
            assert_eq!(label(&mut cache, 400).as_deref(), Some("job-400"));
        }
        assert_eq!(lookups.get(), 1, "one `ps` for thirty polls");
        assert_eq!(label(&mut cache, 512).as_deref(), Some("job-512"));
        assert_eq!(lookups.get(), 2, "a new job is named again");
    }

    #[test]
    fn foreground_labels_name_the_script_an_interpreter_runs() {
        assert_eq!(
            command_label("node /x/node_modules/.bin/vite --port 3000").as_deref(),
            Some("vite")
        );
        assert_eq!(
            command_label("/usr/bin/python3 -m http.server").as_deref(),
            Some("http.server")
        );
        assert_eq!(
            command_label("cargo watch -x test").as_deref(),
            Some("cargo")
        );
        assert_eq!(command_label("-zsh").as_deref(), Some("zsh"));
        assert!(is_shell_name("zsh"));
        assert_eq!(default_title("/work/monocode"), "monocode");
        assert_eq!(default_title("/"), "Terminal");
    }

    #[test]
    fn indexed_colours_follow_the_dark_palette_and_xterm_cube() {
        assert_eq!(indexed_rgb(1, false), 0xf87171);
        assert_eq!(indexed_rgb(16, false), 0x000000);
        assert_eq!(indexed_rgb(196, false), 0xff0000);
        assert_eq!(indexed_rgb(232, false), 0x080808);
        assert_eq!(indexed_rgb(255, false), 0xeeeeee);
        assert_eq!(color_fg_bg(false), "15;0");
    }

    #[test]
    fn light_theme_palette_replies_and_inverse_fallback_follow_the_theme() {
        let light = crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
            theme: "light".into(),
            ..Default::default()
        });
        crate::theme::configure(&light.theme_input(), false);
        let colors = Colors::default();
        let background = hex(color_rgb(257, &colors));
        let foreground = hex(color_rgb(256, &colors));
        let luminance = |value: u32| {
            let channel = |shift: u32| ((value >> shift) & 0xff) as f32 / 255.;
            0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
        };
        assert!(luminance(background) > 0.8, "{background:06x}");
        assert!(luminance(foreground) < 0.4, "{foreground:06x}");
        assert_eq!(background, rgb_value(background_base()));
        assert_eq!(color_fg_bg(true), "0;15");
        for index in [7, 15] {
            assert!(
                luminance(hex(color_rgb(index, &colors))) < 0.5,
                "ANSI {index} must stay readable on the light surface"
            );
        }
        assert_ne!(indexed_rgb(7, true), indexed_rgb(7, false));
        let inverse_fallback = surface();
        assert!(inverse_fallback.l > 0.8, "{inverse_fallback:?}");
        crate::theme::configure(
            &crate::settings::Preferences::default().theme_input(),
            false,
        );
        assert!(surface().l < 0.2);
    }

    #[gpui::test]
    fn hovering_repaints_only_when_the_link_underneath_changes(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|cx| Terminal::new("/tmp".into(), cx));
        let repaints = Rc::new(Cell::new(0));
        let seen = repaints.clone();
        let _watch = cx.update(|cx| cx.observe(&view, move |_, _| seen.set(seen.get() + 1)));
        view.update(cx, |terminal, _| {
            let cell = size(px(8.), px(16.));
            terminal.resize(30, 4, cell);
            terminal.geometry.set(Some(Geometry {
                origin: point(px(0.), px(0.)),
                cell,
            }));
            write_note(&terminal.term, "plain words https://example.com/a tail");
        });
        let hover = |column: Option<usize>, cx: &mut gpui::TestAppContext| {
            let position = column.map(|column| point(px(column as f32 * 8. + 1.), px(1.)));
            view.update(cx, |terminal, cx| terminal.hover_to(position, cx));
            cx.run_until_parked();
            repaints.get()
        };
        assert_eq!(hover(Some(1), cx), 0);
        assert_eq!(hover(Some(3), cx), 0);
        assert_eq!(hover(Some(9), cx), 0, "plain text has no underline to move");
        assert_eq!(hover(Some(15), cx), 1, "entering the link underlines it");
        assert_eq!(hover(Some(20), cx), 1);
        assert_eq!(hover(Some(25), cx), 1, "moving along the same link is free");
        view.read_with(cx, |terminal, _| {
            assert_eq!(
                terminal.hover_link.as_ref().map(|link| link.uri.as_str()),
                Some("https://example.com/a")
            );
        });
        assert_eq!(hover(Some(1), cx), 2, "leaving the link clears it");
        assert_eq!(hover(None, cx), 2);
    }

    #[gpui::test]
    fn input_typed_while_the_shell_starts_is_kept_for_it(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|cx| Terminal::new("/tmp".into(), cx));
        view.update(cx, |terminal, cx| {
            terminal.starting = true;
            terminal.run("ls -la", cx);
            terminal.input(b"x".to_vec(), cx);
            // The shell's first device-attributes query is answered by the
            // grid before the UI has attached the PTY.
            terminal.on_event(TermEvent::PtyWrite("\x1b[?6c".into()), cx);
            assert_eq!(terminal.pending_input, b"ls -la\rx\x1b[?6c");
            terminal.attach(
                Started {
                    sender: None,
                    master_fd: -1,
                    shell_pid: 0,
                },
                cx,
            );
            assert!(!terminal.starting);
            assert!(terminal.pending_input.is_empty());
        });
    }

    #[test]
    fn a_login_shell_runs_and_its_output_reaches_the_grid() {
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        let size = GridSize {
            columns: 60,
            lines: 10,
        };
        let (term, listener, events) = fresh_term(size);
        let mut started = start(&term, listener, &dir, size, 1, false);
        let sender = started.sender.take().expect("the shell started");
        let (master_fd, shell_pid) = (started.master_fd, std::mem::take(&mut started.shell_pid));
        assert!(shell_pid > 1);
        let _ = sender.send(Msg::Input(Cow::Borrowed(b"printf 'mono%scode\\n' -\r")));
        let screen = || {
            let term = term.lock();
            let grid = term.grid();
            (0..grid.screen_lines())
                .map(|line| {
                    (0..grid.columns())
                        .map(|c| grid[Line(line as i32)][Column(c)].c)
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut seen = false;
        for _ in 0..250 {
            std::thread::sleep(Duration::from_millis(20));
            if screen().contains("mono-code") {
                seen = true;
                break;
            }
        }
        assert!(seen, "{}", screen());
        assert_eq!(term.lock().columns(), 60);
        // The shell owns the foreground while it waits at a prompt.
        assert_eq!(foreground_group(master_fd, shell_pid), None);
        let _ = sender.send(Msg::Input(Cow::Borrowed(b"exit\r")));
        let mut exited = false;
        for _ in 0..250 {
            std::thread::sleep(Duration::from_millis(20));
            while let Ok(event) = events.try_recv() {
                exited |= matches!(event, TermEvent::ChildExit(_));
            }
            if exited {
                break;
            }
        }
        assert!(exited);
    }
}
