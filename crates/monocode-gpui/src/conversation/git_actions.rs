//! The commit pill above the composer. It shows while this idle session has
//! edited files that are still uncommitted; one click asks the session's own agent to stage or
//! commit exactly what it changed, leaving other agents' and the user's work
//! alone. The agent, not MonoCode's edit log, decides which changes are its.
//! Once a step lands the pill moves on: staged work offers Commit, and an
//! unpushed commit offers Push.
use super::{ComposerMenu, Conversation, readiness::Blocker};
use crate::{
    git_picker::GitPicker,
    popover::{MenuAction, MenuItem},
    session_work::GitAction,
    store::locked,
    theme::content,
    ui::{AnchorSlot, icon},
};
use gpui::{
    AnyElement, Context, Entity, MouseButton, Role, SharedString, Subscription, div, prelude::*, px,
};
use std::path::Path;

/// The action the pill offers: the last one picked, across sessions.
#[derive(Clone, Copy)]
struct LastGitAction(GitAction);
impl gpui::Global for LastGitAction {}

#[derive(Default)]
pub(super) struct State {
    branch: Option<String>,
    snapshot: Option<monocode_core::git::Snapshot>,
    picker: Option<Entity<GitPicker>>,
    events: Option<Subscription>,
    action_anchor: AnchorSlot,
    /// Files this session's edit tools changed, across its whole history.
    session_edits: Vec<String>,
    session_edits_seen: std::collections::HashSet<String>,
    /// The hash of the session's latest commit, from any turn.
    latest_commit: Option<String>,
    /// Where `session_edits` stand in Git: uncommitted ones show the pill.
    session_git: monocode_core::git::SessionChanges,
    /// The session's latest action commit is on no remote yet: the pill offers Push.
    session_unpushed: bool,
    session_edits_generation: u64,
    /// On screen in a tab or pane, so its git pill is worth keeping current.
    shown: bool,
    /// Git changed while the session was out of sight.
    actions_stale: bool,
}
impl State {
    pub(super) fn new(snapshot: Option<monocode_core::git::Snapshot>) -> Self {
        Self {
            branch: snapshot.as_ref().and_then(|s| s.current.clone()),
            snapshot,
            ..Default::default()
        }
    }
    pub(super) fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }
    pub(super) fn branch_cloned(&self) -> Option<String> {
        self.branch.clone()
    }
    pub(super) fn set_branch(&mut self, branch: Option<String>) {
        self.branch = branch;
    }
    pub(super) fn set_snapshot(&mut self, snapshot: Option<monocode_core::git::Snapshot>) {
        self.branch = snapshot.as_ref().and_then(|s| s.current.clone());
        self.snapshot = snapshot;
    }
    pub(super) fn set_worktree_snapshot(
        &mut self,
        branch: Option<String>,
        snapshot: Option<monocode_core::git::Snapshot>,
    ) {
        self.snapshot = snapshot;
        self.branch = branch.or_else(|| self.snapshot.as_ref().and_then(|s| s.current.clone()));
    }
    pub(super) fn has_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }
    pub(super) fn is_linked(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|s| s.linked)
    }
    pub(super) fn is_detached(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|s| s.detached)
    }
    pub(super) fn picker(&self) -> Option<&Entity<GitPicker>> {
        self.picker.as_ref()
    }
    pub(super) fn picker_open(&self) -> bool {
        self.picker.is_some()
    }
    pub(super) fn close_picker(&mut self) -> bool {
        let had = self.picker.take().is_some();
        self.events = None;
        had
    }
    pub(super) fn open_picker(&mut self, picker: Entity<GitPicker>, events: Subscription) {
        self.picker = Some(picker);
        self.events = Some(events);
    }
    pub(super) fn action_anchor(&self) -> &AnchorSlot {
        &self.action_anchor
    }
    pub(super) fn session_edits_len(&self) -> usize {
        self.session_edits.len()
    }
}

impl Conversation {
    /// Adds `paths` to this session's edits, resolved against its checkout.
    pub(super) fn remember_session_edits(&mut self, paths: Vec<String>) {
        for path in paths {
            let resolved = monocode_core::files::resolve_path(
                Path::new(&path),
                Path::new(self.execution_cwd()),
            )
            .to_string_lossy()
            .into_owned();
            if self.git.session_edits_seen.insert(resolved.clone()) {
                self.git.session_edits.push(resolved);
            }
        }
    }
    /// Reads the tool rows that changed since the last read: their edits join
    /// the saved set, and a commit becomes the one the pill may push.
    fn absorb_work(&mut self, cx: &mut Context<Self>) {
        let work = self.transcript.update(cx, |view, _| view.read_work());
        if !work.paths.is_empty() {
            // Every path read is saved, even one the review or the opened
            // window already showed: only the saved set outlives the window.
            // Remote and Mono chats never restore one.
            if !self.is_remote() && !self.mono.is_active() {
                let (store, session, paths) =
                    (self.store.clone(), self.summary.id, work.paths.clone());
                cx.background_executor()
                    .spawn(async move {
                        let _ = locked(&store).and_then(|s| s.add_session_edits(session, &paths));
                    })
                    .detach();
            }
            self.remember_session_edits(work.paths);
        }
        if let Some(commit) = work.commit {
            self.git.latest_commit = commit;
        }
    }
    pub(super) fn collect_session_edits(&mut self, cx: &mut Context<Self>) {
        self.absorb_work(cx);
        if self.review.read(cx).session().1 != self.execution_cwd() {
            self.git.session_git = Default::default();
            self.git.session_unpushed = false;
        }
        self.refresh_git_actions(cx);
    }
    /// The checkout's Git changed. Each recheck costs git processes, so a
    /// session on screen rechecks at once and one out of sight when it
    /// appears.
    pub(crate) fn git_changed(&mut self, project: &str, cx: &mut Context<Self>) {
        if self.review.read(cx).session().1 != project {
            return;
        }
        if self.git.shown {
            self.reread_git(project, cx);
        } else {
            self.git.actions_stale = true;
        }
    }
    fn reread_git(&mut self, project: &str, cx: &mut Context<Self>) {
        self.refresh_git_actions(cx);
        self.review
            .update(cx, |review, cx| review.git_changed(project, cx));
    }
    pub(crate) fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        let appeared = shown && !self.git.shown;
        self.git.shown = shown;
        if appeared && std::mem::take(&mut self.git.actions_stale) {
            let project = self.review.read(cx).session().1.to_owned();
            self.reread_git(&project, cx);
        }
    }
    /// Recheck only this conversation's files, also when Git changes outside
    /// a turn. A late read must never publish into another working copy.
    pub(crate) fn refresh_git_actions(&mut self, cx: &mut Context<Self>) {
        self.absorb_work(cx);
        self.git.session_edits_generation = self.git.session_edits_generation.wrapping_add(1);
        let generation = self.git.session_edits_generation;
        if !self.history_loaded() || self.turn.busy() || self.is_remote() || self.mono.is_active() {
            return;
        }
        if self.git.session_edits.is_empty() || self.settings.worktree_removed {
            if self.git.session_git.uncommitted() || self.git.session_unpushed {
                self.git.session_git = Default::default();
                self.git.session_unpushed = false;
                cx.notify();
            }
            return;
        }
        let cwd = self.execution_cwd().to_owned();
        let work_cwd = cwd.clone();
        let paths = self.git.session_edits.clone();
        let commit = self.git.latest_commit.clone();
        let work = cx.background_executor().spawn(async move {
            let cwd = Path::new(&work_cwd);
            let changes = monocode_core::git::session_changes(cwd, &paths).unwrap_or_default();
            let unpushed = commit
                .is_some_and(|commit| monocode_core::git::unpushed(cwd, &commit).unwrap_or(false));
            (changes, unpushed)
        });
        cx.spawn(async move |this, cx| {
            let (changes, unpushed) = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.git.session_edits_generation == generation
                    && this.execution_cwd() == cwd
                    && (this.git.session_git, this.git.session_unpushed) != (changes, unpushed)
                {
                    this.git.session_git = changes;
                    this.git.session_unpushed = unpushed;
                    cx.notify();
                }
            });
        })
        .detach();
    }
    /// The next steps for the session's work, the pill's default first:
    /// unstaged work offers every action, staged work skips Stage, and a
    /// committed but unpushed session offers only Push.
    fn git_offers(&self, cx: &gpui::App) -> Vec<GitAction> {
        let mut offers = if self.git.session_git.unstaged {
            GitAction::ALL.to_vec()
        } else if self.git.session_git.staged {
            vec![GitAction::Commit, GitAction::CommitPush]
        } else if self.git.session_unpushed {
            return vec![GitAction::Push];
        } else {
            return Vec::new();
        };
        let last = cx
            .try_global::<LastGitAction>()
            .map_or(GitAction::Commit, |last| last.0);
        let current = if offers.contains(&last) {
            last
        } else {
            GitAction::Commit
        };
        offers.retain(|action| *action != current);
        offers.insert(0, current);
        offers
    }
    /// Idle with nothing queued, so a click starts at once. Keep, Stage and
    /// turns without edits leave the pill available until the work is pushed
    /// or the files are clean.
    fn git_actions_shown(&self, cx: &gpui::App) -> bool {
        (self.git.session_git.uncommitted() || self.git.session_unpushed)
            && self.git_actions_ready(cx)
    }
    /// Everything the pill needs except work to act on: `/stage` and
    /// `/commit` may still ask, and the agent says when it changed nothing.
    pub(super) fn git_actions_ready(&self, cx: &gpui::App) -> bool {
        !self.blocked_by(
            &[
                Blocker::HistoryUnloaded,
                Blocker::Busy,
                Blocker::Stopping,
                Blocker::AccountSwitch,
                Blocker::PreparingWorktree,
                Blocker::QueuedMessages,
                Blocker::Remote,
                Blocker::Mono,
                Blocker::WorktreeRemoved,
            ],
            cx,
        )
    }
    pub(super) fn git_action_menu_items(&self, cx: &gpui::App) -> Vec<MenuItem> {
        let offers = self.git_offers(cx);
        let current = offers.first().copied();
        offers
            .into_iter()
            .map(|action| {
                MenuAction::new(
                    SharedString::from(format!("git-action:{}", action.id())),
                    action.label(),
                )
                .icon(action.icon())
                .description(action.description())
                .checked(Some(action) == current)
                .into()
            })
            .collect()
    }
    /// A menu pick: `true` when `id` was one of the pill's actions.
    pub(super) fn git_action_choice(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let Some(action) = id.strip_prefix("git-action:").and_then(GitAction::from_id) else {
            return false;
        };
        if !self.git_offers(cx).contains(&action) {
            return true;
        }
        self.run_git_action(action, cx);
        true
    }
    /// Starts the turn straight away, without the composer's modes or
    /// attachments; the transcript shows the short message, the agent gets
    /// the full prompt.
    pub(crate) fn run_git_action(&mut self, action: GitAction, cx: &mut Context<Self>) {
        if !self.git_actions_shown(cx) {
            return;
        }
        self.start_git_action(action, cx);
    }
    /// `/stage` or `/commit` typed in the composer: the pill's action, also
    /// when the pill is hidden, unless a skill of that name claims it.
    /// Returns true when `text` was handled here.
    pub(super) fn git_action_command(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let Some(action) = [GitAction::Stage, GitAction::Commit]
            .into_iter()
            .find(|action| text.eq_ignore_ascii_case(&format!("/{}", action.id())))
        else {
            return false;
        };
        if self
            .composer
            .completion()
            .read(cx)
            .has_user_command(action.id())
        {
            return false;
        }
        if self.composer.input().read(cx).is_composing() {
            return true;
        }
        if !self.git_actions_ready(cx) {
            self.turn.set_status(
                if self.blocked_by(&[Blocker::Busy, Blocker::QueuedMessages], cx) {
                    format!(
                        "Wait for the current turn and queued messages before /{}.",
                        action.id()
                    )
                } else {
                    format!("/{} is not available in this session.", action.id())
                },
            );
            cx.notify();
            return true;
        }
        self.composer.input().update(cx, |input, cx| {
            input.take(cx);
        });
        self.composer
            .completion()
            .update(cx, |completion, cx| completion.dismiss(cx));
        self.start_git_action(action, cx);
        true
    }
    fn start_git_action(&mut self, action: GitAction, cx: &mut Context<Self>) {
        // Push is only ever the follow-up, never the pill's habit.
        if action != GitAction::Push {
            cx.set_global(LastGitAction(action));
        }
        let mut message = self.message(action.message().to_owned(), Vec::new(), None, cx);
        message.prepared_prompt = Some(action.prompt());
        self.launch_action(message, None, Some(action.id().to_owned()), cx);
        cx.notify();
    }
    /// The split pill: run the current action, or pick another from the
    /// chevron, like the footer's Actions button.
    pub(super) fn git_action_pill(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.git_actions_shown(cx) {
            return None;
        }
        let offers = self.git_offers(cx);
        let current = *offers.first()?;
        let has_menu = offers.len() > 1;
        let menu_open = self.menu_is(ComposerMenu::GitActions);
        let segment = |id: &'static str| {
            div()
                .id(id)
                .role(Role::Button)
                .h_full()
                .flex()
                .items_center()
                .rounded_full()
                .text_color(content(0.7))
                .cursor_pointer()
                .hover(|s| s.bg(content(0.06)).text_color(content(1.)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        };
        let main = segment("git-action-run")
            .aria_label(SharedString::from(current.message()))
            .pl(px(10.))
            .pr(px(if has_menu { 8. } else { 10. }))
            .gap(px(6.))
            .child(icon(current.icon(), 14.).text_color(content(0.55)))
            .child(div().text_size(px(12.)).child(current.label()))
            .on_click(cx.listener(move |this, _, _, cx| this.run_git_action(current, cx)));
        let chevron = segment("git-action-menu")
            .aria_label("Git actions")
            .aria_expanded(menu_open)
            .relative()
            .px(px(7.))
            .justify_center()
            .when(menu_open, |d| d.bg(content(0.06)).text_color(content(1.)))
            .child(icon("chevron-down", 14.))
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_menu(ComposerMenu::GitActions, window, cx)
            }));
        Some(
            div()
                .id("git-actions")
                .debug_selector(|| "git-actions".into())
                .role(Role::Group)
                .aria_label("Git actions")
                .relative()
                .h(px(30.))
                .flex()
                .items_stretch()
                .rounded_full()
                .border_1()
                .border_color(content(0.1))
                // Hover fills stay clear of the rim.
                .p(px(3.))
                .group("git-actions")
                .child(crate::transcript::floating_surface())
                // The menu opens from the pill's left end, not the chevron.
                .child(self.git.action_anchor.probe())
                .child(main)
                .when(has_menu, |d| {
                    // Dropped while either half is lit, so the fill reads whole.
                    d.child(
                        div()
                            .w_px()
                            .my(px(4.))
                            .bg(content(0.1))
                            .group_hover("git-actions", |s| s.bg(gpui::transparent_black()))
                            .when(menu_open, |d| d.bg(gpui::transparent_black())),
                    )
                    .child(chevron)
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Conversation, LastGitAction};
    use crate::{input, session_work::GitAction, store::Database};
    use gpui::{TestAppContext, prelude::*};
    use monocode_core::{
        store::Store,
        tool::{ToolCall, ToolState},
        transcript::Row,
    };
    use std::{path::Path, sync::atomic::Ordering};

    struct Repo(std::path::PathBuf);
    impl Repo {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "monocode-git-actions-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst),
            ));
            std::fs::create_dir_all(&root).unwrap();
            let repo = Self(std::fs::canonicalize(root).unwrap());
            repo.git(&["init"]);
            repo.git(&["config", "core.autocrlf", "false"]);
            for name in ["own.rs", "other.rs"] {
                std::fs::write(repo.0.join(name), "base\n").unwrap();
            }
            repo.git(&["add", "."]);
            repo.git(&["commit", "-m", "Base"]);
            std::fs::write(repo.0.join("other.rs"), "another session\n").unwrap();
            repo
        }
        fn git(&self, args: &[&str]) {
            let result = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&self.0)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        fn cwd(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[gpui::test]
    fn session_pill_survives_keep_questions_and_stage_but_clears_on_commit_or_undo(
        cx: &mut TestAppContext,
    ) {
        let repo = Repo::new();
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", &repo.cwd()).unwrap();
        summary.provider = "fixture".into();
        summary.has_messages = true;
        let other_summary = store.create("codex", &repo.cwd()).unwrap();
        let mut edit = ToolCall::new("edit", "Edit");
        edit.state = ToolState::Completed;
        edit.input =
            serde_json::json!({"file_path":repo.0.join("own.rs"), "cwd":repo.cwd()}).to_string();
        let row = |role: &str, text: String| Row {
            role: role.into(),
            text,
            first: true,
            sent_at: None,
            action: None,
        };
        store
            .write_rows(
                summary.id,
                0,
                &[
                    row("user", "Edit own.rs".into()),
                    row("tool", serde_json::to_string(&edit).unwrap()),
                    row("user", "Explain that change".into()),
                    row("assistant", "An explanation without further edits".into()),
                ],
            )
            .unwrap();
        let store = Database::new(store);
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, store.clone(), cx);
                    view.load(cx);
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let shown = |visual: &mut gpui::VisualTestContext| {
            visual.run_until_parked();
            visual.debug_bounds("git-actions").is_some()
        };
        assert!(!shown(visual), "only another session's file is dirty");
        window
            .update(visual, |view, _, _| {
                assert!(view.turn.loaded(), "{}", view.turn.status());
                assert_eq!(
                    view.git.session_edits,
                    [repo.0.join("own.rs").to_string_lossy()]
                );
            })
            .unwrap();

        std::fs::write(repo.0.join("own.rs"), "this session\n").unwrap();
        window
            .update(visual, |view, _, cx| view.sync_review(cx))
            .unwrap();
        assert!(
            shown(visual),
            "restored edits survive a later plain question"
        );

        window
            .update(visual, |view, _, cx| {
                view.review.update(cx, |review, cx| {
                    review.set_files(Vec::new(), cx);
                    cx.emit(crate::session_review::SessionReviewEvent::Changed);
                });
            })
            .unwrap();
        assert!(
            shown(visual),
            "Keep clears the card, not uncommitted session edits"
        );

        window
            .update(visual, |view, _, cx| {
                let at = view.transcript.read(cx).source_rows().len();
                view.transcript.update(cx, |view, cx| {
                    view.patch(
                        at,
                        vec![
                            row("user", "One more question".into()),
                            row("assistant", "Another explanation".into()),
                        ],
                        cx,
                    )
                });
                view.sync_review(cx);
            })
            .unwrap();
        assert!(shown(visual), "another turn with no edits keeps the pill");

        let other = window
            .update(visual, |_, _, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(other_summary, store, cx);
                    view.turn.set_loaded(true);
                    view.sync_review(cx);
                    view
                })
            })
            .unwrap();
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(
                !other.read(cx).git_actions_shown(cx),
                "a session with no edits never inherits the pill"
            )
        });

        let other_repo = Repo::new();
        std::fs::write(other_repo.0.join("own.rs"), "another checkout\n").unwrap();
        window
            .update(visual, |view, _, cx| {
                view.refresh_git_actions(cx);
                view.settings.worktree_cwd = Some(other_repo.cwd());
                view.sync_review(cx);
            })
            .unwrap();
        assert!(
            !shown(visual),
            "a late read cannot leak into another checkout"
        );
        window
            .update(visual, |view, _, cx| {
                view.settings.worktree_cwd = None;
                view.sync_review(cx);
            })
            .unwrap();
        assert!(shown(visual));

        repo.git(&["add", "own.rs"]);
        window
            .update(visual, |view, _, cx| view.refresh_git_actions(cx))
            .unwrap();
        assert!(shown(visual), "staged changes are still uncommitted");
        repo.git(&["commit", "-m", "Own changes"]);
        window
            .update(visual, |view, _, cx| view.refresh_git_actions(cx))
            .unwrap();
        assert!(
            !shown(visual),
            "commit hides the pill even with other dirty files"
        );

        std::fs::write(repo.0.join("own.rs"), "another edit\n").unwrap();
        window
            .update(visual, |view, _, cx| view.sync_review(cx))
            .unwrap();
        assert!(shown(visual));
        std::fs::write(repo.0.join("own.rs"), "this session\n").unwrap();
        window
            .update(visual, |view, _, cx| view.refresh_git_actions(cx))
            .unwrap();
        assert!(!shown(visual), "reverting the edits also hides the pill");
    }

    #[gpui::test]
    fn shell_edits_in_the_recorded_turns_offer_the_pill(cx: &mut TestAppContext) {
        let repo = Repo::new();
        std::fs::write(repo.0.join("own.rs"), "written by a shell command\n").unwrap();
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", &repo.cwd()).unwrap();
        summary.provider = "fixture".into();
        summary.has_messages = true;
        let row = |role: &str, text: &str| Row {
            role: role.into(),
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        store
            .write_rows(
                summary.id,
                0,
                &[row("user", "Append a line"), row("assistant", "Done")],
            )
            .unwrap();
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.load(cx);
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let shown = |visual: &mut gpui::VisualTestContext| {
            visual.run_until_parked();
            visual.debug_bounds("git-actions").is_some()
        };
        assert!(!shown(visual), "no Edit tool call names the file");
        let file = monocode_core::checkpoint::CheckpointFile {
            path: repo.0.join("own.rs").to_string_lossy().into_owned(),
            relative: "own.rs".into(),
            status: "modified".into(),
            additions: 1,
            deletions: 1,
            exact: true,
            undoable: true,
        };
        window
            .update(visual, |view, _, cx| {
                view.review.update(cx, |r, cx| r.set_files(vec![file], cx));
            })
            .unwrap();
        assert!(shown(visual), "the recorded turn's shell edit counts");
        assert!(
            visual.debug_bounds("changes-pill").is_some(),
            "the changes pill sits beside it"
        );
    }

    #[gpui::test]
    fn an_edit_the_review_showed_first_is_still_saved(cx: &mut TestAppContext) {
        let repo = Repo::new();
        let own = repo.0.join("own.rs").to_string_lossy().into_owned();
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", &repo.cwd()).unwrap();
        summary.provider = "fixture".into();
        let session = summary.id;
        let store = Database::new(store);
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, store.clone(), cx);
                    view.turn.set_loaded(true);
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let file = monocode_core::checkpoint::CheckpointFile {
            path: own.clone(),
            relative: "own.rs".into(),
            status: "modified".into(),
            additions: 1,
            deletions: 1,
            exact: true,
            undoable: true,
        };
        window
            .update(visual, |view, _, cx| {
                view.review.update(cx, |r, cx| r.set_files(vec![file], cx));
            })
            .unwrap();
        visual.run_until_parked();
        let mut edit = ToolCall::new("edit", "Edit");
        edit.state = ToolState::Completed;
        edit.input = serde_json::json!({ "file_path": own }).to_string();
        window
            .update(visual, |view, _, cx| {
                assert_eq!(view.git.session_edits, std::slice::from_ref(&own));
                view.transcript.update(cx, |transcript, cx| {
                    transcript.patch(
                        0,
                        vec![Row {
                            role: "tool".into(),
                            text: serde_json::to_string(&edit).unwrap(),
                            first: true,
                            sent_at: None,
                            action: None,
                        }],
                        cx,
                    )
                });
                view.sync_review(cx);
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            store.lock().unwrap().session_edits(session).unwrap(),
            Some(vec![own]),
            "the saved set outlives the window, so it holds every edit row read"
        );
    }

    #[gpui::test]
    fn a_mono_chat_saves_no_session_edits(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/fixture").unwrap();
        summary.provider = "fixture".into();
        let session = summary.id;
        let store = Database::new(store);
        let view = cx.new(|cx| {
            let mut view = Conversation::new(summary, store.clone(), cx);
            view.turn.set_loaded(true);
            view.mono
                .set_context_for_test(Some(monocode_core::agent::MonoContext {
                    mono: Default::default(),
                    root: "/fixture".into(),
                    executable: "/fixture/binary".into(),
                }));
            view
        });
        let mut edit = ToolCall::new("edit", "Edit");
        edit.state = ToolState::Completed;
        edit.input = serde_json::json!({ "file_path": "/fixture/own.rs" }).to_string();
        view.update(cx, |view, cx| {
            view.transcript.update(cx, |transcript, cx| {
                transcript.patch(
                    0,
                    vec![Row {
                        role: "tool".into(),
                        text: serde_json::to_string(&edit).unwrap(),
                        first: true,
                        sent_at: None,
                        action: None,
                    }],
                    cx,
                )
            });
            view.refresh_git_actions(cx);
            assert_eq!(view.git.session_edits, ["/fixture/own.rs"]);
        });
        cx.run_until_parked();
        assert_eq!(store.lock().unwrap().session_edits(session).unwrap(), None);
    }

    #[gpui::test]
    fn the_pill_requires_session_changes_and_sends_straight_away(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        // Fails after saving the turn, without launching a real provider.
        let mut summary = store
            .create("codex", "/missing/git-action-project")
            .unwrap();
        summary.provider = "fixture".into();
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let shown = |visual: &mut gpui::VisualTestContext| {
            visual.run_until_parked();
            visual.debug_bounds("git-actions").is_some()
        };
        assert!(!shown(visual), "this session changed nothing");

        let file = monocode_core::checkpoint::CheckpointFile {
            path: "/missing/git-action-project/a.rs".into(),
            relative: "a.rs".into(),
            status: "modified".into(),
            additions: 1,
            deletions: 0,
            exact: true,
            undoable: true,
        };
        window
            .update(visual, |view, _, cx| {
                view.review.update(cx, |r, cx| r.set_files(vec![file], cx));
                view.git.session_git.unstaged = true;
                view.turn.set_busy(true);
                cx.notify();
            })
            .unwrap();
        assert!(!shown(visual), "the agent is still working");

        window
            .update(visual, |view, _, cx| {
                view.turn.set_busy(false);
                cx.notify();
            })
            .unwrap();
        assert!(shown(visual), "idle after a turn that changed files");

        window
            .update(visual, |view, _, cx| {
                view.settings.plan = true;
                view.run_git_action(GitAction::Stage, cx);
                // Sent at once, not parked in the queue above the composer.
                assert!(view.follow_ups.is_empty());
                assert!(view.turn.busy());
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.is_prompt())
                        .map(|row| row.text.as_str())
                        .collect::<String>(),
                    "Stage your changes"
                );
                assert_eq!(
                    rows.iter().find_map(GitAction::of_row),
                    Some(GitAction::Stage),
                    "the row records the action that sent it"
                );
                // The composer keeps its own selections for the next message.
                assert!(view.settings.plan);
            })
            .unwrap();
        assert!(!shown(visual), "hidden while its turn runs");
    }

    #[gpui::test]
    fn a_session_out_of_sight_rereads_git_when_it_appears(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/missing/git-shown").unwrap();
        summary.provider = "fixture".into();
        let window = cx.update(|cx| {
            input::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view
                })
            })
            .unwrap()
        });
        window
            .update(cx, |view, _, cx| {
                let project = view.review.read(cx).session().1.to_owned();
                let generation = view.git.session_edits_generation;
                view.git_changed(&project, cx);
                view.git_changed("/another/checkout", cx);
                assert_eq!(
                    view.git.session_edits_generation, generation,
                    "out of sight, a change costs no git processes"
                );
                assert!(view.git.actions_stale);

                view.set_shown(true, cx);
                assert_eq!(view.git.session_edits_generation, generation + 1);
                assert!(!view.git.actions_stale);

                view.git_changed(&project, cx);
                assert_eq!(
                    view.git.session_edits_generation,
                    generation + 2,
                    "on screen, it rereads at once"
                );
                view.git_changed("/another/checkout", cx);
                assert_eq!(view.git.session_edits_generation, generation + 2);
                view.set_shown(false, cx);
                view.set_shown(true, cx);
                assert_eq!(
                    view.git.session_edits_generation,
                    generation + 2,
                    "reappearing with nothing missed reads nothing"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_pill_moves_on_to_the_next_step(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/missing/git-next-step").unwrap();
        summary.provider = "fixture".into();
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |view, _, cx| {
                cx.set_global(LastGitAction(GitAction::Stage));
                view.git.session_git = monocode_core::git::SessionChanges {
                    staged: false,
                    unstaged: true,
                };
                assert_eq!(view.git_offers(cx), GitAction::ALL, "the habit leads");

                view.git.session_git.staged = true;
                view.git.session_git.unstaged = false;
                assert_eq!(
                    view.git_offers(cx),
                    [GitAction::Commit, GitAction::CommitPush],
                    "staged work skips Stage"
                );
                assert!(view.git_action_choice("git-action:stage", cx));
                assert!(
                    !view.turn.busy(),
                    "an action no longer offered does nothing"
                );

                view.git.session_git = Default::default();
                assert!(!view.git_actions_shown(cx));
                view.git.session_unpushed = true;
                assert!(view.git_actions_shown(cx));
                assert_eq!(view.git_offers(cx), [GitAction::Push]);
                view.run_git_action(GitAction::Push, cx);
                assert!(view.turn.busy());
                assert_eq!(
                    cx.global::<LastGitAction>().0,
                    GitAction::Stage,
                    "Push never becomes the habit"
                );
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter().find_map(GitAction::of_row),
                    Some(GitAction::Push),
                    "the sent row records the action"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn typing_a_pills_message_sends_an_ordinary_turn(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/missing/git-typed").unwrap();
        summary.provider = "fixture".into();
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |view, _, cx| {
                view.composer.input().update(cx, |input, cx| {
                    input.set_text(GitAction::Commit.message().into(), cx)
                });
                view.send(cx);
                assert!(view.turn.busy());
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.is_prompt())
                        .map(|row| row.text.as_str())
                        .collect::<String>(),
                    GitAction::Commit.message()
                );
                assert_eq!(rows.iter().find_map(GitAction::of_row), None);
            })
            .unwrap();
    }

    #[gpui::test]
    fn slash_commands_run_the_pills_actions(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/missing/git-command").unwrap();
        summary.provider = "fixture".into();
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |view, _, cx| {
                view.turn.set_busy(true);
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("/commit".into(), cx));
                view.send(cx);
                assert!(view.follow_ups.is_empty(), "never queued");
                assert_eq!(
                    view.composer.input().read(cx).text(),
                    "/commit",
                    "draft kept"
                );

                // Works without the pill: the agent finds its own changes.
                view.turn.set_busy(false);
                assert!(!view.git_actions_shown(cx));
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("/Commit ".into(), cx));
                view.send(cx);
                assert!(view.turn.busy());
                assert!(view.composer.input().read(cx).text().is_empty());
                let rows = view.transcript.read(cx).source_rows();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.is_prompt())
                        .map(|row| row.text.as_str())
                        .collect::<String>(),
                    "Commit your changes"
                );
                assert_eq!(cx.global::<LastGitAction>().0, GitAction::Commit);
            })
            .unwrap();
    }

    #[test]
    fn only_a_row_that_records_an_action_is_one() {
        let row = |text: &str, action: Option<&str>| Row {
            role: "user".into(),
            text: text.into(),
            first: true,
            sent_at: None,
            action: action.map(str::to_owned),
        };
        assert_eq!(
            GitAction::of_row(&row("Commit and push your changes", Some("commit-push")))
                .map(GitAction::icon),
            Some("cloud-upload")
        );
        for action in GitAction::EVERY {
            assert_eq!(GitAction::of_row(&row(action.message(), None)), None);
            assert_eq!(
                GitAction::of_row(&row("anything", Some(action.id()))),
                Some(action)
            );
        }
        assert_eq!(GitAction::of_row(&row("Commit", Some("unknown"))), None);
    }

    #[test]
    fn prompts_scope_the_work_to_the_agents_own_changes() {
        for action in GitAction::ALL {
            let prompt = action.prompt();
            assert!(prompt.contains("Never use `git add .`"));
            assert!(prompt.contains("only what you changed"));
            assert_eq!(
                prompt.contains("-- <paths>"),
                action != GitAction::Stage,
                "{action:?}"
            );
            assert_eq!(
                prompt.contains("Never force-push"),
                action == GitAction::CommitPush,
                "{action:?}"
            );
        }
        assert!(GitAction::Stage.prompt().contains("Do not commit."));
    }
}
