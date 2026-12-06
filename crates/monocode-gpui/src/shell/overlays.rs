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
    /// The session workspace is what the sidebar and the tab strip point at:
    /// no app view or Mono is shown in its place. Settings and the search
    /// page leave the navigation as it was.
    pub(super) fn session_nav_current(&self, cx: &App) -> bool {
        !self.app_view_open() && !self.mono_active(cx)
    }
    /// A Mono is what is drawn: an app view opened over it takes its place.
    pub(super) fn mono_drawn(&self, cx: &App) -> bool {
        self.mono_active(cx) && !self.app_view_open()
    }
    /// The file search has no workspace to open in: an app view, Settings or
    /// a Mono holds the screen. The search page itself does not count, since
    /// asking again closes it.
    pub(super) fn file_search_blocked(&self, cx: &App) -> bool {
        self.app_view_open() || self.settings.is_some() || self.mono_active(cx)
    }
    /// A modal, dialog, menu or picker over the workspace has the keyboard,
    /// so workspace shortcuts leave what is underneath alone.
    pub(super) fn overlay_open(&self, cx: &App) -> bool {
        self.renaming.is_some() || self.overlay_drawn(cx)
    }
    /// Something floats above the workspace. An inline rename holds the
    /// keyboard but stays in its sidebar row.
    pub(super) fn overlay_drawn(&self, cx: &App) -> bool {
        self.quick_open.is_some()
            || self.app_search.is_some()
            || self.remote_project_picker.is_some()
            || self.image_lightbox.is_some()
            || self.menu.is_some()
            || self.link_dialog.is_some()
            || self.action_dialog.is_some()
            || self.background_dialog.is_some()
            || self.folder_picker.is_some()
            || self.sidebar.worktree_picker_open()
            || self.notification_state.whats_new.is_some()
            || self.resources.read(cx).is_open()
            || crate::accounts::ui(cx).is_some_and(|ui| ui.read(cx).modal_open(cx))
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        file_editor, image_lightbox,
        shell::{MenuTarget, tests::window},
    };
    use gpui::TestAppContext;

    #[gpui::test]
    fn the_named_predicates_match_the_combinations_they_replaced(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let check = |cx: &mut TestAppContext, state: &str| {
            window
                .update(cx, |shell, _, cx| {
                    let (app, settings, mono) = (
                        shell.app_view_open(),
                        shell.settings.is_some(),
                        shell.mono_active(cx),
                    );
                    assert_eq!(shell.session_nav_current(cx), !app && !mono, "{state}: nav");
                    assert_eq!(shell.mono_drawn(cx), mono && !app, "{state}: mono");
                    assert_eq!(
                        shell.file_search_blocked(cx),
                        app || settings || mono,
                        "{state}: search"
                    );
                    assert_eq!(
                        shell.workspace_covered(cx),
                        app || settings || shell.search_page() || mono,
                        "{state}: covered"
                    );
                })
                .unwrap();
        };
        check(cx, "workspace");
        window
            .update(cx, |shell, w, cx| shell.open_inbox(w, cx))
            .unwrap();
        check(cx, "app view");
        window
            .update(cx, |shell, w, cx| {
                shell.close_app_view(w, cx);
                shell.open_settings(crate::settings::Section::General, w, cx);
            })
            .unwrap();
        check(cx, "settings");
        window
            .update(cx, |shell, w, cx| {
                shell.close_settings(w, cx);
                shell.workspace.preferences.search_panel = false;
                shell.open_app_search(w, cx);
                assert!(shell.search_page());
            })
            .unwrap();
        check(cx, "search page");
        window
            .update(cx, |shell, w, cx| {
                shell.close_app_search(w, cx);
                shell.update_preferences(cx, |p| p.monos = true);
                let project = shell.workspace.project.clone();
                shell.mono_manager().update(cx, |monos, cx| {
                    let id = monos.create_test_mono(vec![project]).id.clone();
                    monos.open(&id, w, cx);
                });
            })
            .unwrap();
        check(cx, "mono");
        window
            .update(cx, |shell, w, cx| shell.open_inbox(w, cx))
            .unwrap();
        check(cx, "mono under an app view");
    }

    #[gpui::test]
    fn native_views_are_told_when_an_overlay_covers_the_workspace(cx: &mut TestAppContext) {
        let (window, _, active) = window(cx);
        assert!(!cx.update(|cx| file_editor::is_covered(cx)));
        window
            .update(cx, |shell, w, cx| {
                shell.open(active, w, cx);
                w.dispatch_action(
                    Box::new(image_lightbox::Open {
                        source: image_lightbox::Source::Embedded {
                            data: "".into(),
                            mime: "image/png".into(),
                        },
                        alt: "".into(),
                    }),
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| file_editor::is_covered(cx)));
        window
            .update(cx, |shell, _, cx| {
                shell.image_lightbox = None;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!cx.update(|cx| file_editor::is_covered(cx)));

        window
            .update(cx, |shell, w, cx| {
                shell.run_menu(MenuTarget::Session(active), "rename", None, w, cx);
                assert!(shell.renaming.is_some());
                assert!(shell.overlay_open(cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.renaming.is_some()))
            .unwrap();
        assert!(
            !cx.update(|cx| file_editor::is_covered(cx)),
            "a sidebar rename stays in its row and leaves the video alone"
        );

        let ui = cx.update(|cx| crate::accounts::ui(cx).unwrap());
        ui.update(cx, |ui, cx| ui.open_modal_for_test(cx));
        cx.run_until_parked();
        assert!(
            cx.update(|cx| file_editor::is_covered(cx)),
            "the accounts modal covers the workspace without the shell notifying"
        );
    }
}
