//! AgentMarkdown's file-link actions, with browser actions for web links.
use super::*;
use crate::popover::{Menu, MenuAction, MenuEvent, MenuItem, menu_popover};
use gpui::{AnyElement, Entity, Point, Subscription};
use monocode_core::files;
use std::path::{Path, PathBuf};

/// Rows a missing file link is looked up from: the newest few thousand.
const HINT_ROWS: usize = 4_000;
/// Mentioned paths kept per lookup, newest first.
const MAX_HINTS: usize = 256;

/// Absolute paths `rows` mention, newest first: tool arguments, such as a
/// command's `cd` or a read file, and the agent's and user's own words.
pub(crate) fn path_hints(rows: &[Row]) -> Vec<PathBuf> {
    let mut hints = Vec::new();
    let mut end = rows.len();
    for at in (0..rows.len()).rev() {
        if !rows[at].first {
            continue;
        }
        let message = &rows[at..end];
        end = at;
        let text: String = message.iter().map(|row| row.text.as_str()).collect();
        let text = match rows[at].role {
            // The arguments, not the output: a listing names many unrelated folders.
            RowRole::Tool => match decode_tool(&text) {
                Some(tool) => tool.input,
                None => continue,
            },
            RowRole::Assistant | RowRole::User => text,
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
fn needs_locating(path: &str) -> bool {
    let written = Path::new(path);
    !files::remote::is_remote(written) && !written.exists()
}

#[derive(Default)]
pub(super) struct State {
    pub(super) open: Option<OpenMenu>,
    error: Option<String>,
}
pub(super) struct OpenMenu {
    position: Point<Pixels>,
    menu: Entity<Menu>,
    _events: Subscription,
}
enum Target {
    File {
        path: String,
        location: Option<(usize, usize)>,
        base: Option<String>,
    },
    Web(String),
}
impl Target {
    fn resolve(url: &str, base: Option<&str>) -> Option<Self> {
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
impl TranscriptView {
    /// The rows `existing_or_located` reads, copied for a background lookup.
    pub(crate) fn link_hint_rows(&self) -> Vec<Row> {
        self.source[self.source.len().saturating_sub(HINT_ROWS)..].to_vec()
    }
    /// `link_hint_rows`, when `path` has to be looked up at all.
    fn hint_rows_for(&self, path: &str) -> Vec<Row> {
        if needs_locating(path) {
            self.link_hint_rows()
        } else {
            Vec::new()
        }
    }
    pub(super) fn open_link_menu(
        &mut self,
        request: &markdown::LinkMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = Target::resolve(&request.url, self.file_link_base.as_deref()) else {
            return;
        };
        self.selection.hide_menu();
        self.links.error = None;
        self.links.open = None;
        // Replacing an open menu must restore to the transcript, rather than
        // retaining a focus handle owned by the menu that is being discarded.
        if let Some(focus) = &self.selection_focus {
            window.focus(focus, cx);
        }
        let label = if matches!(&target, Target::File { .. }) {
            "File link actions"
        } else {
            "Link actions"
        };
        let menu = cx.new(|cx| Menu::new(label, target.items(), window, cx));
        let events = cx.subscribe_in(
            &menu,
            window,
            move |this, _, event: &MenuEvent, window, cx| {
                this.links.open = None;
                if let MenuEvent::Picked(id, _) = event {
                    this.run_link_action(id, &target, window, cx);
                }
                cx.notify();
            },
        );
        self.links.open = Some(OpenMenu {
            position: request.position,
            menu,
            _events: events,
        });
        cx.stop_propagation();
        cx.notify();
    }
    fn run_link_action(
        &mut self,
        action: &str,
        target: &Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                let rows = self.hint_rows_for(&path);
                let external = action == "open-default";
                let work = cx.background_executor().spawn(async move {
                    let path = existing_or_located(&path, &bases, &rows);
                    if external {
                        files::open_path_with_default_app(Path::new(&path))
                    } else {
                        files::reveal_path(Path::new(&path))
                    }
                });
                cx.spawn(async move |this, cx| {
                    if let Err(error) = work.await {
                        let _ = this.update(cx, |this, cx| {
                            let action = if external {
                                "open the file in its default app"
                            } else {
                                "complete the file action"
                            };
                            this.links.error = Some(format!("Could not {action}: {error}"));
                            cx.notify();
                        });
                    }
                })
                .detach();
            }
            _ => {}
        }
    }
    pub(super) fn link_overlays(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .absolute()
            .inset_0()
            .when_some(self.links.open.as_ref(), |d, open| {
                d.child(
                    menu_popover(&open.menu, Anchor::Point(open.position), cx)
                        .allow_outside_press(),
                )
            })
            .when_some(self.links.error.as_ref(), |d, error| {
                d.child(
                    div()
                        .id("transcript-link-error")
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
                        .child(error.clone())
                        .child(
                            div()
                                .id("dismiss-link-error")
                                .role(Role::Button)
                                .aria_label("Dismiss file action error")
                                .flex_shrink_0()
                                .cursor_pointer()
                                .child("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.links.error = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn hint_rows_are_copied_only_for_a_file_that_has_to_be_found(cx: &mut TestAppContext) {
        let folder =
            std::env::temp_dir().join(format!("monocode-link-hints-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let existing = folder.join("present.rs");
        std::fs::write(&existing, "fn main() {}").unwrap();
        let missing = folder.join("absent.rs");
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            let row = |role: &str, text: &str| Row {
                role: role.into(),
                text: text.into(),
                first: true,
                sent_at: None,
            };
            view.patch(0, vec![row("user", "Look"), row("assistant", "Done")], cx);
            assert!(view.hint_rows_for(&existing.to_string_lossy()).is_empty());
            assert_eq!(view.hint_rows_for(&missing.to_string_lossy()).len(), 2);
        });
        std::fs::remove_dir_all(&folder).unwrap();
    }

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
}
