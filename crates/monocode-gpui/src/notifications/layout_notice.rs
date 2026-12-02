//! Native counterpart of NewLayoutNotice.tsx rendered directly from shell workspace state.
use crate::theme::*;
use gpui::{AnyElement, App, ClickEvent, FontWeight, Role, Window, div, prelude::*, px};

pub(crate) fn render(
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_try: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    super::surface::glass_frame()
        .id("new-layout-notice")
        .debug_selector(|| "new-layout-notice".into())
        .role(Role::Status)
        .aria_label("Try the Focused layout")
        .child(
            div()
                .relative()
                .p(px(12.))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Try the Focused layout"),
                )
                .child(
                    div()
                        .mt(px(4.))
                        .text_size(px(12.))
                        .line_height(px(19.5))
                        .text_color(content(0.6))
                        .child("A project switcher, workspace tabs and a right panel. Switch back to Classic anytime in Settings → Appearance → Layout."),
                )
                .child(
                    div()
                        .mt(px(12.))
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("new-layout-not-now")
                                .debug_selector(|| "new-layout-not-now".into())
                                .role(Role::Button)
                                .aria_label("Not now")
                                .cursor_pointer()
                                .rounded(px(6.))
                                .px(px(10.))
                                .py(px(6.))
                                .text_size(px(12.))
                                .text_color(content(0.6))
                                .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                                .on_click(on_dismiss)
                                .child("Not now"),
                        )
                        .child(
                            div()
                                .id("new-layout-try")
                                .role(Role::Button)
                                .aria_label("Try it")
                                .cursor_pointer()
                                .rounded(px(6.))
                                .px(px(10.))
                                .py(px(6.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .bg(content(0.1))
                                .hover(|s| s.bg(content(0.15)))
                                .on_click(on_try)
                                .child("Try it"),
                        ),
                ),
        )
        .into_any_element()
}
