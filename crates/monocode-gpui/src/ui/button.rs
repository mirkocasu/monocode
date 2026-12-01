//! The button family: bordered secondary, filled primary and borderless icon
//! actions. Dialogs keep their own larger sizes in `modal`.
use super::color::danger;
use crate::theme::*;
use crate::ui::icon;
use gpui::{Div, ElementId, Role, SharedString, Stateful, div, prelude::*, px, rgb};

/// SecondaryButton.tsx.
pub(crate) fn secondary_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    danger_ink: bool,
    disabled: bool,
) -> Stateful<Div> {
    base(id, label).map(|d| {
        if disabled {
            d.opacity(0.4).text_color(if danger_ink {
                rgb(super::DANGER).into()
            } else {
                content(0.7)
            })
        } else if danger_ink {
            d.cursor_pointer()
                .text_color(rgb(super::DANGER))
                .hover(|s| s.border_color(danger(0.4)).bg(danger(0.1)))
        } else {
            d.cursor_pointer()
                .text_color(content(0.7))
                .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
        }
    })
}

pub(crate) fn primary_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    disabled: bool,
) -> Stateful<Div> {
    let mut ink = shell_fill();
    ink.a = 1.;
    base(id, label)
        .border_0()
        .bg(content(1.))
        .text_color(ink)
        .font_weight(gpui::FontWeight::MEDIUM)
        .map(|d| {
            if disabled {
                d.opacity(0.4)
            } else {
                d.cursor_pointer()
                    .hover(move |s| s.bg(content(0.85)).text_color(ink))
            }
        })
}

fn base(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(6.))
        .rounded_md()
        .border_1()
        .border_color(content(0.1))
        .px(px(10.))
        .py_1()
        .text_size(px(12.))
        .line_height(px(16.))
        .whitespace_nowrap()
}

/// Borderless, square icon actions used by SkillsPage and MonoRow, with 6px
/// corners a caller can round differently.
pub(crate) fn icon_action_sized(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    path: &'static str,
    side: f32,
    icon_side: f32,
    alpha: f32,
    disabled: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.into())
        .group("settings-icon-action")
        .size(px(side))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .text_color(content(alpha))
        .when(disabled, |d| d.opacity(0.4))
        .when(!disabled, |d| {
            d.cursor_pointer()
                .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
        })
        .child(
            icon(path, icon_side)
                .text_color(content(alpha))
                .when(!disabled, |i| {
                    i.group_hover("settings-icon-action", |s| s.text_color(content(1.)))
                }),
        )
}
