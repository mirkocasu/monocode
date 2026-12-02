use super::*;
use crate::file_editor::analysis::ChangeKind;
impl FileEditor {
    pub(super) fn diff_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let input = self.input.read(cx);
        let changes = &input.editor_analysis().changes;
        let total = changes.len();
        let additions: usize = changes
            .iter()
            .filter(|c| c.kind != ChangeKind::Del)
            .map(|c| input.text()[c.from..c.to].lines().count().max(1))
            .sum();
        let deletions: usize = changes
            .iter()
            .filter(|c| c.kind != ChangeKind::Add)
            .map(|c| c.deleted)
            .sum();
        div()
            .id("editor-change-navigation")
            .h(px(32.))
            .px_3()
            .pr_1()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(stroke())
            .role(Role::Toolbar)
            .aria_label("Jump between changes")
            .text_size(px(11.))
            .when(additions > 0, |d| {
                d.child(
                    div()
                        .text_color(diff_foreground(true))
                        .child(format!("+{additions}")),
                )
            })
            .when(deletions > 0, |d| {
                d.child(
                    div()
                        .text_color(diff_foreground(false))
                        .child(format!("-{deletions}")),
                )
            })
            .child(div().flex_1())
            .child(
                icon_action(
                    "previous-change",
                    "Previous change",
                    "chevron-up",
                    total > 0 && self.change_index > 0,
                )
                .size(px(24.))
                .on_click(cx.listener(|this, _, _, cx| this.step_change(true, cx))),
            )
            .child(
                div()
                    .min_w(px(40.))
                    .text_center()
                    .font_family(crate::fonts::mono())
                    .text_size(px(10.5))
                    .text_color(content(0.55))
                    .child(if total == 0 {
                        "0/0".into()
                    } else {
                        format!("{}/{}", (self.change_index + 1).min(total), total)
                    }),
            )
            .child(
                icon_action(
                    "next-change",
                    "Next change",
                    "chevron-down",
                    self.change_index + 1 < total,
                )
                .size(px(24.))
                .on_click(cx.listener(|this, _, _, cx| this.step_change(false, cx))),
            )
            .into_any_element()
    }
    pub(super) fn apply_change(&mut self, stage: bool, cx: &mut Context<Self>) {
        if stage && self.git_staged {
            return;
        }
        let input = self.input.read(cx);
        if input.is_composing() {
            return;
        }
        let changes = &input.editor_analysis().changes;
        let Some(change) = changes.get(self.change_index.min(changes.len().saturating_sub(1)))
        else {
            return;
        };
        let Some(original) = self.git_original.clone() else {
            return;
        };
        let source = input.text().clone();
        let selection = input.selection_range();
        let at = change.from;
        let cursor = at;
        let line_ending = if original.is_empty() {
            self.document().map_or(LineEnding::Lf, |d| d.line_ending)
        } else {
            self.git_line_ending
        };
        let Some(cwd) = self.checkout_root(cx) else {
            return;
        };
        let Ok(relative) = PathBuf::from(&self.path)
            .strip_prefix(&cwd)
            .map(|p| p.to_string_lossy().into_owned())
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let text = source.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::file_editor::analysis::chunk_action(
                        &original, &text, at, selection, stage,
                    )
                })
                .await;
            let Ok(Some(mut text)) = result else {
                return;
            };
            if stage {
                text = line_ending.apply(&text);
                let root = cwd.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        crate::git_status::mutate(&cwd, || {
                            monocode_core::scm::stage_contents(&cwd, &relative, text.as_bytes())
                        })
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if let Err(error) = result {
                        this.notice = Some(error);
                    } else if Path::new(this.git.read(cx).project()) == root {
                        // The model rereads and says so; the baseline follows.
                        this.git.update(cx, |git, cx| {
                            git.changed(
                                crate::fs_watch::Touched {
                                    index: true,
                                    content: true,
                                    ..Default::default()
                                },
                                cx,
                            )
                        });
                    } else {
                        this.refresh_git(cx);
                    }
                    cx.notify();
                });
            } else {
                let _ = this.update(cx, |this, cx| {
                    if *this.input.read(cx).text() == source && !this.input.read(cx).is_composing()
                    {
                        let mut cursor = cursor.min(text.len());
                        while !text.is_char_boundary(cursor) {
                            cursor -= 1;
                        }
                        this.input.update(cx, |i, cx| {
                            i.replace_bytes(0..source.len(), &text, cursor, cx)
                        });
                    }
                });
            }
        })
        .detach();
    }
}
