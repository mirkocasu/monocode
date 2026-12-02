//! File-action failures appear alongside the shell's other error cards.
use crate::ui::icon_button;
use gpui::{AnyElement, App, ClickEvent, Window, prelude::*};

pub(crate) fn render(
    message: String,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    super::errors::card(
        "file-action-error",
        message,
        icon_button(
            "dismiss-file-action-error",
            "Dismiss file action error",
            "close",
        )
        .debug_selector(|| "dismiss-file-action-error".into())
        .on_click(on_dismiss),
    )
    .into_any_element()
}
