use super::{
    Inbox,
    ui::{action, icon_action, icon_action_ink, menu_row},
};
use crate::{
    input::Input,
    popover::{Anchor, popover},
    theme::*,
    ui::{AnchorSlot, icon},
};
use gpui::{AnyElement, Context, Entity, FontWeight, Hsla, Role, div, prelude::*, px, rgb};
use monocode_core::inbox::Item;
use std::path::PathBuf;

pub(super) struct State {
    pub(super) comment: Entity<Input>,
    pub(super) posting: bool,
    pub(super) post_error: Option<String>,
    pub(super) reply: Option<(String, String)>,
    pub(super) acting: bool,
    pub(super) merge_action: String,
    pub(super) start_project: PathBuf,
    pub(super) project_picker: bool,
    pub(super) project_anchor: AnchorSlot,
    pub(super) action_menu: bool,
    pub(super) action_anchor: AnchorSlot,
    pub(super) pr_action_anchors: [AnchorSlot; 4],
    pub(super) error: Option<String>,
    pub(super) notice: Option<String>,
    pub(super) confirm_action: Option<String>,
}

impl Inbox {
    pub(super) fn post_comment(&mut self, cx: &mut Context<Self>) {
        if self.actions.posting {
            return;
        }
        let Some(item) = self.item() else {
            return;
        };
        let body = self.actions.comment.read(cx).text().trim().to_string();
        if body.is_empty() {
            return;
        }
        self.actions.posting = true;
        self.actions.post_error = None;
        let key = item.key();
        let service = self.service.clone();
        let reply = self
            .actions
            .reply
            .as_ref()
            .map(|r| r.0.clone())
            .unwrap_or_default();
        let task = cx
            .background_executor()
            .spawn(async move { service.comment(&item, body, reply) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.actions.posting = false;
                if this.list.selected.as_ref() != Some(&key) {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(_) => {
                        this.actions
                            .comment
                            .update(cx, |input, cx| input.set_text(String::new(), cx));
                        this.actions.reply = None;
                        this.load_detail(false, cx);
                        this.refresh(cx);
                    }
                    Err(error) => this.actions.post_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn run_action(&mut self, cx: &mut Context<Self>) {
        if self.actions.acting {
            return;
        }
        let (Some(item), Some(action)) = (self.item(), self.actions.confirm_action.clone()) else {
            return;
        };
        self.actions.acting = true;
        self.actions.error = None;
        let service = self.service.clone();
        let key = item.key();
        let merging = matches!(action.as_str(), "merge" | "squash" | "rebase");
        let task = cx
            .background_executor()
            .spawn(async move { service.action(&item, &action) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.actions.acting = false;
                match result {
                    Ok(item) => {
                        this.actions.notice = (merging
                            && !item.state.eq_ignore_ascii_case("merged"))
                        .then(|| "Merge queued or auto-merge enabled.".into());
                        if let Some(old) =
                            this.list.snapshot.items.iter_mut().find(|i| i.key() == key)
                        {
                            *old = item;
                        }
                        this.recount_unread(cx);
                        this.actions.confirm_action = None;
                        this.load_detail(false, cx);
                        this.refresh(cx);
                    }
                    Err(error) => this.actions.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn pr_actions(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let open = item.state.eq_ignore_ascii_case("open");
        let selected = self.actions.merge_action.clone();
        let merge_label = match selected.as_str() {
            "squash" => "Squash and merge",
            "rebase" => "Rebase and merge",
            _ => "Merge pull request",
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .when(open && !item.draft, |d| {
                d.child(
                    div()
                        .relative()
                        .h(px(28.))
                        .flex()
                        .items_stretch()
                        .rounded(px(6.))
                        .bg(content(1.))
                        .text_color(shell_fill())
                        .child(self.actions.action_anchor.probe())
                        .child(
                            icon_action_ink(
                                "inbox-pr-merge",
                                merge_label,
                                "git-merge",
                                shell_fill(),
                            )
                            .px(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(shell_fill())
                            .when(self.actions.acting, |d| d.opacity(0.4))
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if !this.actions.acting {
                                        this.actions.confirm_action = Some(selected.clone());
                                        this.actions.error = None;
                                        this.actions.notice = None;
                                        cx.notify();
                                    }
                                },
                            )),
                        )
                        .child(
                            div()
                                .id("inbox-merge-options")
                                .role(Role::Button)
                                .aria_label("Merge options")
                                .h_full()
                                .w(px(28.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .border_l_1()
                                .border_color(shell_fill().opacity(0.2))
                                .cursor_pointer()
                                .child(icon("chevron-down", 12.).text_color(shell_fill()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if !this.actions.acting {
                                        this.actions.action_menu = !this.actions.action_menu;
                                        cx.notify();
                                    }
                                })),
                        ),
                )
            })
            .children(
                [
                    (open && item.draft, "ready", "Ready for review"),
                    (open && !item.draft, "draft", "Convert to draft"),
                    (open, "close", "Close pull request"),
                    (
                        item.state.eq_ignore_ascii_case("closed"),
                        "reopen",
                        "Reopen pull request",
                    ),
                ]
                .into_iter()
                .filter(|(show, _, _)| *show)
                .map(|(_, action_name, label)| {
                    let anchor_ix = match action_name {
                        "ready" => 0,
                        "draft" => 1,
                        "close" => 2,
                        _ => 3,
                    };
                    icon_action(
                        format!("inbox-pr-{action_name}"),
                        label,
                        match action_name {
                            "draft" => "git-pull-request-draft",
                            "close" => "git-pull-request-closed",
                            _ => "git-pull-request",
                        },
                    )
                    .relative()
                    .child(self.actions.pr_action_anchors[anchor_ix].probe())
                    .border_1()
                    .border_color(content(0.15))
                    .px(px(12.))
                    .when(self.actions.acting, |d| d.opacity(0.4))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.actions.acting {
                            this.actions.confirm_action = Some(action_name.into());
                            this.actions.error = None;
                            this.actions.notice = None;
                            cx.notify();
                        }
                    }))
                }),
            )
            .when_some(self.actions.notice.clone(), |d, notice| {
                d.child(
                    div()
                        .text_size(px(11.))
                        .text_color(content(0.55))
                        .child(notice),
                )
            })
            .into_any_element()
    }

    pub(super) fn project_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        popover(
            "inbox-project-menu",
            Anchor::Slot(self.actions.project_anchor.clone()),
        )
        .width(240.)
        .padding(4.)
        .on_dismiss(move |_, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.actions.project_picker = false;
                cx.notify();
            });
        })
        .children(self.projects.iter().enumerate().map(|(ix, project)| {
            let path = project.clone();
            menu_row(
                format!("inbox-start-project-{ix}"),
                self.project_label(&project.to_string_lossy(), cx),
                *project == self.actions.start_project,
            )
            .child(self.project_mark(&project.to_string_lossy(), 14., cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.actions.start_project = path.clone();
                this.actions.project_picker = false;
                cx.notify();
            }))
        }))
        .into_any_element()
    }

    pub(super) fn action_menu_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        popover(
            "inbox-action-menu",
            Anchor::Slot(self.actions.action_anchor.clone()),
        )
        .width(272.)
        .padding(4.)
        .on_dismiss(move |_, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.actions.action_menu = false;
                cx.notify();
            });
        })
        .children(
            [
                (
                    "merge",
                    "Create a merge commit",
                    "Add every commit to the base branch.",
                ),
                (
                    "squash",
                    "Squash and merge",
                    "Combine the commits into one.",
                ),
                (
                    "rebase",
                    "Rebase and merge",
                    "Add the commits without a merge commit.",
                ),
            ]
            .into_iter()
            .map(|(name, label, description)| {
                div()
                    .id(format!("inbox-merge-{name}"))
                    .role(Role::MenuItemRadio)
                    .aria_label(label)
                    .w_full()
                    .px(px(8.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(|s| s.bg(content(0.08)))
                    .child(div().mt(px(4.)).size(px(6.)).rounded_full().bg(
                        if self.actions.merge_action == name {
                            accent_color()
                        } else {
                            content(0.2)
                        },
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(content(0.9))
                                    .child(label),
                            )
                            .child(
                                div()
                                    .mt(px(2.))
                                    .text_size(px(11.))
                                    .line_height(px(15.))
                                    .text_color(content(0.45))
                                    .child(description),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.actions.merge_action = name.into();
                        this.actions.action_menu = false;
                        cx.notify();
                    }))
            }),
        )
        .into_any_element()
    }
    pub(super) fn action_confirmation(&self, cx: &mut Context<Self>) -> AnyElement {
        let action_name = self.actions.confirm_action.clone().unwrap_or_default();
        let details = self.detail.details.clone().unwrap_or_default();
        let source = if details.head_ref_name.is_empty() {
            "this branch".into()
        } else {
            format!("“{}”", details.head_ref_name)
        };
        let destination = if details.base_ref_name.is_empty() {
            "the base branch".into()
        } else {
            format!("“{}”", details.base_ref_name)
        };
        let (title, detail, label, progress) = match action_name.as_str() {
            "merge" => (
                "Merge this pull request?",
                format!(
                    "Every commit from {source} will be added to {destination} with a merge commit."
                ),
                "Merge pull request",
                "Merging…",
            ),
            "squash" => (
                "Squash and merge?",
                format!(
                    "The commits from {source} will be combined into one commit on {destination}."
                ),
                "Squash and merge",
                "Merging…",
            ),
            "rebase" => (
                "Rebase and merge?",
                format!(
                    "The commits from {source} will be rebased individually onto {destination}."
                ),
                "Rebase and merge",
                "Merging…",
            ),
            "close" => (
                "Close this pull request?",
                "The pull request will close without merging. You can reopen it later.".into(),
                "Close pull request",
                "Closing…",
            ),
            "reopen" => (
                "Reopen this pull request?",
                "The pull request will return to the open state.".into(),
                "Reopen pull request",
                "Reopening…",
            ),
            "ready" => (
                "Mark as ready for review?",
                "Reviewers will see that this pull request is ready for feedback.".into(),
                "Ready for review",
                "Updating…",
            ),
            _ => (
                "Convert to draft?",
                "Reviewers will see that this pull request is not ready to merge.".into(),
                "Convert to draft",
                "Converting…",
            ),
        };
        let anchor = match action_name.as_str() {
            "ready" => self.actions.pr_action_anchors[0].clone(),
            "draft" => self.actions.pr_action_anchors[1].clone(),
            "close" => self.actions.pr_action_anchors[2].clone(),
            "reopen" => self.actions.pr_action_anchors[3].clone(),
            _ => self.actions.action_anchor.clone(),
        };
        let weak = cx.entity().downgrade();
        popover("inbox-pr-confirmation", Anchor::Slot(anchor))
            .width(320.)
            .gap(5.)
            .padding(12.)
            .on_dismiss(move |_, cx| {
                let _ = weak.update(cx, |this, cx| {
                    if !this.actions.acting {
                        this.actions.confirm_action = None;
                        this.actions.error = None;
                        cx.notify();
                    }
                });
            })
            .child(
                div()
                    .id("inbox-pr-confirmation-dialog")
                    .role(Role::Dialog)
                    .aria_label(title)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(content(1.))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .text_color(content(0.55))
                            .child(detail),
                    ),
            )
            .when_some(self.actions.error.clone(), |d, text| {
                d.child(
                    div()
                        .mt(px(8.))
                        .text_size(px(11.))
                        .text_color(rgb(crate::ui::DANGER))
                        .child(text),
                )
            })
            .child(
                div()
                    .mt(px(12.))
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        action("inbox-action-cancel", "Cancel")
                            .when(self.actions.acting, |d| d.opacity(0.4))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.actions.acting {
                                    this.actions.confirm_action = None;
                                    this.actions.error = None;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        action(
                            "inbox-action-confirm",
                            if self.actions.acting { progress } else { label },
                        )
                        .font_weight(FontWeight::MEDIUM)
                        .bg(if action_name == "close" {
                            Hsla::from(rgb(0xf43f5e)).opacity(0.2)
                        } else if matches!(action_name.as_str(), "merge" | "squash" | "rebase") {
                            crate::ui::success(0.2)
                        } else {
                            content(1.)
                        })
                        .text_color(if action_name == "close" {
                            rgb(0xfda4af).into()
                        } else if matches!(action_name.as_str(), "merge" | "squash" | "rebase") {
                            rgb(crate::ui::SUCCESS_TEXT).into()
                        } else {
                            shell_fill()
                        })
                        .when(self.actions.acting, |d| d.opacity(0.6))
                        .on_click(cx.listener(|this, _, _, cx| this.run_action(cx))),
                    ),
            )
            .into_any_element()
    }
}
