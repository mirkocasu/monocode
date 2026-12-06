//! The file editor and its previews. Disk work and syntax parsing stay off
//! the UI thread; drafts, selections and scrolling belong to each live tab.
use crate::{
    git_status::{GitChanged, ProjectGit, checkout},
    input::{self, Input},
    schedule,
    theme::*,
    ui::{icon_action, stroke},
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, Image, ImageCacheError,
    ImageFormat, ImageSource, KeyBinding, ObjectFit, PromptLevel, RenderImage, Role, SharedString,
    Subscription, Task, Window, actions, div, img, prelude::*, px, rgb,
};
use monocode_core::files::document::{self, Document, FileStat, LineEnding, TextDocument};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

pub(crate) mod analysis;
mod chrome;
mod diff;
mod file_actions;
pub(crate) use file_actions::reveal;
pub(crate) mod limits;
mod media;
#[cfg(test)]
pub(crate) use media::is_covered;
pub(crate) use media::set_covered;
#[cfg(test)]
#[path = "file_editor/tests.rs"]
mod parity_tests;
mod search;
mod selection;
mod syntax;

actions!(
    file_editor,
    [
        ToggleAutosave,
        ToggleWordWrap,
        ReloadFile,
        Save,
        FindNext,
        FindPrevious,
        DismissSearch,
        MatchCase,
        WholeWord,
        Regex,
        Format,
        PreviousChange,
        NextChange
    ]
);
pub(crate) use crate::commands::actions::editor::{Find, Replace};
pub(crate) fn bind(cx: &mut App) {
    let m = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    cx.bind_keys([
        KeyBinding::new(&format!("{m}-s"), Save, Some("FileEditor")),
        KeyBinding::new("alt-shift-f", Format, Some("FileEditor")),
        KeyBinding::new("alt-z", ToggleWordWrap, Some("FileEditor")),
        KeyBinding::new("alt-c", MatchCase, Some("FileEditor")),
        KeyBinding::new("alt-w", WholeWord, Some("FileEditor")),
        KeyBinding::new("alt-r", Regex, Some("FileEditor")),
        KeyBinding::new("f3", FindNext, Some("FileEditor")),
        KeyBinding::new("shift-f3", FindPrevious, Some("FileEditor")),
        KeyBinding::new("alt-up", PreviousChange, Some("FileEditor")),
        KeyBinding::new("alt-down", NextChange, Some("FileEditor")),
        KeyBinding::new(&format!("{m}-g"), FindNext, Some("FileEditor")),
        KeyBinding::new(&format!("{m}-shift-g"), FindPrevious, Some("FileEditor")),
        KeyBinding::new("escape", DismissSearch, Some("FileEditor")),
    ]);
    crate::commands::bind(crate::commands::Scope::FileEditor, cx);
}
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = file_editor, no_json)]
pub(crate) struct OpenPath(pub String);

const RELEASE_HIDDEN: Duration = Duration::from_secs(60);
const AUTOSAVE_DELAY: Duration = Duration::from_secs(1);
const ANALYSIS_DEBOUNCE: Duration = Duration::from_millis(150);

/// A file link split from its one-based line and column (`:12:4` or `#L12`).
pub(crate) fn split_location(link: &str) -> (&str, Option<(usize, usize)>) {
    if let Some((file, line)) = link.rsplit_once("#L")
        && let Ok(line) = line.split('-').next().unwrap_or("").parse::<usize>()
    {
        return (file, Some((line.max(1), 1)));
    }
    if let Some((prefix, number)) = link.rsplit_once(':')
        && let Ok(last) = number.parse::<usize>()
    {
        if let Some((file, line)) = prefix.rsplit_once(':')
            && let Ok(line) = line.parse::<usize>()
        {
            return (file, Some((line.max(1), last.max(1))));
        }
        return (prefix, Some((last.max(1), 1)));
    }
    (link, None)
}

/// File links may include a one-based line and column (`:12:4` or `#L12`).
pub(crate) fn file_location(raw: &str, cwd: &str) -> (String, Option<(usize, usize)>) {
    let (file, location) = split_location(raw.strip_prefix("file://").unwrap_or(raw));
    let mut path = file.to_owned();
    if raw.starts_with("file://") {
        let bytes = path.as_bytes();
        let mut decoded = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at] == b'%'
                && at + 2 < bytes.len()
                && let Ok(hex) = std::str::from_utf8(&bytes[at + 1..at + 3])
                && let Ok(byte) = u8::from_str_radix(hex, 16)
            {
                decoded.push(byte);
                at += 3;
            } else {
                decoded.push(bytes[at]);
                at += 1;
            }
        }
        path = String::from_utf8_lossy(&decoded).into_owned();
    }
    let path =
        monocode_core::files::resolve_path(std::path::Path::new(&path), std::path::Path::new(cwd));
    (path.to_string_lossy().into_owned(), location)
}

pub(crate) enum FileEvent {
    DirtyChanged,
    Saved,
    SaveFailed,
    AddToChat(String),
}

enum Body {
    Opening,
    Text(TextDocument),
    Media {
        preview: Entity<media::MediaPreview>,
        _events: Subscription,
    },
    Unsupported(String),
    /// The file could not be read and nothing was shown before.
    Failed(String),
}

pub(crate) struct FileEditor {
    pub path: String,
    git: Entity<ProjectGit>,
    /// The checkout this editor opened in, for when the shared model has
    /// moved on to one that doesn't hold the file.
    opened_in: String,
    git_original: Option<String>,
    git_staged: bool,
    git_line_ending: LineEnding,
    git_task: Option<Task<()>>,
    /// One baseline read at a time: a request made meanwhile reads again
    /// when it returns.
    git_reread: bool,
    #[cfg(test)]
    git_reads: usize,
    /// The analysis pass in flight; edits made meanwhile ask for one more.
    analysis: Option<Task<()>>,
    analysis_again: bool,
    #[cfg(test)]
    analysis_passes: usize,
    /// The Tree-sitter parser and last tree, reused by each incremental pass.
    syntax: Arc<std::sync::Mutex<Option<crate::file_editor::syntax::Session>>>,
    focus: FocusHandle,
    pub input: Entity<Input>,
    selection: selection::Selection,
    search: Entity<Input>,
    search_open: bool,
    replacement: Entity<Input>,
    replace_open: bool,
    match_case: bool,
    whole_word: bool,
    regex: bool,
    search_problem: Option<search::Problem>,
    search_task: Option<Task<()>>,
    #[cfg(test)]
    searches: usize,
    matches: Vec<crate::file_editor::analysis::SearchMatch>,
    autosave: Option<Task<()>>,
    /// An autosave came due during IME composition or a save.
    autosave_waiting: bool,
    observed_autosave: bool,
    formatting: Option<Task<()>>,
    show_diff: bool,
    change_index: usize,
    match_index: usize,
    body: Body,
    /// Each edit renders a fresh sprite; the one it replaces is given back.
    svg_preview: Option<Arc<RenderImage>>,
    svg_failed: bool,
    svg_render: Option<Task<()>>,
    /// The raster width the pane showing the SVG asked for when last painted,
    /// and the width the sprite was rendered at.
    svg_wanted: Rc<Cell<u32>>,
    svg_width: Option<u32>,
    /// A failed save, stage or edit, shown above the body.
    notice: Option<String>,
    copied_path: crate::ui::Feedback<()>,
    retry_failed: crate::ui::Feedback<()>,
    disk_changed: bool,
    loading: bool,
    pub saving: bool,
    pub dirty: bool,
    visible: bool,
    /// Drops the parse kept for incremental analysis once a tab has stayed
    /// hidden for a while.
    hidden: Option<Task<()>>,
    preview: bool,
    markdown: Option<Entity<crate::markdown::Page>>,
    markdown_source: SharedString,
    navigation: Option<(usize, usize)>,
    _subscriptions: Vec<Subscription>,
    /// What the file looked like when it was last read, so a poll that finds
    /// the same reads nothing.
    stat: Option<FileStat>,
    poll: schedule::JobId,
}
impl EventEmitter<FileEvent> for FileEditor {}
impl Focusable for FileEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl FileEditor {
    pub(crate) fn new(path: String, git: Entity<ProjectGit>, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new_deferred(path, git, cx);
        this.load(false, cx);
        this
    }
    pub(crate) fn new_deferred(
        path: String,
        git: Entity<ProjectGit>,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(Input::editor);
        let search = cx.new(|cx| {
            let mut field = Input::field("Find", "Find", content(0.35), cx);
            field.set_font_size(12.);
            field
        });
        let replacement = cx.new(|cx| {
            let mut field = Input::field("Replace", "Replace", content(0.35), cx);
            field.set_font_size(12.);
            field
        });
        input.update(cx, |input, _| input.set_editor_path(path.clone()));
        let subscriptions = vec![
            cx.subscribe(&input, |this, _, _: &input::Changed, cx| this.edited(cx)),
            cx.subscribe(&input, |this, _, action: &input::CodeAction, cx| {
                let (index, stage) = match action {
                    input::CodeAction::Stage(index) => (*index, true),
                    input::CodeAction::Revert(index) => (*index, false),
                };
                this.change_index = index;
                this.apply_change(stage, cx);
            }),
            cx.observe(&input, |this, _, cx| {
                this.observe_code_selection(cx);
                if this.autosave_waiting && !this.saving && !this.input.read(cx).is_composing() {
                    this.autosave_waiting = false;
                    this.schedule_autosave(cx);
                }
                cx.notify();
            }),
            cx.subscribe(&input, |this, _, event: &input::Rejected, cx| {
                this.notice = Some(event.0.into());
                cx.notify();
            }),
            cx.subscribe(&search, |this, _, _: &input::Changed, cx| {
                this.find_matches(cx)
            }),
            cx.subscribe(&search, |this, _, _: &input::Submitted, cx| {
                this.step_match(false, cx)
            }),
            cx.subscribe(&replacement, |this, _, _: &input::Changed, cx| {
                this.find_matches(cx)
            }),
            cx.subscribe(&replacement, |this, _, _: &input::Submitted, cx| {
                this.replace_matches(false, cx)
            }),
            cx.subscribe(&git, |this, _, changed: &GitChanged, cx| {
                if this.visible && (changed.status || changed.project) {
                    this.refresh_git(cx);
                }
            }),
            cx.observe_global::<crate::settings::Preferences>(|this, cx| {
                let wrap = crate::settings::Preferences::word_wrap_in(cx);
                let autosave = crate::settings::Preferences::autosave_in(cx);
                let mut changed = false;
                if this.input.read(cx).word_wrap() != wrap {
                    this.input
                        .update(cx, |input, cx| input.set_word_wrap(wrap, cx));
                    changed = true;
                }
                if this.observed_autosave != autosave {
                    this.observed_autosave = autosave;
                    this.schedule_autosave(cx);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            }),
        ];
        let poll = schedule::every(
            cx,
            Duration::from_secs(2),
            schedule::Rule::Visible,
            |this: &mut Self, _, cx| {
                if !this.visible {
                    return schedule::Next::Idle;
                }
                if !this.saving && !this.watches_itself(cx) {
                    this.load(false, cx);
                }
                schedule::Next::Every
            },
        );
        cx.on_release(|this, cx| {
            if let Some(image) = this.svg_preview.take() {
                crate::image_memory::release([image], cx);
            }
        })
        .detach();
        input.update(cx, |input, _| input.set_editor_diff(false, true));
        Self {
            path,
            opened_in: git.read(cx).project().to_owned(),
            git,
            git_original: None,
            git_staged: false,
            git_line_ending: LineEnding::Lf,
            git_task: None,
            git_reread: false,
            #[cfg(test)]
            git_reads: 0,
            analysis: None,
            analysis_again: false,
            #[cfg(test)]
            analysis_passes: 0,
            syntax: Default::default(),
            focus: cx.focus_handle(),
            input,
            selection: selection::Selection::default(),
            search,
            search_open: false,
            replacement,
            replace_open: false,
            match_case: false,
            whole_word: false,
            regex: false,
            search_problem: None,
            search_task: None,
            #[cfg(test)]
            searches: 0,
            autosave: None,
            autosave_waiting: false,
            observed_autosave: crate::settings::Preferences::autosave_in(cx),
            formatting: None,
            show_diff: false,
            change_index: 0,
            matches: Vec::new(),
            match_index: 0,
            body: Body::Opening,
            svg_preview: None,
            svg_failed: false,
            svg_render: None,
            svg_wanted: Rc::default(),
            svg_width: None,
            notice: None,
            copied_path: crate::ui::Feedback::default(),
            retry_failed: crate::ui::Feedback::default(),
            disk_changed: false,
            loading: false,
            saving: false,
            dirty: false,
            visible: false,
            hidden: None,
            preview: false,
            markdown: None,
            markdown_source: "".into(),
            navigation: None,
            _subscriptions: subscriptions,
            stat: None,
            poll,
        }
    }
    pub(crate) fn navigate(&mut self, line: usize, column: usize, cx: &mut Context<Self>) {
        self.navigation = Some((line, column));
        self.apply_navigation(cx);
    }
    fn document(&self) -> Option<&TextDocument> {
        match &self.body {
            Body::Text(document) => Some(document),
            _ => None,
        }
    }
    fn media(&self) -> Option<&Entity<media::MediaPreview>> {
        match &self.body {
            Body::Media { preview: media, .. } => Some(media),
            _ => None,
        }
    }
    fn apply_navigation(&mut self, cx: &mut Context<Self>) {
        if self.document().is_none() {
            return;
        }
        let Some((line, column)) = self.navigation.take() else {
            return;
        };
        self.preview = false;
        self.input.update(cx, |input, cx| {
            let mut start = 0;
            for _ in 1..line.min(input.text().len() + 1) {
                if let Some(n) = input.text()[start..].find('\n') {
                    start += n + 1;
                } else {
                    start = input.text().len();
                    break;
                }
            }
            let end = input.text()[start..]
                .find('\n')
                .map_or(input.text().len(), |n| start + n);
            let at = start
                + input.text()[start..end]
                    .char_indices()
                    .nth(column.saturating_sub(1))
                    .map_or(end - start, |(at, _)| at);
            input.select_range(at..at, cx);
        });
        cx.notify();
    }
    #[cfg(test)]
    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }
    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        let was = self.visible;
        if was == visible {
            return;
        }
        self.visible = visible;
        if !visible {
            self.selection.dismiss();
            if was {
                let syntax = self.syntax.clone();
                let executor = cx.background_executor().clone();
                self.hidden = Some(cx.background_executor().spawn(async move {
                    executor.timer(RELEASE_HIDDEN).await;
                    if let Ok(mut session) = syntax.lock() {
                        *session = None;
                    }
                }));
            }
        } else {
            self.hidden = None;
        }
        if let Some(media) = self.media() {
            media.update(cx, |m, cx| m.set_visible(visible, cx));
        }
        if visible {
            schedule::wake(self.poll, cx);
            self.load(false, cx);
            self.refresh_git(cx);
        }
    }
    /// A local PDF is watched by its own reader, which settles a rebuild
    /// before showing it.
    fn watches_itself(&self, cx: &App) -> bool {
        self.media()
            .is_some_and(|media| media.read(cx).watches_itself())
    }
    fn is_markdown(&self) -> bool {
        crate::syntax::is_markdown(&self.path)
    }
    fn load(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.loading || self.saving {
            return;
        }
        self.loading = true;
        if force {
            self.retry_failed.clear(&());
            cx.notify();
        }
        let path = PathBuf::from(&self.path);
        let shown = self
            .media()
            .filter(|_| !force)
            .and_then(|media| media.read(cx).modified());
        let seen = self.stat.filter(|_| !force);
        let work = cx.background_executor().spawn(async move {
            let (stat, document) = document::read_document_if_changed(&path, shown, seen)?;
            Ok::<_, String>((stat, document.map(media::prepare).transpose()?))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok((stat, Some(loaded))) => {
                        this.retry_failed.clear(&());
                        this.stat = stat;
                        this.show(loaded, force, cx);
                        // A changed file has a new gutter; one that did not
                        // change is covered by `GitChanged`.
                        if !force && this.visible {
                            this.refresh_git(cx);
                        }
                    }
                    Ok((_, None)) => {
                        if force {
                            cx.notify();
                        }
                    }
                    Err(error) => this.load_failed(error, force, cx),
                }
            });
        })
        .detach();
    }
    fn unchanged(&self, loaded: &media::Loaded, cx: &App) -> bool {
        match (&self.body, loaded) {
            (Body::Text(old), media::Loaded::Document(Document::Text(new))) => old.disk == new.disk,
            (Body::Media { preview: media, .. }, media::Loaded::Image(file)) => {
                media.read(cx).shows_image(&file.image)
            }
            (Body::Media { preview: media, .. }, media::Loaded::Document(document)) => {
                media.read(cx).shows(document)
            }
            (Body::Unsupported(old), media::Loaded::Document(Document::Unsupported(new))) => {
                old == new
            }
            _ => false,
        }
    }
    fn show(&mut self, loaded: media::Loaded, force: bool, cx: &mut Context<Self>) {
        if !force && self.unchanged(&loaded, cx) {
            if self.disk_changed {
                self.disk_changed = false;
                self.schedule_autosave(cx);
                cx.notify();
            }
            return;
        }
        if self.dirty && !force {
            if !self.disk_changed {
                self.disk_changed = true;
                cx.notify();
            }
            return;
        }
        self.notice = None;
        self.disk_changed = false;
        let first = self.document().is_none();
        match loaded {
            media::Loaded::Document(Document::Text(doc)) => {
                let text = doc.text.clone();
                self.body = Body::Text(doc);
                self.input.update(cx, |input, cx| {
                    input.reload_file(text, !first && !force, cx);
                });
                if first && !self.show_diff && (self.is_markdown() || self.is_svg()) {
                    self.preview = crate::settings::Preferences::view_mode_in(cx)
                        == crate::settings::FileViewMode::Preview;
                }
                self.apply_navigation(cx);
                self.update_preview(cx);
                self.schedule_analysis(cx);
            }
            media::Loaded::Image(file) => {
                // A rewritten image keeps its preview, and with it the
                // reader's zoom and position.
                match self.media().filter(|m| m.read(cx).is_image() && !force) {
                    Some(media) => media.update(cx, |m, cx| m.replace_image(file, cx)),
                    None => {
                        let path = self.path.clone();
                        self.show_media(cx.new(|cx| media::MediaPreview::image(path, file, cx)), cx)
                    }
                }
            }
            media::Loaded::Document(Document::Video {
                size,
                modified,
                source,
            }) => {
                let path = self.path.clone();
                self.show_media(
                    cx.new(|cx| media::MediaPreview::video(path, size, modified, source, cx)),
                    cx,
                );
            }
            media::Loaded::Document(Document::Pdf {
                size,
                modified,
                source,
            }) => match self.media().filter(|m| m.read(cx).is_pdf() && !force) {
                Some(media) => media.update(cx, |m, cx| m.pdf_changed(size, modified, source, cx)),
                None => {
                    let path = self.path.clone();
                    self.show_media(
                        cx.new(|cx| media::MediaPreview::pdf(path, size, modified, source, cx)),
                        cx,
                    );
                }
            },
            media::Loaded::Document(Document::Unsupported(reason)) => {
                self.body = Body::Unsupported(reason);
            }
            media::Loaded::Document(Document::Image { .. }) => {
                unreachable!("images are prepared")
            }
        }
        self.set_dirty(false, cx);
        cx.notify();
    }
    fn show_media(&mut self, media: Entity<media::MediaPreview>, cx: &mut Context<Self>) {
        let visible = self.visible;
        media.update(cx, |m, cx| m.set_visible(visible, cx));
        let events = cx.subscribe(
            &media,
            |this, _, event: &media::MediaEvent, cx| match event {
                media::MediaEvent::Retry => this.load(true, cx),
                media::MediaEvent::Failed(error) => {
                    this.notice = Some(error.clone());
                    cx.notify();
                }
            },
        );
        self.body = Body::Media {
            preview: media,
            _events: events,
        };
    }
    /// A read error replaces only a placeholder; a shown file stays up, a
    /// text one with the error above it.
    fn load_failed(&mut self, error: String, force: bool, cx: &mut Context<Self>) {
        match &self.body {
            Body::Text(_) if self.notice.as_ref() != Some(&error) => self.notice = Some(error),
            Body::Opening => self.body = Body::Failed(error),
            Body::Failed(old) if *old != error => self.body = Body::Failed(error),
            Body::Failed(_) if force => {
                self.retry_failed.flash(
                    (),
                    Duration::from_millis(1500),
                    |this| &mut this.retry_failed,
                    cx,
                );
                return;
            }
            _ => {
                if force {
                    cx.notify();
                }
                return;
            }
        }
        cx.notify();
    }
    fn set_dirty(&mut self, dirty: bool, cx: &mut Context<Self>) {
        if self.dirty != dirty {
            self.dirty = dirty;
            cx.emit(FileEvent::DirtyChanged);
        }
    }
    fn edited(&mut self, cx: &mut Context<Self>) {
        self.selection.dismiss();
        let Some(doc) = self.document() else { return };
        let dirty = self.input.read(cx).text().as_ref() != doc.text;
        self.set_dirty(dirty, cx);
        // A disk rewrite skipped while dirty cached its stat; forget it once
        // clean so the next poll reads and applies the file on disk.
        if !self.dirty && self.disk_changed {
            self.stat = None;
        }
        self.schedule_analysis(cx);
        self.schedule_autosave(cx);
        if self.dirty {
            self.input
                .update(cx, |input, cx| input.schedule_completion(false, cx));
        }
        if self.search_open {
            self.find_matches(cx);
        }
        cx.notify();
    }
    /// The checkout the file belongs to: the shared model's while the file
    /// is inside it, else the one this editor opened in.
    pub(super) fn checkout_root(&self, cx: &App) -> Option<PathBuf> {
        let path = Path::new(&self.path);
        [self.git.read(cx).project(), self.opened_in.as_str()]
            .into_iter()
            .filter(|root| checkout(root).is_some())
            .map(Path::new)
            .filter(|root| path.strip_prefix(root).is_ok())
            .max_by_key(|root| root.as_os_str().len())
            .map(Path::to_path_buf)
    }
    fn refresh_git(&mut self, cx: &mut Context<Self>) {
        let Some(cwd) = self.checkout_root(cx) else {
            return;
        };
        let Ok(relative) = PathBuf::from(&self.path)
            .strip_prefix(&cwd)
            .map(|p| p.to_string_lossy().into_owned())
        else {
            return;
        };
        if self.git_task.is_some() {
            self.git_reread = true;
            return;
        }
        #[cfg(test)]
        {
            self.git_reads += 1;
        }
        // Whether only the index differs from HEAD is already known to the
        // shared model, which keeps it fresh.
        let known = {
            let git = self.git.read(cx);
            (Path::new(git.project()) == cwd)
                .then(|| git.index.clone())
                .flatten()
                .map(|index| {
                    index
                        .files
                        .iter()
                        .find(|f| f.relative == relative)
                        .is_some_and(|f| f.staged && !f.unstaged)
                })
        };
        let work = cx.background_executor().spawn(async move {
            let staged = match known {
                Some(staged) => staged,
                None => monocode_core::scm::diff_files(&cwd)
                    .ok()?
                    .files
                    .iter()
                    .find(|f| f.relative == relative)
                    .is_some_and(|f| f.staged && !f.unstaged),
            };
            let diff = monocode_core::scm::file_diff(&cwd, &relative, staged).ok()?;
            (!diff.binary && !diff.too_large).then(|| (LineEnding::split(&diff.original), staged))
        });
        self.git_task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let original = result.map(|((original, line_ending), staged)| {
                    this.git_staged = staged;
                    this.push_diff_state(cx);
                    this.git_line_ending = line_ending;
                    original
                });
                if this.git_original != original {
                    this.git_original = original;
                    this.schedule_analysis(cx);
                }
                this.git_task = None;
                if std::mem::take(&mut this.git_reread) {
                    this.refresh_git(cx);
                }
            });
        }));
    }
    fn schedule_analysis(&mut self, cx: &mut Context<Self>) {
        if self.analysis.is_some() {
            self.analysis_again = true;
            return;
        }
        #[cfg(test)]
        {
            self.analysis_passes += 1;
        }
        let text = self.input.read(cx).text().clone();
        let original = self.git_original.clone();
        let path = self.path.clone();
        let syntax = self.syntax.clone();
        self.analysis = Some(cx.spawn(async move |this, cx| {
            let (source, base, file) = (text.clone(), original.clone(), path.clone());
            let native = cx
                .background_executor()
                .spawn(async move {
                    crate::file_editor::syntax::analyze(&syntax, &file, &source, base.as_deref())
                })
                .await;
            let result = match native {
                Some(analysis) => Some(Ok(analysis)),
                None => {
                    // QuickJS reparses everything, so it waits for a pause in
                    // typing.
                    cx.background_executor().timer(ANALYSIS_DEBOUNCE).await;
                    let typing = this
                        .update(cx, |this, _| this.analysis_again)
                        .unwrap_or(true);
                    if typing {
                        None
                    } else {
                        let (source, base) = (text.clone(), original.clone());
                        Some(
                            cx.background_executor()
                                .spawn(async move {
                                    crate::file_editor::analysis::analyze(
                                        &path,
                                        &source,
                                        base.as_deref(),
                                    )
                                })
                                .await,
                        )
                    }
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.analysis = None;
                if let Some(result) = result
                    && *this.input.read(cx).text() == text
                    && this.git_original == original
                {
                    match result {
                        Ok(analysis) => this
                            .input
                            .update(cx, |input, cx| input.set_editor_analysis(analysis, cx)),
                        Err(error) => eprintln!("monocode: editor analysis failed: {error}"),
                    }
                }
                if std::mem::take(&mut this.analysis_again) {
                    this.schedule_analysis(cx);
                }
            });
        }));
    }
    fn toggle_word_wrap(&mut self, cx: &mut Context<Self>) {
        let wrap = !self.input.read(cx).word_wrap();
        self.input
            .update(cx, |input, cx| input.set_word_wrap(wrap, cx));
        crate::settings::Preferences::set_word_wrap(wrap, cx);
        cx.notify();
    }
    fn schedule_autosave(&mut self, cx: &mut Context<Self>) {
        self.autosave = None;
        if !self.dirty || self.disk_changed || !crate::settings::Preferences::autosave_in(cx) {
            return;
        }
        self.autosave = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.autosave = None;
                if this.dirty && !this.disk_changed && crate::settings::Preferences::autosave_in(cx)
                {
                    if this.input.read(cx).is_composing() || this.saving {
                        this.autosave_waiting = true;
                    } else {
                        this.save(cx);
                    }
                }
            });
        }));
    }
    fn format_document(&mut self, cx: &mut Context<Self>) {
        if self.document().is_none() || self.saving || self.input.read(cx).is_composing() {
            return;
        }
        let source = self.input.read(cx).text().clone();
        let at = self.input.read(cx).selection_range().end;
        let path = self.path.clone();
        self.formatting = Some(cx.spawn(async move |this, cx| {
            let text = source.clone();
            let result = cx
                .background_executor()
                .spawn(async move { crate::file_editor::analysis::format(&path, &text, at) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if *this.input.read(cx).text() == source
                    && !this.input.read(cx).is_composing()
                    && let Ok(Some(result)) = result
                    && result.formatted != source.as_ref()
                {
                    this.input.update(cx, |input, cx| {
                        input.replace_bytes(0..source.len(), &result.formatted, result.cursor, cx)
                    });
                }
            });
        }));
    }
    pub(crate) fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving || self.input.read(cx).is_composing() || self.document().is_none() {
            return;
        }
        let source = self.input.read(cx).text().clone();
        let at = self.input.read(cx).selection_range().end;
        let path = self.path.clone();
        let format = crate::settings::Preferences::format_on_save_in(cx);
        self.saving = true;
        self.notice = None;
        cx.spawn(async move |this, cx| {
            if format {
                let text = source.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { crate::file_editor::analysis::format(&path, &text, at) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if *this.input.read(cx).text() == source
                        && !this.input.read(cx).is_composing()
                        && let Ok(Some(result)) = result
                        && result.formatted != source.as_ref()
                    {
                        this.input.update(cx, |input, cx| {
                            input.replace_bytes(
                                0..source.len(),
                                &result.formatted,
                                result.cursor,
                                cx,
                            )
                        });
                    }
                });
            }
            let Ok(Some((path, doc, saved))) = this.update(cx, |this, cx| {
                let composing = this.input.read(cx).is_composing();
                // A load that finished meanwhile can have replaced the text
                // with another kind of file.
                let Some(doc) = this.document().filter(|_| !composing).cloned() else {
                    this.saving = false;
                    this.autosave_waiting |= composing;
                    cx.emit(FileEvent::SaveFailed);
                    cx.notify();
                    return None;
                };
                Some((
                    PathBuf::from(&this.path),
                    doc,
                    this.input.read(cx).text().to_string(),
                ))
            }) else {
                return;
            };
            let text = saved.clone();
            let result = cx
                .background_executor()
                .spawn(async move { document::save_document(&path, &doc, &text) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                if std::mem::take(&mut this.autosave_waiting) {
                    this.schedule_autosave(cx);
                }
                match result {
                    Ok(disk) => {
                        if let Body::Text(doc) = &mut this.body {
                            doc.disk = disk;
                            doc.text = saved;
                        }
                        this.disk_changed = false;
                        this.edited(cx);
                        this.git.update(cx, |git, cx| {
                            git.changed(
                                crate::fs_watch::Touched {
                                    content: true,
                                    ..Default::default()
                                },
                                cx,
                            )
                        });
                        cx.emit(FileEvent::Saved);
                    }
                    Err(error) => {
                        this.notice = Some(error);
                        cx.emit(FileEvent::SaveFailed);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dirty {
            self.load(true, cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "Discard your edits and reload this file?",
            None,
            &["Reload", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if matches!(answer.await, Ok(0)) {
                let _ = this.update(cx, |this, cx| this.load(true, cx));
            }
        })
        .detach();
    }
    fn copy_path(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(self.path.clone()));
        self.copied_path.flash(
            (),
            Duration::from_millis(1500),
            |this| &mut this.copied_path,
            cx,
        );
    }
    fn reveal(&mut self, cx: &mut Context<Self>) {
        let reveal = file_actions::reveal(std::path::Path::new(&self.path), cx);
        cx.spawn(async move |this, cx| {
            if let Err(error) = reveal.await {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(error);
                    cx.notify();
                });
            }
        })
        .detach();
    }
    /// The pane showing the SVG changed size: render it again at the width it
    /// now shows, so a small icon is sharp and a huge drawing is not kept huge.
    fn svg_resized(&mut self, cx: &mut Context<Self>) {
        let wanted = Some(self.svg_wanted.get()).filter(|width| *width > 0);
        if wanted != self.svg_width {
            self.update_preview(cx);
        }
    }
    fn is_svg(&self) -> bool {
        crate::syntax::is_svg(&self.path)
    }
    fn update_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview && self.is_svg() {
            let bytes = self.input.read(cx).text().as_bytes().to_vec();
            let renderer = cx.svg_renderer();
            let width = Some(self.svg_wanted.get()).filter(|width| *width > 0);
            self.svg_width = width;
            let work = cx
                .background_executor()
                .spawn(async move { crate::image_memory::decode_svg(&bytes, &renderer, width) });
            self.svg_render = Some(cx.spawn(async move |this, cx| {
                let image = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.svg_failed = image.is_none();
                    if let Some(old) = std::mem::replace(&mut this.svg_preview, image) {
                        crate::image_memory::release([old], cx);
                    }
                    cx.notify();
                });
            }));
        }
        if self.preview && self.is_markdown() {
            let text = self.input.read(cx).text().clone();
            if self.markdown.is_none() || self.markdown_source != text {
                self.markdown_source = text.clone();
                let base = PathBuf::from(&self.path)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned());
                self.markdown =
                    Some(cx.new(|_| crate::markdown::Page::new(&text, base.as_deref())));
            }
        }
    }
    fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selection.dismiss();
        self.preview = !self.preview;
        let mode = if self.preview {
            crate::settings::FileViewMode::Preview
        } else {
            crate::settings::FileViewMode::Source
        };
        crate::settings::Preferences::set_view_mode(mode, cx);
        self.update_preview(cx);
        window.focus(&self.focus_handle(cx), cx);
        cx.notify();
    }
    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.document().is_none() {
            return;
        }
        self.preview = false;
        if !self.search_open {
            self.search_open = true;
            let input = self.input.read(cx);
            let selected = input.text()[input.selection_range()].to_owned();
            if !selected.is_empty() && !selected.contains('\n') {
                self.search.update(cx, |i, cx| i.set_text(selected, cx));
            } else if !self.search.read(cx).text().is_empty() {
                // Closing Find dropped the matches of the query still in it.
                self.find_matches(cx);
            }
        }
        window.focus(&self.search.focus_handle(cx), cx);
        cx.notify();
    }
    fn find_matches(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.searches += 1;
        }
        let source = self.input.read(cx).text().clone();
        let query = self.search.read(cx).text().clone();
        let replacement = self.replacement.read(cx).text().clone();
        let (case, word, regex) = (self.match_case, self.whole_word, self.regex);
        let previous = self
            .matches
            .get(self.match_index)
            .map(|m| m.from)
            .unwrap_or(0);
        self.matches.clear();
        self.search_task = Some(cx.spawn(async move |this, cx| {
            let text = source.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::file_editor::analysis::search(
                        &text,
                        &query,
                        &replacement,
                        case,
                        word,
                        regex,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if *this.input.read(cx).text() != source {
                    return;
                }
                (this.matches, this.search_problem) = search::outcome(result);
                this.match_index = this
                    .matches
                    .iter()
                    .position(|m| m.from >= previous)
                    .unwrap_or(0);
                let ranges = this.matches.iter().map(|m| m.from..m.to).collect();
                this.input
                    .update(cx, |i, cx| i.set_search_matches(ranges, cx));
                if let Some(m) = this.matches.get(this.match_index) {
                    this.input
                        .update(cx, |i, cx| i.select_range(m.from..m.to, cx));
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
    fn step_match(&mut self, backwards: bool, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        self.match_index = (self.match_index as isize + if backwards { -1 } else { 1 })
            .rem_euclid(self.matches.len() as isize) as usize;
        let m = &self.matches[self.match_index];
        self.input
            .update(cx, |i, cx| i.select_range(m.from..m.to, cx));
        cx.notify();
    }
    fn replace_matches(&mut self, all: bool, cx: &mut Context<Self>) {
        if self.input.read(cx).is_composing() || self.matches.is_empty() {
            return;
        }
        let mut text = self.input.read(cx).text().to_string();
        let cursor = if all {
            for m in self.matches.iter().rev() {
                text.replace_range(m.from..m.to, &m.insert);
            }
            0
        } else {
            let m = &self.matches[self.match_index];
            text.replace_range(m.from..m.to, &m.insert);
            m.from + m.insert.len()
        };
        self.input.update(cx, |i, cx| {
            i.replace_bytes(0..i.text().len(), &text, cursor, cx)
        });
    }
    fn step_change(&mut self, backwards: bool, cx: &mut Context<Self>) {
        let changes = &self.input.read(cx).editor_analysis().changes;
        if changes.is_empty() {
            return;
        }
        self.change_index = if backwards {
            self.change_index.saturating_sub(1)
        } else {
            (self.change_index + 1).min(changes.len() - 1)
        };
        let from = changes[self.change_index].from;
        self.input
            .update(cx, |i, cx| i.select_range(from..from, cx));
        cx.notify();
    }
    fn dismiss_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_open {
            self.search_open = false;
            self.search_task = None;
            self.matches.clear();
            self.search_problem = None;
            self.input
                .update(cx, |i, cx| i.set_search_matches(Vec::new(), cx));
            window.focus(&self.input.focus_handle(cx), cx);
            cx.notify();
        } else {
            cx.propagate();
        }
    }
}
impl FileEditor {
    #[cfg(test)]
    pub(crate) fn showing_diff(&self) -> bool {
        self.show_diff
    }
    pub(crate) fn set_show_diff(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.show_diff != show {
            self.show_diff = show;
            self.push_diff_state(cx);
            cx.notify();
        }
    }
    fn push_diff_state(&self, cx: &mut Context<Self>) {
        let (diff, can_stage) = (self.show_diff, !self.git_staged);
        self.input
            .update(cx, |input, _| input.set_editor_diff(diff, can_stage));
    }
}
/// Reports the raster width the SVG pane needs, a multiple of 256 device
/// pixels so a drag does not render at every width.
fn svg_pane_probe(wanted: Rc<Cell<u32>>, editor: gpui::WeakEntity<FileEditor>) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let width = (bounds.size.width.as_f32() - 32.).max(1.) * window.scale_factor();
            let width = ((width / 256.).ceil() as u32 * 256).clamp(256, 4096);
            if wanted.replace(width) != width {
                crate::frame::after_paint(&editor, window, |this, cx| this.svg_resized(cx));
            }
        },
    )
    .absolute()
    .size_full()
}
impl gpui::Render for FileEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = self.document().is_some();
        let controls = ready.then(|| {
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1p5()
                .when(!self.preview, |d| d.child(self.word_wrap_control(cx)))
                .when(self.is_markdown() || self.is_svg(), |d| {
                    d.child(self.view_mode_control(cx))
                })
                .into_any_element()
        });
        let selection_menu = self.code_selection_menu(window, cx);
        if ((!ready || self.preview) && self.input.focus_handle(cx).is_focused(window))
            || (!self.search_open
                && (self.search.focus_handle(cx).is_focused(window)
                    || self.replacement.focus_handle(cx).is_focused(window)))
        {
            window.focus(&self.focus, cx);
        }
        if ready && !self.preview && self.focus.is_focused(window) {
            window.focus(&self.input.focus_handle(cx), cx);
        }
        let svg_preview: Option<ImageSource> = if !self.preview {
            None
        } else if self.svg_failed {
            Some(ImageSource::Custom(Arc::new(|_, _| {
                Some(Err(ImageCacheError::Asset("Invalid SVG".into())))
            })))
        } else {
            self.svg_preview.clone().map(ImageSource::Render)
        };
        let body: AnyElement = match &self.body {
            Body::Media { preview: media, .. } => media.clone().into_any_element(),
            Body::Text(_) => match svg_preview {
                Some(image) => div()
                    .relative()
                    .size_full()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(svg_pane_probe(
                        self.svg_wanted.clone(),
                        cx.entity().downgrade(),
                    ))
                    .child(
                        img(image)
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .with_fallback(|| {
                                div()
                                    .text_size(px(12.))
                                    .text_color(content(0.5))
                                    .child("Couldn’t decode this image")
                                    .into_any_element()
                            }),
                    )
                    .into_any_element(),
                None if self.preview => self
                    .markdown
                    .clone()
                    .map(|m| m.into_any_element())
                    .unwrap_or_else(|| div().into_any_element()),
                None => self.input.clone().into_any_element(),
            },
            Body::Opening | Body::Unsupported(_) | Body::Failed(_) => {
                let message = match &self.body {
                    Body::Unsupported(message) | Body::Failed(message) => message.clone(),
                    _ => "Opening file…".into(),
                };
                let local = file_actions::is_local(&self.path);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .p_6()
                    .text_size(px(12.))
                    .text_color(content(0.5))
                    .child(message)
                    .when(!(self.loading && matches!(self.body, Body::Opening)), |d| {
                        d.when(local, |d| {
                            d.child(
                                file_actions::button("open-file-externally", "Open externally")
                                    .hover(|s| s.bg(content(0.1)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        file_actions::open_externally(&this.path, cx)
                                    })),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    file_actions::button(
                                        "retry-file",
                                        if self.loading { "Retrying…" } else { "Retry" },
                                    )
                                    .bg(content(0.1))
                                    .when(self.loading, |d| d.opacity(0.6))
                                    .on_click(cx.listener(|this, _, _, cx| this.load(true, cx))),
                                )
                                .when(local, |d| {
                                    d.child(
                                        file_actions::button("reveal-file", "Reveal")
                                            .bg(content(0.1))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.reveal(cx)),
                                            ),
                                    )
                                })
                                .child(
                                    file_actions::copy_path_button(
                                        "copy-file-path",
                                        self.copied_path.is_shown(&()),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| this.copy_path(cx))),
                                ),
                        )
                        .when(self.retry_failed.is_shown(&()), |d| {
                            d.child(
                                div()
                                    .debug_selector(|| "retry-file-feedback".into())
                                    .text_size(px(11.))
                                    .text_color(content(0.6))
                                    .child("Still unavailable"),
                            )
                        })
                    })
                    .into_any_element()
            }
        };
        div()
            .id("file-editor")
            .relative()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .key_context("FileEditor")
            .track_focus(&self.focus)
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.finish_code_selection(window, cx)),
            )
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.selection.dismiss();
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, w, cx| {
                if this.search_open
                    && event.keystroke.key == "enter"
                    && event.keystroke.modifiers.shift
                    && this.search.focus_handle(cx).is_focused(w)
                {
                    this.step_match(true, cx);
                    cx.stop_propagation();
                    return;
                }
                if let Some(media) = this.media() {
                    media.update(cx, |m, cx| m.zoom_key(event, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &Save, _, cx| this.save(cx)))
            .on_action(cx.listener(|this, _: &ToggleWordWrap, _, cx| this.toggle_word_wrap(cx)))
            .on_action(cx.listener(|this, _: &ReloadFile, w, cx| this.reload(w, cx)))
            .on_action(cx.listener(|this, _: &Find, w, cx| this.open_search(w, cx)))
            .on_action(cx.listener(|this, _: &Replace, w, cx| {
                this.open_search(w, cx);
                this.replace_open = true;
            }))
            .on_action(cx.listener(|this, _: &Format, _, cx| this.format_document(cx)))
            .on_action(cx.listener(|this, _: &MatchCase, _, cx| {
                if this.search_open {
                    this.match_case = !this.match_case;
                    this.find_matches(cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &WholeWord, _, cx| {
                if this.search_open {
                    this.whole_word = !this.whole_word;
                    this.find_matches(cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Regex, _, cx| {
                if this.search_open {
                    this.regex = !this.regex;
                    this.find_matches(cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &PreviousChange, _, cx| this.step_change(true, cx)))
            .on_action(cx.listener(|this, _: &NextChange, _, cx| this.step_change(false, cx)))
            .on_action(cx.listener(|this, _: &FindNext, _, cx| this.step_match(false, cx)))
            .on_action(cx.listener(|this, _: &FindPrevious, _, cx| this.step_match(true, cx)))
            .on_action(cx.listener(|this, _: &DismissSearch, w, cx| this.dismiss_search(w, cx)))
            .on_action(
                cx.listener(|this, anchor: &crate::markdown::OpenAnchor, _, cx| {
                    if let Some(page) = &this.markdown
                        && page.update(cx, |page, cx| page.scroll_to_anchor(&anchor.0, cx))
                    {
                        cx.stop_propagation();
                    }
                }),
            )
            .child(self.path_header(controls, cx))
            .when(self.show_diff && ready && !self.preview, |d| {
                d.child(self.diff_toolbar(cx))
            })
            .when(self.search_open, |d| d.child(self.search_panel(cx)))
            .when_some(
                self.notice.clone().or_else(|| {
                    self.disk_changed
                        .then(|| "File changed on disk. Reload to use the new version.".into())
                }),
                |d, error| {
                    d.child(
                        div()
                            .px_3()
                            .py_2()
                            .text_size(px(12.))
                            .text_color(rgb(crate::ui::WARNING))
                            .child(error),
                    )
                },
            )
            .child(div().flex_1().min_h_0().min_w_0().child(body))
            .when(ready && !self.preview, |d| d.child(self.status_footer(cx)))
            .child(self.selection_surface(cx))
            .children(selection_menu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        Bounds, EntityInputHandler, TestAppContext, VisualTestContext, WindowBounds, WindowOptions,
        point, size,
    };
    fn git_command(root: &Path, args: &[&str]) -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(root);
        command
    }
    fn run_git(root: &Path, args: &[&str]) {
        let result = git_command(root, args).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn file_editor_git_tests_isolate_git_config() {
        let command = git_command(Path::new("."), &["status"]);
        let envs: std::collections::HashMap<_, _> = command
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        assert_eq!(envs.get("GIT_CONFIG_GLOBAL"), Some(&"/dev/null"));
        assert_eq!(envs.get("GIT_CONFIG_NOSYSTEM"), Some(&"1"));
    }

    #[gpui::test]
    fn file_overview_tracks_unsaved_syntax_and_staged_or_unstaged_git_baselines(
        cx: &mut TestAppContext,
    ) {
        let root = crate::shell::scratch_dir::ScratchDir::new("file-overview");
        let git = |args: &[&str]| run_git(&root, args);
        git(&["init"]);
        let path = root.join("sample.js");
        let base = "const value = 1;\n";
        std::fs::write(&path, base).unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "base"]);
        let changed = "const value = ;\n";
        std::fs::write(&path, changed).unwrap();
        let project = cx.new(|cx| ProjectGit::new(root.to_string_lossy().into_owned(), cx));
        let window = cx.update(|cx| {
            let project = project.clone();
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| FileEditor::new(path.to_string_lossy().into_owned(), project, cx))
            })
            .unwrap()
        });
        // Nothing watches the checkout here: the shared model is told to read
        // after each change made outside the editor.
        let reread = |cx: &mut TestAppContext| {
            project.update(cx, |project, cx| project.reload(cx));
            cx.run_until_parked();
        };
        reread(cx);
        window
            .update(cx, |view, _, cx| view.set_visible(true, cx))
            .unwrap();
        let finish_analysis = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.executor().advance_clock(ANALYSIS_DEBOUNCE);
            cx.run_until_parked();
        };
        finish_analysis(cx);
        window
            .update(cx, |view, w, cx| {
                assert_eq!(view.git_original.as_deref(), Some(base));
                let input = view.input.read(cx);
                assert_eq!(input.editor_analysis().changes.len(), 1);
                assert!(!input.editor_analysis().diagnostics.is_empty());
                view.input.update(cx, |input, cx| {
                    input.select_range(0..input.text().len(), cx);
                    input.replace_text_in_range(None, base, w, cx);
                });
            })
            .unwrap();
        finish_analysis(cx);
        window
            .update(cx, |view, _, cx| {
                assert!(view.dirty);
                assert!(view.input.read(cx).editor_analysis().changes.is_empty());
                assert!(view.input.read(cx).editor_analysis().diagnostics.is_empty());
            })
            .unwrap();
        git(&["add", "."]);
        reread(cx);
        window
            .update(cx, |view, _, cx| view.refresh_git(cx))
            .unwrap();
        finish_analysis(cx);
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.git_original.as_deref(),
                    Some(base),
                    "staged-only changes compare to HEAD"
                )
            })
            .unwrap();
        std::fs::write(&path, "const value = 2;\n").unwrap();
        reread(cx);
        window
            .update(cx, |view, _, cx| view.refresh_git(cx))
            .unwrap();
        finish_analysis(cx);
        window
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.git_original.as_deref(),
                    Some(changed),
                    "mixed staged/unstaged changes compare to the index"
                );
                assert_eq!(view.input.read(cx).editor_analysis().changes.len(), 1);
            })
            .unwrap();
    }
    fn temp_repo(name: &str) -> crate::shell::scratch_dir::ScratchDir {
        let root = crate::shell::scratch_dir::ScratchDir::new(name);
        let git = |args: &[&str]| run_git(&root, args);
        git(&["init"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "base"]);
        std::fs::write(root.join("a.txt"), "two\n").unwrap();
        root
    }

    #[gpui::test]
    fn the_baseline_reads_what_is_staged_from_the_shared_index(cx: &mut TestAppContext) {
        let root = temp_repo("editor-index");
        let project = cx.new(|cx| ProjectGit::new(root.to_string_lossy().into_owned(), cx));
        cx.run_until_parked();
        // The checkout says the file is unstaged. The model is the only
        // authority the editor asks, so what it says is what is shown.
        project.update(cx, |project, _| {
            let mut index = (**project.index.as_ref().unwrap()).clone();
            index.files[0].staged = true;
            index.files[0].unstaged = false;
            project.index = Some(std::sync::Arc::new(index));
        });
        let view = cx.new(|cx| {
            FileEditor::new(
                root.join("a.txt").to_string_lossy().into_owned(),
                project,
                cx,
            )
        });
        view.update(cx, |view, cx| view.set_visible(true, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.git_staged, "staged-only comes from the model's index");
        });
    }

    #[gpui::test]
    fn staging_a_change_while_the_model_shows_another_checkout_rereads_the_baseline(
        cx: &mut TestAppContext,
    ) {
        let root = temp_repo("editor-stage-elsewhere");
        let project = cx.new(|cx| ProjectGit::new(root.to_string_lossy().into_owned(), cx));
        cx.run_until_parked();
        let window = cx.update(|cx| {
            let project = project.clone();
            let path = root.join("a.txt").to_string_lossy().into_owned();
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| FileEditor::new(path, project, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |view, _, cx| view.set_visible(true, cx))
            .unwrap();
        let settle = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.executor().advance_clock(ANALYSIS_DEBOUNCE);
            cx.run_until_parked();
        };
        settle(cx);
        // The active session moved to a folder with no checkout.
        project.update(cx, |project, cx| project.set_project("~".into(), cx));
        settle(cx);
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.git_original.as_deref(), Some("one\n"));
                assert!(!view.git_staged);
                view.apply_change(true, cx);
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.git_staged,
                    "the baseline is reread although the model reads another checkout"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn baseline_reads_do_not_pile_up(cx: &mut TestAppContext) {
        let root = temp_repo("editor-pileup");
        let project = cx.new(|cx| ProjectGit::new(root.to_string_lossy().into_owned(), cx));
        cx.run_until_parked();
        let view = cx.new(|cx| {
            FileEditor::new(
                root.join("a.txt").to_string_lossy().into_owned(),
                project,
                cx,
            )
        });
        view.update(cx, |view, cx| view.set_visible(true, cx));
        cx.run_until_parked();
        let before = view.read_with(cx, |view, _| view.git_reads);
        view.update(cx, |view, cx| {
            for _ in 0..5 {
                view.refresh_git(cx);
            }
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.git_reads - before,
                2,
                "one read under way and one more for everything asked meanwhile"
            );
            assert!(view.git_task.is_none() && !view.git_reread);
        });
    }

    #[gpui::test]
    fn the_editor_follows_the_shared_checkout_while_it_holds_the_file(cx: &mut TestAppContext) {
        let git = cx.new(|cx| ProjectGit::new("/work/app".into(), cx));
        let view =
            cx.new(|cx| FileEditor::new_deferred("/work/app/sub/a.rs".into(), git.clone(), cx));
        let root = |cx: &mut TestAppContext| view.read_with(cx, |view, cx| view.checkout_root(cx));
        assert_eq!(root(cx), Some(PathBuf::from("/work/app")));
        git.update(cx, |git, cx| git.set_project("/work/app/sub".into(), cx));
        assert_eq!(
            root(cx),
            Some(PathBuf::from("/work/app/sub")),
            "the references follow the root the breadcrumb shows"
        );
        git.update(cx, |git, cx| git.set_project("/elsewhere".into(), cx));
        assert_eq!(
            root(cx),
            Some(PathBuf::from("/work/app")),
            "a model that moved away leaves the file in the checkout it opened in"
        );
    }
    #[test]
    fn file_links_resolve_relative_paths_and_line_locations() {
        assert_eq!(
            file_location("src/../main.rs:12:4", "/project"),
            ("/project/main.rs".into(), Some((12, 4)))
        );
        assert_eq!(
            file_location("file:///project/my%20file.rs#L3", "/elsewhere"),
            ("/project/my file.rs".into(), Some((3, 1)))
        );
        assert_eq!(
            file_location("./README.md", "/project"),
            ("/project/README.md".into(), None)
        );
        assert_eq!(
            file_location("/tmp/a.rs:0", "/project"),
            ("/tmp/a.rs".into(), Some((1, 1)))
        );
        assert_eq!(
            file_location("/tmp/a%20b.txt", "/project"),
            ("/tmp/a%20b.txt".into(), None),
            "only file URLs are percent-decoded"
        );
    }

    #[gpui::test]
    fn remembered_preview_mode_keeps_focus_and_find_switches_to_source(cx: &mut TestAppContext) {
        for (extension, source_mode) in [("md", false), ("svg", false), ("md", true), ("svg", true)]
        {
            let scratch = crate::shell::scratch_dir::ScratchDir::new("preview-focus");
            let path = scratch.join(format!("preview.{extension}"));
            std::fs::write(
                &path,
                if extension == "md" {
                    "# Preview\n"
                } else {
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"/>"
                },
            )
            .unwrap();
            let file = path.to_string_lossy().into_owned();
            let window = cx.update(|cx| {
                let prefs =
                    crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
                        file_view_mode: if source_mode { "source" } else { "preview" }.into(),
                        ..Default::default()
                    });
                cx.set_global(prefs);
                input::bind(cx);
                bind(cx);
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            point(px(0.), px(0.)),
                            size(px(600.), px(400.)),
                        ))),
                        ..Default::default()
                    },
                    |w, cx| {
                        let git = cx.new(|cx| ProjectGit::new("/tmp".into(), cx));
                        let view = cx.new(|cx| FileEditor::new(file, git, cx));
                        w.focus(&view.focus_handle(cx), cx);
                        view
                    },
                )
                .unwrap()
            });
            let cx = &mut VisualTestContext::from_window(window.into(), cx);
            cx.run_until_parked();
            window
                .update(cx, |e, w, cx| {
                    assert_eq!(e.preview, !source_mode);
                    assert!(e.focus.contains_focused(w, cx));
                    assert_eq!(e.input.focus_handle(cx).is_focused(w), source_mode);
                })
                .unwrap();
            let m = if cfg!(target_os = "macos") {
                "cmd"
            } else {
                "ctrl"
            };
            cx.simulate_keystrokes(&format!("{m}-f"));
            cx.run_until_parked();
            window
                .update(cx, |e, w, cx| {
                    assert!(e.search_open);
                    assert!(!e.preview);
                    assert!(e.search.focus_handle(cx).is_focused(w));
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn editor_load_find_save_and_external_edits_preserve_the_draft(cx: &mut TestAppContext) {
        let scratch = crate::shell::scratch_dir::ScratchDir::new("editor");
        let path = scratch.join("editor.rs");
        std::fs::write(&path, "fn hello() {}\r\n// hello 🙂\r\n").unwrap();
        let file = path.to_string_lossy().into_owned();
        let window = cx.update(|cx| {
            input::bind(cx);
            bind(cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(600.), px(400.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| {
                    let git = cx.new(|cx| {
                        ProjectGit::new(std::env::temp_dir().to_string_lossy().into_owned(), cx)
                    });
                    cx.new(|cx| FileEditor::new(file, git, cx))
                },
            )
            .unwrap()
        });
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        window
            .update(cx, |e, w, cx| {
                assert!(e.document().is_some());
                assert!(!e.dirty);
                assert_eq!(
                    e.input.read(cx).text().as_ref(),
                    "fn hello() {}\n// hello 🙂\n"
                );
                e.open_search(w, cx);
                e.search.update(cx, |i, cx| i.set_text("hello".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, w, cx| {
                assert_eq!(e.matches.len(), 2);
                e.step_match(false, cx);
                assert_eq!(e.match_index, 1);
                e.dismiss_search(w, cx);
                e.input
                    .update(cx, |i, cx| i.replace_text_in_range(None, "world", w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, _, cx| {
                assert!(e.dirty);
                e.save(cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fn hello() {}\r\n// world 🙂\r\n"
        );
        window
            .update(cx, |e, w, cx| {
                assert!(!e.dirty);
                e.input
                    .update(cx, |i, cx| i.replace_text_in_range(None, " draft", w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        std::fs::write(&path, "external\n").unwrap();
        window.update(cx, |e, _, cx| e.load(false, cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, _, cx| {
                assert!(e.disk_changed);
                assert!(e.dirty);
                assert!(e.input.read(cx).text().contains("draft"));
                e.save(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, _, _| {
                assert!(e.dirty);
                assert!(e.notice.as_ref().unwrap().contains("changed on disk"));
            })
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external\n");
        std::fs::write(&path, include_bytes!("../assets/monocode.png")).unwrap();
        window.update(cx, |e, _, cx| e.load(true, cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, _, cx| {
                assert!(e.media().is_some_and(|m| m.read(cx).is_image()));
                assert!(!e.dirty);
                assert!(e.document().is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_external_change_reloads_once_edits_are_undone(cx: &mut TestAppContext) {
        let scratch = crate::shell::scratch_dir::ScratchDir::new("editor-undo-reload");
        let path = scratch.join("note.txt");
        std::fs::write(&path, "original\n").unwrap();
        let file = path.to_string_lossy().into_owned();
        let window = cx.update(|cx| {
            input::bind(cx);
            bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                let git = cx.new(|cx| ProjectGit::new(scratch.to_string_lossy().into_owned(), cx));
                cx.new(|cx| FileEditor::new(file, git, cx))
            })
            .unwrap()
        });
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        window
            .update(cx, |e, w, cx| {
                assert_eq!(e.input.read(cx).text().as_ref(), "original\n");
                e.input.update(cx, |i, cx| {
                    i.replace_text_in_range(None, "draft ", w, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, _, _| {
                assert!(e.dirty);
            })
            .unwrap();
        std::fs::write(&path, "from agent\n").unwrap();
        window.update(cx, |e, _, cx| e.load(false, cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, w, cx| {
                assert!(e.disk_changed);
                assert!(e.dirty);
                assert_eq!(e.input.read(cx).text().as_ref(), "draft original\n");
                // Undo the unsaved draft so the buffer matches the last loaded text again.
                e.input.update(cx, |i, cx| {
                    i.select_range(0..i.text().len(), cx);
                    i.replace_text_in_range(None, "original\n", w, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, _, cx| {
                assert!(!e.dirty);
                e.load(false, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |e, _, cx| {
                assert_eq!(e.input.read(cx).text().as_ref(), "from agent\n");
                assert!(!e.disk_changed);
                assert!(!e.dirty);
            })
            .unwrap();
    }
}
