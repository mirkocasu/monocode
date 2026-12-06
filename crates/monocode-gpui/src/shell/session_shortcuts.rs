//! Archive the focused conversation through the existing persistent archive flow.
use super::Shell;
use gpui::{Context, Window};

impl Shell {
    pub(super) fn archive_active_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A held shortcut must not keep archiving the newly selected neighbour.
        // The workspace capture listener resets this on key release, including
        // releases handled by a child input or menu.
        if self.archive_shortcut_held {
            return;
        }
        if self.session_shortcut_blocked(window, cx) {
            cx.propagate();
            return;
        }
        let Some(id) = self.active_session() else {
            cx.propagate();
            return;
        };
        let Some(session) = self.sessions.view(id).map(|view| view.read(cx)) else {
            cx.propagate();
            return;
        };
        if session.summary().archived || session.archive_shortcut_blocked(cx) {
            cx.propagate();
            return;
        }
        self.archive_shortcut_held = true;
        self.toggle_archive(id, cx);
    }

    /// An overlay, another view or a focused side surface owns the keyboard.
    pub(super) fn session_shortcut_blocked(&self, window: &Window, cx: &gpui::App) -> bool {
        self.workspace_covered(cx)
            || self.overlay_open(cx)
            || self.review_focused
            || self.dock_focused(window, cx).is_some()
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        accounts, input,
        popover::Anchor,
        shell::{MenuTarget, Shell, bind_keys},
        store::locked,
        ui::AnchorSlot,
    };
    use gpui::prelude::*;
    use gpui::{Context, Window, px};
    use gpui::{KeyUpEvent, Keystroke, TestAppContext};
    use monocode_core::provider::Kind;

    fn shortcut() -> String {
        format!(
            "{}-shift-a",
            if cfg!(target_os = "macos") {
                "cmd"
            } else {
                "ctrl"
            }
        )
    }

    fn setup(cx: &mut TestAppContext) {
        cx.update(|cx| {
            input::bind(cx);
            bind_keys(cx);
            crate::popover::bind(cx);
            cx.set_reduce_motion(true);
        });
    }

    #[gpui::test]
    fn archive_shortcut_preserves_history_and_ignores_a_held_key(cx: &mut TestAppContext) {
        setup(cx);
        let (window, first, other) = super::super::tests::window(cx);
        window
            .update(cx, |shell, window, cx| shell.open(first, window, cx))
            .unwrap();
        cx.simulate_keystrokes(window.into(), &shortcut());
        cx.run_until_parked();
        let next = window
            .update(cx, |shell, _, cx| {
                assert!(shell.sessions[&first].read(cx).summary().archived);
                assert!(!shell.workspace.open_sessions().contains(&first));
                assert!(
                    !locked(&shell.store)
                        .unwrap()
                        .load(first)
                        .unwrap()
                        .rows
                        .is_empty()
                );
                assert!(!shell.sessions[&other].read(cx).summary().archived);
                shell
                    .workspace
                    .active
                    .expect("archiving selects another pane")
            })
            .unwrap();
        // The test keyboard sends key-down events only, reproducing auto-repeat.
        cx.simulate_keystrokes(window.into(), &shortcut());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.sessions[&next].read(cx).summary().archived);
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::KeyUp(KeyUpEvent {
                    keystroke: Keystroke::parse(&shortcut()).unwrap(),
                }),
                cx,
            );
        })
        .unwrap();
        cx.simulate_keystrokes(window.into(), &shortcut());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.sessions.summary(next).unwrap().archived);
            })
            .unwrap();
    }

    #[gpui::test]
    fn archive_shortcut_respects_disabled_and_remapped_bindings(cx: &mut TestAppContext) {
        setup(cx);
        let (window, first, active) = super::super::tests::window(cx);
        window
            .update(cx, |shell, window, cx| {
                shell.open(active, window, cx);
                shell
                    .workspace
                    .preferences
                    .keybindings
                    .insert("Session: Archive".into(), None);
                crate::commands::apply(&shell.workspace.preferences.keybindings, cx);
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), &shortcut());
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.sessions[&active].read(cx).summary().archived);
                let modifier = if cfg!(target_os = "macos") {
                    "cmd"
                } else {
                    "ctrl"
                };
                shell
                    .workspace
                    .preferences
                    .keybindings
                    .insert("Session: Archive".into(), Some(format!("{modifier}-alt-a")));
                crate::commands::apply(&shell.workspace.preferences.keybindings, cx);
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), &shortcut());
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.sessions[&active].read(cx).summary().archived)
            })
            .unwrap();
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        cx.simulate_keystrokes(window.into(), &format!("{modifier}-alt-a"));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.sessions[&active].read(cx).summary().archived);
                assert!(!shell.sessions[&first].read(cx).summary().archived);
            })
            .unwrap();
    }

    #[gpui::test]
    fn archive_shortcut_does_not_archive_behind_a_picker_or_composer_menu(cx: &mut TestAppContext) {
        setup(cx);
        let (window, _, active) = super::super::tests::window(cx);
        window
            .update(cx, |shell, window, cx| {
                shell.open(active, window, cx);
                shell.open_quick_open(false, window, cx);
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), &shortcut());
        window
            .update(cx, |shell, window, cx| {
                assert!(!shell.sessions[&active].read(cx).summary().archived);
                shell.close_quick_open(window, cx);
                shell.sessions[&active]
                    .update(cx, |session, cx| session.toggle_model_menu(window, cx));
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), &shortcut());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.sessions[&active].read(cx).summary().archived)
            })
            .unwrap();
    }

    #[gpui::test]
    fn archive_shortcut_does_nothing_under_any_overlay(cx: &mut TestAppContext) {
        setup(cx);
        type Opener = fn(&mut Shell, i64, &mut Window, &mut Context<Shell>);
        let overlays: [(&str, Opener); 14] = [
            ("quick open", |shell, _, w, cx| {
                shell.open_quick_open(false, w, cx)
            }),
            ("search panel", |shell, _, w, cx| {
                shell.workspace.preferences.search_panel = true;
                shell.open_app_search(w, cx);
            }),
            ("remote projects", |shell, _, w, cx| {
                shell.open_remote_project(w, cx)
            }),
            ("image lightbox", |_, _, w, cx| {
                w.dispatch_action(
                    Box::new(crate::image_lightbox::Open {
                        source: crate::image_lightbox::Source::Embedded {
                            data: "".into(),
                            mime: "image/png".into(),
                        },
                        alt: "".into(),
                    }),
                    cx,
                );
            }),
            ("menu", |shell, _, w, cx| {
                shell.open_menu(
                    MenuTarget::NewTab,
                    Anchor::Point(gpui::point(px(10.), px(10.))),
                    w,
                    cx,
                )
            }),
            ("rename", |shell, _, w, cx| shell.rename_sidebar_item(w, cx)),
            ("link dialog", |shell, id, w, cx| {
                shell.run_session_menu(id, "link-work-item", w, cx)
            }),
            ("action dialog", |shell, _, w, cx| {
                shell.open_action_dialog(None, w, cx)
            }),
            ("background dialog", |shell, _, w, cx| {
                shell.open_background_dialog("/work/monocode".into(), w, cx)
            }),
            ("folder picker", |shell, id, w, cx| {
                shell.open_folder_picker(id, AnchorSlot::default(), w, cx)
            }),
            ("worktree picker", |shell, _, w, cx| {
                shell.open_classic_worktree_picker(w, cx)
            }),
            ("what's new", |shell, _, _, cx| {
                shell.open_whats_new("1.0.0".into(), cx)
            }),
            ("resources", |shell, _, w, cx| {
                shell.resources.update(cx, |r, cx| r.open(w, cx))
            }),
            ("settings", |shell, _, w, cx| {
                shell.open_settings(crate::settings::Section::General, w, cx)
            }),
        ];
        for (name, open) in overlays {
            let (window, _, active) = super::super::tests::window(cx);
            window
                .update(cx, |shell, window, cx| {
                    shell.open(active, window, cx);
                    open(shell, active, window, cx);
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |shell, window, cx| {
                    shell.archive_active_session(window, cx)
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |shell, _, cx| {
                    assert!(
                        !shell.sessions[&active].read(cx).summary().archived,
                        "archived under {name}"
                    );
                })
                .unwrap();
        }
        let (window, _, active) = super::super::tests::window(cx);
        window
            .update(cx, |shell, window, cx| {
                shell.open(active, window, cx);
                shell.archive_active_session(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.sessions.summary(active).unwrap().archived)
            })
            .unwrap();
    }

    #[gpui::test]
    fn archive_shortcut_does_nothing_under_the_accounts_modals(cx: &mut TestAppContext) {
        setup(cx);
        let (window, _, active) = super::super::tests::window(cx);
        window
            .update(cx, |shell, window, cx| shell.open(active, window, cx))
            .unwrap();
        let ui = cx.update(|cx| crate::accounts::ui(cx).expect("accounts are installed"));
        let archive = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, window, cx| {
                    shell.archive_active_session(window, cx)
                })
                .unwrap();
            cx.run_until_parked();
        };
        let archived = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, cx| {
                    shell.sessions[&active].read(cx).summary().archived
                })
                .unwrap()
        };

        window
            .update(cx, |_, _, cx| {
                ui.update(cx, |ui, cx| ui.open_modal_for_test(cx))
            })
            .unwrap();
        cx.run_until_parked();
        archive(cx);
        assert!(!archived(cx), "archived under the sign-in modal");

        window
            .update(cx, |_, w, cx| {
                let data = accounts::get(cx).expect("accounts are installed");
                data.update(cx, |data, cx| data.cancel_auth(cx));
                ui.update(cx, |ui, cx| {
                    ui.open_picker(
                        Kind::Codex,
                        monocode_core::accounts::DEFAULT,
                        "/p",
                        None,
                        w,
                        cx,
                    )
                })
            })
            .unwrap();
        cx.run_until_parked();
        archive(cx);
        assert!(!archived(cx), "archived under the account picker");

        window
            .update(cx, |_, _, cx| ui.update(cx, |ui, cx| ui.close_picker(cx)))
            .unwrap();
        archive(cx);
        assert!(archived(cx), "the picker must not stay open once closed");
    }
}
