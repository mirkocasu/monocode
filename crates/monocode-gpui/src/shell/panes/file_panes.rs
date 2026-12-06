//! File panes share the session pane tree and title strip. Moving a pane
//! transfers its entity, preserving dirty documents, selection and scroll.
use super::{DragSource, PaneDrag};
use crate::{
    motion::slide::PaneSlide,
    pane_layout::{Edge, Rect},
    shell::Shell,
    workspace::TitleTab,
};
use gpui::prelude::*;
use gpui::{App, Context, Entity, Pixels, Point, Window};

impl Shell {
    pub(in crate::shell) fn review_state<'a>(
        &'a self,
        id: i64,
        cx: &'a App,
    ) -> Option<&'a crate::review::ReviewState> {
        self.reviews
            .get(&id)
            .map(|r| r.read(cx).state())
            .or_else(|| self.workspace.review_state(id))
    }

    pub(in crate::shell) fn non_empty_review_state<'a>(
        &'a self,
        id: i64,
        cx: &'a App,
    ) -> Option<&'a crate::review::ReviewState> {
        self.review_state(id, cx).filter(|r| !r.tabs.is_empty())
    }

    pub(in crate::shell) fn independent_file_pane(
        &mut self,
        id: i64,
        cx: &mut Context<Self>,
    ) -> Option<i64> {
        let pane = self.take_review_pane(id, cx)?;
        self.workspace.open(pane);
        Some(pane)
    }

    /// On a committed chat drop, leave its file surface in the original
    /// layout slot and give the existing conversation its own movable pane.
    pub(in crate::shell) fn separate_session_review(
        &mut self,
        id: i64,
        cx: &mut Context<Self>,
    ) -> Option<i64> {
        if self.review_state(id, cx)?.chat_hidden {
            return None;
        }
        let pane = self.take_review_pane(id, cx)?;
        self.workspace.swap_session(id, pane);
        self.workspace.open(id);
        Some(pane)
    }

    /// A chat can be dropped on its attached file, but never on itself.
    pub(in crate::shell) fn session_review_hit(
        &self,
        id: i64,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<Edge> {
        let state = self.review_state(id, cx)?;
        if state.chat_hidden {
            return None;
        }
        let bounds = self.panes.split_bounds.get(&id)?.get()?;
        let width = bounds.size.width.as_f32();
        let rect = Rect {
            x: width * (1. - state.ratio),
            y: 0.,
            w: width * state.ratio,
            h: bounds.size.height.as_f32(),
        };
        let x = (position.x - bounds.left()).as_f32();
        let y = (position.y - bounds.top()).as_f32();
        (bounds.contains(&position) && x >= rect.x)
            .then(|| crate::pane_layout::edge_from_point(x, y, rect))
    }

    fn take_review_pane(&mut self, id: i64, cx: &mut Context<Self>) -> Option<i64> {
        if self.workspace.is_review_pane(id)
            || self.review_state(id, cx).is_some_and(|r| r.chat_hidden)
        {
            return Some(id);
        }
        let review = self.reviews.remove(&id)?;
        self.review_slide = None;
        review.update(cx, |r, cx| {
            r.set_deferred(false, cx);
            r.set_chat_hidden(true, cx);
        });
        let state = review.read(cx).state().clone();
        let pane = self.workspace.allocate_review_pane(id, state);
        self.reviews.insert(pane, review);
        Some(pane)
    }

    pub(in crate::shell) fn review_for(
        &mut self,
        id: i64,
        cx: &mut Context<Self>,
    ) -> Option<Entity<crate::review::ReviewPane>> {
        if let Some(review) = self.reviews.get(&id) {
            return Some(review.clone());
        }
        let state = self.workspace.review_state(id)?.clone();
        if state.tabs.is_empty() {
            self.workspace.remove_review(id);
            return None;
        }
        Some(self.make_review(id, state, cx))
    }
    pub(in crate::shell) fn make_review(
        &mut self,
        id: i64,
        state: crate::review::ReviewState,
        cx: &mut Context<Self>,
    ) -> Entity<crate::review::ReviewPane> {
        use crate::review::ReviewEvent;
        let git = self.git.clone();
        let window_active = self.window_active && !self.mono_active(cx);
        let review = cx.new(|cx| {
            let mut pane = crate::review::ReviewPane::new(git, state, cx);
            pane.pane_draggable = true;
            pane.set_window_active(window_active, cx);
            pane
        });
        cx.subscribe(&review, move |this, review, event: &ReviewEvent, cx| {
            let Some(id) = this
                .reviews
                .iter()
                .find_map(|(id, pane)| (pane == &review).then_some(*id))
            else {
                return;
            };
            match event {
                ReviewEvent::Changed => {
                    let state = review.read(cx).state().clone();
                    // A closed last tab never comes back as an empty pane.
                    if state.tabs.is_empty() {
                        return;
                    }
                    this.workspace.set_review(id, state);
                    this.repaint_chrome(cx);
                    this.save(cx);
                }
                ReviewEvent::Comment(text) => {
                    let owner = this.workspace.session_for_pane(id);
                    this.add_to_chat(owner, text, cx);
                }
                ReviewEvent::Empty => this.close_review(id, cx),
                ReviewEvent::DragPane(position) => {
                    this.tabs.cancel_drag();
                    this.pane_drag = Some(PaneDrag {
                        source: DragSource::Review(id),
                        start: *position,
                        position: *position,
                        active: false,
                        over: None,
                        insert: None,
                    });
                }
            }
            cx.notify();
        })
        .detach();
        self.reviews.insert(id, review.clone());
        review
    }
    /// Opens a changes or commit review in the active tab; the pane slides in
    /// beside the chat when it is new.
    pub(in crate::shell) fn open_review(
        &mut self,
        tab: crate::review::ReviewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_review_with_preview(tab, None, window, cx);
    }
    /// Explorer search previews reuse a clean file tab; explicit opens keep it.
    pub(in crate::shell) fn open_review_with_preview(
        &mut self,
        tab: crate::review::ReviewTab,
        pin: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let crate::review::ReviewTab::File { cwd, path } = &tab {
            let recent = self.workspace.recent_files.entry(cwd.clone()).or_default();
            recent.retain(|old| old != path);
            recent.insert(0, path.clone());
            recent.truncate(30);
        }
        // Closing a title tab retains its pane, like a conversation tab.
        // Reopening one of its files must recover the existing dirty editor.
        let project = self.workspace.project.clone();
        let retained = self.workspace.review_panes().find_map(|(pane, _)| {
            (self.workspace.tab_of(pane).is_none()
                && self.pane_in_project_scope(pane, &project, cx)
                && self
                    .review_state(pane, cx)
                    .is_some_and(|r| r.tabs.iter().any(|existing| existing.same_tab(&tab))))
            .then_some(pane)
        });
        if let Some(pane) = retained {
            self.open_file_pane(pane, window, cx);
        }
        let Some(id) = self.workspace.active else {
            return;
        };
        let review = match self.review_for(id, cx) {
            Some(review) => review,
            None => {
                let review = self.make_review(id, Default::default(), cx);
                if !cx.reduce_motion() {
                    let ratio = review.read(cx).state().ratio;
                    let distance = self.split_width() * ratio;
                    let previous = self
                        .review_slide
                        .take()
                        .filter(|(sid, _, _)| *sid == id)
                        .map(|(_, slide, _)| slide);
                    let slide =
                        PaneSlide::toward(previous, 0., ratio, distance, crate::motion::now(cx));
                    self.review_slide = Some((id, slide, review.clone()));
                }
                review
            }
        };
        let entering = self
            .review_slide
            .as_ref()
            .is_some_and(|(sid, slide, _)| *sid == id && slide.opening());
        review.update(cx, |r, cx| {
            r.set_deferred(entering, cx);
            if let Some(pin) = pin {
                r.open_file(tab, pin, cx);
            } else {
                r.open(tab, cx);
            }
            r.set_visible(true, cx);
        });
        self.review_focused = true;
        review.update(cx, |r, cx| r.focus_active(window, cx));
        self.fit_sidebar(cx);
        cx.notify();
    }
    /// The pane's last tab closed: it slides out, and a tab without its
    /// chat closes with it.
    pub(in crate::shell) fn close_review(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(review) = self.reviews.remove(&id) else {
            return;
        };
        review.update(cx, |r, cx| r.cache_closed(cx));
        let (chat_hidden, ratio) = {
            let state = review.read(cx).state();
            (state.chat_hidden, state.ratio)
        };
        self.workspace.remove_review(id);
        if self.workspace.active == Some(id) {
            self.review_focused = false;
            if !chat_hidden {
                // The closing pane stays mounted for its slide-out. Move focus
                // before it disappears, rather than leaving keys in its editor.
                self.pending_composer_focus = Some(self.workspace.session_for_pane(id));
            }
        }
        if chat_hidden {
            // The event has no Window; use the title tabs' close path once
            // it is available, including project and focus restoration.
            cx.spawn(async move |this, cx| {
                let _ = this.update_in(cx, |this, window, cx| {
                    let Some(tab) = this.workspace.tab_of(id) else {
                        return;
                    };
                    if this.reviews.contains_key(&id) {
                        return;
                    }
                    if this.workspace.is_split(tab) {
                        this.close_pane(id, window, cx);
                    } else {
                        this.close_tabs(&[id], None, window, cx);
                    }
                });
            })
            .detach();
        } else if !cx.reduce_motion() && self.workspace.active == Some(id) {
            let distance = self.split_width() * ratio;
            let previous = self
                .review_slide
                .take()
                .filter(|(sid, _, _)| *sid == id)
                .map(|(_, slide, _)| slide);
            let slide = PaneSlide::toward(previous, ratio, 0., distance, crate::motion::now(cx));
            self.review_slide = Some((id, slide, review));
        }
        self.fit_sidebar(cx);
        self.repaint_chrome(cx);
        self.save(cx);
        cx.notify();
    }

    pub(in crate::shell) fn open_file_pane(
        &mut self,
        id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owner = self.workspace.session_for_pane(id);
        if self.deleting.contains(&owner) {
            return;
        }
        let Some(session) = self.ensure_session(owner, cx) else {
            return;
        };
        self.workspace.project = session.read(cx).summary().cwd.clone();
        if let Some(monos) = &self.monos {
            monos.update(cx, |m, cx| m.close(cx));
        }
        self.navigation_revision += 1;
        self.leave_app_views(cx);
        self.close_preview(cx);
        self.workspace.open(id);
        self.workspace
            .project_focus
            .insert(self.workspace.project.clone(), id);
        self.record_worktree_session(id, cx);
        self.history.record(id);
        self.review_focused = true;
        if let Some(review) = self.review_for(id, cx) {
            review.update(cx, |r, cx| r.focus_active(window, cx));
        }
        self.remember_title_tab(TitleTab::Session(self.workspace.tab_of(id).unwrap()));
        self.reveal_active_tab(cx);
        self.reconcile_navigation(cx);
        cx.notify();
    }

    /// `(chat_hidden, editor_focused)` for the active file pane, for cross-module tests.
    #[cfg(test)]
    pub(crate) fn active_file_pane_status_for_test(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(bool, bool)> {
        let pane = self.workspace.active?;
        let review = self.reviews.get(&pane)?;
        let chat_hidden = review.read(cx).state().chat_hidden;
        let focused = review.read(cx).active_editor().is_some_and(|editor| {
            gpui::Focusable::focus_handle(editor.read(cx), cx).contains_focused(window, cx)
        });
        Some((chat_hidden, focused))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pane_layout::Edge,
        shell::{Shell, bind_keys, panes::PaneTarget},
        store::locked,
        workspace::{TitleTab, Workspace},
    };
    use gpui::Focusable;
    use gpui::{MouseButton, px};

    use crate::{
        review::ReviewTab,
        shell::{scratch_dir::ScratchDir, tests::window},
    };
    use gpui::{EntityInputHandler, TestAppContext, VisualTestContext, point};

    #[gpui::test]
    fn mono_file_link_opens_visible_editor_and_preserves_its_chat(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let folder = ScratchDir::new("mono-file-link");
        let path = folder.join("README.md").to_string_lossy().into_owned();
        std::fs::write(&path, "# Heading\nsecond line\nthird line\n").unwrap();
        let project = folder.to_string_lossy().into_owned();
        window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(vec![project], w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        let (mono, chat) = window
            .update(cx, |shell, _, cx| {
                assert!(shell.mono_active(cx));
                let mono = shell.active_title_tab(cx).unwrap();
                let chat = shell.mono_manager().read(cx).chat().unwrap();
                chat.read(cx).input().clone().update(cx, |input, cx| {
                    input.set_text("Keep my Mono draft".into(), cx)
                });
                (mono, chat)
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("mono-composer").is_some(),
            "the action starts in the visible Mono"
        );
        window
            .update(visual, |_, w, cx| {
                w.dispatch_action(
                    Box::new(crate::file_editor::OpenPath(format!("{path}:2:3"))),
                    cx,
                );
            })
            .unwrap();
        visual.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("review-tab-strip").is_some(),
            "the file pane is rendered"
        );
        assert!(visual.debug_bounds("mono-composer").is_none());
        let (pane, editor) = window
            .update(visual, |shell, w, cx| {
                assert!(!shell.mono_active(cx));
                let pane = shell.workspace.active.unwrap();
                assert_ne!(pane, session, "the file has its own title tab");
                assert_eq!(shell.workspace.session_for_pane(pane), session);
                assert!(shell.visible_tabs(cx).contains(&mono));
                assert!(shell.visible_tabs(cx).contains(&TitleTab::Session(session)));
                let review = shell.active_review(cx).unwrap();
                assert!(review.read(cx).state.chat_hidden);
                let editor = review
                    .read(cx)
                    .active_editor()
                    .expect("the file editor is mounted");
                assert_eq!(editor.read(cx).path, path);
                assert!(
                    editor.read(cx).focus_handle(cx).contains_focused(w, cx),
                    "focus is inside the visible editor"
                );
                assert_eq!(
                    editor.read(cx).input.read(cx).selection_range(),
                    12..12,
                    "line and column survive navigation"
                );
                editor.read(cx).input.clone().update(cx, |input, cx| {
                    input.replace_text_in_range(None, "unsaved", w, cx)
                });
                shell.open_title_tab(&mono, w, cx);
                (pane, editor)
            })
            .unwrap();
        visual.run_until_parked();
        assert!(visual.debug_bounds("mono-composer").is_some());
        window
            .update(visual, |shell, w, cx| {
                assert_eq!(shell.active_title_tab(cx), Some(mono.clone()));
                let restored = shell.mono_manager().read(cx).chat().unwrap();
                assert_eq!(
                    restored, chat,
                    "the original live Mono conversation is retained"
                );
                assert_eq!(
                    restored.read(cx).input().read(cx).text().as_ref(),
                    "Keep my Mono draft"
                );
                assert!(restored.read(cx).input().focus_handle(cx).is_focused(w));
                w.dispatch_action(Box::new(crate::file_editor::OpenPath(path.clone())), cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert_eq!(shell.workspace.active, Some(pane));
                let reopened = shell
                    .active_review(cx)
                    .unwrap()
                    .read(cx)
                    .active_editor()
                    .unwrap();
                assert_eq!(
                    reopened, editor,
                    "reopening keeps the existing dirty editor"
                );
                assert!(reopened.read(cx).dirty);
                assert!(reopened.read(cx).focus_handle(cx).contains_focused(w, cx));
                assert!(shell.visible_tabs(cx).contains(&mono));
            })
            .unwrap();
    }

    #[gpui::test]
    fn file_word_wrap_is_shared_and_persisted_across_restart(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let folder = ScratchDir::new("wrap-prefs");
        for file in ["one.txt", "two.txt"] {
            std::fs::write(folder.join(file), "a long line ".repeat(50)).unwrap();
        }
        window
            .update(cx, |shell, w, cx| {
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: folder.join("one.txt").to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |_, w, cx| {
                w.dispatch_action(Box::new(crate::file_editor::ToggleWordWrap), cx)
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert!(!shell.workspace.preferences.file_word_wrap);
                assert!(
                    !shell.reviews[&session]
                        .read(cx)
                        .active_editor()
                        .unwrap()
                        .read(cx)
                        .input
                        .read(cx)
                        .word_wrap()
                );
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: folder.join("two.txt").to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        visual.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        let (store, summaries, saved, project) = window
            .update(visual, |shell, _, cx| {
                assert!(
                    !shell.reviews[&session]
                        .read(cx)
                        .active_editor()
                        .unwrap()
                        .read(cx)
                        .input
                        .read(cx)
                        .word_wrap(),
                    "new files inherit the setting"
                );
                let store = locked(&shell.store).unwrap();
                let saved = store.ui_state().unwrap();
                let persisted: Workspace = serde_json::from_str(saved.as_ref().unwrap()).unwrap();
                assert!(!persisted.preferences.file_word_wrap);
                (
                    shell.store.clone(),
                    store.sessions().unwrap(),
                    saved,
                    shell.workspace.project.clone(),
                )
            })
            .unwrap();
        let restored = visual.update(|_, cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| Shell::new(store, summaries, project, saved, window, cx))
            })
            .unwrap()
        });
        visual.run_until_parked();
        visual.refresh().unwrap();
        restored
            .update(visual, |shell, _, cx| {
                assert!(!shell.workspace.preferences.file_word_wrap);
                let editor = shell.reviews[&session].read(cx).active_editor().unwrap();
                assert!(
                    !editor.read(cx).input.read(cx).word_wrap(),
                    "restart restores the setting"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn numbered_shortcuts_return_from_file_only_tabs_to_sessions(cx: &mut TestAppContext) {
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        // File-only tabs can retain a hidden chat or be detached from it.
        for detached in [false, true] {
            let (window, first, session) = window(cx);
            let file = window
                .update(cx, |shell, w, cx| {
                    shell.sessions[&first].update(cx, |s, _| {
                        s.summary_mut().cwd = shell.workspace.project.clone()
                    });
                    shell.open(first, w, cx);
                    shell.open_review(
                        ReviewTab::File {
                            cwd: shell.workspace.project.clone(),
                            path: "/missing/shortcut-test.txt".into(),
                        },
                        w,
                        cx,
                    );
                    shell.open_review(
                        ReviewTab::Changes {
                            cwd: shell.workspace.project.clone(),
                            path: None,
                            staged: None,
                        },
                        w,
                        cx,
                    );
                    let file = if detached {
                        let file = shell.independent_file_pane(first, cx).unwrap();
                        shell.workspace.close(first);
                        shell.reorder_title_tab(&TitleTab::Session(file), 0, cx);
                        file
                    } else {
                        shell.reviews[&first].update(cx, |r, cx| {
                            r.set_chat_hidden(true, cx);
                        });
                        first
                    };
                    shell.open(session, w, cx);
                    assert_eq!(
                        shell.visible_tabs(cx),
                        [TitleTab::Session(file), TitleTab::Session(session)]
                    );
                    file
                })
                .unwrap();
            let visual = &mut VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            for (nested_tab, restored) in [(1, false), (0, false), (1, true)] {
                if restored {
                    window
                        .update(visual, |shell, _, _| {
                            // A restored tab has saved state before its pane is mounted.
                            shell.reviews.remove(&file);
                            shell.workspace.review_mut(file).unwrap().active = nested_tab;
                        })
                        .unwrap();
                }
                visual.simulate_keystrokes(&format!("{modifier}-1"));
                visual.run_until_parked();
                window
                    .update(visual, |shell, _, _| {
                        assert_eq!(shell.workspace.active, Some(file));
                    })
                    .unwrap();
                if nested_tab == 0 {
                    let tab = visual.debug_bounds("file-tab-0").unwrap();
                    visual.simulate_click(tab.center(), Default::default());
                    visual.run_until_parked();
                }
                visual.simulate_keystrokes(&format!("{modifier}-2"));
                visual.run_until_parked();
                window
                    .update(visual, |shell, w, cx| {
                        assert_eq!(
                            shell.workspace.active,
                            Some(session),
                            "Cmd+2 returns from nested tab {nested_tab} (detached={detached}, restored={restored})"
                        );
                        assert!(
                            shell.sessions[&session]
                                .read(cx)
                                .input()
                                .focus_handle(cx)
                                .is_focused(w)
                        );
                    })
                    .unwrap();
            }
        }
    }

    #[gpui::test]
    fn session_pane_grip_detaches_and_redocks_preserving_chat_and_dirty_files(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        let (window, _, session) = window(cx);
        let scratch = ScratchDir::new("chat-pane-drag");
        let path = scratch.join("notes.txt");
        std::fs::write(&path, "original\n").unwrap();
        let (chat, review) = window
            .update(cx, |shell, w, cx| {
                let chat = shell.sessions[&session].clone();
                chat.read(cx).input().clone().update(cx, |input, cx| {
                    input.set_text("Keep this draft".into(), cx);
                });
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: path.to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
                (chat, shell.reviews[&session].clone())
            })
            .unwrap();
        cx.run_until_parked();
        let editor = window
            .update(cx, |_, w, cx| {
                let editor = review.read(cx).active_editor().unwrap();
                editor.read(cx).input.clone().update(cx, |input, cx| {
                    input.replace_text_in_range(None, "unsaved ", w, cx);
                });
                editor
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let grip_selector = Box::leak(format!("drag-session-pane-{session}").into_boxed_str());
        let grip = visual.debug_bounds(grip_selector).unwrap().center();

        // Clicks, tiny moves, self drops, outside drops and Escape do not
        // split the attached file from its session.
        for end in [
            grip,
            grip + point(px(2.), px(0.)),
            grip + point(px(30.), px(0.)),
            point(px(6.), px(100.)),
        ] {
            visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
            visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
            visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        }
        let strip = visual
            .debug_bounds(Box::leak(format!("title-tab-{session}").into_boxed_str()))
            .unwrap();
        let before = point(strip.left() + px(8.), strip.center().y);
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(before, MouseButton::Left, Default::default());
        visual.simulate_keystrokes("escape");
        visual.simulate_mouse_up(before, MouseButton::Left, Default::default());
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.workspace.review_panes().count(), 0);
                assert_eq!(shell.reviews[&session], review);
                assert!(shell.pane_drag.is_none());
            })
            .unwrap();

        // Pulling the chat onto the title strip leaves the file in its tab.
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(before, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(before, MouseButton::Left, Default::default());
        visual.run_until_parked();
        let file = window
            .update(visual, |shell, w, cx| {
                let file = shell.workspace.review_panes().next().unwrap().0;
                assert_eq!(
                    shell.visible_tabs(cx),
                    [TitleTab::Session(session), TitleTab::Session(file)]
                );
                assert_eq!(shell.workspace.active, Some(session));
                assert!(!shell.reviews.contains_key(&session));
                assert_eq!(shell.reviews[&file], review);
                shell.open(file, w, cx);
                file
            })
            .unwrap();
        visual.run_until_parked();

        // Redock the session next to the file, then reorder it with its grip.
        let tab = visual
            .debug_bounds(Box::leak(format!("title-tab-{session}").into_boxed_str()))
            .unwrap()
            .center();
        let bounds = window
            .update(visual, |shell, _, _| shell.panes.bounds.get().unwrap())
            .unwrap();
        let right = point(bounds.right() - px(12.), bounds.center().y);
        visual.simulate_mouse_down(tab, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(right, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(right, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.workspace.layout(file).leaf_ids(), [file, session]);
            })
            .unwrap();
        let grip = visual.debug_bounds(grip_selector).unwrap().center();
        let left = point(bounds.left() + px(12.), bounds.center().y);
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(left, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(left, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.layout(file).leaf_ids(), [session, file]);
                assert_eq!(shell.workspace.active, Some(session));
                assert_eq!(shell.sessions[&session], chat);
                assert_eq!(
                    chat.read(cx).input().read(cx).text().as_ref(),
                    "Keep this draft"
                );
                assert_eq!(shell.reviews[&file], review);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
                assert!(editor.read(cx).dirty);
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                let sessions: Vec<_> = shell
                    .sessions
                    .live_views()
                    .map(|(id, s)| (id, s.read(cx).summary().cwd.clone()))
                    .collect();
                let restored =
                    Workspace::restore(Some(&saved), &sessions, &shell.workspace.project);
                assert_eq!(restored.layout(file), shell.workspace.layout(file));
                assert_eq!(restored.active, Some(session));
                assert_eq!(
                    restored.review_panes().collect::<Vec<_>>(),
                    shell.workspace.review_panes().collect::<Vec<_>>()
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn session_pane_grip_places_chat_on_each_edge_of_its_attached_file(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let (window, _, session) = window(cx);
            window
                .update(cx, |shell, w, cx| {
                    shell.open_review(
                        ReviewTab::File {
                            cwd: shell.workspace.project.clone(),
                            path: "/tmp/chat-pane-edge.rs".into(),
                        },
                        w,
                        cx,
                    );
                })
                .unwrap();
            let visual = &mut VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            let grip = visual
                .debug_bounds(Box::leak(
                    format!("drag-session-pane-{session}").into_boxed_str(),
                ))
                .unwrap()
                .center();
            let file_bounds = visual.debug_bounds("review-frame").unwrap();
            let end = match edge {
                Edge::Left => point(file_bounds.left() + px(12.), file_bounds.center().y),
                Edge::Right => point(file_bounds.right() - px(12.), file_bounds.center().y),
                Edge::Top => point(file_bounds.center().x, file_bounds.top() + px(12.)),
                Edge::Bottom => point(file_bounds.center().x, file_bounds.bottom() - px(12.)),
            };
            visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
            visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
            window
                .update(visual, |shell, _, _| {
                    assert_eq!(
                        shell.pane_drag.as_ref().unwrap().over,
                        Some((PaneTarget::Pane(session), edge))
                    );
                })
                .unwrap();
            visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
            visual.run_until_parked();
            window
                .update(visual, |shell, _, _| {
                    let file = shell.workspace.review_panes().next().unwrap().0;
                    let tab = shell.workspace.tab_of(session).unwrap();
                    let leaves = shell.workspace.layout(tab).leaves();
                    let chat_rect = leaves.iter().find(|l| l.id == session).unwrap().rect;
                    let file_rect = leaves.iter().find(|l| l.id == file).unwrap().rect;
                    assert_eq!(shell.workspace.active, Some(session));
                    assert!(match edge {
                        Edge::Left => chat_rect.x < file_rect.x,
                        Edge::Right => chat_rect.x > file_rect.x,
                        Edge::Top => chat_rect.y < file_rect.y,
                        Edge::Bottom => chat_rect.y > file_rect.y,
                    });
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn file_pane_grip_detaches_and_redocks_without_recreating_dirty_editors(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let scratch = ScratchDir::new("pane-drag");
        let path = scratch.join("notes.txt");
        std::fs::write(&path, "original\n").unwrap();
        let file = path.to_string_lossy().into_owned();
        let review = window
            .update(cx, |shell, w, cx| {
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: file.clone(),
                    },
                    w,
                    cx,
                );
                shell.reviews[&session].clone()
            })
            .unwrap();
        cx.run_until_parked();
        let editor = window
            .update(cx, |_, w, cx| {
                let editor = review.read(cx).active_editor().unwrap();
                let input = editor.read(cx).input.clone();
                input.update(cx, |i, cx| i.replace_text_in_range(None, "unsaved ", w, cx));
                editor
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let grip = visual.debug_bounds("drag-file-pane").unwrap().center();
        // A click and a drop outside the workspace leave the pane attached.
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        let outside = point(px(6.), px(100.));
        visual.simulate_mouse_move(outside, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(outside, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.workspace.review_panes().count(), 0);
                assert_eq!(shell.reviews[&session], review);
            })
            .unwrap();
        let tab = visual
            .debug_bounds(Box::leak(format!("title-tab-{session}").into_boxed_str()))
            .unwrap();
        let drop = point(tab.left() + px(8.), tab.center().y);
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(drop, MouseButton::Left, Default::default());
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.pane_drag.as_ref().unwrap().insert, Some(0));
            })
            .unwrap();
        visual.simulate_mouse_up(drop, MouseButton::Left, Default::default());
        visual.run_until_parked();
        let pane = window
            .update(visual, |shell, _, cx| {
                let pane = shell.workspace.active.unwrap();
                assert!(pane < 0);
                assert_eq!(shell.workspace.session_for_pane(pane), session);
                assert!(!shell.reviews.contains_key(&session));
                assert_eq!(shell.reviews[&pane], review);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
                assert!(editor.read(cx).dirty);
                assert_eq!(
                    shell.visible_tabs(cx),
                    [TitleTab::Session(pane), TitleTab::Session(session)]
                );
                assert_eq!(
                    shell.tab_copy(pane, cx).headline,
                    path.file_name().unwrap().to_string_lossy()
                );
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                let sessions: Vec<_> = shell
                    .sessions
                    .live_views()
                    .map(|(id, s)| (id, s.read(cx).summary().cwd.clone()))
                    .collect();
                let restored =
                    Workspace::restore(Some(&saved), &sessions, &shell.workspace.project);
                assert_eq!(restored.active, Some(pane));
                assert_eq!(restored.tabs(), shell.workspace.tabs());
                assert_eq!(
                    restored.review_panes().collect::<Vec<_>>(),
                    shell.workspace.review_panes().collect::<Vec<_>>()
                );
                pane
            })
            .unwrap();
        assert!(
            visual
                .debug_bounds(Box::leak(format!("title-tab-{pane}").into_boxed_str()))
                .is_some()
        );

        // A closed title tab retains its dirty documents for reopening.
        window
            .update(visual, |shell, w, cx| shell.close(pane, w, cx))
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert!(shell.workspace.tab_of(pane).is_none());
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: file.clone(),
                    },
                    w,
                    cx,
                );
                assert_eq!(shell.workspace.active, Some(pane));
                assert_eq!(shell.reviews[&pane], review);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
                assert!(editor.read(cx).dirty);
            })
            .unwrap();
        visual.run_until_parked();

        // The independent file tab can be pulled back into a split.
        window
            .update(visual, |shell, w, cx| shell.open(session, w, cx))
            .unwrap();
        visual.run_until_parked();
        let tab = visual
            .debug_bounds(Box::leak(format!("title-tab-{pane}").into_boxed_str()))
            .unwrap()
            .center();
        let bounds = window
            .update(visual, |shell, _, _| shell.panes.bounds.get().unwrap())
            .unwrap();
        let left = point(bounds.left() + px(12.), bounds.center().y);
        visual.simulate_mouse_down(tab, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(left, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(left, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [pane, session]);
                assert_eq!(shell.reviews[&pane], review);
                assert!(editor.read(cx).dirty);
            })
            .unwrap();

        // Its grip also reorders panes within the split.
        let grip = visual.debug_bounds("drag-file-pane").unwrap().center();
        let right = point(bounds.right() - px(12.), bounds.center().y);
        visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(right, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(right, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.layout(session).leaf_ids(), [session, pane]);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
                assert!(editor.read(cx).dirty);
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                let sessions: Vec<_> = shell
                    .sessions
                    .live_views()
                    .map(|(id, s)| (id, s.read(cx).summary().cwd.clone()))
                    .collect();
                let restored =
                    Workspace::restore(Some(&saved), &sessions, &shell.workspace.project);
                assert_eq!(restored.layout(session).leaf_ids(), [session, pane]);
                assert_eq!(restored.active, Some(pane));
                let remaining: Vec<_> = sessions
                    .into_iter()
                    .filter(|(id, _)| *id != session)
                    .collect();
                let pruned = Workspace::restore(Some(&saved), &remaining, &shell.workspace.project);
                assert!(!pruned.is_review_pane(pane));
                assert!(pruned.review_state(pane).is_none());
                assert!(pruned.tab_of(pane).is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn file_tab_drag_reorders_and_keeps_the_selected_editor(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let review = window
            .update(cx, |shell, w, cx| {
                for name in ["a.rs", "b.rs", "c.rs"] {
                    shell.open_review(
                        ReviewTab::File {
                            cwd: shell.workspace.project.clone(),
                            path: format!("/tmp/{name}"),
                        },
                        w,
                        cx,
                    );
                }
                shell.reviews[&session].clone()
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let first = visual.debug_bounds("file-tab-0").unwrap();
        let last = visual.debug_bounds("file-tab-2").unwrap();
        let start = point(first.left() + px(20.), first.center().y);
        let end = start + point(last.left() - first.left(), px(0.));
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        let editor = window
            .update(visual, |_, _, cx| review.read(cx).active_editor().unwrap())
            .unwrap();
        visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                let state = &review.read(cx).state;
                assert_eq!(
                    state.tabs.iter().map(ReviewTab::label).collect::<Vec<_>>(),
                    ["b.rs", "c.rs", "a.rs"]
                );
                assert_eq!(state.active, 2);
                assert_eq!(shell.workspace.review_state(session).unwrap().active, 2);
                assert_eq!(review.read(cx).active_editor().unwrap(), editor);
            })
            .unwrap();
    }

    #[gpui::test]
    fn file_pane_grip_places_an_embedded_review_on_each_edge(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, session) = window(cx);
        let review = window
            .update(cx, |shell, w, cx| {
                shell.open_review(
                    ReviewTab::File {
                        cwd: shell.workspace.project.clone(),
                        path: "/tmp/pane-edge.rs".into(),
                    },
                    w,
                    cx,
                );
                shell.reviews[&session].clone()
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        for edge in [Edge::Left, Edge::Top, Edge::Bottom, Edge::Right] {
            let grip = visual.debug_bounds("drag-file-pane").unwrap().center();
            let target = visual
                .debug_bounds(Box::leak(format!("pane-{session}").into_boxed_str()))
                .unwrap_or_else(|| {
                    window
                        .update(visual, |shell, _, _| shell.panes.bounds.get().unwrap())
                        .unwrap()
                });
            let end = match edge {
                Edge::Left => point(target.left() + px(12.), target.center().y),
                Edge::Right => point(target.right() - px(12.), target.center().y),
                Edge::Top => point(target.center().x, target.top() + px(12.)),
                Edge::Bottom => point(target.center().x, target.bottom() - px(12.)),
            };
            visual.simulate_mouse_down(grip, MouseButton::Left, Default::default());
            visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
            visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
            visual.run_until_parked();
            window
                .update(visual, |shell, _, _| {
                    let pane = shell.workspace.active.unwrap();
                    assert_eq!(shell.workspace.review_panes().count(), 1);
                    assert_eq!(shell.reviews[&pane], review);
                    assert!(shell.workspace.review_state(session).is_none());
                    let leaves = shell.workspace.layout(session).leaves();
                    let chat = leaves.iter().find(|l| l.id == session).unwrap().rect;
                    let file = leaves.iter().find(|l| l.id == pane).unwrap().rect;
                    assert!(match edge {
                        Edge::Left => file.x < chat.x,
                        Edge::Right => file.x > chat.x,
                        Edge::Top => file.y < chat.y,
                        Edge::Bottom => file.y > chat.y,
                    });
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn review_panes_leave_no_subscriptions_behind(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let baseline = window
            .update(cx, |shell, _, _| shell.observations.len())
            .unwrap();
        let panes = window
            .update(cx, |shell, _, cx| {
                (0..10)
                    .map(|n| {
                        let id = 9_000 + n;
                        let review = shell.make_review(id, Default::default(), cx);
                        shell.reviews.remove(&id);
                        review.downgrade()
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.observations.len(), baseline);
            })
            .unwrap();
        assert!(
            panes.iter().all(|pane| pane.upgrade().is_none()),
            "a closed pane is freed"
        );
    }
}
