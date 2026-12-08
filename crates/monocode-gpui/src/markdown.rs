//! Markdown blocks from `markdown_model` drawn as styled GPUI elements.
mod cache;
mod code_card;
mod document;
mod fence_highlights;
pub(crate) mod mermaid;
mod page;
mod search;
mod selection;
use crate::markdown_model::{Block, InlineRun, TableAlign};
use crate::syntax::{HighlightedDocument, SyntaxKind};
use crate::theme::*;
pub(crate) use cache::{CacheKey, FileLinks, PreparedRow, RenderCache};
pub(crate) use code_card::{CodeCard, code_card, copyable};
#[cfg(test)]
pub(crate) use document::CODE_BUILT;
pub(crate) use document::{
    Frame, Segment, document_column, document_row, document_rows, frame, segments, text_rows,
};
pub(crate) use fence_highlights::{FenceHighlights, highlight_task};
use gpui::Window;
use gpui::{
    AnyElement, App, ClickEvent, Div, FontStyle, FontWeight, HighlightStyle, InteractiveText,
    MouseButton, Pixels, Point, Role, SharedString, StrikethroughStyle, StyledText, div,
    prelude::*, px, rgb,
};
pub(crate) use page::Page;
pub(crate) use search::{mark_row, mark_styles, row_text};
pub(crate) use selection::{Selection, SelectionHost};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LinkMenu {
    pub url: String,
    pub position: Point<Pixels>,
    pub base: Option<String>,
}

/// A `#heading` link, for the view showing the document to scroll to.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = markdown, no_json)]
pub(crate) struct OpenAnchor(pub String);

/// GitHub's heading anchor: lowercase, spaces as hyphens, other punctuation
/// dropped. Repeated headings take `-1`, `-2`… in `heading_anchor_index`.
pub(crate) fn heading_slug(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .collect()
}

fn percent_decode(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && at + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[at + 1..at + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Finds the first row whose heading slug matches `anchor`, skipping
/// continuation rows and avoiding collisions when an earlier heading already
/// claimed `<base>-1`.
pub(crate) fn heading_anchor_index<'a>(
    rows: impl IntoIterator<Item = Option<&'a MarkdownRow>>,
    anchor: &str,
) -> Option<usize> {
    let wanted = percent_decode(anchor).to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let mut used = std::collections::HashSet::<String>::new();
    for (ix, row) in rows.into_iter().enumerate() {
        let Some(md) = row else {
            continue;
        };
        let Part::Text { runs, heading } = &md.part else {
            continue;
        };
        if *heading == 0 || md.continued {
            continue;
        }
        let text: String = runs.iter().map(|run| run.text.as_str()).collect();
        let base = heading_slug(&text);
        let slug = if used.insert(base.clone()) {
            base
        } else {
            let mut n = 1usize;
            loop {
                let candidate = format!("{base}-{n}");
                if used.insert(candidate.clone()) {
                    break candidate;
                }
                n += 1;
            }
        };
        if slug == wanted {
            return Some(ix);
        }
    }
    None
}

#[derive(Default)]
struct PendingLinkMenu {
    seq: u64,
    pending: Option<(gpui::WindowId, LinkMenu)>,
}
impl gpui::Global for PendingLinkMenu {}

pub(crate) fn link_menu(url: &str, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let seq = cx
        .try_global::<PendingLinkMenu>()
        .map_or(0, |pending| pending.seq)
        .wrapping_add(1);
    cx.set_global(PendingLinkMenu {
        seq,
        pending: Some((
            window.window_handle().window_id(),
            LinkMenu {
                url: url.into(),
                position,
                base: None,
            },
        )),
    });
    // Discard an unclaimed request once this mouse-down dispatch finishes.
    cx.defer(move |cx| {
        if cx.has_global::<PendingLinkMenu>() {
            let pending = cx.global_mut::<PendingLinkMenu>();
            if pending.seq == seq {
                pending.pending = None;
            }
        }
    });
}

pub(crate) fn set_link_menu_base(base: &str, window: &Window, cx: &mut App) {
    if base.is_empty() || !cx.has_global::<PendingLinkMenu>() {
        return;
    }
    let window_id = window.window_handle().window_id();
    let pending = cx.global_mut::<PendingLinkMenu>();
    if let Some((id, menu)) = &mut pending.pending
        && *id == window_id
        && menu.base.is_none()
    {
        menu.base = Some(base.to_owned());
    }
}

pub(crate) fn take_link_menu(window: &Window, cx: &mut App) -> Option<LinkMenu> {
    if !cx.has_global::<PendingLinkMenu>() {
        return None;
    }
    let window_id = window.window_handle().window_id();
    let pending = cx.global_mut::<PendingLinkMenu>();
    if pending
        .pending
        .as_ref()
        .is_some_and(|(id, _)| *id == window_id)
    {
        pending.pending.take().map(|(_, menu)| menu)
    } else {
        None
    }
}

fn activate_link(event: &ClickEvent, selection: Option<&Selection>) -> bool {
    event.click_count() == 1
        && !event.modifiers().shift
        && !selection.is_some_and(Selection::has_selection)
}
use monocode_core::search::LiteralMatcher;
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    sync::Arc,
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Tone {
    Normal,
    Work,
    Reasoning,
}
impl Tone {
    fn prose(self) -> f32 {
        match self {
            Self::Normal => 0.78,
            Self::Work => 0.65,
            Self::Reasoning => 0.48,
        }
    }
    fn strong(self) -> f32 {
        match self {
            Self::Normal => 1.,
            Self::Work => 0.8,
            Self::Reasoning => 0.62,
        }
    }
}
const PART_BYTES: usize = 2048;
pub(crate) const PART_LINES: usize = 24;

#[derive(Clone, PartialEq)]
pub(crate) struct Fence {
    pub code: SharedString,
    pub language: String,
    pub label: String,
    pub path: Option<String>,
    pub start_line: usize,
    pub numbered: bool,
    pub lines: Vec<Range<usize>>,
    /// The widest line, in chars: every chunk of the fence is this wide.
    pub longest: usize,
    pub key: u64,
}
impl Fence {
    pub(crate) fn new(info: &str, code: &str) -> Self {
        let mut words = info.split_whitespace();
        let first = words.next().unwrap_or("");
        let mut language = first.to_owned();
        let mut label = first.to_owned();
        let mut path = None;
        let mut start_line = 1;
        let citation: Vec<_> = first.splitn(3, ':').collect();
        if citation.len() == 3
            && let (Ok(start), Ok(_)) = (citation[0].parse::<usize>(), citation[1].parse::<usize>())
        {
            start_line = start;
            label = citation[2].into();
            path = Some(label.clone());
            language = citation[2].rsplit('.').next().unwrap_or("").into();
        } else if first.contains('/') || first.contains('\\') {
            language = first.rsplit('.').next().unwrap_or("").into();
            path = Some(first.to_owned());
        }

        // A fence info string holds the language, an optional path or title and
        // `startLine=`.
        for word in words {
            if let Some(value) = word.strip_prefix("startLine=") {
                start_line = value.parse().unwrap_or(1);
            } else if let Some(value) = word
                .strip_prefix("title=")
                .or_else(|| word.strip_prefix("file="))
            {
                label = value.trim_matches(['\'', '"']).to_owned();
                path = Some(label.clone());
            } else {
                let word = word.trim_matches(['\'', '"']);
                if names_a_file(word) {
                    label = word.to_owned();
                    path = Some(label.clone());
                }
            }
        }
        if matches!(language.as_str(), "" | "text" | "plaintext" | "txt") {
            language = "text".into();
        }
        let mut hash = DefaultHasher::new();
        language.hash(&mut hash);
        code.hash(&mut hash);
        let mut at = 0;
        let mut lines = Vec::new();
        for line in code.split_inclusive('\n') {
            let end = at + line.trim_end_matches(['\n', '\r']).len();
            lines.push(at..end);
            at += line.len();
        }
        if lines.is_empty() {
            lines.push(0..0);
        }
        let longest = lines
            .iter()
            .map(|line| code[line.clone()].chars().count())
            .max()
            .unwrap_or(0);
        Self {
            code: code.to_owned().into(),
            language,
            label,
            path,
            start_line,
            numbered: !info.contains("noLineNumbers"),
            lines,
            longest,
            key: hash.finish(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) enum Part {
    Text {
        runs: Vec<InlineRun>,
        heading: u8,
    },
    Code {
        fence: Arc<Fence>,
        lines: Range<usize>,
    },
    Mermaid {
        fence: Arc<Fence>,
    },
    Table {
        cells: Vec<Vec<Vec<InlineRun>>>,
        columns: Arc<[f32]>,
        align: Vec<TableAlign>,
        header: bool,
        last: bool,
        /// This part's index among the table's parts.
        chunk: usize,
    },
    Rule,
    Math(String),
    Visual {
        id: String,
        caption: String,
    },
}
#[derive(Clone, PartialEq)]
pub(crate) struct MarkdownRow {
    pub part: Part,
    pub indent: usize,
    pub quote: usize,
    pub marker: Option<String>,
    pub gap: f32,
    pub word_start: usize,
    /// The paragraph goes on from the row before: storage split it, not the text.
    pub continued: bool,
}

pub(crate) fn rows(block: &Block) -> Vec<MarkdownRow> {
    let mut rows = Vec::new();
    flatten(block, 0, 0, None, &mut rows);
    rows
}
fn flatten(
    block: &Block,
    indent: usize,
    quote: usize,
    marker: Option<String>,
    out: &mut Vec<MarkdownRow>,
) {
    let first = out.len();
    let mut add = |part, gap, continued| {
        out.push(MarkdownRow {
            part,
            indent,
            quote,
            marker: None,
            gap,
            word_start: 0,
            continued,
        })
    };
    match block {
        Block::Paragraph { runs } | Block::Heading { runs, .. } => {
            let heading = match block {
                Block::Heading { level, .. } => *level,
                _ => 0,
            };
            for (ix, runs) in split_runs(runs).into_iter().enumerate() {
                add(
                    Part::Text { runs, heading },
                    if ix == 0 {
                        if heading > 0 { 24. } else { 16. }
                    } else {
                        0.
                    },
                    ix > 0,
                );
            }
        }
        Block::CodeBlock { language, code } => {
            let fence = Arc::new(Fence::new(language.as_deref().unwrap_or(""), code));
            if fence.language.eq_ignore_ascii_case("mermaid") {
                add(Part::Mermaid { fence }, 16., false);
            } else {
                for at in (0..fence.lines.len()).step_by(PART_LINES) {
                    add(
                        Part::Code {
                            fence: fence.clone(),
                            lines: at..(at + PART_LINES).min(fence.lines.len()),
                        },
                        if at == 0 { 16. } else { 0. },
                        false,
                    );
                }
            }
        }
        Block::List {
            ordered_start,
            items,
        } => {
            for (ix, children) in items.iter().enumerate() {
                let start = out.len();
                let bullet =
                    ordered_start.map_or_else(|| "•".into(), |n| format!("{}.", n + ix as u64));
                for child in children {
                    flatten(child, indent + 1, quote, None, out);
                }
                if let Some(row) = out.get_mut(start) {
                    row.marker = Some(bullet);
                    row.gap = if ix == 0 { 8. } else { 4. };
                }
            }
        }
        Block::BlockQuote { children } => {
            for child in children {
                flatten(child, indent, quote + 1, None, out);
            }
        }
        Block::Table {
            header,
            rows,
            align,
        } => {
            let all: Vec<_> = std::iter::once(header.clone())
                .chain(rows.iter().cloned())
                .collect();
            let columns = table_column_widths(&all);
            for (ix, cells) in all.chunks(PART_LINES).enumerate() {
                add(
                    Part::Table {
                        cells: cells.to_vec(),
                        columns: columns.clone(),
                        align: align.clone(),
                        header: ix == 0,
                        last: (ix + 1) * PART_LINES >= all.len(),
                        chunk: ix,
                    },
                    if ix == 0 { 16. } else { 0. },
                    false,
                );
            }
        }
        Block::Rule => add(Part::Rule, 24., false),
        Block::Math { tex } => add(Part::Math(tex.clone()), 16., false),
        Block::Visual { id, caption } => add(
            Part::Visual {
                id: id.clone(),
                caption: caption.clone(),
            },
            16.,
            false,
        ),
    }
    if let Some(row) = out.get_mut(first)
        && marker.is_some()
    {
        row.marker = marker;
    }
}

fn table_column_widths(rows: &[Vec<Vec<InlineRun>>]) -> Arc<[f32]> {
    let count = rows.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let mut widths = vec![160_f32; count];
    // These are preferred flex widths, not fixed cell widths. Sample the whole
    // table once so virtualized chunks use the same columns. Short labels keep
    // the stylesheet's 160px minimum; prose receives more of the available room.
    for row in rows {
        for (col, cell) in row.iter().enumerate() {
            let chars = runs_text(cell)
                .lines()
                .map(|line| line.chars().count())
                .max()
                .unwrap_or(0);
            widths[col] = widths[col].max((chars as f32 * 6. + 20.).clamp(160., 480.));
        }
    }
    widths.into()
}

/// Split text while keeping every byte and its inline style; storage boundaries
/// never become paragraph, list, or code-fence boundaries. Parts end after
/// whitespace, so a split never cuts a word or a code span that fits.
fn split_runs(runs: &[InlineRun]) -> Vec<Vec<InlineRun>> {
    const PART_BREAKS: usize = 12;
    let mut parts = Vec::new();
    let mut part: Vec<InlineRun> = Vec::new();
    let mut bytes = 0;
    let mut lines = 0;
    for run in runs {
        let mut text = run.text.as_str();
        while !text.is_empty() {
            if bytes >= PART_BYTES || lines >= PART_BREAKS {
                parts.push(std::mem::take(&mut part));
                bytes = 0;
                lines = 0;
            }
            let mut end = text.len();
            if let Some((at, _)) = text.match_indices('\n').nth(PART_BREAKS - 1 - lines) {
                end = at + 1;
            }
            let room = PART_BYTES - bytes;
            if end > room {
                let mut limit = room;
                while !text.is_char_boundary(limit) {
                    limit -= 1;
                }
                let space = text[..limit]
                    .char_indices()
                    .rev()
                    .find(|(_, c)| c.is_whitespace())
                    .map(|(at, c)| at + c.len_utf8());
                end = match space {
                    Some(at) => at,
                    None if !part.iter().all(|run| run.text.trim().is_empty()) => {
                        parts.push(std::mem::take(&mut part));
                        bytes = 0;
                        lines = 0;
                        continue;
                    }
                    // One word longer than a part; blanks before it join its first piece.
                    None => limit.max(text.chars().next().map_or(0, char::len_utf8)),
                };
            }
            let slice = &text[..end];
            part.push(InlineRun {
                text: slice.to_owned(),
                style: run.style.clone(),
            });
            bytes += end;
            lines += slice.matches('\n').count();
            text = &text[end..];
        }
    }
    if !part.is_empty() {
        parts.push(part);
    }
    parts
}

/// The first text of `tree`, on one line.
pub(crate) fn summary(tree: &crate::markdown_model::BlockTree) -> String {
    tree.blocks
        .iter()
        .flat_map(|block| rows(&block.block))
        .map(|row| row_text(&row))
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn word_count(row: &MarkdownRow) -> usize {
    let count = |runs: &[InlineRun]| {
        runs.iter()
            .filter(|r| !r.style.code && !r.style.math && r.style.link.is_none())
            .map(|r| r.text.split_whitespace().count())
            .sum::<usize>()
    };
    match &row.part {
        Part::Text { runs, .. } => count(runs),
        Part::Table { cells, .. } => cells.iter().flatten().map(|r| count(r)).sum(),
        _ => 0,
    }
}
#[allow(clippy::too_many_arguments)]
fn inline(
    runs: &[InlineRun],
    id: SharedString,
    tone: Tone,
    fade: Option<&crate::reveal::WordFades>,
    word_base: usize,
    font_size: f32,
    heading: bool,
    selection: Option<Selection>,
    prepared: Option<&cache::PreparedInline>,
) -> AnyElement {
    if uses_rich_inline(runs) {
        return rich_inline(
            runs, id, tone, fade, word_base, font_size, heading, selection,
        );
    }
    let uncached;
    let prepared = if let Some(prepared) = prepared {
        prepared
    } else {
        uncached = cache::PreparedInline::new(runs, heading);
        &uncached
    };
    let mut highlights = Vec::new();
    for run in &prepared.runs {
        let style = &run.style;
        let color = if style.link.is_some() {
            accent_color()
        } else if style.bold || style.italic || style.code {
            content(tone.strong())
        } else {
            content(tone.prose())
        };
        let base_opacity = color.a;
        let mut opaque_color = color;
        opaque_color.a = 1.;
        let highlight = HighlightStyle {
            color: Some(opaque_color),
            background_color: style.search.map(search::search_background),
            fade_out: Some(1. - base_opacity),
            font_weight: style.bold.then_some(FontWeight::SEMIBOLD),
            font_style: style.italic.then_some(FontStyle::Italic),
            strikethrough: style.strikethrough.then_some(StrikethroughStyle {
                thickness: px(1.),
                color: None,
            }),
            ..Default::default()
        };
        if fade.is_some_and(|fade| {
            fade.intersects(word_base + run.word_start..word_base + run.word_start + run.words)
        }) {
            for (range, word) in &run.pieces {
                let mut highlight = highlight;
                if let Some(word) = word {
                    let alpha = fade.map_or(1., |fade| fade.opacity(word_base + *word));
                    highlight.fade_out = Some(1. - (1. - highlight.fade_out.unwrap_or(0.)) * alpha);
                }
                highlights.push((range.clone(), highlight));
            }
        } else {
            highlights.push((run.range.clone(), highlight));
        }
    }
    let text = prepared.text.clone();
    let links = prepared.links.clone();
    let urls = prepared.urls.clone();
    let styled = StyledText::new(text.clone())
        .with_highlights(highlights)
        .with_font_family_overrides(prepared.fonts.clone());
    let layout = styled.layout().clone();
    let clicked_selection = selection.clone();
    let clicked_layout = layout.clone();
    let menu_layout = layout.clone();
    let clicked_links = links.clone();
    let menu_links = links.clone();
    let clicked_urls = urls.clone();
    let intercept = link_intercept();
    let text_id: SharedString = format!("{id}-text").into();
    let child = div()
        .id(id)
        .child(InteractiveText::new(text_id, styled).on_click(links, |_, _, _| {}))
        .on_click(move |event, window, cx| {
            if !activate_link(event, clicked_selection.as_ref()) {
                return;
            }
            let Ok(byte) = clicked_layout.index_for_position(event.position()) else {
                return;
            };
            if let Some(ix) = clicked_links.iter().position(|range| range.contains(&byte)) {
                // A drag starting on another link must not activate this one.
                if let ClickEvent::Mouse(mouse) = event {
                    let Ok(down) = clicked_layout.index_for_position(mouse.down.position) else {
                        return;
                    };
                    if !clicked_links[ix].contains(&down) {
                        return;
                    }
                }
                open_link(
                    &clicked_urls[ix],
                    !event.modifiers().secondary(),
                    intercept.as_ref(),
                    window,
                    cx,
                );
            }
        })
        .on_mouse_down(MouseButton::Right, move |event, window, cx| {
            if let Ok(byte) = menu_layout.index_for_position(event.position)
                && let Some(ix) = menu_links.iter().position(|range| range.contains(&byte))
            {
                link_menu(&urls[ix], event.position, window, cx);
            }
        })
        .into_any_element();
    if let Some(selection) = selection {
        selection.wrap(text, layout, child)
    } else {
        child
    }
}
#[allow(clippy::too_many_arguments)]
fn rich_inline(
    runs: &[InlineRun],
    id: SharedString,
    tone: Tone,
    fade: Option<&crate::reveal::WordFades>,
    mut word: usize,
    font_size: f32,
    heading: bool,
    selection: Option<Selection>,
) -> AnyElement {
    let mut children = Vec::new();
    let mut offset = 0;
    for (run_ix, run) in runs.iter().enumerate() {
        let style = &run.style;
        if let Some(task) = &style.task {
            let glyph = task_glyph(task);
            let styled = StyledText::new(glyph);
            let layout = styled.layout().clone();
            let child = styled.into_any_element();
            let child = match &selection {
                Some(selection) => selection.offset(offset).wrap(glyph.into(), layout, child),
                None => child,
            };
            children.push(
                div()
                    .debug_selector(|| "markdown-task".into())
                    .text_size(px(font_size))
                    .line_height(px(24.))
                    .text_color(content(tone.prose()))
                    .child(child)
                    .into_any_element(),
            );
            children.push(div().w(px(font_size * 0.25)).h(px(1.)).into_any_element());
            offset += glyph.len() + 1;
        }
        if style.code {
            let text = run.text.clone();
            let link_file = style.link.as_deref().is_some_and(is_file_link_chip);
            let file = is_file_chip(&text) || link_file;
            let styled = StyledText::new(text.clone());
            let layout = styled.layout().clone();
            let selected = selection.as_ref().map(|s| {
                let selected = s.offset(offset);
                if file {
                    selected.with_cursor(gpui::CursorStyle::PointingHand)
                } else {
                    selected
                }
            });
            let clicked_selection = selected.clone();
            let child = styled.into_any_element();
            let child = if let Some(selected) = selected {
                selected.wrap(text.clone().into(), layout, child)
            } else {
                child
            };
            children.push(
                div()
                    .id(SharedString::from(format!("{id}-code-{run_ix}")))
                    .debug_selector(move || format!("rich-code-{run_ix}"))
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_h(px(24.))
                    .max_w_full()
                    .px(px(6.))
                    .rounded(px(6.))
                    .bg(style
                        .search
                        .map(search::search_background)
                        .unwrap_or_else(|| content(0.08)))
                    .font_family(crate::fonts::mono())
                    .text_size(px(font_size * 0.8))
                    .line_height(px(24.))
                    .text_color(content(1.))
                    .when(file, |d| {
                        let path = style.link.clone().unwrap_or_else(|| text.clone());
                        let menu_path = path.clone();
                        let icon_name = style
                            .link
                            .as_deref()
                            .filter(|url| is_file_link_chip(url))
                            .map_or_else(|| text.clone(), |url| file_link_icon_name(url, &text));
                        d.cursor(gpui::CursorStyle::PointingHand)
                            .hover(|s| s.bg(content(0.13)))
                            .on_click(move |event, window, cx| {
                                if activate_link(event, clicked_selection.as_ref()) {
                                    open_link(&path, false, None, window, cx)
                                }
                            })
                            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                                link_menu(&menu_path, event.position, window, cx);
                            })
                            .child(crate::activity::file_icon(&icon_name, 14.))
                    })
                    // As a flex item, text would keep its unwrapped width and
                    // spill past the chip in narrow table cells; let it wrap.
                    .child(div().min_w_0().child(child))
                    .into_any_element(),
            );
            offset += run.text.len();
            continue;
        }
        if let Some(url) = &style.link
            && is_file_link_chip(url)
        {
            let text = run.text.clone();
            let icon_name = file_link_icon_name(url, &text);
            let styled = StyledText::new(text.clone());
            let layout = styled.layout().clone();
            let selected = selection.as_ref().map(|s| {
                s.offset(offset)
                    .with_cursor(gpui::CursorStyle::PointingHand)
            });
            let clicked_selection = selected.clone();
            let child = styled.into_any_element();
            let child = if let Some(selected) = selected {
                selected.wrap(text.clone().into(), layout, child)
            } else {
                child
            };
            let path = url.clone();
            let menu_path = path.clone();
            children.push(
                div()
                    .id(SharedString::from(format!("{id}-file-{run_ix}")))
                    .debug_selector(move || format!("rich-file-{run_ix}"))
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_h(px(24.))
                    .max_w_full()
                    .px(px(6.))
                    .rounded(px(6.))
                    .bg(style
                        .search
                        .map(search::search_background)
                        .unwrap_or_else(|| content(0.08)))
                    .font_family(crate::fonts::mono())
                    .text_size(px(font_size * 0.8))
                    .line_height(px(24.))
                    .text_color(content(1.))
                    .cursor(gpui::CursorStyle::PointingHand)
                    .hover(|s| s.bg(content(0.13)))
                    .on_click(move |event, window, cx| {
                        if activate_link(event, clicked_selection.as_ref()) {
                            open_link(&path, false, None, window, cx)
                        }
                    })
                    .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                        link_menu(&menu_path, event.position, window, cx);
                    })
                    .child(crate::activity::file_icon(&icon_name, 14.))
                    // As a flex item, text would keep its unwrapped width and
                    // spill past the chip in narrow table cells; let it wrap.
                    .child(div().min_w_0().child(child))
                    .into_any_element(),
            );
            offset += run.text.len();
            continue;
        }
        for (part_ix, part) in run.text.split_inclusive(char::is_whitespace).enumerate() {
            let text = part.trim_end_matches(char::is_whitespace);
            if !text.is_empty() {
                let alpha = if style.link.is_some() || style.math {
                    1.
                } else {
                    let value = fade.map_or(1., |fade| fade.opacity(word));
                    word += 1;
                    value
                };
                let bold = style.bold || heading;
                let color = if style.link.is_some() {
                    accent_color()
                } else if bold || style.italic {
                    content(tone.strong())
                } else {
                    content(tone.prose())
                };
                let base_opacity = color.a;
                let mut opaque_color = color;
                opaque_color.a = 1.;
                let highlight = HighlightStyle {
                    color: Some(opaque_color),
                    background_color: style.search.map(search::search_background),
                    fade_out: Some(1. - base_opacity),
                    font_weight: bold.then_some(FontWeight::SEMIBOLD),
                    font_style: style.italic.then_some(FontStyle::Italic),
                    strikethrough: style.strikethrough.then_some(StrikethroughStyle {
                        thickness: px(1.),
                        color: None,
                    }),
                    ..Default::default()
                };
                let link = style.link.clone();
                let menu_link = link.clone();
                let intercept = link_intercept();
                let styled =
                    StyledText::new(text.to_owned()).with_highlights([(0..text.len(), highlight)]);
                let layout = styled.layout().clone();
                let child = styled.into_any_element();
                let selected = selection.as_ref().map(|s| {
                    let selected = s.offset(offset);
                    if link.is_some() {
                        selected.with_cursor(gpui::CursorStyle::PointingHand)
                    } else {
                        selected
                    }
                });
                let clicked_selection = selected.clone();
                let child = if let Some(selected) = selected {
                    selected.wrap(text.to_owned().into(), layout, child)
                } else {
                    child
                };
                children.push(
                    div()
                        .id(SharedString::from(format!("{id}-{run_ix}-{part_ix}")))
                        .text_size(px(font_size))
                        .line_height(px(24.))
                        .opacity(alpha)
                        .when(link.is_some(), |d| {
                            d.cursor(gpui::CursorStyle::PointingHand)
                        })
                        .child(child)
                        .on_click(move |event, window, cx| {
                            if let Some(url) = &link
                                && activate_link(event, clicked_selection.as_ref())
                            {
                                open_link(
                                    url,
                                    !event.modifiers().secondary(),
                                    intercept.as_ref(),
                                    window,
                                    cx,
                                );
                            }
                        })
                        .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                            if let Some(url) = &menu_link {
                                link_menu(url, event.position, window, cx);
                            }
                        })
                        .into_any_element(),
                );
            }
            offset += part.len();
            if part.ends_with('\n') {
                children.push(div().w_full().h(px(0.)).into_any_element());
            } else if part.len() > text.len() {
                children.push(div().w(px(font_size * 0.25)).h(px(1.)).into_any_element());
            }
        }
    }
    div()
        .id(id)
        .role(Role::Label)
        .aria_label(runs.iter().map(|run| run.text.as_str()).collect::<String>())
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .children(children)
        .into_any_element()
}
/// Whether a Markdown link target renders as a rich local file pill.
fn is_file_link_chip(url: &str) -> bool {
    link_kind(url) == LinkKind::File
}

pub(super) fn uses_rich_inline(runs: &[InlineRun]) -> bool {
    runs.iter()
        .any(|r| r.style.code || r.style.link.as_deref().is_some_and(is_file_link_chip))
}

/// Extracts the filename used to resolve the file-type icon for a file link chip.
fn file_link_icon_name(url: &str, fallback: &str) -> String {
    let is_file_uri = url.starts_with("file://");
    let stripped = url.strip_prefix("file://").unwrap_or(url);
    let (path, _) = crate::file_editor::split_location(stripped);
    let path = if is_file_uri {
        let path = path.split('#').next().unwrap_or(path);
        percent_decode(path)
    } else {
        path.to_owned()
    };
    let trimmed = path.trim_end_matches(['/', '\\']);
    let name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    if !name.is_empty() && crate::file_icons::file_icon_name(name) != "file" {
        return name.to_owned();
    }
    let fallback_trimmed = fallback.trim();
    let (fallback_path, _) = crate::file_editor::split_location(fallback_trimmed);
    let fallback_name = fallback_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(fallback_path);
    if !fallback_name.is_empty() && crate::file_icons::file_icon_name(fallback_name) != "file" {
        return fallback_name.to_owned();
    }
    if !name.is_empty() {
        name.to_owned()
    } else {
        fallback_name.to_owned()
    }
}

/// Inline code that names a file: one word (or a short filename with spaces
/// and a recognized file extension) whose last segment has an extension and
/// that is a path, a dotfile or a known file type. Calls, fields, numbers,
/// shell commands and domains (`cx.notify()`, `self.rows`, `0.5`) are not.
fn is_file_chip(text: &str) -> bool {
    if text.is_empty() || text.contains(['(', ')', '\n', '\r', '\t']) {
        return false;
    }
    let has_space = text.contains(char::is_whitespace);
    if has_space {
        if text.trim() != text
            || text.chars().any(|c| c.is_whitespace() && c != ' ')
            || text.contains(['\'', '"', '`', '|', '&', ';', '>', '<', '$', '='])
            || text.split_whitespace().count() > 6
        {
            return false;
        }
        // Lowercase command words only: `Code Review.md` is a file.
        if [
            "cd ", "git ", "rm ", "ls ", "cat ", "open ", "python", "cargo ", "npm ", "uv ",
            "bun ", "node ", "vim ", "vi ", "nano ", "code ", "tail ", "head ", "less ", "more ",
            "touch ", "mkdir ", "cp ", "mv ", "chmod ", "grep ", "sed ", "awk ", "make ", "diff ",
            "tar ", "unzip ", "curl ", "wget ", "sh ", "bash ",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
        {
            return false;
        }
        // Flags (`-x`, `--long`) and several file names in one span are a
        // command or a list, not one file; a lone dash is part of a name.
        let mut words = text.split(' ').filter(|word| !word.is_empty());
        let last = words.next_back();
        if text
            .split(' ')
            .any(|word| word.len() > 1 && word.starts_with('-'))
            || words.any(|word| {
                word.contains('.')
                    && crate::file_icons::file_icon_name(word.rsplit('/').next().unwrap_or(word))
                        != "file"
            })
            || last.is_none()
        {
            return false;
        }
    }
    let mut path = text.split_once("#L").map_or(text, |(path, _)| path);
    for _ in 0..2 {
        if let Some((head, tail)) = path.rsplit_once(':')
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            path = head;
        }
    }
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    if extension.is_empty() {
        return false;
    }
    if has_space {
        return !stem.trim().is_empty()
            && !stem.ends_with(' ')
            && crate::file_icons::file_icon_name(name) != "file";
    }
    let dotfile = stem.is_empty()
        && extension.bytes().any(|b| b.is_ascii_alphabetic())
        && extension
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    path.len() > name.len() || dotfile || crate::file_icons::file_icon_name(name) != "file"
}
/// A code fence info word that names the file its code comes from.
fn names_a_file(word: &str) -> bool {
    word.bytes().any(|b| b.is_ascii_alphabetic())
        && (word.contains(['/', '\\']) && !word.contains(['(', ')']) || is_file_chip(word))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LinkKind {
    Web,
    File,
    /// Anchors, queries and schemes nothing here opens.
    Inert,
}
/// How a link target opens. Web schemes match in any case; `file://` only as
/// `file_editor::file_location` strips it.
pub(crate) fn link_kind(url: &str) -> LinkKind {
    let scheme = |prefix: &str| {
        url.as_bytes()
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
    };
    if scheme("https://") || scheme("http://") || scheme("mailto:") {
        LinkKind::Web
    } else if url.is_empty()
        || url.starts_with(['#', '?'])
        || scheme("visual:")
        || (url.contains("://") && !url.starts_with("file://"))
    {
        LinkKind::Inert
    } else {
        LinkKind::File
    }
}
/// The `path[:line:column]` target `OpenPath` reads.
pub(crate) fn location_target(path: &str, location: Option<(usize, usize)>) -> String {
    match location {
        Some((line, column)) => format!("{path}:{line}:{column}"),
        None => path.to_owned(),
    }
}
/// `raw` resolved against `base`, as an `OpenPath` target; `line` stands in
/// when `raw` carries no location.
pub(crate) fn file_target(raw: &str, base: &str, line: Option<usize>) -> String {
    let (path, location) = crate::file_editor::file_location(raw, base);
    match (location, line) {
        (None, Some(line)) => format!("{path}:{line}"),
        (location, _) => location_target(&path, location),
    }
}
/// `raw` resolved against uniquely touched session files first (`#986`),
/// falling back to `base`; `line` stands in when `raw` carries no location.
pub(crate) fn file_target_with_touched(
    raw: &str,
    base: &str,
    touched: &[std::path::PathBuf],
    line: Option<usize>,
) -> String {
    let cwd = (!base.is_empty()).then_some(std::path::Path::new(base));
    if let Some(matched) = monocode_core::files::resolve_touched_file(raw, cwd, touched) {
        let (_, location) = crate::file_editor::split_location(raw);
        let path = matched.to_string_lossy();
        return match (location, line) {
            (None, Some(line)) => format!("{path}:{line}"),
            (location, _) => location_target(&path, location),
        };
    }
    file_target(raw, base, line)
}
/// Bind preview links to their document, independent of the focused pane.
pub(crate) fn resolve_file_links(row: &mut MarkdownRow, base: &str) {
    resolve_file_links_with(
        row,
        &FileLinks::Base {
            base: base.to_owned(),
            touched: Arc::from([]),
        },
    );
}
/// Bind preview links according to `links` (`Relative` for Mono chats without
/// baking `$HOME`, or `Base` with optional session-touched files).
pub(crate) fn resolve_file_links_with(row: &mut MarkdownRow, links: &FileLinks) {
    fn resolve(runs: &mut [InlineRun], links: &FileLinks) {
        for run in runs {
            match links {
                FileLinks::None => {}
                FileLinks::Relative => {
                    if run.style.link.is_none()
                        && run.style.code
                        && is_file_chip(&run.text)
                        && link_kind(&run.text) == LinkKind::File
                    {
                        run.style.link = Some(run.text.clone());
                    }
                }
                FileLinks::Base { base, touched } => {
                    let target = run.style.link.clone().or_else(|| {
                        (run.style.code && is_file_chip(&run.text)).then(|| run.text.clone())
                    });
                    if let Some(target) = target
                        && link_kind(&target) == LinkKind::File
                    {
                        run.style.link =
                            Some(file_target_with_touched(&target, base, touched, None));
                    }
                }
            }
        }
    }
    match &mut row.part {
        Part::Text { runs, .. } => resolve(runs, links),
        Part::Table { cells, .. } => {
            for runs in cells.iter_mut().flatten() {
                resolve(runs, links);
            }
        }
        _ => {}
    }
}

/// A surface that owns some web links (the Inbox owns GitHub work items) can
/// claim them before they reach the browser. Return true when handled.
pub(crate) type LinkIntercept = std::rc::Rc<dyn Fn(&str, &mut Window, &mut App) -> bool>;

thread_local! {
    static INTERCEPT: std::cell::RefCell<Option<LinkIntercept>> =
        const { std::cell::RefCell::new(None) };
}

/// Elements built inside `build` route plain link clicks through `intercept`.
/// Modified clicks still open the browser.
pub(crate) fn with_link_intercept<R>(
    intercept: Option<LinkIntercept>,
    build: impl FnOnce() -> R,
) -> R {
    let previous = INTERCEPT.replace(intercept);
    let built = build();
    INTERCEPT.set(previous);
    built
}

fn link_intercept() -> Option<LinkIntercept> {
    INTERCEPT.with_borrow(Clone::clone)
}

/// `route` is false for modified clicks, which always mean the browser.
fn open_link(
    url: &str,
    route: bool,
    intercept: Option<&LinkIntercept>,
    window: &mut Window,
    cx: &mut App,
) {
    if route
        && (intercept.is_some_and(|intercept| intercept(url, window, cx))
            || (monocode_core::inbox::link_target(url).is_some()
                && crate::inbox::open_in_inbox(url, window, cx)))
    {
        return;
    }
    if let Some(anchor) = url.strip_prefix('#') {
        if !anchor.is_empty() {
            window.dispatch_action(Box::new(OpenAnchor(anchor.into())), cx);
        }
        return;
    }
    match link_kind(url) {
        LinkKind::Web => cx.open_url(url),
        LinkKind::File => {
            window.dispatch_action(Box::new(crate::file_editor::OpenPath(url.into())), cx)
        }
        LinkKind::Inert => {}
    }
}

pub(crate) fn body(
    row: &MarkdownRow,
    id: SharedString,
    tone: Tone,
    fade: Option<&crate::reveal::WordFades>,
    selection: Option<Selection>,
    prepared: Option<&PreparedRow>,
) -> AnyElement {
    // Share one logical row across its styled fragments. Selection boundaries
    // then span inline code and formatting without scanning transcript history.
    let selection = selection.map(|selection| {
        selection.with_text(prepared.map_or_else(
            || selection_text(row).into(),
            |prepared| prepared.selection.clone(),
        ))
    });
    let mut body = div()
        .w_full()
        .min_w_0()
        .text_size(px(14.))
        .line_height(px(24.));
    match &row.part {
        Part::Text { runs, heading } => {
            let bold = *heading > 0;
            let heading = if tone == Tone::Work { 0 } else { *heading };
            let (size, line) = match heading {
                0 => (14., 24.),
                1 => (22., 30.),
                2 => (18., 27.),
                _ => (16., 27.),
            };
            if heading > 0 {
                body = body
                    .text_size(px(size))
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_height(px(line));
            }
            body.child(inline(
                runs,
                id,
                tone,
                fade,
                row.word_start,
                size,
                bold,
                selection,
                prepared.and_then(|prepared| prepared.inline.as_ref()),
            ))
            .into_any_element()
        }
        Part::Rule => body
            .py_2()
            .child(div().w_full().h(px(1.)).bg(content(0.1)))
            .into_any_element(),
        // Only the transcript can draw a session's visuals; elsewhere the
        // caption stands in for it.
        Part::Visual { caption, .. } => body
            .text_color(content(0.5))
            .child(if caption.is_empty() {
                "Visual".to_owned()
            } else {
                caption.clone()
            })
            .into_any_element(),
        Part::Math(tex) => {
            let styled = StyledText::new(tex.clone());
            let layout = styled.layout().clone();
            let child = styled.into_any_element();
            let child = if let Some(selection) = selection {
                selection.wrap(tex.clone().into(), layout, child)
            } else {
                child
            };
            body.font_family(crate::fonts::mono())
                .text_color(content(0.78))
                .child(child)
                .into_any_element()
        }
        Part::Table {
            cells,
            columns,
            align,
            header,
            last,
            ..
        } => {
            let uncached;
            let prepared_cells = if let Some(prepared) = prepared {
                &prepared.cells
            } else {
                uncached = cache::table_cells(cells);
                &uncached
            };
            body.id(id.clone())
                .overflow_x_scroll()
                .when_some(prepared.and_then(|p| p.scroll.as_ref()), |d, scroll| {
                    d.track_scroll(scroll)
                })
                .rounded_t(px(if *header { 10. } else { 0. }))
                .rounded_b(px(if *last { 10. } else { 0. }))
                .border_1()
                .border_color(content(0.1))
                .bg(content(0.06))
                .child(
                    div()
                        .w_full()
                        .min_w(px(columns.len() as f32 * 160.))
                        .flex()
                        .flex_col()
                        .children(cells.iter().enumerate().map(|(ix, cells)| {
                            div()
                                .w_full()
                                .flex()
                                .when(ix > 0 || !*header, |d| {
                                    d.border_t_1().border_color(content(0.05))
                                })
                                .children(columns.iter().enumerate().map(|(col, width)| {
                                    let cell =
                                        cells.get(col).map(Vec::as_slice).unwrap_or_default();
                                    let prepared = prepared_cells[ix].get(col);
                                    div()
                                        .debug_selector(move || format!("table-cell-{ix}-{col}"))
                                        .w(px(*width))
                                        .min_w(px(160.))
                                        .flex_grow(*width)
                                        .flex_shrink_1()
                                        .px(px(10.))
                                        .py_2()
                                        .text_size(px(12.))
                                        .line_height(px(18.))
                                        .when(*header && ix == 0, |d| {
                                            d.font_weight(FontWeight::SEMIBOLD)
                                        })
                                        .when(align.get(col) == Some(&TableAlign::Center), |d| {
                                            d.text_center()
                                        })
                                        .when(align.get(col) == Some(&TableAlign::Right), |d| {
                                            d.text_right()
                                        })
                                        .child(inline(
                                            cell,
                                            format!("{id}-{ix}-{col}").into(),
                                            tone,
                                            None,
                                            0,
                                            12.,
                                            false,
                                            selection.as_ref().zip(prepared).map(
                                                |(selection, prepared)| {
                                                    selection.offset(prepared.offset)
                                                },
                                            ),
                                            prepared.and_then(|prepared| prepared.inline.as_ref()),
                                        ))
                                }))
                        })),
                )
                .into_any_element()
        }
        Part::Code { fence, lines } => {
            document::code_box(id, code_lines(fence, lines.clone(), None, None, selection))
        }
        Part::Mermaid { fence } => body
            .child(mermaid::Diagram {
                id,
                fence: fence.clone(),
                selection,
            })
            .into_any_element(),
    }
}

/// A code line's height, which a virtualized fence is sized by.
pub(crate) const CODE_LINE_HEIGHT: f32 = 20.;
/// The width of a fence's lines at the code font: its widest line, and the
/// line numbers' gutter.
pub(crate) fn code_width(fence: &Fence) -> f32 {
    fence.longest as f32 * 7.3 + 48.
}

/// A code chunk's lines as one selectable text.
pub(crate) fn code_text(fence: &Fence, range: Range<usize>) -> String {
    range
        .map(|ix| &fence.code[fence.lines[ix].clone()])
        .collect::<Vec<_>>()
        .join("\n")
}
/// `selection` must already hold the chunk's `code_text`.
pub(crate) fn code_lines(
    fence: &Fence,
    range: Range<usize>,
    highlighted: Option<&HighlightedDocument>,
    search: Option<(&LiteralMatcher, bool)>,
    selection: Option<Selection>,
) -> Div {
    let mut offset = 0;
    div()
        .w(px(code_width(fence)))
        .min_w_full()
        .flex()
        .flex_col()
        .children(range.map(|ix| {
            let line = &fence.code[fence.lines[ix].clone()];
            let styles = highlighted
                .and_then(|h| h.lines.get(ix))
                .into_iter()
                .flatten()
                .filter(|span| span.kind != SyntaxKind::Plain)
                .map(|span| {
                    (
                        span.range.clone(),
                        HighlightStyle {
                            color: Some(crate::theme::syntax_color(span.kind)),
                            ..Default::default()
                        },
                    )
                })
                .collect();
            let styles = mark_styles(line, styles, search);
            let text: SharedString = if line.is_empty() {
                " ".into()
            } else {
                line.to_owned().into()
            };
            let styled = StyledText::new(text.clone()).with_highlights(styles);
            let layout = styled.layout().clone();
            let child = styled.into_any_element();
            let child = if let Some(selection) = selection.as_ref() {
                selection.offset(offset).wrap(text, layout, child)
            } else {
                child
            };
            offset += line.len() + 1;
            div()
                .debug_selector(|| format!("code-line-{ix}"))
                .flex()
                .min_w_full()
                .line_height(px(CODE_LINE_HEIGHT))
                .text_size(px(12.))
                .font_family(crate::fonts::mono())
                .when(fence.numbered, |d| {
                    d.child(
                        div()
                            .w(px(24.))
                            .mr_2()
                            .flex_shrink_0()
                            .text_right()
                            .text_size(px(10.))
                            .text_color(content(0.35))
                            .child((ix + fence.start_line).to_string()),
                    )
                })
                .when(!fence.numbered, |d| d.pl(px(10.)))
                .child(child)
        }))
}

fn task_glyph(task: &crate::markdown_model::TaskMarker) -> &'static str {
    if task.checked { "☑" } else { "☐" }
}
fn runs_text(runs: &[InlineRun]) -> String {
    let mut text = String::new();
    for run in runs {
        if let Some(task) = &run.style.task {
            text.push_str(task_glyph(task));
            text.push(' ');
        }
        text.push_str(&run.text);
    }
    text
}
pub(crate) fn selection_text(row: &MarkdownRow) -> String {
    match &row.part {
        Part::Text { runs, .. } => runs_text(runs),
        Part::Table { cells, .. } => cells
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| runs_text(cell))
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Part::Code { fence, lines } => code_text(fence, lines.clone()),
        _ => row_text(row),
    }
}

#[cfg(test)]
mod file_link_tests {
    use super::*;
    use crate::markdown_model::InlineStyle;
    #[test]
    fn preview_links_keep_their_document_base_and_display_text() {
        let runs = vec![
            InlineRun {
                text: "source".into(),
                style: InlineStyle {
                    link: Some("../main.rs:5".into()),
                    ..Default::default()
                },
            },
            InlineRun {
                text: "src/lib.rs".into(),
                style: InlineStyle {
                    code: true,
                    ..Default::default()
                },
            },
            InlineRun {
                text: "web".into(),
                style: InlineStyle {
                    link: Some("https://example.com".into()),
                    ..Default::default()
                },
            },
        ];
        let mut row = rows(&Block::Paragraph { runs }).remove(0);
        resolve_file_links(&mut row, "/project/docs");
        let Part::Text { runs, .. } = row.part else {
            panic!()
        };
        assert_eq!(runs[0].text, "source");
        assert_eq!(runs[0].style.link.as_deref(), Some("/project/main.rs:5:1"));
        assert_eq!(runs[1].text, "src/lib.rs");
        assert_eq!(
            runs[1].style.link.as_deref(),
            Some("/project/docs/src/lib.rs")
        );
        assert_eq!(runs[2].style.link.as_deref(), Some("https://example.com"));
    }
}

#[cfg(test)]
mod fence_highlight_tests {
    use super::Fence;
    use crate::syntax::{HighlightRequest, Syntax, SyntaxKind, highlight};

    #[test]
    fn prose_fences_do_not_carry_regex_or_string_colors_after_paths() {
        let source = "Don't open ~/Library, or docs/ROADMAP.md.\nThe owner's next step.\n";
        for tag in ["", "text", "plaintext", "txt"] {
            let fence = Fence::new(tag, source);
            assert_eq!(fence.language, "text");
            let result = highlight(HighlightRequest {
                source,
                syntax: &Syntax::for_fence(&fence.language),
            })
            .unwrap();
            assert_eq!(result.lines.len(), 2);
            for line in result.lines {
                assert!(!line.is_empty());
                assert!(line.iter().all(|span| span.kind == SyntaxKind::Plain));
            }
        }
        assert_eq!(Fence::new("javascript", source).language, "javascript");
    }
}

#[cfg(test)]
mod split_tests {
    use super::*;
    use crate::markdown_model::InlineStyle;

    fn run(text: &str) -> InlineRun {
        InlineRun {
            text: text.into(),
            style: InlineStyle::default(),
        }
    }

    #[test]
    fn blanks_before_an_unbroken_word_longer_than_a_part_do_not_make_a_part_of_their_own() {
        let word = "x".repeat(3 * 1024);
        let text = format!("   {word}");
        let parts = split_runs(&[run(&text)]);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(
                part.iter().any(|run| !run.text.trim().is_empty()),
                "a part holds only blanks"
            );
            assert!(part.iter().map(|run| run.text.len()).sum::<usize>() <= PART_BYTES);
        }
        let joined: String = parts
            .iter()
            .flatten()
            .map(|run| run.text.as_str())
            .collect();
        assert_eq!(joined, text);
    }
}

#[cfg(test)]
mod inline_tests {
    use super::*;
    use crate::markdown_model::parse_full;
    use gpui::{TestAppContext, VisualTestContext};

    fn first_row(text: &str) -> MarkdownRow {
        parse_full(text)
            .blocks
            .iter()
            .flat_map(|block| rows(&block.block))
            .next()
            .unwrap()
    }

    struct Probe(MarkdownRow);
    impl gpui::Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            div().size_full().child(body(
                &self.0,
                "probe".into(),
                Tone::Normal,
                None,
                None,
                None,
            ))
        }
    }

    #[gpui::test]
    fn task_items_with_inline_code_draw_their_checkbox(cx: &mut TestAppContext) {
        let row = first_row("- [x] Update `src/main.rs`");
        assert!(selection_text(&row).starts_with("☑ "));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| cx.new(|_| Probe(row)))
                .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("markdown-task").is_some());
    }

    #[test]
    fn only_file_like_code_spans_become_file_chips() {
        for file in [
            "src/main.rs",
            "main.rs",
            "Cargo.toml",
            "README.md",
            ".env",
            ".bashrc",
            "src/main.rs:12",
            "src/main.rs:12:4",
            "docs/notes.unknown",
            "lib.rs#L4",
            "Custodian Mirko Notes.pdf",
            "Application_guidelines_CYD PoC Fellowships.pdf",
            "My Docs/Meeting Notes.md",
            "Code Review.md",
            "Make Notes.pdf",
            "More Info.pdf",
            "Head Office Plan.docx",
            "Report - Final.pdf",
            "Invoice - March 2024.pdf",
        ] {
            assert!(is_file_chip(file), "{file}");
        }
        for code in [
            "cx.notify()",
            "self.rows",
            "0.5",
            "example.com",
            "e.g.",
            "v1.2.3",
            "notes.unknown",
            "git diff main.rs",
            "cat Notes.pdf",
            "python3 script.py",
            "open Report.pdf",
            "tail -f server.log",
            "vim main.rs",
            "touch notes.md",
            "mv old.txt",
            "src/a.rs and src/b.rs",
            "main.rs and lib.rs",
            "a | b.rs",
            "a\tb.rs",
            "one two three four five six seven.pdf",
            "some words.unknown",
            "",
        ] {
            assert!(!is_file_chip(code), "{code}");
        }
    }

    #[gpui::test]
    fn file_links_render_as_rich_file_pills_while_web_links_stay_inline(cx: &mut TestAppContext) {
        let row = first_row(
            "See [Application_guidelines_CYD PoC Fellowships.pdf](file:///Users/mirko/Application_guidelines_CYD%20PoC%20Fellowships.pdf) and [docs](https://example.com) and [notes](file:///Users/mirko/notes/README.md#L10)",
        );
        assert_eq!(
            selection_text(&row),
            "See Application_guidelines_CYD PoC Fellowships.pdf and docs and notes"
        );
        assert!(is_file_link_chip(
            "file:///Users/mirko/Application_guidelines_CYD%20PoC%20Fellowships.pdf"
        ));
        assert!(is_file_link_chip("docs/README.md"));
        for non_file in [
            "https://github.com/owner/repo/issues/1160",
            "http://example.com",
            "mailto:me@example.com",
            "#heading",
            "?query=1",
            "visual:chart-1",
        ] {
            assert!(!is_file_link_chip(non_file), "{non_file}");
        }
        assert_eq!(
            file_link_icon_name(
                "file:///Users/mirko/Application_guidelines_CYD%20PoC%20Fellowships.pdf",
                "Application_guidelines_CYD PoC Fellowships.pdf",
            ),
            "Application_guidelines_CYD PoC Fellowships.pdf"
        );
        assert_eq!(
            crate::file_icons::file_icon_name(&file_link_icon_name(
                "file:///Users/mirko/Application_guidelines_CYD%20PoC%20Fellowships.pdf",
                "guidelines",
            )),
            "pdf"
        );
        assert_eq!(
            crate::file_icons::file_icon_name(&file_link_icon_name(
                "file:///Users/mirko/notes/README.md#L10",
                "notes",
            )),
            "readme"
        );
        assert_eq!(
            crate::file_icons::file_icon_name(&file_link_icon_name(
                "file:///Users/mirko/notes/guide.md#L10",
                "notes",
            )),
            "markdown"
        );
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| cx.new(|_| Probe(row)))
                .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("rich-file-1").is_some());
        assert!(visual.debug_bounds("rich-file-3").is_none());
        assert!(visual.debug_bounds("rich-file-5").is_some());
    }

    #[test]
    fn fence_info_words_name_a_file_only_when_they_look_like_one() {
        assert_eq!(Fence::new("python 3.11", "pass\n").path, None);
        assert_eq!(Fence::new("text v1.2", "x\n").path, None);
        assert_eq!(
            Fence::new("rust src/main.rs", "fn main() {}\n")
                .path
                .as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            Fence::new("sh ./run", "echo\n").path.as_deref(),
            Some("./run")
        );
        assert_eq!(
            Fence::new("toml 'Cargo.toml'", "[package]\n")
                .path
                .as_deref(),
            Some("Cargo.toml")
        );
    }

    #[test]
    fn link_schemes_are_classified_in_any_case() {
        for web in [
            "https://a.dev",
            "HTTPS://A.dev",
            "Http://a",
            "MAILTO:me@a.dev",
        ] {
            assert_eq!(link_kind(web), LinkKind::Web, "{web}");
        }
        for inert in [
            "",
            "#heading",
            "?q=1",
            "ftp://a",
            "FILE:///tmp/a",
            "visual:plot-1",
        ] {
            assert_eq!(link_kind(inert), LinkKind::Inert, "{inert}");
        }
        for file in ["src/main.rs", "/tmp/a.rs:3", "file:///tmp/a.rs"] {
            assert_eq!(link_kind(file), LinkKind::File, "{file}");
        }
    }

    #[test]
    fn file_targets_keep_their_location_or_take_the_given_line() {
        assert_eq!(file_target("a.rs:3:2", "/p", Some(9)), "/p/a.rs:3:2");
        assert_eq!(file_target("a.rs", "/p", Some(9)), "/p/a.rs:9");
        assert_eq!(file_target("a.rs", "/p", None), "/p/a.rs");
        assert_eq!(location_target("/p/a.rs", Some((3, 1))), "/p/a.rs:3:1");
    }

    #[test]
    fn touched_files_resolve_bare_filenames_without_rewriting_explicit_paths() {
        let touched = vec![std::path::PathBuf::from(
            "/Users/me/agents/sales/notes/NOTES.md",
        )];
        let links = FileLinks::Base {
            base: "/repo".into(),
            touched: touched.clone().into(),
        };
        let mut chip_row = parse_full(
            "Updated `NOTES.md:12` and [Notes](NOTES.md) and `/repo/NOTES.md` and `main.rs`.",
        )
        .blocks
        .into_iter()
        .flat_map(|b| rows(&b.block))
        .next()
        .unwrap();
        resolve_file_links_with(&mut chip_row, &links);
        let Part::Text { runs, .. } = &chip_row.part else {
            panic!("expected text row");
        };
        let linked: Vec<(&str, Option<&str>)> = runs
            .iter()
            .filter(|r| r.style.link.is_some())
            .map(|r| (r.text.as_str(), r.style.link.as_deref()))
            .collect();
        assert_eq!(
            linked,
            vec![
                (
                    "NOTES.md:12",
                    Some("/Users/me/agents/sales/notes/NOTES.md:12:1")
                ),
                ("Notes", Some("/Users/me/agents/sales/notes/NOTES.md")),
                ("/repo/NOTES.md", Some("/repo/NOTES.md")),
                ("main.rs", Some("/repo/main.rs")),
            ]
        );

        // Relative mode (Mono chats) activates file chips without baking $HOME.
        let mut mono_row = parse_full("See `NOTES.md:12` and [Other](README.md).")
            .blocks
            .into_iter()
            .flat_map(|b| rows(&b.block))
            .next()
            .unwrap();
        resolve_file_links_with(&mut mono_row, &FileLinks::Relative);
        let Part::Text { runs, .. } = &mono_row.part else {
            panic!("expected text row");
        };
        let mono_links: Vec<(&str, Option<&str>)> = runs
            .iter()
            .filter(|r| r.style.link.is_some())
            .map(|r| (r.text.as_str(), r.style.link.as_deref()))
            .collect();
        assert_eq!(
            mono_links,
            vec![
                ("NOTES.md:12", Some("NOTES.md:12")),
                ("Other", Some("README.md")),
            ]
        );
    }

    #[test]
    fn long_paragraphs_split_between_words_and_continue_their_row() {
        // The code span straddles the first part's byte limit.
        let text = format!(
            "{}`src/main.rs` and {}",
            "word ".repeat(409),
            "more ".repeat(400)
        );
        let rows: Vec<_> = parse_full(&text)
            .blocks
            .iter()
            .flat_map(|block| rows(&block.block))
            .collect();
        assert!(rows.len() > 1);
        assert!(!rows[0].continued && rows[1..].iter().all(|row| row.continued));
        let texts: Vec<_> = rows.iter().map(selection_text).collect();
        for text in &texts[..texts.len() - 1] {
            assert!(text.ends_with(' '), "{text:?}");
        }
        assert!(texts.concat() == text.replace('`', "").trim_end());
        assert!(
            rows.iter()
                .any(|row| matches!(&row.part, Part::Text { runs, .. }
            if runs.iter().any(|run| run.style.code && run.text == "src/main.rs")))
        );
    }

    #[test]
    fn heading_anchor_index_handles_percent_encoding_first_row_and_collisions() {
        let rows = text_rows(
            "# Café Setup\n\n## Notes 1\n\n## Notes\n\n## Notes\n",
            None,
            false,
        );
        let refs = || rows.iter().map(Some);
        assert_eq!(heading_anchor_index(refs(), "caf%C3%A9-setup"), Some(0));
        assert_eq!(heading_anchor_index(refs(), "notes-1"), Some(1));
        assert_eq!(heading_anchor_index(refs(), "notes"), Some(2));
        // Second "## Notes" skips already-used "notes-1" and resolves to "notes-2".
        assert_eq!(heading_anchor_index(refs(), "notes-2"), Some(3));
        assert_eq!(heading_anchor_index(refs(), ""), None);
    }
}

#[cfg(test)]
mod table_wrap_tests {
    use super::*;
    use crate::markdown_model::InlineStyle;
    use gpui::{Context, TestAppContext};

    const PATH: &str = "/Users/me/workspace/project/.worktrees/branch-name/mash1/loyalty_stored_value/docs/prd/card-programs.md";

    fn cell(text: &str, code: bool) -> Vec<InlineRun> {
        vec![InlineRun {
            text: text.into(),
            style: InlineStyle {
                code,
                ..Default::default()
            },
        }]
    }

    struct Fixture;
    impl gpui::Render for Fixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let row = rows(&Block::Table {
                header: vec![cell("Path", false), cell("BRs", false)],
                rows: vec![vec![cell(PATH, true), cell("New: BR-19, BR-20", false)]],
                align: vec![TableAlign::Left, TableAlign::Left],
            })
            .remove(0);
            div()
                .w(px(420.))
                .child(body(&row, "table".into(), Tone::Normal, None, None, None))
        }
    }

    #[gpui::test]
    fn long_inline_code_wraps_inside_its_table_cell(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| cx.new(|_| Fixture))
                .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        visual.refresh().unwrap();
        let cell = visual.debug_bounds("table-cell-1-0").unwrap();
        let next = visual.debug_bounds("table-cell-1-1").unwrap();
        let code = visual.debug_bounds("rich-code-0").unwrap();
        assert!(
            code.right() <= cell.right() && code.right() <= next.left(),
            "code {code:?} overflows cell {cell:?} into {next:?}"
        );
        assert!(
            code.size.height > px(24.),
            "long inline code did not wrap: {code:?}"
        );
    }

    #[test]
    fn link_intercepts_apply_only_while_building_and_restore_the_outer_one() {
        let outer: LinkIntercept = std::rc::Rc::new(|_, _, _| true);
        assert!(link_intercept().is_none());
        with_link_intercept(Some(outer.clone()), || {
            assert!(link_intercept().is_some_and(|set| std::rc::Rc::ptr_eq(&set, &outer)));
            with_link_intercept(None, || assert!(link_intercept().is_none()));
            assert!(link_intercept().is_some_and(|set| std::rc::Rc::ptr_eq(&set, &outer)));
        });
        assert!(link_intercept().is_none());
    }
}
