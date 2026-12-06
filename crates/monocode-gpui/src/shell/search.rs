use super::{app_views::SurfaceTab, *};
use crate::search::{Event, SearchView, Sources};
use gpui::Focusable;
use monocode_core::search::Target;

pub(super) struct Open {
    pub(super) view: Entity<SearchView>,
    /// Floating command panel rather than a page with its own tab.
    pub(super) panel: bool,
    restore: Option<FocusHandle>,
    _events: Subscription,
}

impl Shell {
    /// Search is open as a page that replaces the workspace.
    pub(super) fn search_page(&self) -> bool {
        self.app_search.as_ref().is_some_and(|s| !s.panel)
    }
    /// The panel floats over whatever is open, like Quick Open, so nothing
    /// underneath is left or rearranged while searching.
    pub(super) fn search_modal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let open = self.app_search.as_ref().filter(|s| s.panel)?;
        let viewport = window.viewport_size();
        let width = 680f32.min(viewport.width.as_f32() - 32.);
        let anchor = Anchor::Point(gpui::point(
            px((viewport.width.as_f32() - width) / 2.),
            px((viewport.height.as_f32() * 0.14).max(32.)),
        ));
        let weak = cx.weak_entity();
        Some(
            div()
                .absolute()
                .size_full()
                .child(crate::modal::scrim("app-search-scrim"))
                .child(
                    popover("app-search-modal", anchor)
                        .modal_surface(self.layout_mode().squared())
                        .width(width)
                        .gap(0.)
                        .priority(80)
                        .on_dismiss(move |window, cx| {
                            let _ = weak.update(cx, |this, cx| this.close_app_search(window, cx));
                        })
                        .child(open.view.clone()),
                )
                .into_any_element(),
        )
    }
    pub(super) fn leave_app_search(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = self.app_search.take() {
            self.saved_search = Some(search.view.read(cx).draft(cx));
        }
    }
    pub(super) fn close_search_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_title_tabs(&[TitleTab::Search], None, window, cx);
    }
    pub(super) fn search_title_tab(
        &self,
        width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        self.surface_title_tab(
            SurfaceTab {
                tab: TitleTab::Search,
                menu: MenuTarget::SearchTab,
                label: "Search",
                icon: "search",
                id: "search-title-tab".into(),
                group: "search-title-tab",
                close_id: "close-search-tab".into(),
                active: self.app_search.is_some(),
            },
            width,
            cx,
        )
    }
    pub(super) fn close_app_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = self.app_search.take() {
            self.saved_search = Some(search.view.read(cx).draft(cx));
            self.update_chat_visibility(cx);
            if let Some(restore) = search.restore {
                window.focus(&restore, cx);
            } else {
                self.focus_active(window, cx);
            }
            if let Some(tab) = self.active_title_tab(cx) {
                self.remember_title_tab(tab);
            }
            self.sync_right_panel(cx);
            self.save(cx);
            self.invalidate_chrome(cx);
            cx.notify();
        }
    }
    pub(super) fn open_app_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = &self.app_search {
            window.focus(&search.view.focus_handle(cx), cx);
            return;
        }
        let panel = self.workspace.preferences.search_panel;
        self.close_menu(cx);
        if panel {
            if self.quick_open.is_some() {
                self.close_quick_open(window, cx);
            }
        } else {
            self.close_preview(cx);
            self.leave_app_views(cx);
            if let Some(monos) = &self.monos {
                monos.update(cx, |m, cx| m.close(cx));
            }
            if self.settings.is_some() {
                self.close_settings(window, cx);
            }
        }
        self.navigation_revision += 1;
        let restore = window.focused(cx);
        let conversations = self
            .sessions
            .live_views()
            .map(|(_, v)| v.clone())
            .chain(
                self.monos
                    .as_ref()
                    .map(|m| m.read(cx).search_conversations())
                    .unwrap_or_default(),
            )
            .collect::<Vec<_>>();
        let mut summaries: HashMap<_, _> = self
            .order
            .iter()
            .filter_map(|&id| {
                self.session_metadata(id, cx)
                    .map(|m| (id, m.summary.clone()))
            })
            .collect();
        summaries.extend(
            conversations
                .iter()
                .map(|s| (s.read(cx).summary().id, s.read(cx).summary().clone())),
        );
        let summaries = summaries.into_values().collect();
        let live = conversations
            .iter()
            // A paged Mono's saved search covers turns not loaded yet.
            .filter(|s| {
                s.read(cx).history_loaded() && s.read(cx).transcript().read(cx).history_complete()
            })
            .map(|s| {
                (
                    s.read(cx).summary().id,
                    s.read(cx).transcript().read(cx).history_snapshot(),
                )
            })
            .collect();
        let cwd = self.working_copy().to_owned();
        let store = self.store.clone();
        let projects = self.workspace.projects().to_vec();
        let recent = self
            .workspace
            .recent_files
            .get(&cwd)
            .cloned()
            .unwrap_or_default();
        let view = cx.new(|cx| {
            SearchView::new(
                cwd,
                store,
                Sources {
                    summaries,
                    live,
                    projects,
                    recent,
                    classic: self.layout_mode().squared(),
                    panel,
                    logos: self
                        .appearances
                        .read(cx)
                        .all()
                        .iter()
                        .filter_map(|(path, a)| a.logo.clone().map(|logo| (path.clone(), logo)))
                        .collect(),
                },
                cx,
            )
        });
        if let Some(draft) = self.saved_search.clone() {
            view.update(cx, |v, cx| v.restore_draft(draft, cx));
        }
        let events = cx.subscribe_in(
            &view,
            window,
            |this, _, event: &Event, window, cx| match event {
                Event::Close => this.close_app_search(window, cx),
                Event::Open(target, query) => {
                    this.close_app_search(window, cx);
                    match target {
                        Target::Conversation(id) => this.open_search_session(*id, None, window, cx),
                        Target::Message { session, row } => this.open_search_session(
                            *session,
                            Some((*row, query.clone())),
                            window,
                            cx,
                        ),
                        Target::File { path, location } => {
                            let cwd = this.working_copy().to_owned();
                            this.open_review(
                                crate::review::ReviewTab::File {
                                    cwd,
                                    path: path.clone(),
                                },
                                window,
                                cx,
                            );
                            if let Some((line, column)) = location
                                && let Some(pane) = this.active_review(cx)
                            {
                                pane.update(cx, |p, cx| {
                                    p.navigate_file(*line as usize, *column as usize, cx)
                                });
                            }
                        }
                        Target::Project(path) => this.select_project(path.clone(), window, cx),
                    }
                }
            },
        );
        window.focus(&view.focus_handle(cx), cx);
        self.app_search = Some(Open {
            view,
            panel,
            restore,
            _events: events,
        });
        if panel {
            cx.notify();
            return;
        }
        self.remember_title_tab(TitleTab::Search);
        self.reveal_active_tab(cx);
        self.update_chat_visibility(cx);
        self.sync_right_panel(cx);
        self.save(cx);
        self.invalidate_chrome(cx);
        cx.notify();
    }
    fn open_search_session(
        &mut self,
        id: i64,
        jump: Option<(usize, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.ensure_session(id, cx) {
            self.open(id, window, cx);
            if let Some((row, query)) = jump {
                view.update(cx, |v, cx| v.reveal_search(row, query, cx));
            }
            return;
        }
        if let Some(monos) = &self.monos
            && let Some(view) = monos.update(cx, |m, cx| m.open_search_session(id, window, cx))
        {
            if let Some((row, query)) = jump {
                view.update(cx, |v, cx| v.reveal_search(row, query, cx));
            }
            return;
        }
        let store = self.store.clone();
        let revision = self.navigation_revision;
        let work = cx.background_executor().spawn(async move {
            locked(&store)?
                .session(id)?
                .ok_or_else(|| "Conversation no longer exists".to_owned())
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.navigation_revision != revision {
                    return;
                }
                match result {
                    Ok(summary) => {
                        this.add(summary, cx);
                        this.open(id, window, cx);
                        if let Some((row, query)) = jump
                            && let Some(view) = this.sessions.view(id).cloned()
                        {
                            view.update(cx, |v, cx| v.reveal_search(row, query, cx));
                        }
                    }
                    Err(error) => {
                        this.error = Some(error);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    pub(super) fn sync_mono_search(&mut self, cx: &mut Context<Self>) {
        if self.app_search.is_none() {
            return;
        }
        let views = self
            .monos
            .as_ref()
            .map(|m| m.read(cx).search_conversations())
            .unwrap_or_default();
        for view in &views {
            self.sync_search_view(view, cx);
        }
    }
    pub(super) fn sync_search_session(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Some(view) = self.sessions.view(id).cloned() {
            self.sync_search_view(&view, cx);
        }
    }
    /// Gives an open search the session's loaded history.
    pub(super) fn sync_search_view(&mut self, view: &Entity<Conversation>, cx: &mut Context<Self>) {
        let Some(search) = &self.app_search else {
            return;
        };
        #[cfg(test)]
        {
            self.probe.search_syncs += 1;
        }
        let session = view.read(cx);
        let transcript = session.transcript().read(cx);
        if !transcript.history_complete() {
            return;
        }
        let summary = session.summary().clone();
        let rows = transcript.history_snapshot();
        search
            .view
            .update(cx, |v, cx| v.update_session(summary, rows, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input;
    use gpui::TestAppContext;
    use monocode_core::search::Scope;
    #[gpui::test]
    fn app_search_restores_draft_and_opens_cross_project_result(cx: &mut TestAppContext) {
        cx.update(|cx| {
            input::bind(cx);
            super::super::bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, a, b) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                let input = shell.sessions[&b].read(cx).input().clone();
                input.update(cx, |i, cx| i.set_text("preserve this draft".into(), cx));
                w.focus(&input.focus_handle(cx), cx);
                shell.sessions[&a].update(cx, |v, _| {
                    v.summary_mut().title = "Needle conversation".into()
                });
                shell.open_app_search(w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        window
            .update(cx, |shell, w, cx| {
                let view = &shell.app_search.as_ref().unwrap().view;
                assert!(view.focus_handle(cx).is_focused(w));
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "escape");
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert!(shell.app_search.is_none());
                let input = &shell.sessions[&b].read(cx).input();
                assert_eq!(input.read(cx).text(), "preserve this draft");
                assert!(input.focus_handle(cx).is_focused(w));
                shell.open_app_search(w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_input(window.into(), "Needle");
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.app_search.is_none());
                assert_eq!(shell.workspace.active, Some(a));
                assert_eq!(shell.workspace.project, "/work/another-project");
                assert_eq!(
                    shell.sessions[&b].read(cx).input().read(cx).text(),
                    "preserve this draft"
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn search_shares_loaded_transcripts_instead_of_copying_them(cx: &mut TestAppContext) {
        let (window, a, b) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(a, w, cx);
                shell.open(b, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                let transcript = shell.sessions[&a].read(cx).transcript().clone();
                assert!(!transcript.read(cx).history_rows().is_empty());
                // The transcript and the copy in hand.
                assert_eq!(
                    Arc::strong_count(&transcript.read(cx).history_snapshot()),
                    2
                );
                shell.open_app_search(w, cx);
                assert_eq!(
                    Arc::strong_count(&transcript.read(cx).history_snapshot()),
                    3,
                    "search holds the transcript's rows, not a copy of them"
                );
                shell.sync_search_session(a, cx);
                assert_eq!(
                    Arc::strong_count(&transcript.read(cx).history_snapshot()),
                    3
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn app_search_shares_tab_sizing_order_cycle_and_close(cx: &mut TestAppContext) {
        cx.update(|cx| {
            input::bind(cx);
            super::super::bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, _, _) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, w, cx| {
                for _ in 0..10 {
                    let summary = locked(&shell.store)
                        .unwrap()
                        .create("codex", &shell.workspace.project)
                        .unwrap();
                    let id = summary.id;
                    shell.add(summary, cx);
                    shell.open(id, w, cx);
                }
                shell.open_app_search(w, cx);
                assert_eq!(shell.visible_tabs(cx).last(), Some(&TitleTab::Search));
                assert_eq!(shell.active_title_tab(cx), Some(TitleTab::Search));
            })
            .unwrap();
        cx.run_until_parked();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let strip = visual.debug_bounds("title-tab-strip").unwrap();
        let search = visual.debug_bounds("search-title-tab").unwrap();
        let new = visual.debug_bounds("new-tab").unwrap();
        assert!(
            new.right() <= strip.right(),
            "Search and every session must fit before the new-tab button"
        );
        assert!(search.right() <= new.left());
        assert!(
            new.left() - search.right() <= px(4.5),
            "Search uses the same 2px gap and button margin"
        );
        assert_eq!(search.size.width, px(SELECTED_TAB_MIN_WIDTH));
        window
            .update(visual, |shell, w, cx| {
                assert_eq!(shell.tabs.scroll().max_offset().x, px(0.));
                shell.cycle(-1, w, cx);
                assert!(shell.app_search.is_none());
                assert!(matches!(
                    shell.active_title_tab(cx),
                    Some(TitleTab::Session(_))
                ));
                shell.cycle(1, w, cx);
                assert!(shell.app_search.is_some());
                shell.reorder_title_tab(&TitleTab::Search, 0, cx);
                assert_eq!(shell.visible_tabs(cx).first(), Some(&TitleTab::Search));
                shell.run_title_tab_menu(TitleTab::Search, "right", w, cx);
                assert_eq!(shell.visible_tabs(cx), vec![TitleTab::Search]);
                assert!(shell.app_search.is_some());
                shell.close_search_tab(w, cx);
                assert!(!shell.workspace.title_order().contains(&TitleTab::Search));
                assert!(shell.app_search.is_none() && shell.saved_search.is_none());
            })
            .unwrap();
        visual.run_until_parked();
    }
    #[gpui::test]
    fn search_panel_preference_floats_over_the_workspace_without_a_tab(cx: &mut TestAppContext) {
        cx.update(|cx| {
            input::bind(cx);
            super::super::bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, _, active) = crate::shell::tests::window(cx);
        let tabs = window
            .update(cx, |shell, w, cx| {
                assert!(
                    !shell.workspace.preferences.search_panel,
                    "search opens as a page by default"
                );
                shell.workspace.preferences.search_panel = true;
                let tabs = shell.visible_tabs(cx);
                shell.open_app_search(w, cx);
                tabs
            })
            .unwrap();
        cx.run_until_parked();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("app-search").is_some());
        assert!(visual.debug_bounds("title-tab-strip").is_some());
        window
            .update(visual, |shell, _, cx| {
                assert!(!shell.search_page());
                assert_eq!(shell.visible_tabs(cx), tabs);
                assert!(!shell.workspace.title_order().contains(&TitleTab::Search));
                assert_eq!(shell.active_title_tab(cx), Some(TitleTab::Session(active)));
            })
            .unwrap();
        visual.simulate_input("scope query");
        for (keystroke, expected_scope) in [
            ("tab", Scope::Conversations),
            ("tab", Scope::Files),
            ("tab", Scope::Projects),
            ("tab", Scope::All),
            ("shift-tab", Scope::Projects),
            ("shift-tab", Scope::Files),
            ("shift-tab", Scope::Conversations),
            ("shift-tab", Scope::All),
        ] {
            visual.simulate_keystrokes(keystroke);
            window
                .update(visual, |shell, window, cx| {
                    let search = &shell.app_search.as_ref().unwrap().view;
                    assert_eq!(
                        search.read(cx).draft(cx),
                        ("scope query".into(), expected_scope)
                    );
                    assert!(search.focus_handle(cx).is_focused(window));
                })
                .unwrap();
        }
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert!(shell.app_search.is_none());
                assert!(shell.saved_search.is_some());
                // Switching back to the page style takes effect on the next open.
                shell.workspace.preferences.search_panel = false;
                shell.open_app_search(w, cx);
                assert!(shell.search_page());
                assert_eq!(shell.active_title_tab(cx), Some(TitleTab::Search));
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_mono_rename_leaves_the_open_search_alone_but_a_roster_change_resyncs_it(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let manager = window
            .update(cx, |shell, w, cx| {
                let manager = shell.mono_manager();
                manager.update(cx, |m, cx| m.create(Vec::new(), w, cx));
                manager
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| shell.open_app_search(w, cx))
            .unwrap();
        cx.run_until_parked();
        let syncs = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |shell, _| shell.probe.search_syncs)
                .unwrap()
        };
        let before = syncs(cx);
        manager.update(cx, |_, cx| cx.emit(crate::monos::Changed::Label));
        cx.run_until_parked();
        assert_eq!(syncs(cx), before);
        manager.update(cx, |_, cx| cx.emit(crate::monos::Changed::Roster));
        cx.run_until_parked();
        assert!(syncs(cx) > before);
    }

    #[gpui::test]
    fn a_mono_chat_change_gives_search_only_that_chat(cx: &mut TestAppContext) {
        let (window, a, _) = crate::shell::tests::window(cx);
        let before = window
            .update(cx, |shell, w, cx| {
                shell.open_app_search(w, cx);
                shell.probe.search_syncs
            })
            .unwrap();
        window
            .update(cx, |shell, _, cx| {
                let chat = shell.sessions[&a].clone();
                shell
                    .mono_manager()
                    .update(cx, |_, cx| cx.emit(crate::monos::Changed::Chat(chat)));
            })
            .unwrap();
        cx.run_until_parked();
        let after = window
            .read_with(cx, |shell, _| shell.probe.search_syncs)
            .unwrap();
        assert_eq!(after, before + 1);
    }
}
