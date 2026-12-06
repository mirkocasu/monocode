//! Archiving and deleting projects from their menu, and opening them in an
//! external editor.
use super::Shell;
use crate::popover::MenuAction;
use gpui::{Context, Window};
use monocode_core::external_editor::{self, ExternalEditor};
use monocode_core::util::paths::is_remote_path;
use std::collections::HashSet;

impl Shell {
    /// Finds installed editors once, off the main thread; the first lookup
    /// may read the login shell's PATH.
    pub(super) fn scan_external_editors(&mut self, cx: &mut Context<Self>) {
        let work = cx
            .background_executor()
            .spawn(async { external_editor::installed_blocking() });
        cx.spawn(async move |this, cx| {
            let editors = work.await;
            let _ = this.update(cx, |this, _| this.external_editors = Some(editors));
        })
        .detach();
    }
    pub(super) fn external_editor_menu(&self, path: &str) -> MenuAction {
        let item = MenuAction::new("external-editor", "Open in editor").icon("app-window");
        let none =
            |label: &str| vec![MenuAction::new("external-editor:none", label).disabled(true)];
        if is_remote_path(path) {
            return item
                .disabled(true)
                .submenu(none("Remote folders stay on their host"));
        }
        match &self.external_editors {
            None => item.disabled(true).submenu(none("Looking for editors…")),
            Some(editors) if editors.is_empty() => item.submenu(none("No supported editors found")),
            Some(editors) => item.submenu(
                editors
                    .iter()
                    .map(|ExternalEditor { id, name }| {
                        MenuAction::new(format!("external-editor:{id}"), *name)
                    })
                    .collect(),
            ),
        }
    }
    pub(super) fn open_in_external_editor(
        &mut self,
        editor: &str,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        let (editor, path) = (editor.to_owned(), path.to_owned());
        let work = cx
            .background_executor()
            .spawn(async move { external_editor::open_blocking(&editor, &path) });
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

    /// Closes the project's tabs and drops it from the rail. Its chats stay in
    /// history, and opening the folder again (or a new chat there) restores it.
    pub(super) fn archive_project(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.leave_project(path, window, cx);
        self.workspace.archive_project(path);
        self.invalidate_chrome(cx);
        self.save(cx);
        self.sync_settings(cx);
        cx.notify();
    }
    pub(super) fn unarchive_project(&mut self, path: &str, cx: &mut Context<Self>) {
        self.workspace.add_project(path);
        self.invalidate_chrome(cx);
        self.save(cx);
        self.sync_settings(cx);
        cx.notify();
    }
    /// Asks before deleting every conversation in the project. The folder on
    /// disk is left alone; opening it again brings the project back empty.
    pub(super) fn confirm_delete_project(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.project_sessions(&path).len();
        let detail = match count {
            0 => String::new(),
            1 => "Its 1 saved conversation will be deleted. ".into(),
            n => format!("Its {n} saved conversations will be deleted. "),
        } + "The folder on disk stays put, and opening it again brings the project back empty.";
        let prompt = window.prompt(
            gpui::PromptLevel::Critical,
            &format!("Delete “{}”?", self.project_label(&path, cx)),
            Some(&detail),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if prompt.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.delete_project(&path, window, cx)
            });
        })
        .detach();
    }
    fn delete_project(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let sessions = self.project_sessions(path);
        self.leave_project(path, window, cx);
        self.workspace.remove_project_data(path);
        self.appearances
            .update(cx, |appearances, cx| appearances.remove(path, cx));
        self.invalidate_chrome(cx);
        self.save(cx);
        self.sync_settings(cx);
        for id in sessions {
            self.delete_session(id, window, cx);
        }
        cx.notify();
    }
    /// Asks before permanently deleting conversations.
    pub(super) fn confirm_delete_sessions(
        &mut self,
        ids: Vec<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (message, detail) = match ids.as_slice() {
            [] => return,
            [id] => (
                format!(
                    "Delete “{}”?",
                    self.session_metadata(*id, cx)
                        .map_or_else(|| "this conversation".into(), |m| m.display_title())
                ),
                "This conversation and its saved settings will be removed permanently.",
            ),
            many => (
                format!("Delete {} conversations?", many.len()),
                "These conversations and their saved settings will be removed permanently.",
            ),
        };
        let prompt = window.prompt(
            gpui::PromptLevel::Critical,
            &message,
            Some(detail),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if prompt.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                for id in ids {
                    this.delete_session(id, window, cx);
                }
            });
        })
        .detach();
    }

    fn project_sessions(&self, path: &str) -> Vec<i64> {
        self.sessions
            .summaries()
            .filter(|(_, summary)| summary.cwd == path)
            .map(|(id, _)| id)
            .collect()
    }
    /// Closes the project's panes and moves to another project if it was current.
    fn leave_project(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let sessions: HashSet<i64> = self.project_sessions(path).into_iter().collect();
        let panes: Vec<i64> = self
            .workspace
            .open_sessions()
            .into_iter()
            .filter(|pane| sessions.contains(&self.workspace.session_for_pane(*pane)))
            .collect();
        for pane in panes {
            self.close_pane(pane, window, cx);
        }
        self.workspace.remove_from_rail(path);
        if self.workspace.project == path {
            let next = self
                .workspace
                .projects()
                .first()
                .cloned()
                .unwrap_or_else(|| {
                    monocode_core::util::env::home()
                        .map_or("/".into(), |home| home.display().to_string())
                });
            if !self.workspace.projects().contains(&next) {
                self.workspace.add_project(&next);
            }
            self.select_project(next, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::shell::tests::window;
    use gpui::TestAppContext;

    #[gpui::test]
    fn archiving_a_project_keeps_its_look_group_and_collapse_state(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let path = "/work/another-project".to_owned();
        window
            .update(cx, |shell, w, cx| {
                let mut appearance = shell.appearance(&path, cx);
                appearance.name = "Side".into();
                shell.save_project_appearance(path.clone(), appearance, cx);
                shell.workspace.assign_project_rail_group(&path, Some("g"));
                shell.workspace.collapsed.insert(path.clone());
                shell.archive_project(&path, w, cx);
                assert!(!shell.workspace.projects().contains(&path));
                assert_eq!(
                    shell.workspace.archived_projects(),
                    std::slice::from_ref(&path)
                );
                assert_eq!(shell.project_label(&path, cx), "Side");
                assert_eq!(
                    shell.workspace.project_rail_assignments().get(&path),
                    Some(&"g".to_owned())
                );
                assert!(shell.workspace.collapsed.contains(&path));
                shell.unarchive_project(&path, cx);
                assert!(shell.workspace.projects().contains(&path));
                assert_eq!(shell.project_label(&path, cx), "Side");
            })
            .unwrap();
    }

    #[gpui::test]
    fn deleting_a_project_forgets_its_look_group_and_collapse_state(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let path = "/work/another-project".to_owned();
        window
            .update(cx, |shell, w, cx| {
                let mut appearance = shell.appearance(&path, cx);
                appearance.name = "Side".into();
                shell.save_project_appearance(path.clone(), appearance, cx);
                shell.workspace.assign_project_rail_group(&path, Some("g"));
                shell.workspace.collapsed.insert(path.clone());
                shell.delete_project(&path, w, cx);
                assert!(!shell.workspace.projects().contains(&path));
                assert_ne!(shell.project_label(&path, cx), "Side");
                assert!(
                    shell
                        .workspace
                        .project_rail_assignments()
                        .get(&path)
                        .is_none()
                );
                assert!(!shell.workspace.collapsed.contains(&path));
            })
            .unwrap();
    }
}
