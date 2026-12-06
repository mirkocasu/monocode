//! The composer's searchable branch picker and existing-worktree list.
use crate::ui::icon;
use crate::{input, popover, theme::*};
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, Role, Subscription, Window,
    div, prelude::*, px,
};
use monocode_core::git::{self, Snapshot};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Branch,
    Base,
    Worktree,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn all_picker_modes_start_with_cached_choices_and_keep_them_after_refresh_failure(
        cx: &mut TestAppContext,
    ) {
        let cwd = "/nonexistent/monocode-cached-git-picker";
        crate::git_status::remember(
            cwd,
            &Snapshot {
                current: Some("main".into()),
                branches: vec![
                    git::Branch {
                        name: "main".into(),
                        remote: None,
                    },
                    git::Branch {
                        name: "feature".into(),
                        remote: None,
                    },
                ],
                worktrees: vec![git::Worktree {
                    path: cwd.into(),
                    branch: Some("main".into()),
                    main: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let pickers: Vec<_> = [Mode::Branch, Mode::Base, Mode::Worktree]
            .into_iter()
            .map(|mode| {
                let picker = cx.new(|cx| GitPicker::new(cwd.into(), mode, None, cx));
                picker.update(cx, |view, cx| {
                    assert!(
                        view.state.is_some(),
                        "choices are available before any background work"
                    );
                    assert_eq!(
                        view.choices(cx).len(),
                        if mode == Mode::Worktree { 1 } else { 2 }
                    );
                });
                picker
            })
            .collect();
        cx.run_until_parked();
        for picker in pickers {
            picker.update(cx, |view, cx| {
                assert!(view.error.is_some());
                assert!(
                    !view.choices(cx).is_empty(),
                    "a failed refresh retains usable choices"
                );
            });
        }
        assert!(crate::git_status::get(cwd).is_some());
    }

    #[gpui::test]
    fn a_branch_picked_right_after_opening_is_what_the_chat_reads_next(cx: &mut TestAppContext) {
        let root =
            std::env::temp_dir().join(format!("monocode-git-picker-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let run = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        run(&["init", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "base"]);
        run(&["branch", "feature"]);
        let picker = cx.new(|cx| GitPicker::new(root.clone(), Mode::Branch, None, cx));
        cx.run_until_parked();
        picker.update(cx, |view, cx| {
            let ix = view
                .choices(cx)
                .iter()
                .position(|choice| matches!(choice, Choice::Branch(b) if b.name == "feature"))
                .unwrap();
            view.pick(ix, cx);
        });
        cx.run_until_parked();
        // The menu's own read moments ago must not answer for the new HEAD.
        let state = crate::git_status::load(&root).unwrap();
        assert_eq!(state.current.as_deref(), Some("feature"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[gpui::test]
    fn the_current_worktree_is_resolved_once_per_snapshot(cx: &mut TestAppContext) {
        let root = std::env::temp_dir().join(format!("monocode-git-picker-{}", std::process::id()));
        let real = root.join("project");
        let link = root.join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real_path = real.to_string_lossy().into_owned();
        crate::git_status::remember(
            &link.to_string_lossy(),
            &Snapshot {
                worktrees: vec![
                    git::Worktree {
                        path: format!("{real_path}-other"),
                        branch: Some("other".into()),
                        ..Default::default()
                    },
                    git::Worktree {
                        path: real_path.clone(),
                        branch: Some("main".into()),
                        main: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| GitPicker::new(link.clone(), Mode::Worktree, None, cx))
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("git-option-1-selected").is_some());
        std::fs::remove_file(&link).unwrap();
        window.update(visual, |_, _, cx| cx.notify()).unwrap();
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("git-option-1-selected").is_some(),
            "rendering reads no paths from disk"
        );
        assert!(visual.debug_bounds("git-option-0-selected").is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}
pub(crate) enum Picked {
    Changed,
    Base(String),
    Worktree(String),
    Dismissed,
}
pub(crate) struct GitPicker {
    cwd: PathBuf,
    mode: Mode,
    selected: Option<String>,
    state: Option<Snapshot>,
    search: Entity<input::Input>,
    active: usize,
    busy: bool,
    existing_only: bool,
    /// The worktree holding `cwd`, resolved once per snapshot.
    current: Option<String>,
    error: Option<String>,
    _changed: Subscription,
}
#[derive(Clone)]
enum Choice {
    Branch(git::Branch),
    Create(String),
    Worktree(git::Worktree),
}
impl EventEmitter<Picked> for GitPicker {}
impl GitPicker {
    pub(crate) fn new(
        cwd: PathBuf,
        mode: Mode,
        selected: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            input::Input::field(
                if mode == Mode::Worktree {
                    "Search working copies"
                } else {
                    "Search branches"
                },
                if mode == Mode::Worktree {
                    "Search working copies…"
                } else {
                    "Search branches…"
                },
                content(0.4),
                cx,
            )
        });
        let changed = cx.subscribe(&search, |this, _, _: &input::Changed, cx| {
            this.active = 0;
            cx.notify();
        });
        let state = crate::git_status::get(&cwd.to_string_lossy());
        let worktrees = mode == Mode::Worktree;
        let current = state
            .as_ref()
            .filter(|_| worktrees)
            .and_then(|state| current_worktree(&cwd, state));
        let load_cwd = cwd.clone();
        let work = cx.background_executor().spawn(async move {
            crate::git_status::load(&load_cwd).map(|state| {
                let current = worktrees
                    .then(|| current_worktree(&load_cwd, &state))
                    .flatten();
                (state, current)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((state, current)) => {
                        this.state = Some(state);
                        this.current = current;
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        Self {
            cwd,
            mode,
            selected,
            state,
            search,
            active: 0,
            busy: false,
            existing_only: false,
            current,
            error: None,
            _changed: changed,
        }
    }
    pub(crate) fn focus(&self, cx: &gpui::App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
    pub(crate) fn mode(&self) -> Mode {
        self.mode
    }
    /// The workspace submenu contains available linked copies; the parent
    /// already offers the project folder through Current checkout.
    pub(crate) fn existing_worktrees(mut self) -> Self {
        self.existing_only = true;
        self
    }
    fn choices(&self, cx: &gpui::App) -> Vec<Choice> {
        let query = self.search.read(cx).text().trim().to_owned();
        let needle = query.to_lowercase();
        let Some(state) = &self.state else {
            return Vec::new();
        };
        if self.mode == Mode::Worktree {
            return state
                .worktrees
                .iter()
                .filter(|tree| !self.existing_only || crate::git_status::is_linked(tree))
                .filter(|tree| {
                    format!(
                        "{} {}",
                        tree.branch.as_deref().unwrap_or("detached"),
                        tree.path
                    )
                    .to_lowercase()
                    .contains(&needle)
                })
                .cloned()
                .map(Choice::Worktree)
                .collect();
        }
        let mut choices: Vec<_> = state
            .branches
            .iter()
            .filter(|branch| {
                format!("{} {}", branch.name, branch.remote.as_deref().unwrap_or(""))
                    .to_lowercase()
                    .contains(&needle)
            })
            .cloned()
            .map(Choice::Branch)
            .collect();
        if self.mode == Mode::Branch
            && !query.is_empty()
            && !state
                .branches
                .iter()
                .any(|b| b.remote.is_none() && b.name == query)
        {
            choices.push(Choice::Create(query));
        }
        choices
    }
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.active = self
            .active
            .saturating_add_signed(delta)
            .min(self.choices(cx).len().saturating_sub(1));
        cx.notify();
    }
    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(choice) = self.choices(cx).get(ix).cloned() else {
            return;
        };
        match choice {
            Choice::Worktree(tree) => {
                if !tree.missing {
                    cx.emit(Picked::Worktree(tree.path));
                }
            }
            Choice::Branch(branch) if self.mode == Mode::Base => {
                cx.emit(Picked::Base(
                    branch.remote.map_or(branch.name.clone(), |remote| {
                        format!("{remote}/{}", branch.name)
                    }),
                ));
            }
            Choice::Branch(branch)
                if branch.remote.is_none()
                    && self.state.as_ref().and_then(|s| s.current.as_ref())
                        == Some(&branch.name) =>
            {
                cx.emit(Picked::Dismissed)
            }
            choice => {
                self.busy = true;
                self.error = None;
                let cwd = self.cwd.clone();
                let work = cx.background_executor().spawn(async move {
                    let result = crate::git_status::mutate(&cwd, || match &choice {
                        Choice::Branch(branch) => git::checkout(&cwd, branch),
                        Choice::Create(name) => git::create_branch(&cwd, name),
                        _ => unreachable!(),
                    });
                    // The list this menu opened on may still count as fresh;
                    // the chat rereads its branch right after.
                    crate::git_status::invalidate(&cwd.to_string_lossy());
                    result
                });
                cx.spawn(async move |this, cx| {
                    let result = work.await;
                    let _ = this.update(cx, |this, cx| {
                        this.busy = false;
                        match result {
                            Ok(()) => cx.emit(Picked::Changed),
                            Err(error) => this.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }
}
/// The worktree whose real path is `cwd`'s, which may be spelled through a
/// symlink.
fn current_worktree(cwd: &Path, state: &Snapshot) -> Option<String> {
    let cwd = std::fs::canonicalize(cwd).ok()?;
    state
        .worktrees
        .iter()
        .find(|tree| std::fs::canonicalize(&tree.path).ok().as_ref() == Some(&cwd))
        .map(|tree| tree.path.clone())
}
impl gpui::Render for GitPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let choices = self.choices(cx);
        let empty = choices.is_empty();
        let rows: Vec<AnyElement> = choices
            .into_iter()
            .enumerate()
            .map(|(ix, choice)| {
                let (label, detail, selected, disabled, path) = match choice {
                    Choice::Branch(branch) => {
                        let full = branch
                            .remote
                            .as_ref()
                            .map_or(branch.name.clone(), |r| format!("{r}/{}", branch.name));
                        let selected = if self.mode == Mode::Base {
                            self.selected.as_ref() == Some(&full)
                        } else {
                            branch.remote.is_none()
                                && self.state.as_ref().and_then(|s| s.current.as_ref())
                                    == Some(&branch.name)
                        };
                        (branch.name, branch.remote, selected, false, "git-branch")
                    }
                    Choice::Create(name) => (
                        format!("Create branch ‘{name}’"),
                        None,
                        false,
                        false,
                        "plus",
                    ),
                    Choice::Worktree(tree) => {
                        let selected = if self.existing_only {
                            self.selected.as_deref().is_some_and(|path| {
                                monocode_core::files::path_key(path)
                                    == monocode_core::files::path_key(&tree.path)
                            })
                        } else {
                            self.current.as_ref() == Some(&tree.path)
                        };
                        (
                            crate::git_status::worktree_label(&tree),
                            Some(if tree.main {
                                "Project folder".into()
                            } else {
                                tree.path
                            }),
                            selected,
                            tree.missing,
                            if tree.main {
                                "git-branch"
                            } else {
                                "folder-tree"
                            },
                        )
                    }
                };
                div()
                    .id(("git-option", ix))
                    .debug_selector(move || format!("git-option-{ix}"))
                    .role(Role::ListBoxOption)
                    .aria_label(label.clone())
                    .aria_selected(selected)
                    .flex_shrink_0()
                    .min_h(px(32.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_color(content(if disabled || self.busy { 0.35 } else { 0.9 }))
                    .when(ix == self.active, |d| d.bg(content(0.08)))
                    .child(icon(path, 14.).text_color(content(0.5)))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .child(div().truncate().text_size(px(12.)).child(label))
                            .when_some(detail, |d, detail| {
                                d.child(
                                    div()
                                        .truncate()
                                        .text_size(px(10.))
                                        .text_color(content(0.4))
                                        .child(detail),
                                )
                            }),
                    )
                    .when(selected, |d| {
                        d.child(
                            icon("check-2", 14.)
                                .debug_selector(move || format!("git-option-{ix}-selected")),
                        )
                    })
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            this.active = ix;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(ix, cx)))
                    .into_any_element()
            })
            .collect();
        let existing_only = self.existing_only;
        div()
            .id("git-picker")
            .debug_selector(move || {
                if existing_only {
                    "existing-worktrees-submenu".into()
                } else {
                    "git-picker".into()
                }
            })
            .role(Role::Dialog)
            .aria_label(if existing_only {
                "Existing worktrees"
            } else if self.mode == Mode::Worktree {
                "Working copies"
            } else if self.mode == Mode::Base {
                "Worktree base branch"
            } else {
                "Branches"
            })
            .key_context("GitPicker")
            .w_full()
            .when(!existing_only, |d| d.h_full())
            .when(existing_only, |d| d.max_h(px(320.)))
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .capture_action(cx.listener(|this, _: &input::Left, window, cx| {
                if this.existing_only && this.search.read(cx).text().is_empty() {
                    window.dispatch_action(Box::new(popover::CloseSubmenu), cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &input::Up, _, cx| {
                this.step(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &input::Down, _, cx| {
                this.step(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &input::Submit, _, cx| {
                this.pick(this.active, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|_, _: &popover::Cancel, _, cx| {
                cx.emit(Picked::Dismissed);
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|_, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.emit(Picked::Dismissed);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .h(px(36.))
                    .px(px(12.))
                    .border_b_1()
                    .border_color(content(0.07))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(icon("search", 14.).text_color(content(0.4)))
                    .child(div().flex_1().min_w_0().child(self.search.clone())),
            )
            .child(
                div()
                    .id("git-choices")
                    .role(Role::ListBox)
                    .aria_label("Working copy options")
                    .when(!existing_only, |d| d.flex_1())
                    .when(existing_only, |d| d.max_h(px(284.)))
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(4.))
                    .flex()
                    .flex_col()
                    .children(rows)
                    .when(empty, |d| {
                        d.child(
                            div()
                                .p(px(12.))
                                .text_size(px(12.))
                                .text_color(content(0.45))
                                .child(if self.state.is_none() && self.error.is_none() {
                                    "Loading…"
                                } else if existing_only
                                    && self.search.read(cx).text().trim().is_empty()
                                {
                                    "No existing worktrees"
                                } else {
                                    "No matches"
                                }),
                        )
                    }),
            )
            .when(self.mode == Mode::Branch, |d| {
                d.child(
                    div()
                        .px(px(12.))
                        .py(px(6.))
                        .text_size(px(10.))
                        .text_color(content(0.4))
                        .child("Type a new name to create a branch"),
                )
            })
            .when_some(self.error.clone(), |d, error| {
                d.child(
                    div()
                        .p(px(10.))
                        .text_size(px(11.))
                        .text_color(gpui::rgb(crate::ui::DANGER))
                        .child(error),
                )
            })
    }
}
