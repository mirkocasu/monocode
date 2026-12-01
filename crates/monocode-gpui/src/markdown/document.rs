//! Rows of rendered Markdown laid out as a page: the frame around each row
//! (gap, indent, marker, quote), its code, and how a source text becomes rows.
//! The transcript, notes, the inbox, skills, habit reports and release notes
//! all draw their prose here.
use super::*;
use gpui::{
    AvailableSpace, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId,
    Style, point, size,
};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// How a row sits among its neighbours.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Frame {
    /// A chat's reading column: wide indents, thick quote rule.
    Chat,
    /// A flowing document.
    Page,
}
/// The width a page's frame takes before the row's body starts.
pub(crate) fn page_inset(row: &MarkdownRow) -> f32 {
    2. + if row.quote > 0 {
        14.
    } else {
        row.indent.saturating_sub(usize::from(row.marker.is_some())) as f32 * 16.
    } + if row.marker.is_some() { 24. } else { 0. }
}

/// `body` in the frame `row` asks for, `gap` below the row before it.
pub(crate) fn frame(row: &MarkdownRow, style: Frame, gap: f32, body: impl IntoElement) -> Div {
    match style {
        Frame::Chat => div()
            .w_full()
            .flex()
            .pt(px(gap))
            .pl(px(row.indent.saturating_sub(1) as f32 * 24.))
            .when(row.quote > 0, |d| {
                d.ml(px(4.)).pl_4().border_l_4().border_color(content(0.2))
            })
            .when(row.indent > 0, |d| {
                d.child(
                    div()
                        .w(px(24.))
                        .flex_shrink_0()
                        .text_color(content(0.78))
                        .child(row.marker.clone().unwrap_or_default()),
                )
            })
            .child(body),
        Frame::Page => div()
            .w_full()
            .pt(px(gap))
            .min_w_0()
            .flex()
            .gap_2()
            .pl(px(
                row.indent.saturating_sub(usize::from(row.marker.is_some())) as f32 * 16.,
            ))
            .when(row.quote > 0, |d| {
                d.border_l_2().border_color(content(0.16)).pl_3()
            })
            .when_some(row.marker.clone(), |d, marker| {
                d.child(
                    div()
                        .min_w(px(16.))
                        .flex_shrink_0()
                        .text_size(px(14.))
                        .line_height(px(24.))
                        .text_color(content(0.78))
                        .child(marker),
                )
            })
            .child(div().flex_1().min_w_0().child(body)),
    }
}

/// One row of a page. A fence in a page shows as one box whose lines are
/// built only where `width` says the page is on screen.
pub(crate) fn document_row(
    row: &MarkdownRow,
    id: SharedString,
    width: Option<Pixels>,
) -> AnyElement {
    let body = match (&row.part, width) {
        (Part::Code { fence, lines }, Some(width)) => {
            let width = px(code_width(fence)).max((width - px(page_inset(row))).max(px(1.)));
            code_box(
                id,
                CodeLines {
                    fence: fence.clone(),
                    lines: lines.clone(),
                    width,
                },
            )
        }
        _ => body(row, id, Tone::Normal, None, None, None),
    };
    frame(row, Frame::Page, row.gap, body).into_any_element()
}

/// The rows of one text, stacked.
pub(crate) fn document_column(rows: &[MarkdownRow], id: &str) -> Div {
    div().w_full().min_w_0().children(
        rows.iter()
            .enumerate()
            .map(|(ix, row)| document_row(row, format!("{id}-{ix}").into(), None)),
    )
}

/// A fence's whole code in its bordered box, with the one sideways scroll.
pub(super) fn code_box(id: SharedString, lines: impl IntoElement) -> AnyElement {
    div()
        .id(id)
        .w_full()
        .min_w_0()
        .overflow_x_scroll()
        .rounded(px(10.))
        .border_1()
        .border_color(content(0.1))
        .bg(content(0.03))
        .py_2()
        .child(lines)
        .into_any_element()
}

/// The rows of `text`, links resolved against `base`, as the transcript's
/// virtual list takes them: long fences and tables in chunks.
pub(crate) fn text_rows(text: &str, base: Option<&str>, hard_breaks: bool) -> Vec<MarkdownRow> {
    let tree = if hard_breaks {
        crate::markdown_model::parse_full_hard_breaks(text)
    } else {
        crate::markdown_model::parse_full(text)
    };
    tree.blocks
        .iter()
        .flat_map(|block| rows(&block.block))
        .map(|mut row| {
            if let Some(base) = base {
                resolve_file_links(&mut row, base);
            }
            row
        })
        .collect()
}

/// `text_rows` with the chunks of a fence joined again: a page shows the
/// whole fence in one box.
pub(crate) fn document_rows(text: &str, base: Option<&str>, hard_breaks: bool) -> Vec<MarkdownRow> {
    let mut out: Vec<MarkdownRow> = Vec::new();
    for row in text_rows(text, base, hard_breaks) {
        if let Part::Code { fence, lines } = &row.part
            && let Some(previous) = out.last_mut()
            && let Part::Code {
                fence: last,
                lines: last_lines,
            } = &mut previous.part
            && Arc::ptr_eq(fence, last)
            && last_lines.end == lines.start
        {
            last_lines.end = lines.end;
            continue;
        }
        out.push(row);
    }
    out
}

/// A text cut at its images.
pub(crate) enum Segment<'a> {
    Markdown(&'a str),
    Image { url: String, alt: String },
}

pub(crate) fn segments(text: &str) -> Vec<Segment<'_>> {
    let mut spans = Vec::new();
    let mut open: Option<(usize, String, String)> = None;
    for (event, range) in Parser::new_ext(text, Options::all()).into_offset_iter() {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                open = Some((range.start, dest_url.into_string(), String::new()));
            }
            Event::Text(value) if open.is_some() => {
                open.as_mut().unwrap().2.push_str(&value);
            }
            Event::End(TagEnd::Image) => {
                if let Some((start, url, alt)) = open.take() {
                    spans.push((start..range.end, url, alt));
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    let mut at = 0;
    for (range, url, alt) in spans {
        if range.start < at || range.end > text.len() {
            continue;
        }
        out.push(Segment::Markdown(&text[at..range.start]));
        out.push(Segment::Image { url, alt });
        at = range.end;
    }
    out.push(Segment::Markdown(&text[at..]));
    out
}

/// Preserve a fence's full dimensions and single horizontal scroll container,
/// while only constructing the code lines inside the vertical content mask.
pub(crate) struct CodeLines {
    pub fence: Arc<Fence>,
    pub lines: Range<usize>,
    pub width: Pixels,
}

#[cfg(test)]
thread_local! {
    /// How many lines the last prepaint of a `CodeLines` built.
    pub(crate) static CODE_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl IntoElement for CodeLines {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for CodeLines {
    type RequestLayoutState = ();
    type PrepaintState = Option<AnyElement>;
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = self.width.into();
        style.size.height = px(self.lines.len() as f32 * CODE_LINE_HEIGHT).into();
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let visible = window.content_mask().bounds.intersect(&bounds);
        if visible.size.height <= px(0.) || visible.size.width <= px(0.) {
            return None;
        }
        let start = ((visible.top() - bounds.top()).as_f32() / CODE_LINE_HEIGHT)
            .floor()
            .max(0.) as usize;
        let end = (((visible.bottom() - bounds.top()).as_f32() / CODE_LINE_HEIGHT).ceil() as usize)
            .min(self.lines.len());
        #[cfg(test)]
        CODE_BUILT.with(|built| built.set(end - start));
        let mut body = code_lines(
            &self.fence,
            self.lines.start + start..self.lines.start + end,
            None,
            None,
            None,
        )
        .into_any_element();
        body.layout_as_root(
            size(
                AvailableSpace::Definite(self.width),
                AvailableSpace::MinContent,
            ),
            window,
            cx,
        );
        body.prepaint_at(
            bounds.origin + point(px(0.), px(start as f32 * CODE_LINE_HEIGHT)),
            window,
            cx,
        );
        Some(body)
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        child: &mut Option<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(child) = child {
            child.paint(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(rows: &[MarkdownRow]) -> Vec<String> {
        rows.iter().map(selection_text).collect()
    }

    #[test]
    fn a_long_fence_is_one_row_in_a_document() {
        let code: String = (0..60).map(|ix| format!("line {ix}\n")).collect();
        let rows = document_rows(
            &format!("Before\n\n```rust\n{code}```\n\nAfter"),
            None,
            false,
        );
        assert_eq!(rows.len(), 3);
        let Part::Code { lines, .. } = &rows[1].part else {
            panic!("a code row")
        };
        assert_eq!(*lines, 0..60);
        assert_eq!(text_of(&rows)[2], "After");
    }

    #[test]
    fn two_fences_stay_two_rows() {
        let rows = document_rows("```a\none\n```\n\n```a\ntwo\n```", None, false);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn hard_breaks_keep_prose_lines_apart() {
        assert_eq!(
            text_of(&document_rows("one\ntwo", None, false)),
            ["one two"]
        );
        assert_eq!(
            text_of(&document_rows("one\ntwo", None, true)),
            ["one\ntwo"]
        );
    }

    #[test]
    fn images_cut_a_text_into_its_parts() {
        let parts = segments("before ![alt](a.png) after");
        assert!(matches!(parts[0], Segment::Markdown("before ")));
        assert!(matches!(&parts[1], Segment::Image { url, alt } if url == "a.png" && alt == "alt"));
        assert!(matches!(parts[2], Segment::Markdown(" after")));
        assert_eq!(segments("plain").len(), 1);
    }

    #[test]
    fn the_frame_inset_follows_the_row() {
        let rows = document_rows("- item\n\n> quote", None, false);
        assert_eq!(page_inset(&rows[0]), 2. + 24.);
        assert_eq!(page_inset(&rows[1]), 2. + 14.);
    }
}
