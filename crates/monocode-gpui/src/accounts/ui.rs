use super::masked::masked_text;
use super::*;
use crate::ui::{icon, icon_button, provider_icon};
use crate::{
    theme::*,
    ui::{primary_button, secondary_button},
};
use gpui::{AnyElement, App, Div, FontWeight, MouseButton, Role, SharedString, div, px};
fn account_button(
    id: SharedString,
    label: SharedString,
    path: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .size_7()
        .rounded_md()
        .flex()
        .items_center()
        .justify_center()
        .text_color(content(0.4))
        .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
        .child(icon(path, 14.))
}

impl Accounts {
    fn editor_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(editor) = &self.editor else {
            return div().into_any_element();
        };
        let data = self.data.read(cx);
        let working = data.working();
        let error = data.error().map(str::to_owned);
        if editor.in_footer {
            let back = cx.listener(|this, _: &(), window, cx| this.cancel_edit(window, cx));
            return div()
                .child(back_header(
                    "cancel-account-edit",
                    "Back to accounts",
                    format!("Add {} account", editor.kind.label()),
                    move |window, cx| back(&(), window, cx),
                ))
                .child(
                    div()
                        .mt_1()
                        .px_1()
                        .text_size(px(10.))
                        .line_height(px(16.))
                        .text_color(content(0.4))
                        .child(
                            "Give this account a local name, then finish sign-in in your browser.",
                        ),
                )
                .child(
                    div()
                        .mt_3()
                        .text_size(px(10.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(content(0.55))
                        .child("Account name"),
                )
                .child(
                    div()
                        .mt(px(6.))
                        .h_8()
                        .w_full()
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .rounded_lg()
                        .bg(content(0.04))
                        .border_1()
                        .border_color(content(0.1))
                        .text_size(px(11.))
                        .when(working, |d| d.opacity(0.55))
                        .child(editor.input.clone()),
                )
                .child(
                    primary_button(
                        "save-account-edit",
                        "Sign in and add account",
                        working || editor.input.read(cx).text().trim().is_empty(),
                    )
                    .mt_3()
                    .h_8()
                    .w_full()
                    .rounded_lg()
                    .justify_center()
                    .gap(px(6.))
                    .text_size(px(11.))
                    .when(working, |d| {
                        d.child(crate::ui::live::turning(
                            "refresh-cw",
                            14.,
                            crate::pulse::Rate::Half,
                            crate::theme::content(0.5),
                        ))
                    })
                    .child(if working {
                        "Waiting for browser…"
                    } else {
                        "Sign in and add account"
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.submit_editor(cx))),
                )
                .children(error.as_ref().map(|error| {
                    div()
                        .mt_2()
                        .text_size(px(10.))
                        .line_height(px(16.))
                        .text_color(gpui::rgb(crate::ui::DANGER))
                        .child(error.clone())
                }))
                .into_any_element();
        }
        let adding = editor.id.is_none();
        div()
            .h(px(48.))
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(content(0.05))
            .flex()
            .items_center()
            .child(
                div()
                    .h_8()
                    .min_w_0()
                    .flex_1()
                    .pr_1()
                    .rounded_md()
                    .overflow_hidden()
                    .border_1()
                    .border_color(content(0.1))
                    .bg(content(0.04))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .px(px(10.))
                            .when(working, |d| d.opacity(0.5))
                            .child(editor.input.clone()),
                    )
                    .child(
                        secondary_button("cancel-account-edit", "Cancel", false, false)
                            .h_6()
                            .border_0()
                            .px(px(10.))
                            .rounded(px(4.5))
                            .bg(content(0.05))
                            .text_size(px(11.))
                            .text_color(content(0.45))
                            .child("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_edit(window, cx);
                            })),
                    )
                    .child(
                        primary_button(
                            "save-account-edit",
                            if adding {
                                "Sign in and add"
                            } else {
                                "Save account"
                            },
                            working || editor.input.read(cx).text().trim().is_empty(),
                        )
                        .ml_1()
                        .h_6()
                        .px(px(10.))
                        .rounded(px(4.5))
                        .gap(px(6.))
                        .text_size(px(11.))
                        .when(working, |d| {
                            d.child(crate::ui::live::turning(
                                "refresh-cw",
                                12.,
                                crate::pulse::Rate::Half,
                                crate::theme::content(0.5),
                            ))
                        })
                        .child(if adding {
                            if working {
                                "Waiting for browser…"
                            } else {
                                "Sign in and add"
                            }
                        } else {
                            "Save"
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.submit_editor(cx))),
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn settings_rows(
        &mut self,
        mask_emails: bool,
        show_remaining: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let working = self.data.read(cx).working();
        for kind in accounts::providers() {
            let accounts: Vec<_> = self.data.read(cx).accounts(kind).to_vec();
            let count = accounts.len();
            let adding = self
                .editor
                .as_ref()
                .is_some_and(|e| e.kind == kind && e.id.is_none() && !e.in_footer);
            let header = div()
                .px_4()
                .py(px(14.))
                .flex()
                .items_center()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .size_7()
                                .rounded_lg()
                                .bg(content(0.05))
                                .border_1()
                                .border_color(content(0.06))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(provider_icon(kind.id(), 16.)),
                        )
                        .child(
                            div()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(kind.label()),
                                )
                                .child(
                                    div()
                                        .mt(px(2.))
                                        .text_size(px(11.))
                                        .text_color(content(0.4))
                                        .child(format!(
                                            "{count} {}",
                                            if count == 1 { "account" } else { "accounts" }
                                        )),
                                ),
                        ),
                )
                .when(accounts::supports_profiles(kind), |d| {
                    d.child(
                        secondary_button(
                            SharedString::from(format!("add-account-{}", kind.id())),
                            "Add account",
                            false,
                            working,
                        )
                        .child(icon("plus", 14.))
                        .child("Add account")
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.start_edit(kind, None, false, window, cx)
                            },
                        )),
                    )
                });
            let mut body = div()
                .border_t_1()
                .border_color(content(0.05))
                .bg(content(0.015))
                .pl_10();
            for account in accounts {
                if self.editor.as_ref().is_some_and(|e| {
                    e.kind == kind && e.id.as_ref() == Some(&account.id) && !e.in_footer
                }) {
                    body = body.child(self.editor_row(cx));
                    continue;
                }
                let id = account.id.clone();
                let rename_id = id.clone();
                let key = (kind, id.clone());
                let (identity, status) = {
                    let data = self.data.read(cx);
                    (
                        data.identity_for(kind, &id).cloned(),
                        data.status(kind, &id),
                    )
                };
                let identity = identity.as_ref();
                let subtitle = identity
                    .and_then(|i| i.email.clone().or(i.name.clone()))
                    .unwrap_or_else(|| {
                        if account.is_default() {
                            "Provider CLI profile".into()
                        } else {
                            "Isolated profile".into()
                        }
                    });
                let masked = mask_emails
                    && identity.and_then(|i| i.email.as_ref()).is_some()
                    && !self.revealed.contains(&key);
                let org = identity
                    .and_then(|i| i.organization.as_ref().or(i.plan.as_ref()))
                    .cloned();
                let mut controls = div()
                    .w(px(96.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_1();
                if account.is_default() {
                    controls = controls.child(
                        div()
                            .mr_1()
                            .text_size(px(10.))
                            .text_color(content(0.3))
                            .child("DEFAULT"),
                    );
                }
                controls = controls.child(
                    account_button(
                        SharedString::from(format!("rename-{id}-{}", kind.id())),
                        SharedString::from(format!("Rename {}", account.label)),
                        "pencil-edit-02",
                    )
                    .size_7()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_edit(kind, Some(rename_id.clone()), false, window, cx)
                    })),
                );
                if !account.is_default() {
                    let remove = account.clone();
                    controls = controls.child(
                        account_button(
                            SharedString::from(format!("remove-{id}-{}", kind.id())),
                            SharedString::from(format!("Remove {}", account.label)),
                            "delete-02",
                        )
                        .size_7()
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.remove(remove.clone(), window, cx),
                        )),
                    );
                }
                let row = div()
                    .h_12()
                    .border_b_1()
                    .border_color(content(0.05))
                    .px_4()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .truncate()
                                            .child(account.label.clone()),
                                    )
                                    .children(org.map(|org| {
                                        div()
                                            .px_1()
                                            .rounded_sm()
                                            .bg(content(0.07))
                                            .text_size(px(9.))
                                            .text_color(content(0.5))
                                            .child(org)
                                    })),
                            )
                            .child(
                                div()
                                    .mt(px(2.))
                                    .flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .text_size(px(10.))
                                    .child(status_label(&status).flex_shrink_0())
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "account-email-{}-{id}",
                                                kind.id()
                                            )))
                                            .when(
                                                mask_emails
                                                    && identity
                                                        .and_then(|i| i.email.as_ref())
                                                        .is_some(),
                                                |d| {
                                                    d.role(Role::Button).aria_label(if masked {
                                                        "Reveal email"
                                                    } else {
                                                        "Hide email"
                                                    })
                                                },
                                            )
                                            .text_color(content(0.3))
                                            .relative()
                                            .truncate()
                                            .child(masked_text(subtitle, masked))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if mask_emails && !this.revealed.remove(&key) {
                                                    this.revealed.insert(key.clone());
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(self.meters(kind, &id, show_remaining, cx))
                    .child(controls);
                body = body.child(row);
            }
            if adding {
                body = body.child(self.editor_row(cx));
            }
            rows.push(
                div()
                    .border_b_1()
                    .border_color(content(0.05))
                    .child(header)
                    .child(body)
                    .into_any_element(),
            );
        }
        if let Some(error) = self.data.read(cx).error() {
            rows.push(
                div()
                    .id("account-settings-error")
                    .role(Role::Alert)
                    .px_4()
                    .py_2()
                    .text_size(px(11.))
                    .text_color(gpui::rgb(crate::ui::DANGER))
                    .child(error.to_owned())
                    .into_any_element(),
            );
        }
        rows
    }
    fn meters(&self, kind: Kind, id: &str, show_remaining: bool, cx: &App) -> AnyElement {
        let Some(snapshot) = self
            .data
            .read(cx)
            .usage_state(kind, id, None)
            .and_then(|s| s.snapshot.as_ref())
        else {
            return div().into_any_element();
        };
        let now = monocode_core::time::now_ms() as i64;
        div()
            .flex()
            .items_center()
            .gap_3()
            .children(snapshot.windows.iter().map(|w| {
                let presentation = WindowPresentation::new(w, now, show_remaining);
                div()
                    .w(px(64.))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_size(px(9.))
                            .text_color(content(0.4))
                            .child(w.label())
                            .child(format!("{:.0}%", presentation.shown)),
                    )
                    .child(
                        div()
                            .relative()
                            .mt_1()
                            .h(px(3.))
                            .rounded_full()
                            .bg(content(0.08))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(px(64. * presentation.fraction()))
                                    .rounded_full()
                                    .bg(bar_color(presentation.used)),
                            )
                            .children(pace_marker(w, now, show_remaining)),
                    )
            }))
            .into_any_element()
    }
    /// "Pro · email", the email blurred until clicked.
    pub(crate) fn subtitle(&self, kind: Kind, id: &str, cx: &mut Context<Self>) -> Option<Div> {
        let identity = self.data.read(cx).identity_for(kind, id)?;
        if identity.plan.is_none() && identity.email.is_none() {
            return None;
        }
        let (mask_emails, _) = display_preferences(cx);
        let key = (kind, id.to_owned());
        let masked = mask_emails && !self.revealed.contains(&key);
        Some(
            div()
                .flex()
                .items_baseline()
                .gap_1()
                .min_w_0()
                .children(
                    identity
                        .plan
                        .clone()
                        .map(|plan| div().flex_shrink_0().child(plan)),
                )
                .when(identity.plan.is_some() && identity.email.is_some(), |d| {
                    d.child("·")
                })
                .children(identity.email.clone().map(|email| {
                    div()
                        .id(SharedString::from(format!(
                            "account-email-{}-{id}",
                            kind.id()
                        )))
                        .role(Role::Button)
                        .aria_label(if masked { "Reveal email" } else { "Hide email" })
                        .min_w_0()
                        .relative()
                        .truncate()
                        .child(masked_text(email, masked))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if mask_emails && !this.revealed.remove(&key) {
                                this.revealed.insert(key.clone());
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }))
                })),
        )
    }
    pub(crate) fn picker(
        &self,
        target: PickerTarget<'_>,
        on_back: impl Fn(&mut Window, &mut App) + 'static,
        on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let PickerTarget {
            kind,
            selected,
            project,
            session,
        } = target;
        let adding = self
            .editor
            .as_ref()
            .is_some_and(|e| e.kind == kind && e.in_footer);
        if adding {
            return self.editor_row(cx);
        }
        let (_, show_remaining) = display_preferences(cx);
        let now = monocode_core::time::now_ms() as i64;
        let mut rows = div()
            .id("provider-account-choices")
            .role(Role::Group)
            .aria_label(format!("{} accounts", kind.label()))
            .mt_2()
            .flex()
            .flex_col()
            .gap_1();
        let accounts: Vec<_> = self.data.read(cx).accounts(kind).to_vec();
        let (working, error) = {
            let data = self.data.read(cx);
            (data.working(), data.error().map(str::to_owned))
        };
        for (index, account) in accounts.into_iter().enumerate() {
            let (status, org, windows) = {
                let data = self.data.read(cx);
                (
                    data.status(kind, &account.id),
                    data.identity_for(kind, &account.id)
                        .and_then(organization_tag),
                    data.usage_state(kind, &account.id, None)
                        .and_then(|s| s.snapshot.as_ref())
                        .map(|s| s.windows.clone())
                        .unwrap_or_default(),
                )
            };
            let active = account.id == selected;
            let id = account.id.clone();
            let project = project.to_owned();
            let highlighted = self
                .picker
                .as_ref()
                .is_some_and(|p| p.kind == kind && p.index == index);
            let fill = if active {
                crate::ui::accent(if highlighted { 0.14 } else { 0.1 })
            } else {
                content(if highlighted { 0.075 } else { 0.035 })
            };
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("pick-account-{}", id)))
                    .role(Role::MenuItem)
                    .aria_label(account.label.clone())
                    .px(px(10.))
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(if active {
                        crate::ui::accent(0.2)
                    } else {
                        content(0.06)
                    })
                    .bg(fill)
                    .when(working, |d| d.opacity(0.5))
                    .when(!working, |d| {
                        d.cursor_pointer().hover(move |s| {
                            s.bg(if active {
                                crate::ui::accent(0.14)
                            } else {
                                content(0.075)
                            })
                        })
                    })
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_size(px(11.))
                    .text_color(content(if active { 1. } else { 0.7 }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .py(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(6.))
                                    .min_w_0()
                                    .child(div().flex_shrink_0().child(account.label))
                                    .children(
                                        self.subtitle(kind, &id, cx).map(|d| {
                                            d.text_size(px(10.)).text_color(content(0.35))
                                        }),
                                    )
                                    .children(org.map(|org| {
                                        div()
                                            .max_w(px(96.))
                                            .flex_shrink_0()
                                            .truncate()
                                            .px_1()
                                            .rounded_sm()
                                            .bg(content(0.07))
                                            .text_size(px(9.))
                                            .line_height(px(16.))
                                            .text_color(content(0.5))
                                            .child(org)
                                    })),
                            )
                            .child(
                                div()
                                    .mt_1()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .min_w_0()
                                    .text_size(px(10.))
                                    .child(status_label(&status).map(|d| {
                                        if windows.is_empty() {
                                            d.min_w_0()
                                        } else {
                                            d.flex_shrink_0()
                                        }
                                    }))
                                    .when(!windows.is_empty(), |d| {
                                        d.child(
                                            div().flex().flex_1().min_w_0().gap(px(10.)).children(
                                                windows
                                                    .iter()
                                                    .map(|w| meter(w, now, show_remaining)),
                                            ),
                                        )
                                    }),
                            ),
                    )
                    .children(active.then(|| icon("check", 14.).text_color(crate::ui::accent(1.))))
                    .when(!working, |d| {
                        d.on_click(cx.listener(move |this, _, _, cx| {
                            this.choose(kind, id.clone(), project.clone(), session, cx)
                        }))
                    }),
            );
        }
        let list_row = |id: &'static str, label: &'static str, ink: f32| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .h_8()
                .w_full()
                .px(px(10.))
                .rounded_lg()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(11.))
                .text_color(content(ink))
                .cursor_pointer()
                .hover(|s| s.bg(content(0.07)).text_color(content(1.)))
        };
        div()
            .track_focus(&self.picker_focus)
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "escape" | "tab") {
                        on_dismiss(window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    this.picker_key(event, cx);
                }),
            )
            .child(back_header(
                "back-to-usage",
                "Back to usage",
                format!("{} accounts", kind.label()),
                on_back,
            ))
            .child(
                div()
                    .mt_1()
                    .px_1()
                    .text_size(px(10.))
                    .line_height(px(16.))
                    .text_color(content(0.4))
                    .child("Choosing an account moves the current conversation to it."),
            )
            .child(rows)
            .children(error.map(|error| {
                div()
                    .id("account-picker-error")
                    .role(Role::Alert)
                    .mt_2()
                    .px_1()
                    .text_size(px(10.))
                    .line_height(px(16.))
                    .text_color(gpui::rgb(crate::ui::DANGER))
                    .child(error)
            }))
            .when(accounts::supports_profiles(kind), |d| {
                d.child(
                    list_row("footer-add-account", "Add account", 0.55)
                        .mt_2()
                        .when(working, |d| d.opacity(0.4))
                        .child(icon("plus", 14.))
                        .child("Add account")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if !this.data.read(cx).working() {
                                this.start_edit(kind, None, true, window, cx)
                            }
                        })),
                )
            })
            .child(
                list_row("manage-provider-accounts", "Manage accounts", 0.45)
                    .mt(px(2.))
                    .child("Manage accounts…")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AccountUiEvent::Manage))),
            )
            .into_any_element()
    }
}

pub(crate) struct PickerTarget<'a> {
    pub kind: Kind,
    pub selected: &'a str,
    pub project: &'a str,
    pub session: Option<i64>,
}

/// Back arrow and title at the top of an account popover.
fn back_header(
    id: &'static str,
    label: &'static str,
    title: String,
    on_back: impl Fn(&mut Window, &mut App) + 'static,
) -> Div {
    div()
        .h_7()
        .flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .size_6()
                .rounded_md()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(content(0.1)))
                .child(icon("arrow-left", 14.).text_color(content(0.45)))
                .on_click(move |_, window, cx| on_back(window, cx)),
        )
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .child(title),
        )
}

/// "Jane's Organization" is a personal workspace.
fn organization_tag(identity: &accounts::Identity) -> Option<String> {
    let name = identity.organization.as_deref()?.trim();
    if name.is_empty() {
        None
    } else if name.ends_with("'s Organization") || name.ends_with("’s Organization") {
        Some("Personal".into())
    } else {
        Some(name.into())
    }
}

/// The colour of a usage bar: danger from 90%, warning from 80%. Shared by
/// the footer chip and the account cards.
pub(crate) fn bar_color(used: f64) -> gpui::Hsla {
    if used >= 90. {
        gpui::rgb(crate::ui::DANGER).into()
    } else if used >= 80. {
        gpui::rgb(crate::ui::WARNING).into()
    } else {
        content(0.45)
    }
}

/// Even-pace tick: where the fill would sit if usage were spread evenly.
pub(crate) fn pace_marker(w: &usage::Window, now: i64, show_remaining: bool) -> Option<Div> {
    let pace = w.pace(now)?;
    let at = if show_remaining { 100. - pace } else { pace };
    Some(
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left(gpui::relative(at as f32 / 100.))
            .w(px(1.5))
            .bg(content(0.8)),
    )
}

/// The account status: "● Ready" or "● Exhausted back in 31m".
pub(crate) fn status_label(status: &Status) -> Div {
    let (dot, ink) = match status.tone {
        Tone::Ready => (crate::ui::tinted(crate::ui::SUCCESS, 1.), content(0.6)),
        Tone::Low => (
            crate::ui::tinted(crate::ui::WARNING, 1.),
            crate::ui::tinted(crate::ui::WARNING, 0.9),
        ),
        Tone::Exhausted => (
            crate::ui::tinted(crate::ui::DANGER, 1.),
            crate::ui::tinted(crate::ui::DANGER, 0.9),
        ),
        Tone::Checking | Tone::Unknown => (content(0.25), content(0.35)),
    };
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .min_w_0()
        .child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(dot))
        .child(
            div()
                .text_color(ink)
                .map(|d| {
                    if status.tone == Tone::Unknown {
                        d.min_w_0().truncate()
                    } else {
                        d.flex_shrink_0()
                    }
                })
                .child(status.label.clone()),
        )
        .children(status.detail.clone().map(|detail| {
            div()
                .min_w_0()
                .truncate()
                .text_color(content(0.4))
                .child(detail)
        }))
}

/// A usage meter with the short "5h · 3h 10m" title used in account rows.
fn meter(w: &usage::Window, now: i64, show_remaining: bool) -> Div {
    let presentation = WindowPresentation::new(w, now, show_remaining);
    let reset = match w.resets_at {
        None => w.label(),
        Some(at) if at <= now => "reset due".into(),
        Some(at) => monocode_core::time::duration(at - now),
    };
    div()
        .flex_1()
        .min_w_0()
        .child(
            div()
                .flex()
                .items_baseline()
                .justify_between()
                .gap_2()
                .text_size(px(10.))
                .line_height(px(12.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(content(0.4))
                        .child(format!("{} · {reset}", w.label())),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .map(|d| {
                            if presentation.full {
                                d.font_weight(FontWeight::MEDIUM)
                                    .text_color(gpui::rgb(crate::ui::DANGER))
                            } else {
                                d.text_color(content(0.6))
                            }
                        })
                        .child(if show_remaining {
                            format!("{:.0}% left", presentation.remaining)
                        } else if presentation.full {
                            "Full".into()
                        } else {
                            format!("{:.0}%", presentation.used)
                        }),
                ),
        )
        .child(
            div()
                .relative()
                .mt(px(6.))
                .h_1()
                .rounded_full()
                .bg(content(0.1))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(gpui::relative(presentation.fraction()))
                        .rounded_full()
                        .bg(bar_color(presentation.used)),
                )
                .children(pace_marker(w, now, show_remaining)),
        )
}

impl Render for Accounts {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.has_modal_auth(cx) {
            return div().into_any_element();
        }
        let data = self.data.read(cx);
        let Some(signin) = &data.signin else {
            return div().into_any_element();
        };
        let working = data.working;
        let kind = signin.kind;
        let complete = signin.complete;
        let failed = signin.error.is_some();
        let title = if complete {
            format!("Signed in to {}", kind.label())
        } else if failed {
            "Authentication required".into()
        } else {
            "Waiting for browser…".into()
        };
        let error = signin.error.clone();
        let retry_id = signin.profile.id.clone();
        let adding = signin.adding.clone();
        let is_adding = adding.is_some();
        if !self.dialog_presented {
            self.dialog_presented = true;
            self.previous_focus = self
                .editor
                .as_ref()
                .filter(|e| is_adding && !e.in_footer)
                .and_then(|e| e.previous_focus.clone())
                .or_else(|| window.focused(cx));
            window.focus(&self.dialog_focus, cx);
        }
        div()
            .absolute()
            .inset_0()
            .occlude()
            .child(crate::modal::scrim("provider-signin-scrim"))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("provider-signin-panel")
                    .role(Role::Dialog)
                    .aria_label("Authentication required")
                    .track_focus(&self.dialog_focus)
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" {
                            this.close_auth(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .w(px(400.))
                    .relative()
                    .rounded(px(crate::modal::RADIUS))
                    .border_1()
                    .border_color(content(crate::modal::BORDER))
                    .child(crate::modal::surface(crate::modal::RADIUS - 1.))
                    .p_6()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(div().w_full().flex().justify_end().child(
                        icon_button("close-provider-signin", "Close sign-in", "close").on_click(
                            cx.listener(|this, _, window, cx| {
                                this.close_auth(window, cx);
                            }),
                        ),
                    ))
                    .child(
                        div()
                            .size_16()
                            .rounded(px(16.))
                            .bg(content(0.06))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(provider_icon(kind.id(), 36.)),
                    )
                    .child(
                        div()
                            .mt(px(14.))
                            .text_size(px(15.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(title),
                    )
                    .child(
                        div()
                            .mt_1()
                            .text_size(px(11.))
                            .text_color(content(0.45))
                            .child(if complete {
                                "You can retry your last message now."
                            } else {
                                "The provider CLI opens its browser to complete sign-in."
                            }),
                    )
                    .child(
                        secondary_button(
                            "provider-auth-action",
                            if complete {
                                "Continue"
                            } else if failed {
                                "Retry sign-in"
                            } else {
                                "Waiting for browser"
                            },
                            true,
                            (!complete && !failed) || working,
                        )
                        .mt_4()
                        .child(if complete {
                            "Continue"
                        } else if failed {
                            "Retry sign-in"
                        } else {
                            "Waiting for browser…"
                        })
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if complete {
                                    this.close_auth(window, cx);
                                } else if failed {
                                    this.begin_auth(kind, &retry_id, adding.clone(), cx);
                                }
                            },
                        )),
                    )
                    .children(error.map(|error| {
                        div()
                            .id("provider-signin-error")
                            .role(Role::Alert)
                            .mt_2()
                            .text_size(px(10.))
                            .text_color(gpui::rgb(crate::ui::DANGER))
                            .child(error)
                    })),
            )
            .into_any_element()
    }
}

impl Accounts {
    pub(super) fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(focus) = self.editor.take().and_then(|e| e.previous_focus) {
            window.focus(&focus, cx);
        }
        self.data.update(cx, |data, cx| {
            if data.signin.as_ref().is_some_and(|s| s.adding.is_some()) {
                data.cancel_auth(cx);
            }
            data.clear_error(cx);
        });
        cx.notify();
    }

    fn close_auth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_auth(cx);
        if let Some(focus) = self.previous_focus.take() {
            window.focus(&focus, cx);
        }
        cx.notify();
    }
    /// Abandon a sign-in still waiting on the browser. The CLI cannot tell
    /// that its browser tab was closed and would otherwise wait 10 minutes,
    /// leaving every Sign in button disabled until then.
    pub(crate) fn cancel_auth(&mut self, cx: &mut Context<Self>) {
        self.modal_auth = false;
        self.dialog_presented = false;
        self.footer_auth = None;
        self.data.update(cx, |data, cx| data.cancel_auth(cx));
        if let Some(editor) = &self.editor {
            editor
                .input
                .update(cx, |input, _| input.set_read_only(false));
        }
        cx.notify();
    }
}
