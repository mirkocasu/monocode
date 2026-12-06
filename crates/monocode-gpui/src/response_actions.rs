//! The small icon buttons under a transcript's messages.
use crate::theme::*;
use crate::ui::icon;
use gpui::{Role, SharedString, div, prelude::*, px};

pub(crate) fn button(
    turn: usize,
    action: &'static str,
    label: impl Into<SharedString>,
    glyph: &'static str,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id((action, turn))
        .role(Role::Button)
        .aria_label(label.into())
        .group("response-action")
        .flex_shrink_0()
        .size(px(22.))
        .p(px(4.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .text_color(content(if active { 0.7 } else { 0.4 }))
        .when(active, |d| d.bg(content(0.08)))
        .hover(|s| s.bg(content(0.08)).text_color(content(0.7)))
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            icon(glyph, 14.)
                .text_color(content(if active { 0.7 } else { 0.4 }))
                .group_hover("response-action", |s| s.text_color(content(0.7))),
        )
}
