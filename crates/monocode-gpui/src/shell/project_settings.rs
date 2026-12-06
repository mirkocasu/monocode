use super::{MenuTarget, Shell};
use crate::settings::Preferences;
use crate::{
    conversation::Conversation,
    popover::{Anchor, Flyout, Menu, MenuAction, MenuEvent, popover},
};
use crate::{
    project_background::ProjectBackground,
    project_settings::{
        AppearanceControls, BackgroundDialog, Event, GLOBAL_BACKGROUNDS, PROJECT_IMAGES,
    },
    project_theme::ThemeDialog,
    settings::SliderKind,
};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, Focusable, StyleRefinement, Subscription, Window, div, px,
};
use monocode_core::project_appearance::{
    Background, Effect, ProjectAppearance, Scope, referenced_images, sweep_images,
};
use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::OsString;

/// A project dialog from the project menu: its background or theme colors.
pub(super) struct OpenBackground {
    view: ProjectDialog,
    _events: Subscription,
}
#[derive(Clone)]
enum ProjectDialog {
    Background(Entity<BackgroundDialog>),
    Theme(Entity<ThemeDialog>),
}
/// The Settings chat background, resolved again only when a preference it
/// reads changes.
#[derive(Default)]
pub(super) struct GlobalBackground {
    source: Option<(Option<String>, String, String, u32, u32)>,
    resolved: Option<Background>,
}
impl GlobalBackground {
    pub(super) fn get(&mut self, p: &Preferences) -> Option<&Background> {
        let current = self.source.as_ref().is_some_and(|s| {
            s.0 == p.chat_background
                && s.1 == p.chat_background_effect
                && s.2 == p.chat_background_scope
                && s.3 == p.chat_background_empty
                && s.4 == p.chat_background_session
        });
        if !current {
            self.source = Some((
                p.chat_background.clone(),
                p.chat_background_effect.clone(),
                p.chat_background_scope.clone(),
                p.chat_background_empty,
                p.chat_background_session,
            ));
            self.resolved = p.chat_background.as_ref().map(|path| Background {
                path: path.clone(),
                effect: match p.chat_background_effect.as_str() {
                    "dither" => Effect::Dither,
                    "ascii" => Effect::Ascii,
                    "halftone" => Effect::Halftone,
                    "scanlines" => Effect::Scanlines,
                    "gradient-blur" => Effect::GradientBlur,
                    _ => Effect::None,
                },
                scope: if p.chat_background_scope == "empty" {
                    Scope::Empty
                } else {
                    Scope::All
                },
                empty_opacity: SliderKind::BackgroundEmpty.clamp(p.chat_background_empty) as f32
                    / 100.,
                session_opacity: SliderKind::BackgroundSession.clamp(p.chat_background_session)
                    as f32
                    / 100.,
            });
        }
        self.resolved.as_ref()
    }
}
/// A project's own appearance with the Settings background laid under it.
/// Borrowed unless a Settings background applies.
fn appearance_with<'a>(
    own: Option<&'a ProjectAppearance>,
    global: Option<&Background>,
) -> Cow<'a, ProjectAppearance> {
    match (own, global) {
        (Some(own), None) => Cow::Borrowed(own),
        (own, Some(global)) => {
            let mut appearance = own.cloned().unwrap_or_default();
            appearance.background = Some(global.clone());
            Cow::Owned(appearance)
        }
        (None, None) => Cow::Owned(ProjectAppearance::default()),
    }
}
impl Shell {
    pub(super) fn appearance(&self, path: &str, cx: &App) -> ProjectAppearance {
        self.appearances.read(cx).of(path)
    }
    pub(crate) fn project_label(&self, path: &str, cx: &App) -> String {
        self.appearances.read(cx).label(path)
    }
    pub(super) fn project_mark(&self, path: &str, side: f32, cx: &App) -> AnyElement {
        self.appearances.read(cx).mark(path, side)
    }
    pub(super) fn save_project_appearance(
        &mut self,
        path: String,
        mut appearance: ProjectAppearance,
        cx: &mut Context<Self>,
    ) {
        appearance.normalize();
        let images = |appearance: &ProjectAppearance| referenced_images([appearance], None);
        let replaced_images = images(&appearance) != images(&self.appearance(&path, cx));
        for (_, session) in self.sessions.live_views() {
            if session.read(cx).summary().cwd == path {
                session.update(cx, |session, cx| {
                    session.set_project_appearance(&appearance, cx)
                });
            }
        }
        self.appearances
            .update(cx, |appearances, cx| appearances.set(path, appearance, cx));
        self.invalidate_chrome(cx);
        self.save(cx);
        if replaced_images {
            // The saved workspace may still name the replaced file until the
            // debounced save has written.
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Self::SAVE_DEBOUNCE * 2)
                    .await;
                let _ = this.update(cx, |this, cx| this.sweep_project_images(cx).detach());
            })
            .detach();
        }
        cx.notify();
    }
    /// File names of every imported logo and background referenced by project
    /// appearances, the global chat background, or a Mono. Returns `None` if
    /// the Mono roster failed to load, so callers skip sweeping rather than
    /// deleting Mono backgrounds they could not read.
    pub(crate) fn referenced_images(&self, cx: &App) -> Option<HashSet<OsString>> {
        let monos = self.monos.as_ref()?.read(cx);
        if !monos.roster_loaded() {
            return None;
        }
        let other = self
            .workspace
            .preferences
            .chat_background
            .as_deref()
            .into_iter()
            .chain(
                monos
                    .monos()
                    .iter()
                    .filter_map(|mono| mono.background.as_ref().map(|b| b.path.as_str())),
            );
        Some(referenced_images(
            self.appearances.read(cx).all().values(),
            other,
        ))
    }
    /// Deletes the logo and background copies no appearance, Mono background,
    /// or Settings background names any more. Returns how many it removed.
    pub(super) fn sweep_project_images(&self, cx: &mut Context<Self>) -> gpui::Task<usize> {
        let Some(keep) = self.referenced_images(cx) else {
            return gpui::Task::ready(0);
        };
        let data = crate::services::data_dir(cx);
        cx.background_executor().spawn(async move {
            [PROJECT_IMAGES, GLOBAL_BACKGROUNDS]
                .iter()
                .map(|folder| sweep_images(&data.join(folder), &keep))
                .sum()
        })
    }
    pub(super) fn project_appearance_controls(
        &self,
        path: &str,
        events: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<AppearanceControls> {
        let path = path.to_owned();
        let controls =
            cx.new(|cx| AppearanceControls::new(path.clone(), self.appearance(&path, cx), cx));
        events.push(cx.subscribe_in(
            &controls,
            window,
            move |this, _, event: &Event, window, cx| match event {
                Event::Changed(appearance) => {
                    this.save_project_appearance(path.clone(), appearance.clone(), cx)
                }
                Event::Close => {
                    this.close_menu(cx);
                    this.focus_workspace(window, cx);
                }
            },
        ));
        controls
    }
    pub(super) fn project_settings_flyout(
        &self,
        events: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Flyout {
        let target = MenuTarget::Project {
            path: self.workspace.project.clone(),
            rail: false,
        };
        let spec = self.menu_items(&target, events, window, cx);
        let width = spec.width;
        let menu = cx.new(|cx| {
            Menu::embedded(spec.label, spec.items, cx)
                .width(spec.width)
                .style(spec.style)
        });
        let surface = menu.read(cx).surface_region();
        let focus = menu.read(cx).content_focus();
        events.push(cx.subscribe_in(
            &menu,
            window,
            move |this, _, event: &MenuEvent, window, cx| {
                this.close_menu(cx);
                if let MenuEvent::Picked(action, row) = event {
                    this.run_menu(target.clone(), action, *row, window, cx);
                    this.invalidate_chrome(cx);
                }
                if this.background_dialog.is_none() {
                    this.focus_workspace(window, cx);
                }
                cx.notify();
            },
        ));
        Flyout {
            view: menu.into(),
            width,
            padding: 8.,
            height: None,
            max_height: Some(640.),
            focus: Some(focus),
            surface: Some(surface),
        }
    }
    /// The Theme colors dialog for `path`. Its colors show live, so the
    /// project opens first.
    pub(super) fn open_project_theme(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.project != path {
            self.select_project(path.clone(), window, cx);
        }
        self.close_menu(cx);
        self.close_preview(cx);
        let app = self.workspace.preferences.project_theme();
        let appearance = self.appearance(&path, cx);
        let view = cx.new(|cx| ThemeDialog::new(path.clone(), appearance, app, cx));
        let events = self.project_dialog_events(&view, path, window, cx);
        window.focus(&view.focus_handle(cx), cx);
        self.background_dialog = Some(OpenBackground {
            view: ProjectDialog::Theme(view),
            _events: events,
        });
        cx.notify();
    }
    fn project_dialog_events<T: gpui::EventEmitter<Event>>(
        &mut self,
        view: &Entity<T>,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            view,
            window,
            move |this, _, event: &Event, window, cx| match event {
                Event::Changed(appearance) => {
                    this.save_project_appearance(path.clone(), appearance.clone(), cx)
                }
                Event::Close => this.close_background_dialog(window, cx),
            },
        )
    }
    pub(super) fn open_background_dialog(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu(cx);
        self.close_preview(cx);
        let view = cx.new(|cx| BackgroundDialog::new(path.clone(), self.appearance(&path, cx), cx));
        let events = self.project_dialog_events(&view, path, window, cx);
        window.focus(&view.focus_handle(cx), cx);
        self.background_dialog = Some(OpenBackground {
            view: ProjectDialog::Background(view),
            _events: events,
        });
        cx.notify();
    }
    fn close_background_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.background_dialog = None;
        self.focus_workspace(window, cx);
        cx.notify();
    }
    pub(super) fn background_modal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let view = self.background_dialog.as_ref()?.view.clone();
        let viewport = window.viewport_size();
        let width = 420f32.min(viewport.width.as_f32() - 24.);
        let (measured, popup_region, view): (_, _, gpui::AnyView) = match view {
            ProjectDialog::Background(view) => (
                view.read(cx).measured_height().unwrap_or(622.),
                view.read(cx).popup_region(),
                view.into(),
            ),
            ProjectDialog::Theme(view) => (
                view.read(cx).measured_height().unwrap_or(490.),
                Default::default(),
                view.into(),
            ),
        };
        let height = (measured + 2.).min(viewport.height.as_f32() - 32.);
        let anchor = Anchor::Point(gpui::point(
            px((viewport.width.as_f32() - width) / 2.),
            px((viewport.height.as_f32() - height) / 2.),
        ));
        let weak = cx.weak_entity();
        Some(
            div()
                .absolute()
                .size_full()
                .child(crate::modal::scrim("project-background-scrim"))
                .child(
                    popover("project-background-modal", anchor)
                        .modal_surface(self.layout_mode().squared())
                        .width(width)
                        .gap(0.)
                        .max_height(viewport.height.as_f32() - 32.)
                        .ignore(popup_region)
                        .priority(60)
                        .on_dismiss(move |window, cx| {
                            let _ = weak
                                .update(cx, |this, cx| this.close_background_dialog(window, cx));
                        })
                        .child(view),
                )
                .into_any_element(),
        )
    }
    pub(super) fn chat_with_background(
        &mut self,
        id: i64,
        chat: Option<Entity<Conversation>>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let Some(chat) = chat else {
            return div().flex_1().min_h_0();
        };
        let (path, empty) = {
            let session = chat.read(cx);
            (
                session.summary().cwd.clone(),
                !session.summary().has_messages,
            )
        };
        let squared = self.layout_mode().squared();
        let has_own_background = self
            .appearances
            .read(cx)
            .get(&path)
            .is_some_and(|own| own.background.is_some());
        let global = if has_own_background {
            None
        } else {
            self.global_background.get(&self.workspace.preferences)
        };
        let settings = self.appearances.update(cx, |appearances, cx| {
            let appearance = appearance_with(appearances.get(&path), global);
            chat.update(cx, |session, cx| {
                session.set_project_appearance(&appearance, cx);
                session.set_classic_layout(squared, cx);
            });
            appearance
                .background
                .as_ref()
                .filter(|b| b.opacity(empty) > 0.)
                .cloned()
        });
        if settings.is_none() {
            self.backgrounds.remove(&id);
        }
        let background = settings.map(|settings| {
            let clip = (!self.layout_mode().squared()).then(|| self.background_card.clone());
            let background = self
                .backgrounds
                .entry(id)
                .or_insert_with(|| cx.new(|_| ProjectBackground::default()))
                .clone();
            background.update(cx, |background, cx| {
                background.configure(Some(settings), empty, clip, cx)
            });
            background
        });
        if self.workspace.active == Some(id) {
            let previous = self.backdrop.replace((id, background.is_some()));
            if let (Some((previous, false)), Some(background)) = (previous, &background)
                && previous != id
            {
                background.update(cx, |background, cx| background.fade_in(cx));
            }
        }
        let linked = if self.workspace.active == Some(id) && !self.review_focused {
            self.linked_notice(id, cx)
        } else {
            None
        };
        div()
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .when_some(background, |d, background| {
                d.child(background.cached(StyleRefinement::default().absolute().size_full()))
            })
            .child(
                div()
                    .relative()
                    .size_full()
                    .child(chat.cached(StyleRefinement::default().size_full())),
            )
            .children(linked.map(|notice| {
                div()
                    .absolute()
                    .top(px(12.))
                    .right(px(12.))
                    .w(px(320.))
                    .max_w_full()
                    .child(notice)
            }))
    }
}

impl Shell {
    pub(super) fn project_notification_menu(&self, cwd: &str) -> MenuAction {
        let now = monocode_core::time::now_ms();
        let prefs = &self.workspace.preferences;
        let muted = crate::notifications::delivery::is_path_muted(
            &prefs.project_notifications,
            &prefs.notification_projects,
            cwd,
            now,
        );
        if muted {
            MenuAction::new("mute:resume", "Resume notifications").icon("bell")
        } else {
            MenuAction::new("notifications-mute", "Mute notifications")
                .icon("bell-off")
                .submenu(vec![
                    MenuAction::new("mute:1h", "For 1 hour"),
                    MenuAction::new("mute:4h", "For 4 hours"),
                    MenuAction::new("mute:8h", "For 8 hours"),
                    MenuAction::new("mute:forever", "Until resumed"),
                    MenuAction::new("mute:custom", "Custom…"),
                ])
        }
    }

    pub(super) fn run_project_notification_menu(
        &mut self,
        cwd: &str,
        action: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == "mute:custom" {
            self.open_settings(crate::settings::Section::Inbox, window, cx);
            return;
        }
        let now = monocode_core::time::now_ms();
        let hours = match action {
            "mute:resume" => None,
            "mute:1h" => Some(Some(1)),
            "mute:4h" => Some(Some(4)),
            "mute:8h" => Some(Some(8)),
            "mute:forever" => Some(None),
            _ => return,
        };
        self.update_preferences(cx, |prefs| {
            let prefs = &mut **prefs;
            match hours {
                None => {
                    crate::notifications::delivery::mute_path(
                        &mut prefs.project_notifications,
                        &prefs.notification_projects,
                        cwd,
                        None,
                        now,
                    );
                }
                Some(hours) => {
                    let mute =
                        hours.map_or(crate::notifications::delivery::Mute::Indefinite, |hours| {
                            crate::notifications::delivery::Mute::Until(now + hours * 3_600_000)
                        });
                    crate::notifications::delivery::mute_path(
                        &mut prefs.project_notifications,
                        &prefs.notification_projects,
                        cwd,
                        Some(mute),
                        now,
                    );
                }
            }
        });
        self.sync_settings(cx);
        self.save(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project_image(cx: &mut gpui::TestAppContext, folder: &str, prefix: &str) -> String {
        let directory = cx.update(|cx| crate::services::data_dir(cx)).join(folder);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!(
            "{prefix}-{}.png",
            monocode_core::util::ids::new_id()
        ));
        std::fs::write(&path, b"png").unwrap();
        path.to_string_lossy().into_owned()
    }

    #[gpui::test]
    fn replacing_a_project_logo_deletes_the_old_file_and_keeps_the_referenced_ones(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let old = project_image(cx, PROJECT_IMAGES, "logo");
        let other = project_image(cx, PROJECT_IMAGES, "background");
        let global = project_image(cx, GLOBAL_BACKGROUNDS, "background");
        let stale = project_image(cx, GLOBAL_BACKGROUNDS, "background");
        window
            .update(cx, |shell, _, cx| {
                shell.update_preferences(cx, |p| p.chat_background = Some(global.clone()));
                let background = Background {
                    path: other.clone(),
                    ..Default::default()
                };
                shell.save_project_appearance(
                    "/work/other".into(),
                    ProjectAppearance {
                        background: Some(background),
                        ..Default::default()
                    },
                    cx,
                );
                let mut appearance = shell.appearance("/work/monocode", cx);
                appearance.logo = Some(old.clone());
                shell.save_project_appearance("/work/monocode".into(), appearance, cx);
            })
            .unwrap();
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE * 3);
        cx.run_until_parked();
        assert!(!std::path::Path::new(&stale).exists());
        assert!(std::path::Path::new(&old).exists());
        let new = project_image(cx, PROJECT_IMAGES, "logo");

        window
            .update(cx, |shell, _, cx| {
                let mut appearance = shell.appearance("/work/monocode", cx);
                appearance.logo = Some(new.clone());
                shell.save_project_appearance("/work/monocode".into(), appearance, cx);
            })
            .unwrap();
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE * 3);
        cx.run_until_parked();

        assert!(!std::path::Path::new(&old).exists());
        for kept in [&new, &other, &global] {
            assert!(std::path::Path::new(kept).exists(), "{kept}");
            std::fs::remove_file(kept).unwrap();
        }
    }

    #[gpui::test]
    fn sweep_project_images_keeps_mono_backgrounds(cx: &mut gpui::TestAppContext) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("mono-bg-sweep");
        let db = monocode_core::store::Store::open(&dir.join("monocode.db")).unwrap();
        let images_dir = dir.join(PROJECT_IMAGES);
        std::fs::create_dir_all(&images_dir).unwrap();
        let mono_bg = images_dir
            .join(format!(
                "background-{}.png",
                monocode_core::util::ids::new_id()
            ))
            .to_string_lossy()
            .into_owned();
        let stale = images_dir
            .join(format!(
                "background-{}.png",
                monocode_core::util::ids::new_id()
            ))
            .to_string_lossy()
            .into_owned();
        std::fs::write(&mono_bg, b"png").unwrap();
        std::fs::write(&stale, b"png").unwrap();

        let mut roster = monocode_core::mono::Roster::default();
        roster.create(vec!["/work/monocode".into()]);
        roster.monos[0].background = Some(Background {
            path: mono_bg.clone(),
            ..Default::default()
        });
        roster.save(&db).unwrap();

        let store = crate::store::Database::new(db);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(store, Vec::new(), "/work/monocode".into(), None, window, cx)
                })
            })
            .unwrap()
        });
        let removed = std::rc::Rc::new(std::cell::Cell::new(None));
        let out = removed.clone();
        let task = window
            .update(cx, |shell, _, cx| shell.sweep_project_images(cx))
            .unwrap();
        cx.spawn(async move |_| out.set(Some(task.await))).detach();
        cx.run_until_parked();

        assert_eq!(
            removed.get(),
            Some(1),
            "only the unreferenced image is deleted"
        );
        assert!(
            std::path::Path::new(&mono_bg).exists(),
            "the Mono background must survive sweep_project_images"
        );
        assert!(!std::path::Path::new(&stale).exists());

        // The launch sweep in main.rs uses the same keep set.
        let keep = window
            .read_with(cx, |shell, cx| shell.referenced_images(cx))
            .unwrap()
            .expect("roster loaded");
        let stale_launch = images_dir
            .join(format!(
                "background-{}.png",
                monocode_core::util::ids::new_id()
            ))
            .to_string_lossy()
            .into_owned();
        std::fs::write(&stale_launch, b"png").unwrap();
        assert_eq!(sweep_images(&images_dir, &keep), 1);
        assert!(std::path::Path::new(&mono_bg).exists());
        assert!(!std::path::Path::new(&stale_launch).exists());

        // If the persisted Mono roster fails to parse, sweeping is skipped so
        // unreadable Mono backgrounds are never deleted.
        let broken_dir = crate::shell::scratch_dir::ScratchDir::new("mono-bg-sweep-broken");
        let broken_db = monocode_core::store::Store::open(&broken_dir.join("monocode.db")).unwrap();
        broken_db.save_setting("mono-roster", "{not json").unwrap();
        let broken_images = broken_dir.join(PROJECT_IMAGES);
        std::fs::create_dir_all(&broken_images).unwrap();
        let protected = broken_images.join("background-protected.png");
        std::fs::write(&protected, b"png").unwrap();
        let broken_store = crate::store::Database::new(broken_db);
        let broken_window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(
                        broken_store,
                        Vec::new(),
                        "/work/monocode".into(),
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        assert!(
            broken_window
                .read_with(cx, |shell, cx| shell.referenced_images(cx))
                .unwrap()
                .is_none()
        );
        let broken_removed = std::rc::Rc::new(std::cell::Cell::new(None));
        let out = broken_removed.clone();
        let task = broken_window
            .update(cx, |shell, _, cx| shell.sweep_project_images(cx))
            .unwrap();
        cx.spawn(async move |_| out.set(Some(task.await))).detach();
        cx.run_until_parked();
        assert_eq!(broken_removed.get(), Some(0));
        assert!(protected.exists());
    }

    #[test]
    fn a_chat_is_drawn_with_the_project_look_and_the_settings_background_under_it() {
        let background = |path: &str| Background {
            path: path.into(),
            ..Default::default()
        };
        let own = ProjectAppearance {
            name: "Mine".into(),
            ..Default::default()
        };
        let with_own_background = ProjectAppearance {
            background: Some(background("/mine.png")),
            ..own.clone()
        };
        let global = background("/sea.png");

        let alone = appearance_with(Some(&own), None);
        assert!(matches!(alone, Cow::Borrowed(shown) if std::ptr::eq(shown, &own)));
        assert_eq!(
            appearance_with(Some(&with_own_background), None).background,
            Some(background("/mine.png"))
        );
        assert_eq!(
            *appearance_with(Some(&own), Some(&global)),
            ProjectAppearance {
                background: Some(global.clone()),
                ..own.clone()
            }
        );
        assert_eq!(
            *appearance_with(None, Some(&global)),
            ProjectAppearance {
                background: Some(global),
                ..Default::default()
            }
        );
        assert_eq!(*appearance_with(None, None), ProjectAppearance::default());
    }

    #[test]
    fn the_settings_background_is_resolved_only_when_its_preferences_change() {
        let mut cache = GlobalBackground::default();
        let mut prefs = Preferences::default();
        assert!(cache.get(&prefs).is_none());
        prefs.chat_background = Some("/pictures/sea.png".into());
        prefs.chat_background_effect = "dither".into();
        let first = cache.get(&prefs).unwrap().path.as_ptr();
        assert_eq!(cache.get(&prefs).unwrap().path.as_ptr(), first);
        assert_eq!(cache.get(&prefs).unwrap().effect, Effect::Dither);
        prefs.chat_background_effect = "ascii".into();
        let changed = cache.get(&prefs).unwrap();
        assert_eq!(changed.effect, Effect::Ascii);
        assert_ne!(changed.path.as_ptr(), first);
        prefs.chat_background = None;
        assert!(cache.get(&prefs).is_none());
    }
}
