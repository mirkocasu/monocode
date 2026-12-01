//! A fence's chunk as a card: its file label, copy button and highlighted
//! lines, with the sideways scroll the chunks of one fence share.
use super::*;
use crate::syntax::Syntax;
use crate::ui::icon_button;
use gpui::{ScrollHandle, Window};

type OnCopy = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

pub(crate) struct CodeCard<'a> {
    /// Names the card's elements among its neighbours.
    pub id: usize,
    pub fence: &'a Fence,
    pub lines: Range<usize>,
    pub highlighted: Option<&'a HighlightedDocument>,
    pub search: Option<(&'a LiteralMatcher, bool)>,
    pub selection: Option<Selection>,
    pub scroll: Option<&'a ScrollHandle>,
    /// What clicking the label opens.
    pub file_link: Option<String>,
    pub copied: bool,
    pub on_copy: OnCopy,
}

pub(crate) fn code_card(card: CodeCard) -> AnyElement {
    let CodeCard {
        id: ix,
        fence,
        lines,
        highlighted,
        search,
        selection,
        scroll,
        file_link,
        copied,
        on_copy,
    } = card;
    let first = lines.start == 0;
    let last = lines.end == fence.lines.len();
    div()
        .relative()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded_t(px(if first { 10. } else { 0. }))
        .rounded_b(px(if last { 10. } else { 0. }))
        .border_x_1()
        .when(first, |d| d.border_t_1())
        .when(last, |d| d.border_b_1())
        .border_color(content(0.1))
        .bg(content(0.06))
        .when(first, |d| {
            d.child(
                div()
                    .when(!fence.label.is_empty(), |d| d.min_h(px(36.)))
                    .when(fence.label.is_empty(), |d| {
                        d.absolute().top(px(6.)).right(px(6.))
                    })
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(content(0.65))
                    .when(!fence.label.is_empty(), |d| {
                        let file = if fence.label.contains('.') {
                            fence.label.clone()
                        } else {
                            format!("code.{}", Syntax::for_fence(&fence.language).extension)
                        };
                        d.child(crate::activity::file_icon(&file, 16.))
                    })
                    .child(
                        div()
                            .id(("code-file-link", ix))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when_some(file_link, |d, path| {
                                let menu_path = path.clone();
                                d.role(Role::Link)
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(rgb(crate::ui::LINK_HOVER)))
                                    .on_click(move |event, window, cx| {
                                        if event.click_count() == 1 {
                                            window.dispatch_action(
                                                Box::new(crate::file_editor::OpenPath(
                                                    path.clone(),
                                                )),
                                                cx,
                                            );
                                        }
                                    })
                                    .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                                        link_menu(&menu_path, event.position, window, cx);
                                        cx.stop_propagation();
                                    })
                            })
                            .child(fence.label.clone()),
                    )
                    .child(
                        icon_button(
                            "copy-code",
                            if copied { "Copied" } else { "Copy code" },
                            if copied { "check" } else { "copy" },
                        )
                        .debug_selector(move || format!("copy-code-{ix}"))
                        .on_click(on_copy),
                    ),
            )
        })
        .child(
            div()
                .id(("code-scroll", ix))
                .overflow_x_scroll()
                .when_some(scroll, |d, scroll| d.track_scroll(scroll))
                .w_full()
                .py(px(10.))
                .pr_2()
                .when(first && !fence.label.is_empty(), |d| {
                    d.border_t_1().border_color(content(0.1))
                })
                .child(code_lines(fence, lines, highlighted, search, selection)),
        )
        .into_any_element()
}

/// The text a code card's copy button puts on the clipboard.
pub(crate) fn copyable(code: &str) -> String {
    code.strip_suffix("\r\n")
        .or_else(|| code.strip_suffix('\n'))
        .unwrap_or(code)
        .to_owned()
}
