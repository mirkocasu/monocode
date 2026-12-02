//! What follows from the shell's own state and the window is pushed when
//! either changes: the shell notifying itself, or the window resizing,
//! activating or switching appearance. Render only reads the result, so a
//! frame drawn for an animation or a child's change does none of this work.
use super::*;
use crate::settings::SettingsView;

/// How often each sync ran, so tests can see that a drawn frame costs none.
#[cfg(test)]
#[derive(Default)]
pub(super) struct Probe {
    pub(super) settings: usize,
    pub(super) theme: usize,
    pub(super) agents: usize,
    pub(super) keymap_reinstalls: usize,
    pub(super) menu_installs: usize,
    pub(super) transcript_applies: usize,
    pub(super) monos_applies: usize,
    pub(super) notification_syncs: usize,
}

impl Shell {
    /// Installs what lives as long as the window: shortcuts, focus recovery,
    /// the close prompt and the observers that keep derived state current.
    pub(super) fn install_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shortcuts = Some(shortcuts::install(cx.weak_entity(), window, cx));
        self.observations
            .push(cx.on_focus_lost(window, |this, window, cx| {
                // Cached editors and previews can outlive their rendered pane.
                // Recover as soon as its focus node leaves the tree, including
                // close paths without a Window in their original event.
                let target = window
                    .focus_lost_restore_target(cx)
                    .unwrap_or_else(|| this.focus.clone());
                window.focus(&target, cx);
            }));
        self.observations
            .extend(crate::schedule::follow_window(window, cx));
        self.window_active = window.is_window_active();
        self.observations
            .push(cx.observe_window_activation(window, |this, window, cx| {
                this.window_active = window.is_window_active();
                this.refresh_notification_permission(cx);
                if !this.window_active {
                    this.close_preview(cx);
                    this.peek_leave(cx);
                } else {
                    this.resume_git(cx);
                    this.check_github_star(true, cx);
                    if let Some(center) = crate::accounts::get(cx) {
                        center.update(cx, |center, cx| center.app_reactivated(cx));
                    }
                    if let Some(monos) = this.monos.clone() {
                        monos.update(cx, |monos, cx| monos.refresh_changes_summary(cx));
                    }
                }
                cx.notify();
            }));
        if let Some(monos) = self.monos.clone() {
            monos.update(cx, |monos, cx| monos.bind_window(window, cx));
        }
        self.start_native_notifications(cx);
        self.check_github_star(false, cx);
        let shell = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            shell
                .update(cx, |shell, cx| {
                    shell.save_window_state(window, cx);
                    #[cfg(all(target_os = "macos", not(test)))]
                    if shell.workspace.preferences.close_to_tray
                        && shell.workspace.preferences.mono_menu_bar_icon
                        && shell
                            .monos
                            .as_ref()
                            .is_some_and(|m| !m.read(cx).roster.monos.is_empty())
                        && !shell.unsaved_files(cx)
                    {
                        crate::appkit::hide(window);
                        return false;
                    }
                    if shell.unsaved_files(cx) {
                        shell.request_quit(window, cx);
                        false
                    } else {
                        true
                    }
                })
                .unwrap_or(true)
        });
        self.observations
            .push(cx.observe_window_bounds(window, |this, window, cx| {
                this.save_window_state(window, cx);
                this.close_preview(cx);
                this.sync(window, cx);
            }));
        self.observations
            .push(cx.observe_window_appearance(window, |this, window, cx| {
                this.sync_theme(window, cx);
            }));
        let own = cx.entity();
        self.observations
            .push(cx.observe_in(&own, window, |this, _, window, cx| this.sync(window, cx)));
        self.sync(window, cx);
    }

    pub(super) fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.probe.agents += 1;
        }
        self.keep_visible_idle_agents(cx);
        self.sync_ui_scale(window, cx);
        self.sync_window_facts(window, cx);
        self.sync_theme(window, cx);
        self.sync_settings_cached(cx);
        self.sync_notice_focus(window, cx);
        if self.mono_panes_unsettled(cx) {
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |this, cx| this.settle_mono_panes(window, cx));
            });
        }
        if self.sidebar_peek.is_some() && !self.peek_available() {
            self.drop_peek();
        }
        self.sync_folder_picker(window, cx);
        self.refit_sidebar_to_room(window, cx);
        self.ensure_right_panel(window, cx);
        self.sync_terminals(cx);
        let poll_git = self.window_active && !self.mono_active(cx);
        self.git.update(cx, |git, cx| {
            git.set_polling(poll_git && git.available(), cx)
        });
        self.sync_panel_chrome(cx);
    }

    /// What the window says about its size and chrome. Layout reads these, so
    /// render takes them again; the syncs need them current too.
    pub(super) fn read_window_facts(&mut self, window: &Window, cx: &App) {
        self.viewport_width = window.viewport_size().width.as_f32();
        self.viewport_height = window.viewport_size().height.as_f32();
        // Native fullscreen transitions resize the window, which lands here.
        self.fullscreen = window.is_fullscreen();
        self.window_controls = corner_controls_width(window);
        // The corner's tools share the panel's header with client-drawn
        // window controls, so the panel keeps room for both. A Mono's icon
        // tabs need 252px (`corner_room`).
        let tools = if self.window_controls > 0. && self.mono_active(cx) {
            252.
        } else {
            crate::right_panel::WIDTH_MIN
        };
        self.right_panel_min = tools + self.window_controls;
    }

    fn sync_window_facts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.read_window_facts(window, cx);
        #[cfg(target_os = "linux")]
        {
            let client = matches!(
                window.window_decorations(),
                gpui::Decorations::Client { .. }
            );
            if self.client_decorations != client {
                self.client_decorations = client;
                self.invalidate_chrome(cx);
            }
        }
    }

    /// Rebuilds the paint tokens and the window's backdrop from the
    /// preferences, the project's colors and the system appearance. A blend
    /// toward another project's colors steps once per frame until it ends.
    pub(super) fn sync_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.probe.theme += 1;
        }
        let p = &self.workspace.preferences;
        let system_light = matches!(
            cx.window_appearance(),
            gpui::WindowAppearance::Light | gpui::WindowAppearance::VibrantLight
        );
        let project = &self.workspace.project;
        let animate = !cx.reduce_motion()
            && self
                .theme_project
                .as_ref()
                .is_some_and(|previous| previous != project);
        let project_theme = self
            .workspace
            .project_appearance
            .get(project)
            .and_then(|a| a.theme.as_ref());
        // Repainting bypasses cached views, so every surface follows the blend.
        if configure_project(&p.theme_input(), project_theme, system_light, animate) {
            cx.refresh_windows();
        }
        if self.theme_project.as_ref() != Some(project) {
            self.theme_project = Some(project.clone());
        }
        let glass = window_glass(p.theme_mode(), system_light);
        if self.window_glass != Some(glass) {
            self.window_glass = Some(glass);
            window.set_background_appearance(crate::theme::window_backdrop(glass));
        }
        if tweening() && !self.theme_stepping {
            self.theme_stepping = true;
            let this = cx.weak_entity();
            window.on_next_frame(move |window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.theme_stepping = false;
                    this.sync_theme(window, cx);
                });
            });
            window.request_animation_frame();
        }
    }

    pub(super) fn sync_settings_cached(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.settings.clone() else {
            return;
        };
        let mobile = view.read(cx).mobile_status();
        self.push_settings(view, mobile, cx);
    }

    /// Pushes the context and preferences to an open Settings, polling the
    /// mobile host for its status.
    pub(super) fn sync_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.settings.clone() {
            let mobile = self.mobile_status();
            self.push_settings(view, mobile, cx);
        }
    }

    fn push_settings(
        &mut self,
        view: Entity<SettingsView>,
        mobile: Option<monocode_core::mobile::Status>,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        {
            self.probe.settings += 1;
        }
        let context = self.settings_context(mobile, cx);
        let prefs = self.workspace.preferences.clone();
        let in_nav = self.workspace.classic_layout || self.settings_nav_visible;
        view.update(cx, |v, cx| {
            v.set_context(context, cx);
            v.set_preferences(&prefs, cx);
            v.set_search_in_nav(in_nav, cx);
        });
    }

    fn sync_folder_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((id, anchor)) = self.pending_folder.take()
            && self.workspace.active == Some(id)
            && self.sessions.contains_key(&id)
        {
            self.open_folder_picker(id, anchor, window, cx);
        }
        if let Some(open) = &self.folder_picker
            && (self.workspace.active != Some(open.session)
                || self.settings.is_some()
                || self.app_view_open())
        {
            self.folder_picker = None;
        }
    }

    /// Terminals show while their project's dock does; the dock's tabs of a
    /// restored project start their shells once it is shown.
    fn sync_terminals(&mut self, cx: &mut Context<Self>) {
        let project = self.workspace.project.clone();
        // Touching a terminal redraws the window on its output, so they are
        // only touched when what they show changes.
        let shown = (
            project.clone(),
            self.app_view_open(),
            self.terminals
                .values()
                .flatten()
                .map(|terminal| terminal.entity_id())
                .collect::<Vec<_>>(),
        );
        if self.terminals_shown.as_ref() != Some(&shown) {
            for (path, live) in &self.terminals {
                let shown = *path == project && !self.app_view_open();
                for terminal in live {
                    terminal.update(cx, |t, cx| t.set_visible(shown, cx));
                }
            }
            self.terminals_shown = Some(shown);
        }
        // Shells start only once their dock or panel tab shows, not while
        // Settings, the search page or a Mono covers the workspace.
        if self.app_view_open()
            || self.settings.is_some()
            || self.search_page()
            || self.mono_active(cx)
        {
            return;
        }
        if self.terminal_in_panel(cx) {
            if self.right_panel_shown(cx) && self.panel_terminal_shown(cx) {
                self.ensure_panel_terminal(cx);
            }
            return;
        }
        let sliding = self
            .dock_slide
            .as_ref()
            .is_some_and(|(slid, _)| *slid == project);
        if self
            .workspace
            .docks
            .get(&project)
            .is_some_and(|dock| dock.open || sliding)
        {
            self.ensure_terminals(&project, cx);
        }
    }

    /// The setters a panel, the search page and the Monos pane expose for
    /// the chrome around them.
    fn sync_panel_chrome(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.right_panel.clone() {
            let classic = self.workspace.boxy_layout();
            let tab_width = self.project_tabs_width(cx);
            let show_excluded = self.workspace.preferences.show_excluded_files;
            panel.update(cx, |p, cx| {
                p.set_top_inset(if classic { TITLE_BAR_HEIGHT } else { 0. }, cx);
                p.set_tab_width(tab_width, cx);
                p.set_show_excluded(show_excluded, cx);
            });
        }
        if let Some(search) = &self.app_search {
            let original = self.workspace.classic_layout.then(|| {
                if self.workspace.project_rail_open {
                    12.
                } else {
                    self.strip_lead(cx) + 6.
                }
            });
            search
                .view
                .update(cx, |search, cx| search.set_original_header(original, cx));
        }
        if let Some(monos) = self.monos.clone() {
            let classic = self.workspace.classic_layout;
            monos.update(cx, |monos, cx| monos.set_original_chrome(classic, cx));
            let details = monos.read(cx).details.clone();
            let inset = if self.workspace.boxy_layout() && !self.workspace.classic_layout {
                TITLE_BAR_HEIGHT
            } else {
                0.
            };
            details.update(cx, |view, cx| view.set_top_inset(inset, cx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Section;
    use crate::shell::tests::window;
    use gpui::TestAppContext;

    fn frames(cx: &mut TestAppContext, count: usize) {
        for _ in 0..count {
            cx.refresh().unwrap();
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn a_drawn_frame_runs_none_of_the_syncs(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, window, cx| {
                shell.open_settings(Section::General, window, cx)
            })
            .unwrap();
        frames(cx, 3);
        let ran = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, cx| {
                    let monos = shell.monos.as_ref().unwrap().read(cx).status_syncs;
                    let probe = &shell.probe;
                    (probe.agents, probe.theme, probe.settings, monos)
                })
                .unwrap()
        };
        let before = ran(cx);
        frames(cx, 5);
        assert_eq!(
            ran(cx),
            before,
            "idle agents, theme, settings and the menu bar status follow state, not frames"
        );
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        let notified = ran(cx);
        assert_eq!(notified.0, before.0 + 1);
        assert_eq!(notified.2, before.2 + 1);
    }

    #[gpui::test]
    fn a_theme_change_reaches_the_tokens_before_any_frame(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let light = |cx: &mut TestAppContext, theme: &str| {
            window
                .update(cx, |shell, _, cx| {
                    shell.update_preferences(cx, |p| p.theme = theme.into());
                    cx.notify();
                })
                .unwrap();
            crate::theme::is_light()
        };
        assert!(light(cx, "light"));
        assert!(!light(cx, "dark"));
    }

    #[gpui::test]
    fn settings_follow_the_shell_without_a_frame(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, window, cx| {
                shell.open_settings(Section::General, window, cx)
            })
            .unwrap();
        window
            .update(cx, |shell, _, cx| {
                shell.quick.error = Some("no quick composer".into());
                cx.notify();
            })
            .unwrap();
        let shown = window
            .update(cx, |shell, _, cx| {
                shell
                    .settings
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .context()
                    .quick_error
                    .clone()
            })
            .unwrap();
        assert_eq!(shown.as_deref(), Some("no quick composer"));
    }

    #[gpui::test]
    fn the_settings_search_text_follows_the_nav_it_sits_in(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, window, cx| {
                shell.workspace.classic_layout = false;
                shell.open_settings(Section::General, window, cx)
            })
            .unwrap();
        let size = |cx: &mut TestAppContext, nav: bool| {
            window
                .update(cx, |shell, _, cx| {
                    shell.settings_nav_visible = nav;
                    cx.notify();
                })
                .unwrap();
            window
                .update(cx, |shell, _, cx| {
                    shell
                        .settings
                        .as_ref()
                        .unwrap()
                        .read(cx)
                        .search_text_size(cx)
                })
                .unwrap()
        };
        assert_eq!(size(cx, true), 14.);
        assert_eq!(size(cx, false), 12.);
        assert_eq!(size(cx, true), 14.);
    }

    #[gpui::test]
    fn the_sidebar_refits_once_the_right_panel_has_slid_shut(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let slide = |cx: &mut TestAppContext, open: bool| {
            window
                .update(cx, |shell, window, cx| {
                    shell.workspace.classic_layout = false;
                    shell.set_right_panel_open(open, window, cx);
                })
                .unwrap();
            frames(cx, 1);
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(2));
            frames(cx, 2);
            window
                .update(cx, |shell, _, cx| {
                    assert!(shell.right_slide.is_none());
                    let room = shell.narrowest_chat(false, cx).round() as i32;
                    (shell.sidebar_fitted_room.map(|(fitted, _)| fitted), room)
                })
                .unwrap()
        };
        let (fitted, room) = slide(cx, true);
        assert_eq!(fitted, Some(room));
        let (fitted, shut) = slide(cx, false);
        assert!(shut > room);
        assert_eq!(fitted, Some(shut), "the room the panel left is fitted");
    }

    #[gpui::test]
    fn a_restored_dock_starts_its_terminals_outside_frames(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/work/monocode").unwrap();
        let mut state = Workspace::default();
        state.add_project("/work/monocode");
        state.open(summary.id);
        let dock = state.docks.entry("/work/monocode".into()).or_default();
        for _ in 0..4 {
            dock.add("/work/monocode".into());
        }
        let saved = serde_json::to_string(&state).unwrap();
        let store = Arc::new(Mutex::new(store));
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
                    shell.terminals.get("/work/monocode").map_or(0, Vec::len)
                })
                .unwrap()
        };
        assert_eq!(started(cx), 4, "the shells start with the window");
        frames(cx, 3);
        window
            .update(cx, |shell, _, _| {
                shell.terminals.clear();
                shell.terminals_shown = None;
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
    }

    #[gpui::test]
    fn a_folder_choice_opens_its_picker_without_a_frame(cx: &mut TestAppContext) {
        let (window, _, active) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.pending_folder = Some((active, Default::default()));
                cx.notify();
            })
            .unwrap();
        let opened = window
            .update(cx, |shell, _, _| {
                (
                    shell.pending_folder.is_none(),
                    shell.folder_picker.is_some(),
                )
            })
            .unwrap();
        assert_eq!(opened, (true, true));
        window
            .update(cx, |shell, window, cx| {
                shell.open_settings(Section::General, window, cx)
            })
            .unwrap();
        let closed = window
            .update(cx, |shell, _, _| shell.folder_picker.is_none())
            .unwrap();
        assert!(closed, "settings put it away");
    }

    #[gpui::test]
    fn a_peek_ends_when_the_sidebar_docks(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let peeking = window
            .update(cx, |shell, _, cx| {
                shell.workspace.classic_layout = false;
                shell.workspace.sidebar_visible = false;
                shell.set_peek(true, cx);
                shell.sidebar_peek.is_some()
            })
            .unwrap();
        assert!(peeking);
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.sidebar_visible = true;
                cx.notify();
            })
            .unwrap();
        let dropped = window
            .update(cx, |shell, _, _| {
                shell.sidebar_peek.is_none() && !shell.peek_animating
            })
            .unwrap();
        assert!(dropped);
    }
}
