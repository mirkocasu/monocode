//! The right-click menu of a link or file chip, for every host of rendered
//! Markdown. The transcript keeps its own menu entity beside its selection;
//! everywhere else the shell's `LinkMenus` answers the action.
use crate::markdown::{self, LinkMenu};
use crate::popover::{Anchor, Menu, MenuAction, MenuEvent, MenuItem, menu_popover};
use gpui::{
    AnyElement, App, ClipboardItem, Context, DispatchPhase, Element, ElementId, Entity,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Point, Position, Render, Role, Style, Subscription, Task, Window, div,
    prelude::*, px, rgb,
};
use monocode_core::files;
use monocode_core::tool::ToolState;
use monocode_core::transcript::{Role as RowRole, Row, message_text, tool_call};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// A Mono chat's allowed file-link boundary (`#1141`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MonoLinkScope {
    pub(crate) projects: Vec<PathBuf>,
    pub(crate) allowed_roots: Vec<PathBuf>,
}

/// Concrete absolute file paths the session's non-failed tool calls touched
/// (`#986`). Relative shell arguments like `"NOTES.md"` are skipped.
pub(crate) fn session_touched_paths(rows: &[Row]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let expanded = monocode_core::util::env::expand_home(Path::new(trimmed));
        if !expanded.is_absolute() {
            return;
        }
        let key = files::path_key(&expanded.to_string_lossy());
        if seen.insert(key) {
            paths.push(expanded);
        }
    };
    for at in 0..rows.len() {
        if !rows[at].first || rows[at].role != RowRole::Tool {
            continue;
        }
        let Some(call) = tool_call(rows, at) else {
            continue;
        };
        if matches!(call.state, ToolState::Failed | ToolState::Cancelled) {
            continue;
        }
        if let Some(path) = call.presentation().file_path {
            push(&path);
        }
        if let Ok(input) = serde_json::from_str::<serde_json::Value>(&call.input) {
            for key in ["file_path", "path", "target_file", "notebook_path"] {
                if let Some(value) = input.get(key).and_then(serde_json::Value::as_str) {
                    push(value);
                }
            }
            if let Some(list) = input.get("paths").and_then(serde_json::Value::as_array) {
                for item in list.iter().filter_map(serde_json::Value::as_str) {
                    push(item);
                }
            }
        }
        if let Some(display) = &call.display {
            if let Some(value) = display
                .get("preview")
                .and_then(|preview| preview.get("path"))
                .and_then(serde_json::Value::as_str)
            {
                push(value);
            }
            if let Some(list) = display.get("paths").and_then(serde_json::Value::as_array) {
                for item in list.iter().filter_map(serde_json::Value::as_str) {
                    push(item);
                }
            }
        }
    }
    paths
}

fn decode_file_link(raw: &str) -> (String, Option<(usize, usize)>) {
    let trimmed = raw.trim();
    let (file, location) =
        crate::file_editor::split_location(trimmed.strip_prefix("file://").unwrap_or(trimmed));
    if !trimmed.starts_with("file://") {
        return (file.to_owned(), location);
    }
    let bytes = file.as_bytes();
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
    (String::from_utf8_lossy(&decoded).into_owned(), location)
}

fn clean_absolute(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    clean
}

pub(crate) type ResolvedMonoLink = (PathBuf, PathBuf, Option<(usize, usize)>);

/// Resolves a file link clicked in a Mono chat strictly within `allowed_roots`
/// (`#1141`), coordinating bare-filename touched-file resolution (`#986`).
/// Returns `(matched_root, resolved_path, location)` or a user-facing refusal.
/// Blocking; call off the UI thread.
pub(crate) fn resolve_mono_link(
    raw: &str,
    projects: &[PathBuf],
    allowed_roots: &[PathBuf],
    rows: &[Row],
) -> Result<ResolvedMonoLink, String> {
    if allowed_roots.is_empty() {
        return Err("This link is outside this Mono’s assigned projects.".into());
    }
    let (decoded, location) = decode_file_link(raw);
    if decoded.trim().is_empty() {
        return Err("File link target is empty.".into());
    }
    let expanded = monocode_core::util::env::expand_home(Path::new(&decoded));
    if expanded.is_absolute() || decoded.starts_with('~') {
        let Some(matched_root) = files::path_within_roots(&expanded, allowed_roots) else {
            return Err("Blocked file link outside this Mono’s assigned projects.".into());
        };
        return Ok((matched_root, clean_absolute(&expanded), location));
    }
    // Reject any relative traversal (`..`) up front; `resolve_path` must never
    // strip `..` into a root-relative path.
    if Path::new(&decoded)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("Blocked file link outside this Mono’s assigned projects.".into());
    }
    let allowed_touched: Vec<PathBuf> = session_touched_paths(rows)
        .into_iter()
        .filter(|path| files::path_within_roots(path, allowed_roots).is_some())
        .collect();
    if let Some(found) = files::resolve_touched_file(&decoded, None, &allowed_touched)
        && let Some(matched_root) = files::path_within_roots(&found, allowed_roots)
    {
        return Ok((matched_root, clean_absolute(&found), location));
    }
    let rel = Path::new(&decoded);
    let direct: Vec<(PathBuf, PathBuf)> = allowed_roots
        .iter()
        .filter_map(|root| {
            let candidate = root.join(rel);
            (candidate.is_file() && files::path_within_roots(&candidate, allowed_roots).is_some())
                .then(|| (root.clone(), clean_absolute(&candidate)))
        })
        .collect();
    if direct.len() == 1 {
        let (root, candidate) = direct.into_iter().next().unwrap();
        return Ok((root, candidate, location));
    }
    let hints: Vec<PathBuf> = path_hints(rows)
        .into_iter()
        .filter(|hint| files::path_within_roots(hint, allowed_roots).is_some())
        .collect();
    let bases: Vec<PathBuf> = if projects.is_empty() {
        allowed_roots.to_vec()
    } else {
        projects.to_vec()
    };
    if let Some(found) = files::locate_link_within(rel, &bases, &hints, allowed_roots)
        && let Some(matched_root) = files::path_within_roots(&found, allowed_roots)
    {
        return Ok((matched_root, clean_absolute(&found), location));
    }
    Err("Could not find this file inside this Mono’s assigned projects.".into())
}

/// Rows a missing file link is looked up from: the newest few thousand.
pub(crate) const HINT_ROWS: usize = 4_000;
/// Mentioned paths kept per lookup, newest first.
const MAX_HINTS: usize = 256;

/// Absolute paths `rows` mention, newest first: tool arguments, such as a
/// command's `cd` or a read file, and the agent's and user's own words.
pub(crate) fn path_hints(rows: &[Row]) -> Vec<PathBuf> {
    let mut hints = Vec::new();
    for at in (0..rows.len()).rev() {
        if !rows[at].first {
            continue;
        }
        let text = match rows[at].role {
            // The arguments, not the output: a listing names many unrelated folders.
            RowRole::Tool => match tool_call(rows, at) {
                Some(tool) => tool.input.into(),
                None => continue,
            },
            RowRole::Assistant | RowRole::User => message_text(rows, at),
            _ => continue,
        };
        hints.extend(files::mentioned_paths(&text).into_iter().rev());
        if hints.len() >= MAX_HINTS {
            hints.truncate(MAX_HINTS);
            break;
        }
    }
    hints
}

/// `path`, or the file it most likely means when it doesn't exist as written:
/// agents cite files relative to the folder they `cd`'d into, or by name.
/// Blocking; call it off the UI thread.
pub(crate) fn existing_or_located(path: &str, bases: &[PathBuf], rows: &[Row]) -> String {
    if !needs_locating(path) {
        return path.into();
    }
    files::locate_link(Path::new(path), bases, &path_hints(rows))
        .map_or_else(|| path.into(), |found| found.to_string_lossy().into_owned())
}
pub(crate) fn needs_locating(path: &str) -> bool {
    let written = Path::new(path);
    !files::remote::is_remote(written) && !written.exists()
}

pub(crate) enum Target {
    File {
        path: String,
        location: Option<(usize, usize)>,
        base: Option<String>,
    },
    MonoFile {
        raw: String,
        scope: MonoLinkScope,
    },
    Web(String),
}
impl Target {
    pub(crate) fn resolve(url: &str, base: Option<&str>) -> Option<Self> {
        match markdown::link_kind(url) {
            markdown::LinkKind::Web => return Some(Self::Web(url.into())),
            markdown::LinkKind::Inert => return None,
            markdown::LinkKind::File => {}
        }
        let (path, location) = crate::file_editor::file_location(url, base.unwrap_or(""));
        if !Path::new(&path).is_absolute() {
            return None;
        }
        Some(Self::File {
            path,
            location,
            base: base.map(str::to_owned),
        })
    }
    pub(crate) fn resolve_mono(url: &str, scope: MonoLinkScope) -> Option<Self> {
        match markdown::link_kind(url) {
            markdown::LinkKind::Web => Some(Self::Web(url.into())),
            markdown::LinkKind::Inert => None,
            markdown::LinkKind::File => Some(Self::MonoFile {
                raw: url.into(),
                scope,
            }),
        }
    }
    fn label(&self) -> &'static str {
        match self {
            Self::File { .. } | Self::MonoFile { .. } => "File link actions",
            Self::Web(_) => "Link actions",
        }
    }
    fn items(&self) -> Vec<MenuItem> {
        match self {
            Self::Web(_) => vec![
                MenuAction::new("open-web", "Open Link").into(),
                MenuAction::new("copy-link", "Copy Link Address").into(),
            ],
            Self::File { base, .. } => {
                let reveal = crate::commands::REVEAL_LABEL;
                let mut items = vec![
                    MenuAction::new("open-monocode", "Open in MonoCode").into(),
                    MenuAction::new("open-default", "Open in Default App").into(),
                    MenuAction::new("reveal", reveal).into(),
                    MenuItem::Separator,
                    MenuAction::new("copy-path", "Copy Path").into(),
                ];
                if base.is_some() {
                    items.push(MenuAction::new("copy-relative-path", "Copy Relative Path").into());
                }
                items
            }
            Self::MonoFile { .. } => {
                let reveal = crate::commands::REVEAL_LABEL;
                vec![
                    MenuAction::new("open-monocode", "Open in MonoCode").into(),
                    MenuAction::new("open-default", "Open in Default App").into(),
                    MenuAction::new("reveal", reveal).into(),
                    MenuItem::Separator,
                    MenuAction::new("copy-path", "Copy Path").into(),
                ]
            }
        }
    }
}

/// A menu on screen, and the subscription that hears its pick.
pub(crate) struct OpenMenu {
    position: Point<Pixels>,
    menu: Entity<Menu>,
    _events: Subscription,
}
impl OpenMenu {
    pub(crate) fn new<V: 'static>(
        target: Target,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<V>,
        on_event: impl Fn(&mut V, &Target, &MenuEvent, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        let menu = cx.new(|cx| Menu::new(target.label(), target.items(), window, cx));
        let events = cx.subscribe_in(
            &menu,
            window,
            move |this, _, event: &MenuEvent, window, cx| {
                on_event(this, &target, event, window, cx)
            },
        );
        Self {
            position,
            menu,
            _events: events,
        }
    }
    pub(crate) fn popover(&self, cx: &App) -> AnyElement {
        menu_popover(&self.menu, Anchor::Point(self.position), cx)
            .allow_outside_press()
            .into_any_element()
    }
}

/// Runs a picked menu item. Opening or revealing a file looks for it off the
/// UI thread, so that comes back as a task whose failure the host reports.
pub(crate) fn run_action(
    action: &str,
    target: &Target,
    hint_rows: Vec<Row>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Task<Result<(), String>>> {
    match (action, target) {
        ("open-web", Target::Web(url)) => cx.open_url(url),
        ("copy-link", Target::Web(url)) => {
            cx.write_to_clipboard(ClipboardItem::new_string(url.clone()))
        }
        ("open-monocode", Target::File { path, location, .. }) => {
            let target = markdown::location_target(path, *location);
            window.dispatch_action(Box::new(crate::file_editor::OpenPath(target)), cx);
        }
        ("open-monocode", Target::MonoFile { raw, .. }) => {
            window.dispatch_action(Box::new(crate::file_editor::OpenPath(raw.clone())), cx);
        }
        ("copy-path", Target::File { path, .. }) => {
            cx.write_to_clipboard(ClipboardItem::new_string(path.clone()))
        }
        ("copy-path", Target::MonoFile { raw, .. }) => {
            let (decoded, _) = decode_file_link(raw);
            cx.write_to_clipboard(ClipboardItem::new_string(decoded))
        }
        ("copy-relative-path", Target::File { path, base, .. }) => cx.write_to_clipboard(
            ClipboardItem::new_string(files::display_path(path, base.as_deref())),
        ),
        ("open-default" | "reveal", Target::MonoFile { raw, scope }) => {
            let raw = raw.clone();
            let scope = scope.clone();
            let external = action == "open-default";
            return Some(cx.background_executor().spawn(async move {
                let (_, resolved, _) =
                    resolve_mono_link(&raw, &scope.projects, &scope.allowed_roots, &hint_rows)?;
                let done = if external {
                    files::open_path_with_default_app(&resolved)
                } else {
                    files::reveal_path(&resolved)
                };
                done.map_err(|error| {
                    let action = if external {
                        "open the file in its default app"
                    } else {
                        "complete the file action"
                    };
                    format!("Could not {action}: {error}")
                })
            }));
        }
        ("open-default" | "reveal", Target::File { path, base, .. }) => {
            let path = path.clone();
            let bases: Vec<PathBuf> = base.iter().map(PathBuf::from).collect();
            let external = action == "open-default";
            return Some(cx.background_executor().spawn(async move {
                let path = existing_or_located(&path, &bases, &hint_rows);
                let done = if external {
                    files::open_path_with_default_app(Path::new(&path))
                } else {
                    files::reveal_path(Path::new(&path))
                };
                done.map_err(|error| {
                    let action = if external {
                        "open the file in its default app"
                    } else {
                        "complete the file action"
                    };
                    format!("Could not {action}: {error}")
                })
            }));
        }
        _ => {}
    }
    None
}

/// The dismissible notice a failed file action leaves.
pub(crate) fn error_toast(
    id: &'static str,
    message: String,
    dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .role(Role::Alert)
        .absolute()
        .bottom(px(16.))
        .right(px(16.))
        .max_w(px(384.))
        .flex()
        .items_start()
        .gap_3()
        .px_3()
        .py_2()
        .rounded(px(12.))
        .border_1()
        .border_color(rgb(crate::ui::DANGER))
        .bg(rgb(0x252525))
        .text_size(px(12.))
        .text_color(rgb(crate::ui::DANGER_TEXT))
        .child(message)
        .child(
            div()
                .id("dismiss-link-error")
                .role(Role::Button)
                .aria_label("Dismiss file action error")
                .flex_shrink_0()
                .cursor_pointer()
                .child("Dismiss")
                .on_click(move |_, window, cx| dismiss(window, cx)),
        )
        .into_any_element()
}

struct LinkMenuListener(Entity<LinkMenus>);
impl IntoElement for LinkMenuListener {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for LinkMenuListener {
    type RequestLayoutState = ();
    type PrepaintState = ();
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
        let style = Style {
            position: Position::Absolute,
            ..Default::default()
        };
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) {
        let menus = self.0.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble
                && event.button == MouseButton::Right
                && let Some(request) = markdown::take_link_menu(window, cx)
            {
                menus.update(cx, |this, cx| this.show(&request, window, cx));
                cx.stop_propagation();
            }
        });
    }
}

/// The menu for links in hosts that have none of their own: documents,
/// notes, skills, habit reports and release notes. Their links are already
/// resolved against their folder.
#[derive(Default)]
pub(crate) struct LinkMenus {
    open: Option<OpenMenu>,
    error: Option<String>,
}
impl LinkMenus {
    /// Answers `LinkMenu` for everything under `element`; a host with a
    /// handler of its own below it stops the right-click first.
    pub(crate) fn attach<E: ParentElement>(element: E, menus: &Entity<Self>) -> E {
        element.child(LinkMenuListener(menus.clone()))
    }

    fn show(&mut self, request: &LinkMenu, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = Target::resolve(&request.url, request.base.as_deref()) else {
            return;
        };
        self.error = None;
        self.open = Some(OpenMenu::new(
            target,
            request.position,
            window,
            cx,
            |this, target, event, window, cx| {
                this.open = None;
                if let MenuEvent::Picked(id, _) = event {
                    this.run(id, target, window, cx);
                }
                cx.notify();
            },
        ));
        cx.notify();
    }

    fn run(&mut self, action: &str, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        let Some(work) = run_action(action, target, Vec::new(), window, cx) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Err(error) = work.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(error);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }
}
impl Render for LinkMenus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let menus = cx.weak_entity();
        div()
            .absolute()
            .inset_0()
            .when_some(self.open.as_ref(), |d, open| d.child(open.popover(cx)))
            .when_some(self.error.clone(), |d, error| {
                d.child(error_toast("link-menu-error", error, move |_, cx| {
                    let _ = menus.update(cx, |this, cx| {
                        this.error = None;
                        cx.notify();
                    });
                }))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    #[test]
    fn the_link_menu_and_a_click_agree_on_which_links_open() {
        assert!(matches!(
            Target::resolve("HTTPS://example.com", None),
            Some(Target::Web(_))
        ));
        assert!(Target::resolve("?page=2", Some("/p")).is_none());
        assert!(matches!(
            Target::resolve("src/a.rs:4", Some("/p")),
            Some(Target::File {
                location: Some((4, 1)),
                ..
            })
        ));
    }

    struct Host {
        menus: Entity<LinkMenus>,
        rows: Vec<markdown::MarkdownRow>,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            LinkMenus::attach(div().size_full(), &self.menus)
                .id("host")
                .child(
                    markdown::document_column(&self.rows, "link-host")
                        .debug_selector(|| "link-host-document".into()),
                )
                .child(self.menus.clone())
        }
    }

    fn host(text: &str, cx: &mut TestAppContext) -> (VisualTestContext, Entity<LinkMenus>) {
        let rows = markdown::document_rows(text, None, false);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Host {
                    menus: cx.new(|_| LinkMenus::default()),
                    rows,
                })
            })
            .unwrap()
        });
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        let menus = window
            .read_with(&visual, |host, _| host.menus.clone())
            .unwrap();
        visual.refresh().unwrap();
        (visual, menus)
    }

    #[gpui::test]
    fn right_clicking_a_link_in_any_markdown_host_opens_the_shared_menu(cx: &mut TestAppContext) {
        let (mut visual, menus) = host("[the docs](https://example.com/docs)", cx);
        let document = visual.debug_bounds("link-host-document").unwrap();
        visual.simulate_mouse_down(
            document.origin + gpui::point(px(6.), px(28.)),
            gpui::MouseButton::Right,
            Default::default(),
        );
        visual.run_until_parked();
        assert!(menus.read_with(&visual, |menus, _| menus.is_open()));
    }

    #[gpui::test]
    fn an_inert_link_opens_no_menu(cx: &mut TestAppContext) {
        let (mut visual, menus) = host("[top](#heading)", cx);
        let document = visual.debug_bounds("link-host-document").unwrap();
        visual.simulate_mouse_down(
            document.origin + gpui::point(px(6.), px(28.)),
            gpui::MouseButton::Right,
            Default::default(),
        );
        visual.run_until_parked();
        assert!(!menus.read_with(&visual, |menus, _| menus.is_open()));
    }

    #[gpui::test]
    fn right_clicking_a_page_link_while_a_transcript_has_focus_opens_the_shared_menu_with_relative_copy(
        cx: &mut TestAppContext,
    ) {
        struct Split {
            menus: Entity<LinkMenus>,
            transcript: Entity<crate::transcript::TranscriptView>,
            page: Entity<markdown::Page>,
        }
        impl Render for Split {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                LinkMenus::attach(div().size_full().flex(), &self.menus)
                    .child(
                        div()
                            .w(px(300.))
                            .h_full()
                            .debug_selector(|| "split-transcript".into())
                            .child(self.transcript.clone()),
                    )
                    .child(
                        div()
                            .w(px(400.))
                            .h_full()
                            .debug_selector(|| "split-page".into())
                            .child(self.page.clone()),
                    )
                    .child(self.menus.clone())
            }
        }
        let window = cx.update(|cx| {
            cx.open_window(
                gpui::WindowOptions {
                    window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                        gpui::point(px(0.), px(0.)),
                        gpui::size(px(700.), px(400.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|cx| Split {
                        menus: cx.new(|_| LinkMenus::default()),
                        transcript: cx.new(|_| crate::transcript::TranscriptView::new()),
                        page: cx
                            .new(|_| markdown::Page::new("[src/a.rs](src/a.rs)", Some("/project"))),
                    })
                },
            )
            .unwrap()
        });
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        visual.refresh().unwrap();
        let transcript = visual.debug_bounds("split-transcript").unwrap();
        visual.simulate_mouse_down(transcript.center(), MouseButton::Right, Default::default());
        visual.run_until_parked();
        visual.update(|window, cx| assert!(window.focused(cx).is_some()));

        let page = visual.debug_bounds("split-page").unwrap();
        visual.simulate_mouse_down(
            page.origin + gpui::point(px(44.), px(44.)),
            MouseButton::Right,
            Default::default(),
        );
        visual.run_until_parked();
        let (menu_open, transcript_open) = window
            .read_with(&visual, |split, cx| {
                (
                    split.menus.read(cx).is_open(),
                    split.transcript.read(cx).has_open_link_menu(),
                )
            })
            .unwrap();
        assert!(menu_open);
        assert!(!transcript_open);
        assert!(
            visual
                .debug_bounds("menu-action-copy-relative-path")
                .is_some()
        );
    }

    #[test]
    fn session_touched_paths_collects_concrete_tool_paths_and_skips_failed_or_relative() {
        let tool_row = |input: serde_json::Value, state: ToolState| {
            let mut call = monocode_core::tool::ToolCall::new("t", "Read");
            call.input = input.to_string();
            call.state = state;
            Row {
                role: RowRole::Tool,
                text: serde_json::to_string(&call).unwrap(),
                first: true,
                sent_at: None,
                action: None,
            }
        };
        let rows = vec![
            tool_row(
                serde_json::json!({"file_path": "/repo/docs/NOTES.md"}),
                ToolState::Completed,
            ),
            tool_row(
                serde_json::json!({"file_path": "NOTES.md"}),
                ToolState::Completed,
            ),
            tool_row(
                serde_json::json!({"file_path": "/repo/gone.rs"}),
                ToolState::Failed,
            ),
            tool_row(
                serde_json::json!({"paths": ["/repo/a.rs", "/repo/docs/NOTES.md"]}),
                ToolState::Completed,
            ),
        ];
        assert_eq!(
            session_touched_paths(&rows),
            vec![
                PathBuf::from("/repo/docs/NOTES.md"),
                PathBuf::from("/repo/a.rs"),
            ]
        );
    }

    #[test]
    fn resolve_mono_link_enforces_allowed_roots_and_coordinates_touched_files() {
        let temp = crate::shell::scratch_dir::ScratchDir::new("mono-link-boundary");
        let root = temp.to_path_buf();
        let project_a = root.join("project-a");
        let project_b = root.join("project-b");
        let home_dir = root.join("fake-home");
        let mono_dir = root.join("monos/m1");
        let other_mono = root.join("monos/m2");
        std::fs::create_dir_all(project_a.join("notes")).unwrap();
        std::fs::create_dir_all(&project_b).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&mono_dir).unwrap();
        std::fs::create_dir_all(&other_mono).unwrap();
        let allowed_notes = project_a.join("notes/NOTES.md");
        let forbidden_file = project_b.join("secret.rs");
        let home_file = home_dir.join("private.txt");
        let own_soul = mono_dir.join("SOUL.md");
        let other_soul = other_mono.join("SOUL.md");
        std::fs::write(&allowed_notes, "ok").unwrap();
        std::fs::write(&forbidden_file, "secret").unwrap();
        std::fs::write(&home_file, "home").unwrap();
        std::fs::write(&own_soul, "mine").unwrap();
        std::fs::write(&other_soul, "theirs").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&forbidden_file, project_a.join("escape.rs")).unwrap();

        let read_tool = |path: &Path| {
            let mut call = monocode_core::tool::ToolCall::new("t", "Read");
            call.input = serde_json::json!({"file_path": path}).to_string();
            call.state = ToolState::Completed;
            Row {
                role: RowRole::Tool,
                text: serde_json::to_string(&call).unwrap(),
                first: true,
                sent_at: None,
                action: None,
            }
        };
        let rows = vec![read_tool(&allowed_notes), read_tool(&forbidden_file)];
        let projects = vec![project_a.clone()];
        let allowed = vec![project_a.clone(), mono_dir.clone()];

        // Bare filename resolves via touched file inside allowed root with line:col.
        let (matched_root, resolved, loc) =
            resolve_mono_link("NOTES.md:12:4", &projects, &allowed, &rows).unwrap();
        assert_eq!(matched_root, project_a);
        assert_eq!(resolved, allowed_notes);
        assert_eq!(loc, Some((12, 4)));

        // Mono's own SOUL.md is inside allowed roots.
        let (matched_root, resolved, _) =
            resolve_mono_link("SOUL.md", &projects, &allowed, &rows).unwrap();
        assert_eq!(matched_root, mono_dir);
        assert_eq!(resolved, own_soul);

        // Touched file in unauthorized Project B must NOT resolve by bare name or absolute path.
        assert!(resolve_mono_link("secret.rs", &projects, &allowed, &rows).is_err());
        assert!(
            resolve_mono_link(
                &forbidden_file.to_string_lossy(),
                &projects,
                &allowed,
                &rows
            )
            .is_err()
        );
        // Home file, other Mono's SOUL.md, traversal, and symlink escape must all be blocked.
        assert!(
            resolve_mono_link(&home_file.to_string_lossy(), &projects, &allowed, &rows).is_err()
        );
        assert!(
            resolve_mono_link(&other_soul.to_string_lossy(), &projects, &allowed, &rows).is_err()
        );
        assert!(resolve_mono_link("../project-b/secret.rs", &projects, &allowed, &rows).is_err());
        #[cfg(unix)]
        assert!(resolve_mono_link("escape.rs", &projects, &allowed, &rows).is_err());
    }
}
