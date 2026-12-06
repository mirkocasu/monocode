//! Project workspace selection, independent of the project's identity. Existing
//! conversations keep their execution directory and running provider process.
use super::Shell;
use crate::popover::Flyout;
use crate::store::locked;
use crate::worktree_switcher::{Event, TabSession, WorktreeFocus, WorktreeSwitcher};
use gpui::prelude::*;
use gpui::{App, Context, Subscription, Window};
use monocode_core::files::{is_equal_or_inside, path_key};
use monocode_core::util::paths::is_remote_path;
use std::path::Path;

impl Shell {
    pub(super) fn working_copy(&self) -> &str {
        self.worktree_focus
            .get(&self.workspace.project)
            .map_or(&self.workspace.project, |focus| &focus.path)
    }
    pub(super) fn session_working_copy<'a>(&'a self, id: i64, cx: &'a App) -> &'a str {
        let id = self.workspace.session_for_pane(id);
        let Some(session) = self.session_metadata(id, cx) else {
            return "";
        };
        self.sessions
            .worktree(id)
            .flatten()
            .or_else(|| {
                self.sessions
                    .view(id)
                    .and_then(|v| v.read(cx).settings().worktree_cwd.as_deref())
            })
            .unwrap_or(&session.summary.cwd)
    }
    pub(super) fn in_worktree_scope(&self, id: i64, cx: &App) -> bool {
        let scope = self
            .workspace
            .tab_of(id)
            .and_then(|tab| self.workspace.tab_workspace(tab))
            .unwrap_or_else(|| self.session_working_copy(id, cx));
        path_key(scope) == path_key(self.working_copy())
    }
    pub(super) fn in_sidebar_worktree_scope(&self, id: i64, cx: &App) -> bool {
        self.worktree_focus
            .get(&self.workspace.project)
            .is_none_or(|focus| {
                path_key(self.session_working_copy(id, cx)) == path_key(&focus.path)
            })
    }
    pub(super) fn record_worktree_session(&mut self, id: i64, _cx: &App) {
        let project = self.workspace.project.clone();
        let path = self.working_copy().to_owned();
        // Opening a saved chat must not silently narrow the sidebar. Only an
        // explicit workspace selection changes that project-wide filter.
        if let Some(tab) = self.workspace.tab_of(id) {
            self.workspace.set_tab_workspace(tab, path.clone());
        }
        self.worktree_returns.insert((project, path), id);
    }
    pub(super) fn worktree_flyout(
        &self,
        events: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Flyout {
        let project = self.workspace.project.clone();
        let ids = self
            .order
            .iter()
            .copied()
            .filter(|id| {
                self.session_metadata(*id, cx)
                    .is_some_and(|session| session.summary.cwd == project)
            })
            .collect();
        let sessions = self
            .workspace
            .tabs()
            .iter()
            .flat_map(|tab| {
                self.workspace
                    .layout(*tab)
                    .leaf_ids()
                    .into_iter()
                    .filter_map(|id| {
                        let session = self.session_metadata(id, cx)?;
                        (session.summary.cwd == project).then(|| TabSession {
                            id,
                            tab: *tab,
                            cwd: self.session_working_copy(id, cx).to_owned(),
                            workspace: self.workspace.tab_workspace(*tab).map(str::to_owned),
                            busy: session.busy,
                        })
                    })
            })
            .collect();
        let focus = self.worktree_focus.get(&project).cloned();
        let view = cx.new(|cx| {
            WorktreeSwitcher::new(
                project.clone(),
                focus,
                sessions,
                ids,
                self.store.clone(),
                cx,
            )
        });
        events.push(
            cx.subscribe_in(&view, window, move |this, _, event: &Event, window, cx| {
                match event {
                    Event::Metadata(paths) => {
                        for (id, path) in paths {
                            this.sessions.set_worktree(*id, path.clone());
                            if let Some(session) = this.sessions.view(*id).cloned() {
                                let path = session.update(cx, |session, cx| {
                                    session.restore_worktree(path.clone(), None, cx)
                                });
                                this.sessions.set_worktree(*id, path);
                            }
                        }
                        this.sync_git(cx);
                        this.invalidate_chrome(cx);
                    }
                    Event::Selected(focus) if this.workspace.project == project => {
                        this.close_menu(cx);
                        this.select_worktree(focus.clone(), window, cx);
                    }
                    Event::Selected(_) | Event::Dismissed => {
                        this.close_menu(cx);
                        this.focus_workspace(window, cx);
                    }
                }
                cx.notify();
            }),
        );
        Flyout {
            focus: Some(view.read(cx).focus(cx)),
            view: view.into(),
            width: 280.,
            padding: 0.,
            height: None,
            max_height: Some(360.),
            surface: None,
        }
    }
    pub(super) fn select_worktree(
        &mut self,
        focus: Option<WorktreeFocus>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.workspace.project.clone();
        if let Some(id) = self.workspace.active {
            self.worktree_returns
                .insert((project.clone(), self.working_copy().into()), id);
        }
        let target = focus.as_ref().map_or(&project, |f| &f.path).clone();
        match focus {
            Some(focus) => {
                self.worktree_focus.insert(project.clone(), focus);
            }
            None => {
                self.worktree_focus.remove(&project);
            }
        }
        self.navigation_revision += 1;
        self.leave_app_views(cx);
        self.close_preview(cx);
        if let Some(monos) = self.monos.clone() {
            monos.update(cx, |m, cx| m.close(cx));
        }
        if self.restore_scope_tab(window, cx) {
            return;
        }
        let matches = |id: &i64| {
            self.session_metadata(self.workspace.session_for_pane(*id), cx)
                .is_some_and(|s| s.summary.cwd == project && !s.summary.archived)
                && self.in_worktree_scope(*id, cx)
                && self.workspace.tab_of(*id).is_some()
        };
        let active = self
            .worktree_returns
            .get(&(project.clone(), target.clone()))
            .copied()
            .filter(matches)
            .or_else(|| self.workspace.active.filter(matches))
            .or_else(|| {
                self.workspace
                    .tabs()
                    .iter()
                    .rev()
                    .flat_map(|tab| self.workspace.layout(*tab).leaf_ids())
                    .find(matches)
            });
        self.workspace.active = active;
        if let Some(id) = active {
            self.activate_session(id, window, cx);
        } else {
            self.ensure_project_session(window, cx);
        }
        self.focus_active(window, cx);
        self.reconcile_navigation(cx);
        cx.notify();
    }
    pub(super) fn seed_worktree(
        &mut self,
        id: i64,
        focus: Option<&WorktreeFocus>,
        cx: &mut Context<Self>,
    ) {
        let path = focus.map(|f| f.path.clone());
        self.sessions.set_worktree(id, path.clone());
        if let Some(session) = self.sessions.view(id).cloned() {
            session.update(cx, |session, cx| {
                session.restore_worktree(path, focus.and_then(|f| f.branch.clone()), cx);
            });
        }
    }

    fn session_worktree_removed(&self, id: i64, cx: &App) -> bool {
        self.sessions
            .view(id)
            .is_some_and(|v| v.read(cx).settings().worktree_removed)
            || self
                .sessions
                .details(id)
                .is_some_and(|d| d.worktree_removed)
    }

    /// The non-main worktree bound to `id`, if it has not already been removed.
    fn session_bound_worktree<'a>(&'a self, id: i64, cx: &'a App) -> Option<&'a str> {
        let summary = self.sessions.summary(id)?;
        if is_remote_path(&summary.cwd) || self.session_worktree_removed(id, cx) {
            return None;
        }
        let wt = self.sessions.worktree(id).flatten().or_else(|| {
            self.sessions
                .view(id)
                .and_then(|v| v.read(cx).settings().worktree_cwd.as_deref())
        })?;
        (path_key(wt) != path_key(&summary.cwd)).then_some(wt)
    }

    /// Whether `session_id` is the only session (open, closed, or previously
    /// archived with `worktree_removed = false`) still bound to `worktree_path`.
    pub(super) fn worktree_only_used_by(
        &self,
        worktree_path: &str,
        session_id: i64,
        cx: &App,
    ) -> bool {
        !self.sessions.summary_ids().any(|other| {
            if other == session_id
                || self.deleting.contains(&other)
                || self.session_worktree_removed(other, cx)
            {
                return false;
            }
            let working_copy = self.session_working_copy(other, cx);
            !working_copy.is_empty() && is_equal_or_inside(working_copy, worktree_path)
        })
    }

    /// When archiving `id` would leave its non-main worktree with no sessions,
    /// returns `(project_cwd, worktree_path)` to check against Git.
    pub(super) fn unused_worktree_for_archive(
        &self,
        id: i64,
        cx: &App,
    ) -> Option<(String, String)> {
        let summary = self.sessions.summary(id)?;
        if summary.archived {
            return None;
        }
        let wt = self.session_bound_worktree(id, cx)?;
        self.worktree_only_used_by(wt, id, cx)
            .then(|| (summary.cwd.clone(), wt.to_owned()))
    }

    /// Checks whether `wt_path` is a removable non-main branch worktree; if so,
    /// asks whether to delete it alongside archiving `id`. Any failed lookup
    /// falls back to a normal one-click archive without offering disk cleanup.
    pub(super) fn archive_with_worktree_check(
        &mut self,
        id: i64,
        cwd: String,
        wt_path: String,
        cx: &mut Context<Self>,
    ) {
        if !self.archiving.insert(id) {
            return;
        }
        self.close_preview(cx);
        let check_cwd = cwd.clone();
        let check_path = wt_path.clone();
        let check = cx.background_executor().spawn(async move {
            monocode_core::worktree_management::check_blocking(
                Path::new(&check_cwd),
                Path::new(&check_path),
            )
        });
        cx.spawn(async move |this, cx| {
            let tree = match check.await {
                Ok(tree) => tree,
                Err(_) => {
                    let _ = this.update(cx, |this, cx| {
                        this.archiving.remove(&id);
                        this.set_archived(id, true, false, cx);
                    });
                    return;
                }
            };
            let prompt = this.update_in(cx, |this, window, cx| {
                let still_unarchived = this
                    .sessions
                    .summary(id)
                    .is_some_and(|summary| !summary.archived);
                if !still_unarchived {
                    this.archiving.remove(&id);
                    return None;
                }
                if !this.worktree_only_used_by(&wt_path, id, cx) {
                    this.archiving.remove(&id);
                    this.set_archived(id, true, false, cx);
                    return None;
                }
                let title = this
                    .session_metadata(id, cx)
                    .map_or_else(|| "this session".into(), |m| m.display_title());
                let branch = tree.branch.as_deref().unwrap_or("");
                let detail = format!(
                    "“{title}” is the last session using worktree “{branch}” ({wt_path}). \
                     Deleting the unused worktree keeps its branch and commits, and the \
                     archived transcript stays readable."
                );
                Some(window.prompt(
                    gpui::PromptLevel::Warning,
                    "Archive session?",
                    Some(&detail),
                    &["Archive", "Archive & Delete Worktree", "Cancel"],
                    cx,
                ))
            });
            let Ok(Some(prompt)) = prompt else {
                return;
            };
            match prompt.await {
                Ok(0) => {
                    let _ = this.update(cx, |this, cx| {
                        this.archiving.remove(&id);
                        this.set_archived(id, true, false, cx);
                    });
                }
                Ok(1) => {
                    let _ = this.update(cx, |this, cx| {
                        this.archive_and_remove_worktree(id, cwd, wt_path, cx);
                    });
                }
                _ => {
                    let _ = this.update(cx, |this, cx| {
                        this.archiving.remove(&id);
                        this.invalidate_chrome(cx);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
        self.invalidate_chrome(cx);
    }

    fn archive_and_remove_worktree(
        &mut self,
        id: i64,
        cwd: String,
        wt_path: String,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let archive_store = store.clone();
        let archive_work = cx
            .background_executor()
            .spawn(async move { archive_store.remote().set_archived(id, true) });
        cx.spawn(async move |this, cx| {
            if let Err(error) = archive_work.await {
                let _ = this.update(cx, |this, cx| {
                    this.archiving.remove(&id);
                    this.finish_linked_cleanup(id, false, cx);
                    this.error = Some(format!("Could not update archive: {error}"));
                    this.invalidate_chrome(cx);
                    cx.notify();
                });
                return;
            }
            let proceed = this.update_in(cx, |this, window, cx| {
                // Keep the archived session detached rather than offering an undo
                // toast while its worktree is being removed from disk.
                this.apply_archived_state(id, true, false, false, window, cx);
                if this.terminal_inside(&wt_path, cx) {
                    return Err("Close the terminals using this worktree first.".to_owned());
                }
                if !this.worktree_only_used_by(&wt_path, id, cx) {
                    return Err("Another session is using this worktree.".to_owned());
                }
                Ok(())
            });
            match proceed {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.archiving.remove(&id);
                        this.error = Some(format!(
                            "The session was archived. Its worktree was kept: {reason} \
                             You can manage it in Settings → Worktrees."
                        ));
                        this.invalidate_chrome(cx);
                        cx.notify();
                    });
                    return;
                }
                Err(_) => return,
            }
            store.flush_writes().await;
            let worker_path = wt_path.clone();
            let remove_work = cx.background_executor().spawn(async move {
                let snapshot = monocode_core::git::snapshot(Path::new(&cwd))?;
                let main = snapshot
                    .worktrees
                    .first()
                    .ok_or("No main working copy found")?;
                monocode_core::worktree_management::remove_blocking(
                    Path::new(&main.path),
                    Path::new(&worker_path),
                )?;
                locked(&store)?.detach_worktree(&worker_path, &main.path)
            });
            let result = remove_work.await;
            let _ = this.update(cx, |this, cx| {
                this.archiving.remove(&id);
                match result {
                    Ok(detached) => {
                        for (summary, settings) in detached {
                            let sid = summary.id;
                            this.sessions.register_summary(summary.clone());
                            this.sessions
                                .set_worktree(sid, settings.worktree_cwd.clone());
                            if let Some(view) = this.sessions.view(sid).cloned() {
                                view.update(cx, |v, cx| v.worktree_deleted(summary, settings, cx));
                            }
                        }
                        this.worktree_focus
                            .retain(|_, focus| !is_equal_or_inside(&focus.path, &wt_path));
                        this.sync_git(cx);
                        this.sync_settings(cx);
                    }
                    Err(error) => {
                        this.error = Some(format!(
                            "The session was archived. Its worktree was kept: {error}. \
                             You can manage it in Settings → Worktrees."
                        ));
                    }
                }
                this.invalidate_chrome(cx);
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tests::window;
    use crate::{
        input, pane_layout::SplitDir, popover::Anchor, shell::MenuTarget, store::locked,
        workspace::TitleTab,
    };
    use gpui::Focusable;
    use gpui::TestAppContext;
    use gpui::px;
    use monocode_core::provider::Kind;
    use std::collections::HashSet;

    #[gpui::test]
    fn header_settings_and_worktree_actions_open_focused_native_surfaces(cx: &mut TestAppContext) {
        cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            crate::shell::bind_keys(cx);
        });
        let (window, _, active) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_menu(
                    MenuTarget::Header,
                    Anchor::Slot(shell.project_anchor.clone()),
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let settings = visual.debug_bounds("menu-action-settings").unwrap();
        visual.simulate_click(settings.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                let settings = shell.settings.as_ref().expect("Settings is enabled");
                assert!(settings.focus_handle(cx).contains_focused(w, cx));
                assert!(shell.menu.is_none());
                assert_eq!(shell.workspace.active, Some(active));
            })
            .unwrap();
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert!(shell.settings.is_none());
                shell.open_menu(
                    MenuTarget::Header,
                    Anchor::Slot(shell.project_anchor.clone()),
                    w,
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        let row = visual.debug_bounds("menu-action-switch-worktree").unwrap();
        visual.simulate_click(row.center(), Default::default());
        visual.run_until_parked();
        let panel = visual
            .debug_bounds("worktree-switcher")
            .expect("worktree flyout opens");
        assert!((panel.size.width - px(278.)).abs() < px(1.));
        assert_eq!(
            visual
                .debug_bounds("worktree-switcher-search")
                .unwrap()
                .size
                .height,
            px(44.)
        );
        visual.simulate_input("a-copy");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(shell.menu.is_some());
                assert!(
                    shell.sessions[&active]
                        .read(cx)
                        .input()
                        .read(cx)
                        .text()
                        .is_empty(),
                    "typing belongs to the flyout"
                );
            })
            .unwrap();
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| assert!(shell.menu.is_none()))
            .unwrap();
    }

    #[gpui::test]
    fn project_folder_selection_keeps_subfolder_sessions_and_new_session_cwd(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            crate::shell::bind_keys(cx);
        });
        let project = "/work/monocode";
        crate::git_status::remember(
            project,
            &monocode_core::git::Snapshot {
                worktrees: vec![monocode_core::git::Worktree {
                    path: "/work".into(),
                    branch: Some("main".into()),
                    main: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let (window, _, existing) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.sessions[&existing]
                    .update(cx, |session, _| session.summary_mut().has_messages = true);
                shell.open_menu(
                    MenuTarget::Header,
                    Anchor::Slot(shell.project_anchor.clone()),
                    w,
                    cx,
                );
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let row = visual.debug_bounds("menu-action-switch-worktree").unwrap();
        visual.simulate_click(row.center(), Default::default());
        visual.run_until_parked();
        let row = visual.debug_bounds("working-copy-1").unwrap();
        visual.simulate_click(row.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(shell.sidebar_session_ids(cx).contains(&existing));
                shell.create(Kind::Claude, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                let id = shell.workspace.active.unwrap();
                assert_ne!(id, existing);
                let session = shell.sessions[&id].read(cx);
                assert_eq!(session.summary().cwd, project);
                assert_eq!(
                    session
                        .settings()
                        .worktree_cwd
                        .as_deref()
                        .unwrap_or(&session.summary().cwd),
                    project
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn copies_keep_running_sessions_and_route_new_tabs_and_splits(cx: &mut TestAppContext) {
        let (window, feature_session, main_session) = window(cx);
        window
            .update(cx, |shell, w, cx| shell.open(feature_session, w, cx))
            .unwrap();
        cx.run_until_parked();
        let project = "/work/monocode";
        let feature = WorktreeFocus {
            path: "/work/monocode-worktrees/feature".into(),
            branch: Some("feature".into()),
        };
        let other = WorktreeFocus {
            path: "/work/monocode-worktrees/other".into(),
            branch: Some("other".into()),
        };
        window
            .update(cx, |shell, w, cx| {
                shell.sessions[&feature_session].update(cx, |session, cx| {
                    session.summary_mut().cwd = project.into();
                    session.settings_mut().worktree_cwd = Some(feature.path.clone());
                    session.set_busy_for_test(true);
                    session
                        .input()
                        .update(cx, |input, cx| input.set_text("keep this draft".into(), cx));
                });
                shell
                    .sessions
                    .set_worktree(feature_session, Some(feature.path.clone()));
                shell
                    .workspace
                    .set_tab_workspace(feature_session, feature.path.clone());
                shell.sessions[&main_session]
                    .update(cx, |session, _| session.summary_mut().has_messages = true);
                shell.open(main_session, w, cx);
                shell
                    .groups
                    .entry(project.into())
                    .or_default()
                    .create_folder(&[main_session], "saved-folder".into());
                shell.select_worktree(Some(feature.clone()), w, cx);
                assert_eq!(shell.workspace.project, project);
                assert_eq!(shell.workspace.active, Some(feature_session));
                assert_eq!(shell.sidebar_session_ids(cx), [feature_session]);
                assert_eq!(shell.terminal_cwd(cx), feature.path);
                shell.select_worktree(None, w, cx);
                assert_eq!(shell.workspace.active, Some(main_session));
                assert_eq!(
                    shell
                        .sidebar_session_ids(cx)
                        .into_iter()
                        .collect::<HashSet<_>>(),
                    HashSet::from([main_session, feature_session]),
                    "the default workspace lists the whole project"
                );
                assert_eq!(shell.terminal_cwd(cx), project);
                shell.open(feature_session, w, cx);
                assert_eq!(shell.working_copy(), project);
                assert!(shell.worktree_focus.is_empty());
                assert!(
                    shell
                        .visible_tabs(cx)
                        .contains(&TitleTab::Session(feature_session)),
                    "opening a worktree chat keeps its tab in the current workspace"
                );
                assert!(shell
                    .session_entries(&shell.sidebar_session_ids(cx), cx)
                    .iter()
                    .any(|entry| matches!(entry, monocode_core::session_groups::Entry::Folder { id, .. } if id == "saved-folder")),
                    "opening a worktree chat must not hide the project's other folders");
                shell.open(main_session, w, cx);
                // A late blank from the other copy cannot take over after returning.
                shell.select_worktree(Some(other.clone()), w, cx);
                shell.select_worktree(None, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.workspace.active, Some(main_session));
                assert_eq!(shell.sessions.live_count(), 3);
                shell.select_worktree(Some(other.clone()), w, cx);
                let id = shell
                    .workspace
                    .active
                    .expect("reuse the completed blank for this copy");
                assert_eq!(shell.sessions.live_count(), 3);
                assert_eq!(shell.sessions[&id].read(cx).summary().cwd, project);
                assert_eq!(
                    shell.sessions[&id]
                        .read(cx)
                        .settings()
                        .worktree_cwd
                        .as_deref(),
                    Some(other.path.as_str())
                );
                assert_eq!(
                    locked(&shell.store)
                        .unwrap()
                        .agent_settings(id)
                        .unwrap()
                        .unwrap()
                        .worktree_cwd
                        .as_deref(),
                    Some(other.path.as_str())
                );
                shell.create(Kind::Claude, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.sessions.live_count(), 4);
                assert_eq!(shell.terminal_cwd(cx), other.path);
                shell.split_session(SplitDir::Right, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.sessions.live_count(), 5);
                assert_eq!(shell.workspace.project, project);
                assert_eq!(shell.terminal_cwd(cx), other.path);
                let running = shell.sessions[&feature_session].read(cx);
                assert!(running.is_busy());
                assert_eq!(running.input().read(cx).text().as_ref(), "keep this draft");
                assert!(shell.worktree_focus.contains_key(project));
                // A directly opened chat joins the selected workspace without
                // changing either its checkout or the explicit sidebar filter.
                shell.open(main_session, w, cx);
                assert_eq!(shell.worktree_focus[project].path, other.path);
                assert!(
                    shell
                        .visible_tabs(cx)
                        .contains(&TitleTab::Session(main_session))
                );
                assert_eq!(shell.terminal_cwd(cx), project);
                assert_eq!(
                    shell.worktree_returns[&(project.to_owned(), other.path.clone())],
                    main_session
                );
                shell.select_project("/work/another-project".into(), w, cx);
                shell.select_project(project.into(), w, cx);
                assert_eq!(shell.worktree_focus[project].path, other.path);
                assert_eq!(shell.workspace.active, Some(main_session));
            })
            .unwrap();
    }

    fn git_ok(cwd: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .is_ok_and(|out| out.status.success())
    }

    fn init_git_repo() -> crate::shell::scratch_dir::ScratchDir {
        let dir = crate::shell::scratch_dir::ScratchDir::new("archive-worktree");
        let run = |args: &[&str]| assert!(git_ok(&dir, args), "git {args:?} failed");
        run(&["init", "-q"]);
        run(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        run(&["config", "commit.gpgsign", "false"]);
        run(&["config", "user.email", "fixture@example.invalid"]);
        run(&["config", "user.name", "Fixture"]);
        std::fs::write(dir.join("README.md"), "hello").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "Initial"]);
        dir
    }

    #[gpui::test]
    fn archive_last_session_in_non_main_worktree_offers_and_deletes_worktree_keeping_transcript(
        cx: &mut TestAppContext,
    ) {
        let repo = init_git_repo();
        let project = repo.to_string_lossy().to_string();
        let tree =
            monocode_core::git::create_project_worktree(&repo, "archive-cleanup", None, false)
                .unwrap();
        let wt_path = tree.path.clone();
        assert!(Path::new(&wt_path).exists());

        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.workspace.add_project(&project);
                shell.select_project(project.clone(), w, cx);
                shell.select_worktree(
                    Some(WorktreeFocus {
                        path: wt_path.clone(),
                        branch: Some("archive-cleanup".into()),
                    }),
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();

        let active = window
            .update(cx, |shell, _, cx| {
                let id = shell.workspace.active.expect("worktree session created");
                assert_eq!(shell.session_working_copy(id, cx), wt_path);
                shell.toggle_archive(id, cx);
                id
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_prompt_answer("Archive & Delete Worktree");
        cx.run_until_parked();

        window
            .update(cx, |shell, _, cx| {
                assert!(shell.error.is_none(), "unexpected error: {:?}", shell.error);
                assert!(
                    !Path::new(&wt_path).exists(),
                    "unused non-main worktree should be deleted from disk"
                );
                assert!(
                    git_ok(
                        &repo,
                        &["show-ref", "--verify", "refs/heads/archive-cleanup"]
                    ),
                    "git branch must be kept"
                );
                let summary = shell.sessions.summary(active).expect("transcript kept");
                assert!(summary.archived);
                assert!(shell.sessions[&active].read(cx).settings().worktree_removed);
                assert!(
                    shell.archive_undo.is_none(),
                    "undo toast should not offer unarchive after worktree deletion"
                );
                let saved = locked(&shell.store)
                    .unwrap()
                    .agent_settings(active)
                    .unwrap()
                    .unwrap();
                assert!(saved.worktree_removed);
            })
            .unwrap();
        let _ = std::fs::remove_dir(monocode_core::git::worktrees_root(&repo));
    }

    #[gpui::test]
    fn archive_last_session_in_non_main_worktree_can_keep_worktree_or_cancel(
        cx: &mut TestAppContext,
    ) {
        let repo = init_git_repo();
        let project = repo.to_string_lossy().to_string();
        let tree = monocode_core::git::create_project_worktree(&repo, "archive-keep", None, false)
            .unwrap();
        let wt_path = tree.path.clone();

        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.workspace.add_project(&project);
                shell.select_project(project.clone(), w, cx);
                shell.select_worktree(
                    Some(WorktreeFocus {
                        path: wt_path.clone(),
                        branch: Some("archive-keep".into()),
                    }),
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();

        let active = window
            .update(cx, |shell, _, cx| {
                let id = shell.workspace.active.expect("worktree session created");
                shell.toggle_archive(id, cx);
                id
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.sessions.summary(active).unwrap().archived);
                assert!(Path::new(&wt_path).exists());
                shell.toggle_archive(active, cx);
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_prompt_answer("Archive");
        cx.run_until_parked();

        window
            .update(cx, |shell, _, _| {
                assert!(shell.sessions.summary(active).unwrap().archived);
                assert!(
                    Path::new(&wt_path).exists(),
                    "choosing Archive keeps the worktree on disk"
                );
                assert!(
                    shell.archive_undo.is_some(),
                    "keeping the worktree preserves the 8s archive undo toast"
                );
            })
            .unwrap();

        let _ = monocode_core::worktree_management::remove_blocking(&repo, Path::new(&wt_path));
        let _ = std::fs::remove_dir(monocode_core::git::worktrees_root(&repo));
    }

    #[gpui::test]
    fn archive_skips_worktree_prompt_when_another_session_uses_it_or_on_main_worktree(
        cx: &mut TestAppContext,
    ) {
        let repo = init_git_repo();
        let project = repo.to_string_lossy().to_string();
        let tree =
            monocode_core::git::create_project_worktree(&repo, "archive-shared", None, false)
                .unwrap();
        let wt_path = tree.path.clone();

        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.workspace.add_project(&project);
                shell.select_project(project.clone(), w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let main_session = window
            .update(cx, |shell, w, cx| {
                let main_id = shell.workspace.active.expect("main session created");
                shell.select_worktree(
                    Some(WorktreeFocus {
                        path: wt_path.clone(),
                        branch: Some("archive-shared".into()),
                    }),
                    w,
                    cx,
                );
                main_id
            })
            .unwrap();
        cx.run_until_parked();
        let first_wt = window
            .update(cx, |shell, _, cx| {
                let id = shell.workspace.active.expect("first worktree session");
                shell.create(Kind::Claude, cx);
                id
            })
            .unwrap();
        cx.run_until_parked();
        let second_wt = window
            .update(cx, |shell, _, cx| {
                let id = shell.workspace.active.expect("second worktree session");
                assert_ne!(id, first_wt);
                assert_eq!(shell.session_working_copy(first_wt, cx), wt_path);
                assert_eq!(shell.session_working_copy(id, cx), wt_path);
                // Archiving `first_wt` while `second_wt` still uses `wt_path` must not prompt.
                assert!(shell.unused_worktree_for_archive(first_wt, cx).is_none());
                shell.toggle_archive(first_wt, cx);
                id
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.sessions.summary(first_wt).unwrap().archived);
                assert!(!shell.sessions.summary(second_wt).unwrap().archived);
                assert!(Path::new(&wt_path).exists());
                assert!(shell.archive_undo.is_some());
                // Archiving a session on the main worktree must not prompt either.
                assert!(
                    shell
                        .unused_worktree_for_archive(main_session, cx)
                        .is_none()
                );
                shell.toggle_archive(main_session, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.sessions.summary(main_session).unwrap().archived);
                assert!(shell.archive_undo.is_some());
            })
            .unwrap();

        let _ = monocode_core::worktree_management::remove_blocking(&repo, Path::new(&wt_path));
        let _ = std::fs::remove_dir(monocode_core::git::worktrees_root(&repo));
    }
}
