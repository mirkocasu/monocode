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
use monocode_core::transcript::{Role as RowRole, Row, message_text, tool_call};
use std::path::{Path, PathBuf};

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
    fn label(&self) -> &'static str {
        match self {
            Self::File { .. } => "File link actions",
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
                let reveal = if cfg!(target_os = "macos") {
                    "Reveal in Finder"
                } else if cfg!(target_os = "windows") {
                    "Reveal in File Explorer"
                } else {
                    "Open Containing Folder"
                };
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
        ("copy-path", Target::File { path, .. }) => {
            cx.write_to_clipboard(ClipboardItem::new_string(path.clone()))
        }
        ("copy-relative-path", Target::File { path, base, .. }) => cx.write_to_clipboard(
            ClipboardItem::new_string(files::display_path(path, base.as_deref())),
        ),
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
}
