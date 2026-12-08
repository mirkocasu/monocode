//! The Markdown model of a message: blocks and inline runs parsed from text,
//! repaired while it streams.
use pulldown_cmark::{
    Alignment, CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd,
};
use std::{ops::Range, sync::Arc};

mod preprocess;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strikethrough: bool,
    pub link: Option<String>,
    pub task: Option<TaskMarker>,
    pub math: bool,
    pub search: Option<bool>,
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TaskMarker {
    pub checked: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineRun {
    pub text: String,
    pub style: InlineStyle,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TableAlign {
    Left,
    Center,
    Right,
}
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::enum_variant_names)] // Markdown terms: code block and block quote.
pub(crate) enum Block {
    Paragraph {
        runs: Vec<InlineRun>,
    },
    Heading {
        level: u8,
        runs: Vec<InlineRun>,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    List {
        ordered_start: Option<u64>,
        items: Vec<Vec<Block>>,
    },
    BlockQuote {
        children: Vec<Block>,
    },
    Table {
        header: Vec<Vec<InlineRun>>,
        rows: Vec<Vec<Vec<InlineRun>>>,
        align: Vec<TableAlign>,
    },
    Rule,
    Math {
        tex: String,
    },
    /// `![caption](visual:id)` on its own line: a published visual placed
    /// in the prose.
    Visual {
        id: String,
        caption: String,
    },
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TopBlock {
    range: Range<usize>,
    pub block: Block,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BlockTree {
    pub blocks: Vec<Arc<TopBlock>>,
}
#[derive(Default)]
pub(crate) struct MarkdownParser {
    source: String,
    tree: BlockTree,
    /// The source holds a reference definition, which can change links
    /// anywhere in it, so every change reparses it whole.
    definitions: bool,
    display: Option<Display>,
    display_dirty: bool,
    summary: std::sync::OnceLock<String>,
    #[cfg(test)]
    parsed_bytes: usize,
    #[cfg(test)]
    mended_bytes: usize,
}
impl MarkdownParser {
    pub fn set_text(&mut self, text: &str) {
        if self.source == text {
            return;
        }
        let append = text.starts_with(&self.source);
        self.display_dirty = true;
        self.summary = Default::default();
        if !append {
            self.display = None;
            self.source.clear();
            self.tree = BlockTree::default();
            self.definitions = false;
        }
        self.source.push_str(&text[self.source.len()..]);
        let boundary = if self.definitions {
            0
        } else {
            reparse_boundary(&self.tree, &self.source)
        };
        self.reparse(boundary);
    }
    fn reparse(&mut self, boundary: usize) {
        #[cfg(test)]
        {
            self.parsed_bytes += self.source.len() - boundary;
        }
        let (blocks, definitions) = parse_at(&self.source[boundary..], boundary, false);
        if definitions && !self.definitions && boundary > 0 {
            self.definitions = true;
            return self.reparse(0);
        }
        self.definitions |= definitions;
        self.tree.blocks.retain(|block| block.range.end <= boundary);
        self.tree.blocks.extend(blocks.blocks);
    }
    pub fn tree(&self) -> &BlockTree {
        &self.tree
    }
    /// What `summarize` makes of the tree, kept until the text changes.
    pub fn summary(&self, summarize: impl FnOnce(&BlockTree) -> String) -> &str {
        self.summary.get_or_init(|| summarize(&self.tree))
    }
    /// The tree of `mend_stream(source)`: unfinished Markdown closed for
    /// display while it streams. Only the source since the last settled line
    /// is repaired again, and only the blocks that repair touches are parsed.
    pub fn display_tree(&mut self) -> BlockTree {
        let display = self.display.get_or_insert_with(Display::default);
        if !std::mem::take(&mut self.display_dirty) {
            return display.tree.clone();
        }
        #[cfg(test)]
        {
            self.mended_bytes += self.source.len() - display.mend.source;
        }
        let settled = display.mend.text.len();
        let tail = display.mend.advance(&self.source);
        let clean = display.mend.clean && tail == self.source[display.mend.source..];
        // The settled text only grows, so the old and new repairs share at
        // least its old length.
        let mut common = settled;
        let rest = display.mend.text[settled..].bytes().chain(tail.bytes());
        common += rest
            .zip(display.tail.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let unchanged = common == display.mend.text.len() + tail.len()
            && common == settled + display.tail.len()
            && !display.tree.blocks.is_empty();
        display.tail = tail;
        if clean {
            display.tree = self.tree.clone();
            display.definitions |= self.definitions;
        } else if !unchanged {
            let (settled, tail) = (display.mend.text.as_str(), display.tail.as_str());
            let boundary = if display.definitions {
                0
            } else {
                display_boundary(&display.tree, settled, tail, common)
            };
            let from = |at: usize| {
                let mut text = settled.get(at..).unwrap_or_default().to_owned();
                text.push_str(&tail[at.saturating_sub(settled.len())..]);
                text
            };
            let text = from(boundary);
            #[cfg(test)]
            {
                self.parsed_bytes += text.len();
            }
            let (mut blocks, definitions) = parse_at(&text, boundary, false);
            if definitions && !display.definitions {
                display.definitions = true;
                if boundary > 0 {
                    blocks = parse_at(&from(0), 0, false).0;
                    display.tree.blocks.clear();
                }
            }
            // Blocks no repair touched share canonical storage, so rows built
            // for them survive the end of the stream.
            for block in &mut blocks.blocks {
                let at = self
                    .tree
                    .blocks
                    .partition_point(|canonical| canonical.range.start < block.range.start);
                if let Some(canonical) = self.tree.blocks.get(at)
                    && canonical == block
                {
                    *block = canonical.clone();
                }
            }
            display
                .tree
                .blocks
                .retain(|block| block.range.end <= boundary);
            display.tree.blocks.extend(blocks.blocks);
        }
        display.tree.clone()
    }
    pub fn finish_display(&mut self) {
        self.display = None;
        self.display_dirty = true;
    }
}

/// Where an append to `text`, whose old tree is `tree`, must reparse from:
/// it can turn the last paragraph into a table or a heading, or merge it into
/// a loose list, so the last two blocks stay open.
fn reparse_boundary(tree: &BlockTree, text: &str) -> usize {
    let n = tree.blocks.len();
    if n <= 2 {
        return 0;
    }
    let mut boundary = tree.blocks[n - 2].range.start;
    let previous = tree.blocks[n - 3].range.start;
    let between = &text[previous..boundary];
    if matches!(
        tree.blocks[n - 3].block,
        Block::List { .. } | Block::BlockQuote { .. }
    ) && between[between.trim_end().len()..].matches('\n').count() < 2
    {
        boundary = previous;
    }
    text[..boundary].rfind('\n').map_or(0, |at| at + 1)
}
/// Where a repair, `settled` then `tail`, that changed after byte `common`
/// must reparse from. Synthetic closers can change anywhere after that point,
/// not only at the end, so three blocks before it are parsed again.
fn display_boundary(tree: &BlockTree, settled: &str, tail: &str, common: usize) -> usize {
    let prefix = tree
        .blocks
        .partition_point(|block| block.range.end <= common);
    if prefix < 3 {
        return 0;
    }
    let at = tree.blocks[prefix - 3].range.start;
    let line = match at.checked_sub(settled.len()) {
        Some(at) => tail[..at].rfind('\n').map(|at| settled.len() + at),
        None => None,
    };
    line.or_else(|| settled[..at.min(settled.len())].rfind('\n'))
        .map_or(0, |at| at + 1)
}

/// The streaming display of one message: its repair so far and its tree.
#[derive(Default)]
struct Display {
    mend: Mend,
    /// The repair of the source after `mend.source`, as last parsed.
    tail: String,
    tree: BlockTree,
    definitions: bool,
}

/// Repairs prose blocks of a streaming answer (closing unfinished emphasis,
/// links and the like) while leaving literal fences untouched. Repairs affect
/// only the display tree, never stored text. This is the repair up to a settled
/// line, which no later byte changes.
struct Mend {
    source: usize,
    text: String,
    /// Whether `text` is the source unchanged.
    clean: bool,
    fence: Option<(u8, usize)>,
}
impl Default for Mend {
    fn default() -> Self {
        Self {
            source: 0,
            text: String::new(),
            clean: true,
            fence: None,
        }
    }
}
impl Mend {
    /// Settle every complete line of `source` after the settled part that
    /// ends a prose block or belongs to a fence, and return the repair of
    /// the rest.
    fn advance(&mut self, source: &str) -> String {
        let mut out = String::new();
        let mut prose = String::new();
        let mut fence = self.fence;
        let mut at = self.source;
        for line in source[self.source..].split_inclusive('\n') {
            let trimmed = line.trim_start_matches(' ');
            let indent = line.len() - trimmed.len();
            let marker = trimmed.as_bytes().first().copied().unwrap_or(0);
            let width = trimmed.bytes().take_while(|b| *b == marker).count();
            let is_fence = indent <= 3 && matches!(marker, b'`' | b'~') && width >= 3;
            if let Some((opened, count)) = fence {
                out.push_str(line);
                if is_fence
                    && marker == opened
                    && width >= count
                    && trimmed[width..].trim().is_empty()
                {
                    fence = None;
                }
            } else if is_fence {
                out.push_str(&mend_prose(&prose));
                prose.clear();
                out.push_str(line);
                fence = Some((marker, width));
            } else {
                prose.push_str(line);
                if line.trim().is_empty() {
                    out.push_str(&mend_prose(&prose));
                    prose.clear();
                }
            }
            at += line.len();
            if prose.is_empty() && line.ends_with('\n') {
                self.clean &= out == source[self.source..at];
                self.text.push_str(&out);
                out.clear();
                self.source = at;
                self.fence = fence;
            }
        }
        out.push_str(&mend_prose(&prose));
        out
    }
}

#[cfg(test)]
fn mend_stream(source: &str) -> String {
    let mut mend = Mend::default();
    let tail = mend.advance(source);
    mend.text + &tail
}
#[cfg(test)]
thread_local! {
    static PROSE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn mend_prose(source: &str) -> String {
    let mut text = source.to_owned();
    let mut stack: Vec<String> = Vec::new();
    let mut brackets = Vec::new();
    let mut code = None;
    let mut at = 0;
    // Only an unfinished tag at the very end of the text is hidden: no
    // space and no `>` follows it.
    let end = text.trim_end().len();
    let last_break = text[..end].rfind(|c: char| c == '>' || c.is_whitespace());
    // Whether the current line is blank up to `scanned`.
    let (mut scanned, mut line_blank) = (0, true);
    while at < text.len() {
        let byte = text.as_bytes()[at];
        if byte == b'\\' {
            at += 1;
            if at < text.len() {
                at += text[at..].chars().next().unwrap().len_utf8();
            }
            continue;
        }
        if byte == b'`' {
            let n = text[at..].bytes().take_while(|b| *b == b'`').count();
            match code {
                Some(width) if width == n => code = None,
                None => code = Some(n),
                _ => {}
            }
            at += n;
            continue;
        }
        if code.is_some() {
            at += text[at..].chars().next().unwrap().len_utf8();
            continue;
        }
        if byte == b'<'
            && at < end
            && last_break.is_none_or(|last| last < at)
            && text[at + 1..]
                .trim_start_matches('/')
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
        {
            text.truncate(at);
            break;
        }
        if byte == b'[' {
            brackets.push(at);
        }
        if byte == b']'
            && let Some(open) = brackets.pop()
            && text.as_bytes().get(at + 1) == Some(&b'(')
        {
            let mut depth = 1;
            let mut end = at + 2;
            while end < text.len() {
                match text.as_bytes()[end] {
                    b'\\' => {
                        end = (end + 2).min(text.len());
                        continue;
                    }
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                end += 1;
            }
            if depth != 0 {
                if open > 0 && text.as_bytes()[open - 1] == b'!' {
                    text.truncate(open - 1);
                } else {
                    text.truncate(at + 2);
                    text.push_str("streamdown:incomplete-link)");
                }
                break;
            }
            at = end + 1;
            continue;
        }
        if matches!(byte, b'*' | b'_' | b'~') {
            let n = text[at..].bytes().take_while(|b| *b == byte).count();
            let previous = text[..at].chars().next_back();
            let next = text[at + n..].chars().next();
            #[cfg(test)]
            PROSE_SCANS.with(|scans| scans.set(scans.get() + at - scanned));
            for c in text[scanned..at].chars() {
                if c == '\n' {
                    line_blank = true;
                } else if !c.is_whitespace() {
                    line_blank = false;
                }
            }
            scanned = at;
            let line_start = line_blank;
            let rule = n >= 3
                && line_start
                && text[at..]
                    .split('\n')
                    .next()
                    .unwrap_or("")
                    .chars()
                    .all(|c| c == byte as char || c.is_whitespace());
            let list = line_start && n == 1 && byte == b'*' && next.is_none_or(char::is_whitespace);
            let intraword = byte == b'_'
                && previous.is_some_and(char::is_alphanumeric)
                && next.is_some_and(char::is_alphanumeric);
            if !rule && !list && !intraword && (byte != b'~' || n == 2) && n <= 3 {
                let delimiter = text[at..at + n].to_owned();
                if previous.is_some_and(|c| !c.is_whitespace()) && stack.last() == Some(&delimiter)
                {
                    stack.pop();
                } else if next.is_some_and(|c| !c.is_whitespace()) {
                    stack.push(delimiter);
                }
            }
            at += n;
        } else {
            at += text[at..].chars().next().unwrap().len_utf8();
        }
    }
    if code.is_none()
        && let Some(open) = brackets.last().copied()
    {
        if open > 0 && text.as_bytes()[open - 1] == b'!' {
            text.truncate(open - 1);
        } else if !text[open + 1..].trim().is_empty() {
            text.push_str("](streamdown:incomplete-link)");
        }
    }
    let whitespace = text.len() - text.trim_end().len();
    let tail = text.split_off(text.len() - whitespace);
    if let Some(width) = code {
        text.push_str(&"`".repeat(width));
    }
    for delimiter in stack.into_iter().rev() {
        text.push_str(&delimiter);
    }
    text.push_str(&tail);
    let last = text.trim_end().rsplit('\n').next().unwrap_or("");
    if matches!(last.trim(), "-" | "--" | "=" | "==") && text.trim_end().contains('\n') {
        let at = text.trim_end().len();
        text.insert(at, '\u{200b}');
    }
    text
}
/// The events of one top-level block, with the source they were parsed from.
struct Inline<'a> {
    events: Vec<Option<(Event<'a>, Range<usize>)>>,
    at: usize,
    source: &'a str,
    /// Where the last leaf or closed span ended. Container events span their
    /// whole element, so a closing delimiter starts here.
    leaf_end: usize,
    /// The `leaf_end` before the event last taken.
    before: usize,
    /// Enclosing spans a bare link closed, and the source left after it.
    close: usize,
    spill: Option<Range<usize>>,
}
impl<'a> Inline<'a> {
    fn new(events: Vec<(Event<'a>, Range<usize>)>, source: &'a str, start: usize) -> Self {
        Self {
            events: events.into_iter().map(Some).collect(),
            at: 0,
            source,
            leaf_end: start,
            before: start,
            close: 0,
            spill: None,
        }
    }
    fn peek(&self) -> Option<&(Event<'a>, Range<usize>)> {
        self.events.get(self.at)?.as_ref()
    }
    fn next(&mut self) -> Option<(Event<'a>, Range<usize>)> {
        let (event, range) = self.events.get_mut(self.at)?.take()?;
        self.at += 1;
        if !matches!(event, Event::Start(_)) {
            self.before = self.leaf_end;
            self.leaf_end = range.end;
        }
        Some((event, range))
    }
}
pub(crate) fn parse_full(text: &str) -> BlockTree {
    parse_at(text, 0, false).0
}

/// Notes preserve prose line breaks.
pub(crate) fn parse_full_hard_breaks(text: &str) -> BlockTree {
    parse_at(text, 0, true).0
}

/// The blocks of `text`, placed at `base`, and whether it defines a link
/// reference.
fn parse_at(text: &str, base: usize, hard_breaks: bool) -> (BlockTree, bool) {
    let (prepared, source_map) = preprocess::preprocess_markdown(text);
    let source = prepared.as_ref();
    let parser = Parser::new_ext(
        source,
        Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_MATH,
    );
    let mut tree = BlockTree::default();
    let mut pending = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut events = parser.into_offset_iter();
    for (event, range) in events.by_ref() {
        if pending.is_empty() {
            start = range.start;
        }
        match &event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        let event = if (hard_breaks && matches!(event, Event::SoftBreak))
            || matches!(&event, Event::InlineHtml(html) if is_html_br(html))
        {
            Event::HardBreak
        } else {
            event
        };
        pending.push((event, range.clone()));
        if depth == 0 {
            let mut inline = Inline::new(std::mem::take(&mut pending), source, start);
            let orig_start = base + source_map.to_orig_start(start);
            let orig_end = base + source_map.to_orig_end(range.end);
            tree.blocks
                .extend(blocks(&mut inline, None, 0).into_iter().map(|block| {
                    Arc::new(TopBlock {
                        range: orig_start..orig_end,
                        block,
                    })
                }));
        }
    }
    let definitions = events.reference_definitions().iter().next().is_some();
    (tree, definitions)
}

fn is_html_br(html: &str) -> bool {
    let trimmed = html.trim();
    let Some(inner) = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .map(str::trim)
    else {
        return false;
    };
    let inner = inner.strip_suffix('/').map(str::trim).unwrap_or(inner);
    inner.eq_ignore_ascii_case("br")
}
fn blocks(cx: &mut Inline<'_>, until: Option<TagEnd>, depth: usize) -> Vec<Block> {
    let mut out = Vec::new();
    let style = InlineStyle::default();
    while let Some((event, range)) = cx.next() {
        match event {
            Event::End(end) if until == Some(end) => break,
            Event::Start(
                tag @ (Tag::Strong
                | Tag::Emphasis
                | Tag::Strikethrough
                | Tag::Link { .. }
                | Tag::Image { .. }),
            ) => {
                let mut runs = Vec::new();
                inline_span(cx, tag, style.clone(), true, &mut runs);
                settle(cx, &style, &mut runs);
                extend_paragraph(&mut out, runs);
            }
            Event::Start(tag) if depth < 32 => match tag {
                Tag::Paragraph => {
                    if let Some(placed) = placed_visual(cx) {
                        out.extend(placed);
                        continue;
                    }
                    if let Some((Event::DisplayMath(_), _)) = cx.peek()
                        && matches!(
                            cx.events.get(cx.at + 1),
                            Some(Some((Event::End(TagEnd::Paragraph), _)))
                        )
                    {
                        let Some((Event::DisplayMath(tex), _)) = cx.next() else {
                            unreachable!()
                        };
                        cx.next();
                        out.push(Block::Math {
                            tex: format_math(&tex),
                        });
                        continue;
                    }
                    out.push(Block::Paragraph {
                        runs: inlines(cx, TagEnd::Paragraph),
                    })
                }
                Tag::Heading { level, .. } => {
                    let number = match level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        HeadingLevel::H4 => 4,
                        HeadingLevel::H5 => 5,
                        HeadingLevel::H6 => 6,
                    };
                    out.push(Block::Heading {
                        level: number,
                        runs: inlines(cx, TagEnd::Heading(level)),
                    });
                }
                Tag::CodeBlock(kind) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(info) if !info.is_empty() => Some(info.into_string()),
                        _ => None,
                    };
                    let mut code = String::new();
                    while let Some((event, _)) = cx.next() {
                        match event {
                            Event::End(TagEnd::CodeBlock) => break,
                            Event::Text(text) => code.push_str(&text),
                            _ => {}
                        }
                    }
                    out.push(Block::CodeBlock { language, code });
                }
                Tag::BlockQuote(kind) => out.push(Block::BlockQuote {
                    children: blocks(cx, Some(TagEnd::BlockQuote(kind)), depth + 1),
                }),
                Tag::List(start) => {
                    let mut items = Vec::new();
                    while let Some((event, _)) = cx.next() {
                        match event {
                            Event::End(TagEnd::List(_)) => break,
                            Event::Start(Tag::Item) => {
                                items.push(blocks(cx, Some(TagEnd::Item), depth + 1))
                            }
                            _ => {}
                        }
                    }
                    out.push(Block::List {
                        ordered_start: start,
                        items,
                    });
                }
                Tag::Table(alignment) => {
                    let align = alignment
                        .into_iter()
                        .map(|a| match a {
                            Alignment::Center => TableAlign::Center,
                            Alignment::Right => TableAlign::Right,
                            _ => TableAlign::Left,
                        })
                        .collect();
                    let mut rows = Vec::new();
                    let mut row = Vec::new();
                    let mut header = Vec::new();
                    let mut head = false;
                    while let Some((event, _)) = cx.next() {
                        match event {
                            Event::End(TagEnd::Table) => break,
                            Event::Start(Tag::TableHead) => head = true,
                            Event::Start(Tag::TableCell) => {
                                row.push(inlines(cx, TagEnd::TableCell))
                            }
                            Event::End(TagEnd::TableHead) => {
                                header = std::mem::take(&mut row);
                                head = false;
                            }
                            Event::End(TagEnd::TableRow) if !head => {
                                rows.push(std::mem::take(&mut row))
                            }
                            _ => {}
                        }
                    }
                    out.push(Block::Table {
                        header,
                        rows,
                        align,
                    });
                }
                _ => {}
            },
            Event::Rule => out.push(Block::Rule),
            Event::DisplayMath(tex) => out.push(Block::Math {
                tex: format_math(&tex),
            }),
            // Tight list items have no paragraph event around their inline runs.
            event @ (Event::Text(_)
            | Event::Code(_)
            | Event::TaskListMarker(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::InlineMath(_)) => {
                let mut runs = vec![];
                append_event(cx, event, range, &style, true, &mut runs);
                settle(cx, &style, &mut runs);
                while let Some((next, _)) = cx.peek() {
                    // A closing delimiter whose span a bare link opened stays text.
                    let orphan = matches!(
                        next,
                        Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough)
                    );
                    if !orphan
                        && matches!(
                            next,
                            Event::Start(
                                Tag::List(_)
                                    | Tag::BlockQuote(_)
                                    | Tag::CodeBlock(_)
                                    | Tag::Paragraph
                            ) | Event::End(_)
                        )
                    {
                        break;
                    }
                    let (next, range) = cx.next().unwrap();
                    match next {
                        Event::Start(tag) => inline_span(cx, tag, style.clone(), true, &mut runs),
                        event => append_event(cx, event, range, &style, true, &mut runs),
                    }
                    settle(cx, &style, &mut runs);
                }
                extend_paragraph(&mut out, runs);
            }
            _ => {}
        }
    }
    out
}
fn extend_paragraph(out: &mut Vec<Block>, runs: Vec<InlineRun>) {
    if let Some(Block::Paragraph { runs: previous }) = out.last_mut() {
        previous.extend(runs);
    } else {
        out.push(Block::Paragraph { runs });
    }
}
/// A paragraph that starts with a `visual:` image places that visual, and
/// what follows the image on its line stays a paragraph. Consumes the
/// paragraph when it matches; leaves the events untouched otherwise.
fn placed_visual(cx: &mut Inline<'_>) -> Option<Vec<Block>> {
    let id = match cx.peek()? {
        (Event::Start(Tag::Image { dest_url, .. }), _) => dest_url
            .strip_prefix("visual:")
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 96
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            })?
            .to_owned(),
        _ => return None,
    };
    cx.next();
    let mut caption = String::new();
    while let Some((event, _)) = cx.next() {
        match event {
            Event::End(TagEnd::Image) => break,
            Event::Text(text) | Event::Code(text) => caption.push_str(&text),
            _ => {}
        }
    }
    let mut placed = vec![Block::Visual { id, caption }];
    let mut rest = inlines(cx, TagEnd::Paragraph);
    if let Some(first) = rest.first_mut() {
        first.text = first.text.trim_start().to_owned();
    }
    if rest.iter().any(|run| !run.text.trim().is_empty()) {
        placed.push(Block::Paragraph { runs: rest });
    }
    Some(placed)
}

/// The ids of the visuals `tree` places in its prose: the one grammar that
/// decides both which visual rows an answer hides and which it draws.
pub(crate) fn placed_visuals(tree: &BlockTree) -> Vec<&str> {
    fn collect<'a>(blocks: impl Iterator<Item = &'a Block>, out: &mut Vec<&'a str>) {
        for block in blocks {
            match block {
                Block::Visual { id, .. } => out.push(id),
                Block::List { items, .. } => {
                    for item in items {
                        collect(item.iter(), out);
                    }
                }
                Block::BlockQuote { children } => collect(children.iter(), out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    collect(tree.blocks.iter().map(|top| &top.block), &mut out);
    out
}
fn inlines(cx: &mut Inline<'_>, end: TagEnd) -> Vec<InlineRun> {
    let style = InlineStyle::default();
    let mut out = Vec::new();
    while let Some((event, range)) = cx.next() {
        match event {
            Event::End(tag) if tag == end => break,
            Event::Start(tag) => inline_span(cx, tag, style.clone(), true, &mut out),
            event => append_event(cx, event, range, &style, true, &mut out),
        }
        settle(cx, &style, &mut out);
    }
    out
}
fn inline_span(
    cx: &mut Inline<'_>,
    tag: Tag<'_>,
    mut style: InlineStyle,
    autolink: bool,
    out: &mut Vec<InlineRun>,
) {
    let end = tag.to_end();
    // Link text and image alt text never autolink.
    let autolink = autolink && !matches!(tag, Tag::Link { .. } | Tag::Image { .. });
    match tag {
        Tag::Strong => style.bold = true,
        Tag::Emphasis => style.italic = true,
        Tag::Strikethrough => style.strikethrough = true,
        Tag::Link {
            link_type: LinkType::Email,
            dest_url,
            ..
        } => style.link = Some(format!("mailto:{dest_url}")),
        Tag::Link { dest_url, .. } if dest_url.as_ref() != "streamdown:incomplete-link" => {
            style.link = Some(dest_url.into_string());
        }
        _ => {}
    }
    while let Some((event, range)) = cx.next() {
        match event {
            Event::End(tag) if tag == end => break,
            Event::Start(tag) => inline_span(cx, tag, style.clone(), autolink, out),
            event => append_event(cx, event, range, &style, autolink, out),
        }
        if !settle(cx, &style, out) {
            return;
        }
    }
}
/// After an inline event: whether this span goes on. A bare link that ran
/// past its closing delimiter ends it, and the source after such a link
/// belongs to the span that remains open.
fn settle(cx: &mut Inline<'_>, style: &InlineStyle, out: &mut Vec<InlineRun>) -> bool {
    loop {
        if cx.close > 0 {
            cx.close -= 1;
            return false;
        }
        let Some(rest) = cx.spill.take() else {
            return true;
        };
        append_source(cx, rest, style, out);
    }
}
fn append_event(
    cx: &mut Inline<'_>,
    event: Event<'_>,
    range: Range<usize>,
    style: &InlineStyle,
    autolink: bool,
    out: &mut Vec<InlineRun>,
) {
    let mut style = style.clone();
    let text = match event {
        Event::Text(text) => {
            // Entities and escapes are decoded; bare links are found in
            // text that reads as the source does.
            if autolink && style.link.is_none() && text.as_ref() == &cx.source[range.clone()] {
                return append_source(cx, range, &style, out);
            }
            text.into_string()
        }
        Event::Code(text) => {
            style.code = true;
            text.into_string()
        }
        Event::SoftBreak => " ".into(),
        Event::HardBreak => "\n".into(),
        Event::TaskListMarker(checked) => {
            style.task = Some(TaskMarker { checked });
            "\u{200b}".into()
        }
        Event::InlineMath(text) | Event::DisplayMath(text) => {
            style.math = true;
            format_math(&text)
        }
        // A span whose opening delimiter a bare link swallowed: its closing
        // delimiter stays text, as GFM renders it.
        Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough) => {
            cx.source[cx.before..range.end].to_owned()
        }
        _ => return,
    };
    push_run(out, text, style);
}
fn push_run(out: &mut Vec<InlineRun>, text: String, style: InlineStyle) {
    if text.is_empty() {
        return;
    }
    if !style.code
        && !style.math
        && style.task.is_none()
        && let Some(last) = out.last_mut()
        && last.style == style
    {
        last.text.push_str(&text);
        return;
    }
    out.push(InlineRun { text, style });
}
fn push_text(out: &mut Vec<InlineRun>, text: &str, style: &InlineStyle) {
    if !text.is_empty() {
        push_run(out, text.to_owned(), style.clone());
    }
}
/// What the next event is to a bare link running past the current text.
enum Covered {
    Opener,
    Closer,
    Text { verbatim: bool },
    SpanEnd,
    Leaf,
}
fn covered(event: &Event<'_>, range: &Range<usize>, source: &str) -> Covered {
    match event {
        Event::Start(Tag::Strong | Tag::Emphasis | Tag::Strikethrough) => Covered::Opener,
        Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough) => Covered::Closer,
        Event::Text(text) => Covered::Text {
            verbatim: text.as_ref() == &source[range.clone()],
        },
        Event::End(_) => Covered::SpanEnd,
        _ => Covered::Leaf,
    }
}
/// Where a bare link that runs past the current event (ending at `pos_end`)
/// has to stop: before the first event it cannot take, or at `end`.
fn link_end(cx: &Inline<'_>, mut end: usize, mut pos_end: usize) -> usize {
    for slot in &cx.events[cx.at..] {
        let Some((event, r)) = slot else { break };
        match covered(event, r, cx.source) {
            Covered::Opener => {
                if r.start >= end {
                    break;
                }
            }
            Covered::Closer => {
                if pos_end >= end {
                    break;
                }
                if r.end > end {
                    end = pos_end;
                    break;
                }
                pos_end = r.end;
            }
            Covered::Text { verbatim } => {
                if r.start >= end {
                    break;
                }
                // An entity is not cut in half.
                if r.end > end && !verbatim {
                    end = r.start;
                    break;
                }
                pos_end = r.end;
                if r.end >= end {
                    break;
                }
            }
            Covered::SpanEnd => {
                end = end.min(pos_end);
                break;
            }
            Covered::Leaf => {
                end = end.min(r.start);
                break;
            }
        }
    }
    end
}
/// Appends verbatim source, linking bare URLs and emails like GFM's
/// extended autolinks. The parser splits emphasis delimiters, entities and
/// escapes out of the text around them, so a link found here follows the
/// source past this event and takes the events it covers.
fn append_source(
    cx: &mut Inline<'_>,
    mut range: Range<usize>,
    style: &InlineStyle,
    out: &mut Vec<InlineRun>,
) {
    let source = cx.source;
    loop {
        let Some(link) = bare_link(source, range.clone()) else {
            push_text(out, &source[range], style);
            return;
        };
        let start = link.range.start;
        push_text(out, &source[range.start..start], style);
        let mut end = link.range.end;
        if end > range.end {
            end = link_end(cx, end, range.end);
            // Stopping short can leave sentence punctuation at the end.
            if end < link.range.end {
                end = trim_link_end(source, start, end);
            }
        }
        if end <= start + link.prefix() {
            // Nothing valid remains: the first character stays prose.
            push_text(out, &source[start..start + 1], style);
            range = start + 1..range.end;
            continue;
        }
        // Take the events the link covers.
        let mut rest = None;
        let (mut close, mut depth) = (0, 0usize);
        while let Some((event, r)) = cx.peek() {
            let r = r.clone();
            match covered(event, &r, source) {
                Covered::Opener if r.start < end => {
                    depth += 1;
                    cx.next();
                }
                Covered::Closer if cx.leaf_end < end && r.end <= end => {
                    if depth > 0 {
                        depth -= 1;
                    } else {
                        close += 1;
                    }
                    cx.next();
                }
                Covered::Text { .. } if r.start < end => {
                    cx.next();
                    if r.end > end {
                        rest = Some(end..r.end);
                        break;
                    }
                }
                _ => break,
            }
        }
        let mut linked = style.clone();
        linked.link = Some(link.target(&source[start..end]));
        push_text(out, &source[start..end], &linked);
        if rest.is_none() && end < range.end {
            rest = Some(end..range.end);
        }
        if close > 0 {
            cx.close = close;
            cx.spill = rest;
            return;
        }
        match rest {
            Some(rest) => range = rest,
            None => return,
        }
    }
}
#[derive(Clone, Copy)]
enum LinkKind {
    Http { scheme: usize },
    Www,
    Email,
}
struct BareLink {
    range: Range<usize>,
    kind: LinkKind,
}
impl BareLink {
    fn prefix(&self) -> usize {
        match self.kind {
            LinkKind::Http { scheme } => scheme,
            LinkKind::Www => 4,
            LinkKind::Email => 0,
        }
    }
    fn target(&self, text: &str) -> String {
        match self.kind {
            LinkKind::Http { scheme } => {
                format!("{}{}", text[..scheme].to_ascii_lowercase(), &text[scheme..])
            }
            LinkKind::Www => format!("http://{text}"),
            LinkKind::Email => format!("mailto:{text}"),
        }
    }
}
/// The first bare link starting inside `range`. It may end past the range,
/// where the parser moved the rest of it into other events.
fn bare_link(source: &str, range: Range<usize>) -> Option<BareLink> {
    let bytes = source.as_bytes();
    let mut at = range.start;
    while at < range.end {
        at += bytes[at..range.end]
            .iter()
            .position(|b| matches!(b, b'h' | b'H' | b'w' | b'W' | b'@'))?;
        let link = if bytes[at] == b'@' {
            email_at(source, range.start, at)
        } else {
            url_at(source, range.start, at)
        };
        if link.is_some() {
            return link;
        }
        at += 1;
    }
    None
}
fn is_local(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-._+".contains(c)
}
fn is_label(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-_.".contains(c)
}
/// An email around the `@` at `at`, with its local part no earlier than `from`.
fn email_at(source: &str, from: usize, at: usize) -> Option<BareLink> {
    let start = source[from..at]
        .char_indices()
        .rev()
        .find(|(_, c)| !is_local(*c))
        .map_or(from, |(ix, c)| from + ix + c.len_utf8());
    if start == at || source[..start].ends_with('/') {
        return None;
    }
    // GFM: the domain has a dot, ends in a letter and stops before `..`.
    let rest = &source[at + 1..];
    let mut domain = &rest[..rest.find(|c| !is_label(c)).unwrap_or(rest.len())];
    if let Some(ix) = domain.find("..") {
        domain = &domain[..ix];
    }
    let domain = domain.trim_end_matches('.');
    if !domain.contains('.') || !domain.ends_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(BareLink {
        range: start..at + 1 + domain.len(),
        kind: LinkKind::Email,
    })
}
/// A URL or www address starting at `at`.
fn url_at(source: &str, from: usize, at: usize) -> Option<BareLink> {
    let rest = &source[at..];
    let has = |prefix: &str| {
        rest.get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    };
    let kind = if has("https://") {
        LinkKind::Http { scheme: 8 }
    } else if has("http://") {
        LinkKind::Http { scheme: 7 }
    } else if has("www.") {
        LinkKind::Www
    } else {
        return None;
    };
    let before = source[..at].chars().next_back();
    let bounded = match kind {
        LinkKind::Http { .. } => !before.is_some_and(|c| c.is_ascii_alphabetic()),
        // GFM: a www address follows a line start, whitespace or `*_~([]`,
        // so a path like `src/www.config.js` stays text.
        _ => before.is_none_or(|c| c.is_whitespace() || "*_~([]".contains(c)),
    };
    if !bounded {
        return None;
    }
    // `www.me@a.com` is an email.
    let local_end = at + rest.find(|c| !is_local(c)).unwrap_or(rest.len());
    if source[local_end..].starts_with('@')
        && let Some(email) = email_at(source, from, local_end)
        && email.range.start <= at
    {
        return Some(email);
    }
    let prefix = BareLink {
        range: at..at,
        kind,
    }
    .prefix();
    let after = &source[at + prefix..];
    let domain_len = after.find(|c| !is_label(c)).unwrap_or(after.len());
    if domain_len == 0 {
        return None;
    }
    // The path runs to whitespace or `<`. CJK punctuation ends it too, since
    // prose in those scripts has no space before it.
    let stop =
        |c: char| c.is_whitespace() || c == '<' || "，。！？；：、（）「」《》【】".contains(c);
    let path = &after[domain_len..];
    let mut end = at + prefix + domain_len + path.find(stop).unwrap_or(path.len());
    // Broken link syntax: `[https://a.com](https://b` is two links, not one.
    if let Some(ix) = source[at..end].find("](") {
        end = at + ix;
    }
    end = trim_link_end(source, at, end);
    if end <= at + prefix {
        return None;
    }
    // GFM: no underscore in the last two labels of the domain. A trimmed
    // delimiter, as in `_www.a.com_`, is not part of it.
    let domain = &source[at + prefix..(at + prefix + domain_len).min(end)];
    if domain.rsplit('.').take(2).any(|label| label.contains('_')) {
        return None;
    }
    Some(BareLink {
        range: at..end,
        kind,
    })
}
/// Drops the sentence punctuation a URL runs into, as GFM does: trailing
/// `?!.,:*_~'"]`, unbalanced `)` and a final entity reference.
fn trim_link_end(source: &str, start: usize, mut end: usize) -> usize {
    let (mut opens, mut closes) = (0, 0);
    for b in source[start..end].bytes() {
        match b {
            b'(' => opens += 1,
            b')' => closes += 1,
            _ => {}
        }
    }
    while let Some(last) = source[start..end].bytes().next_back() {
        match last {
            b'?' | b'!' | b'.' | b',' | b':' | b'*' | b'_' | b'~' | b'\'' | b'"' | b']' => end -= 1,
            b')' if closes > opens => {
                end -= 1;
                closes -= 1;
            }
            b';' => {
                let body = &source[start..end - 1];
                end = match body.rfind('&') {
                    Some(amp)
                        if body.len() > amp + 1
                            && body[amp + 1..].bytes().all(|b| b.is_ascii_alphanumeric()) =>
                    {
                        start + amp
                    }
                    _ => end - 1,
                };
            }
            _ => break,
        }
    }
    end
}

/// Converts common LaTeX math symbols, wrappers, fractions, roots and simple
/// scripts into readable Unicode without external dependencies.
pub(crate) fn format_math(tex: &str) -> String {
    let raw = format_math_inner(tex, 0);
    normalize_math_whitespace(&raw)
}

fn format_math_inner(input: &str, depth: usize) -> String {
    if depth > 32 {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut out = String::with_capacity(input.len());
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 >= bytes.len() {
                    out.push('\\');
                    break;
                }
                if bytes[i + 1].is_ascii_alphabetic() {
                    let start = i + 1;
                    let mut end = start;
                    while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
                        end += 1;
                    }
                    let cmd = &input[start..end];
                    i = end;
                    match cmd {
                        "begin" => {
                            if let Some((env, next)) = read_braced(input, i) {
                                i = next;
                                match env.trim() {
                                    "pmatrix" => out.push('('),
                                    "bmatrix" => out.push('['),
                                    "vmatrix" => out.push('|'),
                                    "Bmatrix" => out.push('{'),
                                    "cases" => out.push_str("{ "),
                                    "array" => {
                                        if let Some((_, after_spec)) = read_braced(input, i) {
                                            i = after_spec;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        "end" => {
                            if let Some((env, next)) = read_braced(input, i) {
                                i = next;
                                match env.trim() {
                                    "pmatrix" => out.push(')'),
                                    "bmatrix" => out.push(']'),
                                    "vmatrix" => out.push('|'),
                                    "Bmatrix" => out.push('}'),
                                    _ => {}
                                }
                            }
                        }
                        "text" | "texttt" | "textbf" | "textit" | "textsf" | "textrm"
                        | "textsc" | "mbox" | "hbox" | "operatorname" => {
                            if let Some((inner, next)) = read_braced(input, i) {
                                out.push_str(&unescape_math_text(inner));
                                i = next;
                            }
                        }
                        "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathcal" | "mathbb"
                        | "mathfrak" | "mathscr" | "mathnormal" | "boldsymbol" | "bm" | "boxed"
                        | "underline" | "cancel" => {
                            if let Some((inner, next)) = read_braced(input, i) {
                                out.push_str(&format_math_inner(inner, depth + 1));
                                i = next;
                            }
                        }
                        "color" => {
                            if let Some((_, next)) = read_braced(input, i) {
                                i = next;
                            }
                        }
                        "textcolor" => {
                            if let Some((_, after_color)) = read_braced(input, i) {
                                if let Some((inner, next)) = read_braced(input, after_color) {
                                    out.push_str(&format_math_inner(inner, depth + 1));
                                    i = next;
                                } else {
                                    i = after_color;
                                }
                            }
                        }
                        "hat" | "widehat" | "bar" | "overline" | "tilde" | "widetilde" | "vec"
                        | "dot" | "ddot" => {
                            if let Some((arg, next)) = read_math_arg(input, i) {
                                let body =
                                    normalize_math_whitespace(&format_math_inner(arg, depth + 1));
                                let combining = match cmd {
                                    "hat" | "widehat" => '\u{0302}',
                                    "bar" | "overline" => '\u{0304}',
                                    "tilde" | "widetilde" => '\u{0303}',
                                    "vec" => '\u{20D7}',
                                    "dot" => '\u{0307}',
                                    "ddot" => '\u{0308}',
                                    _ => unreachable!(),
                                };
                                if body.chars().count() == 1 {
                                    out.push_str(&body);
                                    out.push(combining);
                                } else {
                                    out.push_str(&body);
                                }
                                i = next;
                            }
                        }
                        "binom" | "tbinom" | "dbinom" => {
                            if let Some((n, after_n)) = read_math_arg(input, i) {
                                let n = normalize_math_whitespace(&format_math_inner(n, depth + 1));
                                if let Some((k, after_k)) = read_math_arg(input, after_n) {
                                    let k =
                                        normalize_math_whitespace(&format_math_inner(k, depth + 1));
                                    out.push_str(&format!("binom({n}, {k})"));
                                    i = after_k;
                                } else {
                                    out.push_str(&n);
                                    i = after_n;
                                }
                            }
                        }
                        "not" => {
                            let pos = skip_hspaces(input, i);
                            if input[pos..].starts_with('=') {
                                out.push('≠');
                                i = pos + 1;
                            } else if input[pos..].starts_with('<') {
                                out.push('≮');
                                i = pos + 1;
                            } else if input[pos..].starts_with('>') {
                                out.push('≯');
                                i = pos + 1;
                            } else if input[pos..].starts_with('\\') {
                                let mut cmd_end = pos + 1;
                                while cmd_end < bytes.len() && bytes[cmd_end].is_ascii_alphabetic()
                                {
                                    cmd_end += 1;
                                }
                                let negated = match &input[pos + 1..cmd_end] {
                                    "in" => Some("∉"),
                                    "subset" => Some("⊄"),
                                    "subseteq" => Some("⊈"),
                                    "supset" => Some("⊅"),
                                    "supseteq" => Some("⊉"),
                                    "equiv" => Some("≢"),
                                    "approx" => Some("≉"),
                                    "sim" => Some("≁"),
                                    "le" | "leq" => Some("≰"),
                                    "ge" | "geq" => Some("≱"),
                                    _ => None,
                                };
                                if let Some(sym) = negated {
                                    out.push_str(sym);
                                    i = cmd_end;
                                } else {
                                    out.push('¬');
                                }
                            } else {
                                out.push('¬');
                            }
                        }
                        "frac" | "dfrac" | "tfrac" => {
                            if let Some((num, after_num)) = read_math_arg(input, i) {
                                let num =
                                    normalize_math_whitespace(&format_math_inner(num, depth + 1));
                                if let Some((den, after_den)) = read_math_arg(input, after_num) {
                                    let den = normalize_math_whitespace(&format_math_inner(
                                        den,
                                        depth + 1,
                                    ));
                                    if needs_frac_parens(&num, true) {
                                        out.push('(');
                                        out.push_str(&num);
                                        out.push(')');
                                    } else {
                                        out.push_str(&num);
                                    }
                                    out.push('/');
                                    if needs_frac_parens(&den, false) {
                                        out.push('(');
                                        out.push_str(&den);
                                        out.push(')');
                                    } else {
                                        out.push_str(&den);
                                    }
                                    i = after_den;
                                } else {
                                    out.push_str(&num);
                                    i = after_num;
                                }
                            }
                        }
                        "sqrt" => {
                            let mut root_index: Option<String> = None;
                            let mut pos = skip_hspaces(input, i);
                            if input[pos..].starts_with('[')
                                && let Some(rel_close) = input[pos + 1..].find(']')
                            {
                                let idx_raw = &input[pos + 1..pos + 1 + rel_close];
                                root_index = Some(normalize_math_whitespace(&format_math_inner(
                                    idx_raw,
                                    depth + 1,
                                )));
                                pos += rel_close + 2;
                            }
                            if let Some((radicand, next)) = read_math_arg(input, pos) {
                                let body = normalize_math_whitespace(&format_math_inner(
                                    radicand,
                                    depth + 1,
                                ));
                                match root_index.as_deref() {
                                    Some("3") => out.push('∛'),
                                    Some("4") => out.push('∜'),
                                    Some(idx) => {
                                        if let Some(sup) = to_superscript_str(idx) {
                                            out.push_str(&sup);
                                        } else {
                                            out.push_str(idx);
                                        }
                                        out.push('√');
                                    }
                                    None => out.push('√'),
                                }
                                if body.chars().count() == 1
                                    || (!body.is_empty()
                                        && body.chars().all(|c| c.is_alphanumeric()))
                                {
                                    out.push_str(&body);
                                } else {
                                    out.push('(');
                                    out.push_str(&body);
                                    out.push(')');
                                }
                                i = next;
                            } else {
                                out.push('√');
                                i = pos;
                            }
                        }
                        "left" | "right" => {
                            if bytes.get(i) == Some(&b'.') {
                                i += 1;
                            }
                        }
                        "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr"
                        | "biggl" | "biggr" | "Biggl" | "Biggr" | "middle" | "limits"
                        | "nolimits" | "displaystyle" | "textstyle" | "scriptstyle"
                        | "scriptscriptstyle" | "allowbreak" | "nonumber" | "notag" => {}
                        "hspace" | "vspace" => {
                            if let Some((_, next)) = read_braced(input, i) {
                                i = next;
                            }
                            out.push(' ');
                        }
                        "phantom" | "hphantom" | "vphantom" | "label" => {
                            if let Some((_, next)) = read_braced(input, i) {
                                i = next;
                            }
                        }
                        "tag" | "eqref" => {
                            if let Some((inner, next)) = read_braced(input, i) {
                                out.push_str(" (");
                                out.push_str(&unescape_math_text(inner));
                                out.push(')');
                                i = next;
                            }
                        }
                        "quad" | "qquad" | "enspace" | "thinspace" | "medspace" | "thickspace" => {
                            out.push(' ');
                        }
                        cmd => {
                            if let Some(sym) = math_symbol(cmd) {
                                out.push_str(sym);
                            } else if is_math_function(cmd) {
                                out.push_str(cmd);
                            } else {
                                out.push('\\');
                                out.push_str(cmd);
                            }
                        }
                    }
                } else {
                    let ch = input[i + 1..].chars().next().unwrap();
                    i += 1 + ch.len_utf8();
                    match ch {
                        '%' | '$' | '_' | '&' | '{' | '}' | '#' => out.push(ch),
                        '|' => out.push('‖'),
                        ',' | ';' | ':' | ' ' => out.push(' '),
                        '!' => {}
                        '\\' => {
                            out.push('\n');
                            let pos = skip_hspaces(input, i);
                            if input[pos..].starts_with('[')
                                && let Some(rel_close) = input[pos + 1..].find(']')
                            {
                                i = pos + rel_close + 2;
                            }
                        }
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                }
            }
            b'^' => {
                i += 1;
                if let Some((arg, next)) = read_math_arg(input, i) {
                    if arg.trim() == "\\circ" {
                        out.push('°');
                        i = next;
                        continue;
                    }
                    let formatted = normalize_math_whitespace(&format_math_inner(arg, depth + 1));
                    if let Some(sup) = to_superscript_str(&formatted) {
                        out.push_str(&sup);
                    } else if formatted.chars().count() == 1 {
                        out.push('^');
                        out.push_str(&formatted);
                    } else if !formatted.is_empty() {
                        out.push_str("^(");
                        out.push_str(&formatted);
                        out.push(')');
                    }
                    i = next;
                } else {
                    out.push('^');
                }
            }
            b'_' => {
                i += 1;
                if let Some((arg, next)) = read_math_arg(input, i) {
                    let formatted = normalize_math_whitespace(&format_math_inner(arg, depth + 1));
                    if let Some(sub) = to_subscript_str(&formatted) {
                        out.push_str(&sub);
                    } else if formatted.chars().count() == 1 {
                        out.push('_');
                        out.push_str(&formatted);
                    } else if !formatted.is_empty() {
                        out.push_str("_{");
                        out.push_str(&formatted);
                        out.push('}');
                    }
                    i = next;
                } else {
                    out.push('_');
                }
            }
            b'{' | b'}' => {
                i += 1;
            }
            b'&' => {
                out.push(' ');
                i += 1;
            }
            _ => {
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn skip_hspaces(input: &str, mut pos: usize) -> usize {
    let bytes = input.as_bytes();
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    pos
}

fn read_braced(input: &str, pos: usize) -> Option<(&str, usize)> {
    let bytes = input.as_bytes();
    let start = skip_hspaces(input, pos);
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let mut i = start + 1;
    let mut level = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 < bytes.len() {
                    let ch = input[i + 1..].chars().next().unwrap();
                    i += 1 + ch.len_utf8();
                } else {
                    i += 1;
                }
            }
            b'{' => {
                level += 1;
                i += 1;
            }
            b'}' => {
                level -= 1;
                if level == 0 {
                    return Some((&input[start + 1..i], i + 1));
                }
                i += 1;
            }
            _ => {
                let ch = input[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
        }
    }
    Some((&input[start + 1..], input.len()))
}

fn read_math_arg(input: &str, pos: usize) -> Option<(&str, usize)> {
    if let Some(braced) = read_braced(input, pos) {
        return Some(braced);
    }
    let start = skip_hspaces(input, pos);
    let bytes = input.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'\\' {
        let mut end = start + 1;
        if end < bytes.len() && bytes[end].is_ascii_alphabetic() {
            while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
                end += 1;
            }
        } else if end < bytes.len() {
            let ch = input[end..].chars().next().unwrap();
            end += ch.len_utf8();
        }
        return Some((&input[start..end], end));
    }
    let ch = input[start..].chars().next()?;
    let end = start + ch.len_utf8();
    Some((&input[start..end], end))
}

fn unescape_math_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            match next {
                '%' | '$' | '_' | '&' | '{' | '}' | '#' | '\\' => out.push(next),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn needs_frac_parens(expr: &str, is_numerator: bool) -> bool {
    if expr.is_empty() {
        return false;
    }
    expr.chars().any(|c| {
        matches!(c, ' ' | '+' | '-' | '=') || (!is_numerator && matches!(c, '/' | '×' | '·'))
    })
}

fn normalize_math_whitespace(input: &str) -> String {
    let lines: Vec<String> = input
        .split('\n')
        .map(|line| {
            let mut out = String::with_capacity(line.len());
            let mut prev_space = true;
            for ch in line.chars() {
                if ch == ' ' || ch == '\t' {
                    if !prev_space {
                        out.push(' ');
                        prev_space = true;
                    }
                } else {
                    out.push(ch);
                    prev_space = false;
                }
            }
            if out.ends_with(' ') {
                out.pop();
            }
            out
        })
        .collect();
    let start = lines
        .iter()
        .position(|l| !l.is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(start, |i| i + 1);
    lines[start..end].join("\n")
}

fn to_superscript_str(input: &str) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(input.len() * 2);
    for ch in input.chars() {
        let mapped = match ch {
            '0' => '⁰',
            '1' => '¹',
            '2' => '²',
            '3' => '³',
            '4' => '⁴',
            '5' => '⁵',
            '6' => '⁶',
            '7' => '⁷',
            '8' => '⁸',
            '9' => '⁹',
            '+' => '⁺',
            '-' => '⁻',
            '=' => '⁼',
            '(' => '⁽',
            ')' => '⁾',
            'n' => 'ⁿ',
            'i' => 'ⁱ',
            'k' => 'ᵏ',
            'm' => 'ᵐ',
            't' => 'ᵗ',
            'T' => 'ᵀ',
            'x' => 'ˣ',
            'y' => 'ʸ',
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn to_subscript_str(input: &str) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(input.len() * 2);
    for ch in input.chars() {
        let mapped = match ch {
            '0' => '₀',
            '1' => '₁',
            '2' => '₂',
            '3' => '₃',
            '4' => '₄',
            '5' => '₅',
            '6' => '₆',
            '7' => '₇',
            '8' => '₈',
            '9' => '₉',
            '+' => '₊',
            '-' => '₋',
            '=' => '₌',
            '(' => '₍',
            ')' => '₎',
            'a' => 'ₐ',
            'e' => 'ₑ',
            'h' => 'ₕ',
            'i' => 'ᵢ',
            'j' => 'ⱼ',
            'k' => 'ₖ',
            'l' => 'ₗ',
            'm' => 'ₘ',
            'n' => 'ₙ',
            'o' => 'ₒ',
            'p' => 'ₚ',
            'r' => 'ᵣ',
            's' => 'ₛ',
            't' => 'ₜ',
            'u' => 'ᵤ',
            'v' => 'ᵥ',
            'x' => 'ₓ',
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn is_math_function(cmd: &str) -> bool {
    matches!(
        cmd,
        "sin"
            | "cos"
            | "tan"
            | "cot"
            | "sec"
            | "csc"
            | "arcsin"
            | "arccos"
            | "arctan"
            | "sinh"
            | "cosh"
            | "tanh"
            | "log"
            | "ln"
            | "exp"
            | "lim"
            | "min"
            | "max"
            | "sup"
            | "inf"
            | "det"
            | "arg"
            | "gcd"
            | "lcm"
            | "mod"
            | "Pr"
            | "argmax"
            | "argmin"
            | "dim"
            | "ker"
            | "hom"
            | "rank"
            | "tr"
            | "Var"
            | "Cov"
            | "softmax"
            | "sigmoid"
            | "ReLU"
            | "diag"
            | "sign"
            | "sgn"
            | "span"
            | "log2"
            | "log10"
    )
}

fn math_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        // Relations & comparisons
        "lt" => "<",
        "gt" => ">",
        "ge" | "geq" | "geqslant" => "≥",
        "le" | "leq" | "leqslant" => "≤",
        "neq" | "ne" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "mid" | "vert" => "|",
        "Vert" | "parallel" => "‖",
        "perp" | "bot" => "⊥",
        "top" => "⊤",
        "vdash" => "⊢",
        "models" => "⊨",
        // Operators & misc
        "times" | "time" => "×",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "cdot" => "·",
        "dots" | "ldots" | "cdots" => "…",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "infty" => "∞",
        "degree" | "deg" => "°",
        "circ" => "∘",
        "ast" => "∗",
        "star" => "⋆",
        "bullet" => "•",
        "diamond" => "⋄",
        "triangle" => "△",
        "angle" => "∠",
        "measuredangle" => "∡",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lbrace" => "{",
        "rbrace" => "}",
        "backslash" => "\\",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "aleph" => "ℵ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "prime" => "′",
        "dagger" => "†",
        "ddagger" => "‡",
        "therefore" => "∴",
        "because" => "∵",
        "colon" => ":",
        "checkmark" => "✓",
        "euro" => "€",
        "pounds" => "£",
        // Arrows
        "to" | "rightarrow" => "→",
        "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "longleftrightarrow" => "⟷",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "Longrightarrow" => "⟹",
        "Longleftarrow" => "⟸",
        "Longleftrightarrow" => "⟺",
        "mapsto" => "↦",
        "hookrightarrow" => "↪",
        "hookleftarrow" => "↩",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "Uparrow" => "⇑",
        "Downarrow" => "⇓",
        "nearrow" => "↗",
        "searrow" => "↘",
        "swarrow" => "↙",
        "nwarrow" => "↖",
        // Sets & logic
        "in" => "∈",
        "notin" => "∉",
        "ni" | "owns" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "nsubseteq" => "⊈",
        "subsetneq" => "⊊",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "nsupseteq" => "⊉",
        "supsetneq" => "⊋",
        "cup" => "∪",
        "cap" => "∩",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "bigoplus" => "⨁",
        "bigotimes" => "⨂",
        "emptyset" | "varnothing" => "∅",
        "setminus" => "∖",
        "forall" => "∀",
        "exists" => "∃",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        // Calculus & big operators
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "partial" => "∂",
        "nabla" => "∇",
        // Greek lowercase
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Greek uppercase
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        _ => return None,
    })
}

#[cfg(test)]
mod bare_link_tests {
    use super::*;

    fn runs(text: &str) -> Vec<(String, Option<String>)> {
        fn collect(block: &Block, out: &mut Vec<(String, Option<String>)>) {
            let runs = |runs: &[InlineRun], out: &mut Vec<_>| {
                out.extend(
                    runs.iter()
                        .map(|run| (run.text.clone(), run.style.link.clone())),
                )
            };
            match block {
                Block::Paragraph { runs: r } | Block::Heading { runs: r, .. } => runs(r, out),
                Block::List { items, .. } => items.iter().flatten().for_each(|b| collect(b, out)),
                Block::BlockQuote { children } => children.iter().for_each(|b| collect(b, out)),
                Block::Table { header, rows, .. } => {
                    header.iter().for_each(|cell| runs(cell, out));
                    rows.iter().flatten().for_each(|cell| runs(cell, out));
                }
                _ => {}
            }
        }
        let tree = parse_full(text);
        let mut out = Vec::new();
        for top in &tree.blocks {
            collect(&top.block, &mut out);
        }
        out
    }
    fn links(text: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (_, link) in runs(text) {
            if let Some(link) = link
                && out.last() != Some(&link)
            {
                out.push(link);
            }
        }
        out
    }
    fn text(text: &str) -> String {
        runs(text).into_iter().map(|(text, _)| text).collect()
    }

    #[test]
    fn bare_urls_become_links_and_keep_the_surrounding_text() {
        let url = "https://github.com/hardbeat920/monocode/issues/1260";
        assert_eq!(links(url), [url]);
        assert_eq!(
            runs(&format!("See {url} now")),
            [
                ("See ".into(), None),
                (url.into(), Some(url.into())),
                (" now".into(), None)
            ]
        );
    }

    #[test]
    fn urls_keep_the_characters_the_parser_splits_them_at() {
        for url in [
            "https://github.com/x/y/blob/main/__init__.py",
            "https://a.com/_x_/y",
            "https://a.com/*x*/y",
            "https://a.com/~me/[1]/x",
            "http://example.com/wiki/Rust_(language)",
            "https://example.com/a_b_c?x=1&y=2#z",
            "https://a.com/x&amp;y=1",
            "https://a.com/x\\_y",
        ] {
            assert_eq!(runs(&format!("go {url} here")).len(), 3, "{url}");
            assert_eq!(links(&format!("go {url} here")), [url], "{url}");
        }
    }

    #[test]
    fn a_link_that_runs_through_a_delimiter_keeps_the_text_as_gfm_renders_it() {
        // The `_` closes nothing once the link has its opener.
        let source = "https://a.com/_x and more_";
        assert_eq!(links(source), ["https://a.com/_x"]);
        assert_eq!(text(source), source);
        // The strong span ends inside the link; the remaining `**` are text.
        let source = "**bold https://a.com/x**y** end";
        assert_eq!(links(source), ["https://a.com/x**y"]);
        assert_eq!(text(source), "bold https://a.com/x**y** end");
        assert!(runs(source)[0].0 == "bold ");
        let source = "- https://a.com/_x and more_";
        assert_eq!(text(source), "https://a.com/_x and more_");
        assert_eq!(links("*a https://x.com/*b* c*"), ["https://x.com/*b"]);
    }

    #[test]
    fn a_link_stops_at_code_other_links_and_the_end_of_a_cell() {
        assert_eq!(links("https://a.com/x`y`"), ["https://a.com/x"]);
        assert_eq!(text("https://a.com/x`y`"), "https://a.com/xy");
        assert_eq!(
            links("[https://a.com/x](https://exa"),
            ["https://a.com/x", "https://exa"]
        );
        assert_eq!(links("|h|\n|-|\n|https://a.com/x|y|"), ["https://a.com/x"]);
        assert_eq!(links("# https://a.com/x #"), ["https://a.com/x"]);
        assert_eq!(links("https://a.com/x\\\nnext"), ["https://a.com/x"]);
        assert_eq!(links("https://a.com/x&amp;"), ["https://a.com/x"]);
        assert_eq!(text("https://a.com/x&amp;"), "https://a.com/x&");
    }

    #[test]
    fn urls_are_found_in_every_inline_context() {
        let url = "https://example.com/x";
        assert_eq!(links(&format!("- item {url}")), [url]);
        assert_eq!(links(&format!("# title {url}")), [url]);
        assert_eq!(links(&format!("**{url}**")), [url]);
        assert_eq!(links(&format!("~~{url}~~")), [url]);
        assert_eq!(links(&format!("> {url}")), [url]);
        assert_eq!(links(&format!("|a|\n|-|\n|{url}|")), [url]);
        assert_eq!(links(&format!("链接{url}，然后")), [url]);
        assert_eq!(links(&format!("1{url}")), [url]);
        assert_eq!(links(&format!("x{url}")), Vec::<String>::new());
    }

    #[test]
    fn sentence_punctuation_stays_outside_the_link() {
        let url = "https://example.com/x";
        for text in [
            format!("{url}."),
            format!("({url})"),
            format!("[{url}]"),
            format!("\"{url}\","),
            format!("{url}?!"),
            format!("{url}_"),
            format!("{url}*"),
            format!("{url};"),
            format!("{url}。"),
        ] {
            assert_eq!(links(&text), [url], "{text}");
        }
        assert_eq!(links("https://a.com/(x))"), ["https://a.com/(x)"]);
        assert_eq!(links("https://a.com/x}"), ["https://a.com/x}"]);
    }

    #[test]
    fn schemes_match_in_any_case_and_open_in_lowercase() {
        assert_eq!(links("HTTPS://A.COM/x"), ["https://A.COM/x"]);
        assert_eq!(text("HTTPS://A.COM/x"), "HTTPS://A.COM/x");
        assert_eq!(links("Www.a.com/x"), ["http://Www.a.com/x"]);
    }

    #[test]
    fn www_addresses_open_over_http_and_need_a_delimiter_before_them() {
        assert_eq!(links("see www.a.com."), ["http://www.a.com"]);
        assert_eq!(links("(www.a.com/x)"), ["http://www.a.com/x"]);
        assert_eq!(links("*www.a.com*"), ["http://www.a.com"]);
        assert_eq!(links("_www.a.com_"), ["http://www.a.com"]);
        assert_eq!(text("www.a.com/x"), "www.a.com/x");
        for text in [
            "awww.a.com",
            "www. alone",
            "edit src/www.config.js",
            "foo.www.bar.com",
        ] {
            assert!(links(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn hostnames_follow_gfm_underscore_rules() {
        assert_eq!(links("http://localhost:1420"), ["http://localhost:1420"]);
        assert_eq!(
            links("https://my_app.example.com/x"),
            ["https://my_app.example.com/x"]
        );
        assert!(links("http://my_host:8080/x").is_empty());
        assert!(links("https://_a.com/x").is_empty());
    }

    #[test]
    fn emails_become_mailto_links() {
        for email in [
            "me@a.com",
            "me.you+x@a.co.uk",
            "me@www.a.com",
            "www.me@a.com",
            "me@mail.www.example.org",
            "pkg@1.0.0-beta",
        ] {
            let target = format!("mailto:{email}");
            assert_eq!(
                links(&format!("write to {email}.")),
                [target.as_str()],
                "{email}"
            );
            assert_eq!(links(&format!("邮箱{email}")), [target.as_str()], "{email}");
        }
        assert_eq!(links("<me@a.com>"), ["mailto:me@a.com"]);
        assert_eq!(
            runs("mailto:me@a.com"),
            [
                ("mailto:".into(), None),
                ("me@a.com".into(), Some("mailto:me@a.com".into()))
            ]
        );
        assert_eq!(links("a&amp;b@c.com"), ["mailto:b@c.com"]);
    }

    #[test]
    fn versions_handles_and_url_credentials_are_not_emails() {
        for text in [
            "react@18.2.0",
            "@types/node",
            "a@b",
            "x/me@a.com",
            "a@b..com",
            "a@b.c-",
        ] {
            assert!(links(text).is_empty(), "{text}");
        }
        assert_eq!(links("https://me:pw@a.com/x"), ["https://me:pw@a.com/x"]);
    }

    #[test]
    fn link_text_alt_text_and_code_never_autolink() {
        assert!(links("![https://a.com/x](b.png)").is_empty());
        assert!(links("- ![https://a.com/x](b.png)").is_empty());
        assert_eq!(
            links("[![https://a.com/x](b.png)](https://target.example)"),
            ["https://target.example"]
        );
        assert_eq!(
            links("[https://shown.example](https://target.example)"),
            ["https://target.example"]
        );
        assert!(links("`https://example.com`").is_empty());
        assert!(links("```\nhttps://example.com\n```").is_empty());
        assert!(links("https:// and http and xhttps://example.com").is_empty());
    }

    #[test]
    fn deep_nesting_treats_alt_text_the_same() {
        let deep = format!("{}![https://a.com/x](b.png)", "> ".repeat(40));
        assert!(links(&deep).is_empty());
    }
}

#[cfg(test)]
mod note_break_tests {
    use super::*;

    #[test]
    fn notes_preserve_prose_breaks_without_changing_chat_or_code() {
        fn prose(tree: &BlockTree) -> String {
            let Block::Paragraph { runs } = &tree.blocks[0].block else {
                panic!("expected paragraph")
            };
            runs.iter().map(|run| run.text.as_str()).collect()
        }
        assert_eq!(prose(&parse_full("one\ntwo")), "one two");
        assert_eq!(prose(&parse_full_hard_breaks("one\ntwo")), "one\ntwo");
        let tree = parse_full_hard_breaks("```text\none\ntwo\n```");
        let Block::CodeBlock { code, .. } = &tree.blocks[0].block else {
            panic!("expected code")
        };
        assert_eq!(code, "one\ntwo\n");
    }
}

#[cfg(test)]
mod visual_tests {
    use super::*;

    fn text(runs: &[InlineRun]) -> String {
        runs.iter().map(|run| run.text.as_str()).collect()
    }

    #[test]
    fn text_after_a_placed_visual_stays_prose() {
        let tree = parse_full("![Chart](visual:x) — revenue grew 12%\n\nNext");
        let [first, second, third] = &tree.blocks[..] else {
            panic!("{:?}", tree.blocks)
        };
        assert_eq!(
            first.block,
            Block::Visual {
                id: "x".into(),
                caption: "Chart".into()
            }
        );
        let Block::Paragraph { runs } = &second.block else {
            panic!("{:?}", second.block)
        };
        assert_eq!(text(runs), "— revenue grew 12%");
        assert!(matches!(third.block, Block::Paragraph { .. }));
    }

    #[test]
    fn only_an_image_that_starts_a_paragraph_places_a_visual() {
        for placed in [
            "![x](visual:a)",
            "![x](visual:a \"title\")",
            "- ![x](visual:a)\n\n- second",
            "> ![x](visual:a)",
        ] {
            assert_eq!(placed_visuals(&parse_full(placed)), ["a"], "{placed}");
        }
        for plain in [
            "see ![x](visual:a).",
            "[x](visual:a)",
            "`![x](visual:a)`",
            "```\n![x](visual:a)\n```",
            &format!("![x](visual:{})", "a".repeat(97)),
        ] {
            assert!(placed_visuals(&parse_full(plain)).is_empty(), "{plain}");
        }
    }
}

#[cfg(test)]
mod math_format_tests {
    use super::*;

    fn paragraph_text(md: &str) -> String {
        let tree = parse_full(md);
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("expected paragraph, got {:?}", tree.blocks);
        };
        runs.iter().map(|run| run.text.as_str()).collect()
    }

    #[test]
    fn inline_and_display_math_format_latex_commands_to_unicode() {
        assert_eq!(
            paragraph_text(
                "**Via B — Qualsiasi contratto di lavoro svizzero $\\ge 12$ mesi fuori da EPFL**"
            ),
            "Via B — Qualsiasi contratto di lavoro svizzero ≥ 12 mesi fuori da EPFL"
        );
        assert_eq!(paragraph_text("$a \\times b \\le c$"), "a × b ≤ c");

        let display = parse_full("$$\\sum_{i=1}^{n} \\alpha_i \\approx \\infty$$");
        assert_eq!(
            display.blocks[0].block,
            Block::Math {
                tex: "∑ᵢ₌₁ⁿ αᵢ ≈ ∞".into()
            }
        );

        assert_eq!(format_math("\\frac{x}{2}"), "x/2");
        assert_eq!(format_math("\\frac{a + b}{c - d}"), "(a + b)/(c - d)");
        assert_eq!(format_math("\\sqrt{x}"), "√x");
        assert_eq!(format_math("\\sqrt{x + 1}"), "√(x + 1)");
        assert_eq!(format_math("x^2 + 10^{-1}"), "x² + 10⁻¹");
        assert_eq!(format_math("a_0 + a_9"), "a₀ + a₉");
        assert_eq!(
            format_math("90^\\circ + 45^{\\circ} + 10\\degree"),
            "90° + 45° + 10°"
        );
        assert_eq!(
            format_math(
                "\\text{CHF } 50\\% \\quad \\forall x \\in \\Omega \\implies x \\neq \\emptyset"
            ),
            "CHF 50% ∀ x ∈ Ω ⇒ x ≠ ∅"
        );
        assert_eq!(format_math("\\left(a \\pm b\\right)"), "(a ± b)");
        assert_eq!(format_math("  \\ge   12  "), "≥ 12");
        assert_eq!(
            format_math("\\begin{aligned}a &= b + c \\\\[4pt] d &= e\\end{aligned}"),
            "a = b + c\nd = e"
        );
        assert_eq!(
            format_math("x \\not= y \\land z \\not\\in S"),
            "x ≠ y ∧ z ∉ S"
        );
        assert_eq!(
            format_math("A^T + \\binom{n}{k} + \\|v\\|"),
            "Aᵀ + binom(n, k) + ‖v‖"
        );
        assert_eq!(
            format_math("\\hat{y} + \\bar{x} + \\textbf{ok}"),
            "y\u{0302} + x\u{0304} + ok"
        );
    }

    fn paragraph_runs(md: &str) -> Vec<InlineRun> {
        let tree = parse_full(md);
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("expected paragraph, got {:?}", tree.blocks);
        };
        runs.clone()
    }

    #[test]
    fn currency_dollars_never_corrupt_bold_or_inline_code_spans() {
        for (input, expected_bold) in [
            (
                "Praticamente **1,50 – 2,50 $** in tutto (e su Modal il piano base include già `$30/mese` di crediti gratuiti).",
                "1,50 – 2,50 $",
            ),
            (
                "Praticamente **$1,50 – $2,50** in tutto (e su Modal il piano base include già `$30/mese` di crediti gratuiti).",
                "$1,50 – $2,50",
            ),
            (
                "Praticamente **$1,50 – 2,50** in tutto (e su Modal il piano base include già `$30/mese` di crediti gratuiti).",
                "$1,50 – 2,50",
            ),
            (
                "Praticamente **$1,50 – $2,50 ** in tutto (e su Modal il piano base include già `$30/mese` di crediti gratuiti).",
                "$1,50 – $2,50",
            ),
        ] {
            let runs = paragraph_runs(input);
            assert!(
                runs.iter().all(|r| !r.style.math),
                "currency must never parse as math: {runs:?}"
            );
            assert!(
                runs.iter().any(|r| r.style.bold && r.text == expected_bold),
                "expected bold {expected_bold:?} in {runs:?}"
            );
            assert!(
                runs.iter().any(|r| r.style.code && r.text == "$30/mese"),
                "expected inline code `$30/mese` in {runs:?}"
            );
        }

        assert_eq!(
            paragraph_text("Costa **$1,50** – **$2,50** (circa $0,05/1k o $10/$20)."),
            "Costa $1,50 – $2,50 (circa $0,05/1k o $10/$20)."
        );
        assert_eq!(
            paragraph_text("Usa $HOME e $USER (o $PATH/$SHELL) con PID $$."),
            "Usa $HOME e $USER (o $PATH/$SHELL) con PID $$."
        );
        // Currency followed by real inline math on the same line.
        let mixed = paragraph_runs("Costa $10 per $n \\ge 5$ utenti.");
        let mixed_text: String = mixed.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(mixed_text, "Costa $10 per n ≥ 5 utenti.");
        assert!(mixed.iter().any(|r| r.style.math && r.text == "n ≥ 5"));

        // Currency across Markdown table cells must keep table structure intact.
        let table = parse_full(
            "| Piano | Costo | Crediti |\n| --- | --- | --- |\n| Base | $1,50 | $30/mese |",
        );
        let Block::Table { rows, .. } = &table.blocks[0].block else {
            panic!("expected table, got {:?}", table.blocks);
        };
        let cell1: String = rows[0][1].iter().map(|r| r.text.as_str()).collect();
        let cell2: String = rows[0][2].iter().map(|r| r.text.as_str()).collect();
        assert_eq!(cell1, "$1,50");
        assert_eq!(cell2, "$30/mese");
    }

    #[test]
    fn latex_delimiters_bare_prose_commands_file_links_and_br_tags_parse_cleanly() {
        assert_eq!(
            paragraph_text("Contratto \\(\\ge 12\\) mesi e \\(O(n \\log n)\\)."),
            "Contratto ≥ 12 mesi e O(n log n)."
        );
        let display = parse_full("\\[\n\\frac{a + b}{2} = c\n\\]");
        assert_eq!(
            display.blocks[0].block,
            Block::Math {
                tex: "(a + b)/2 = c".into()
            }
        );
        // Plain escaped brackets stay literal brackets.
        assert_eq!(
            paragraph_text("Vedi nota \\[1\\] e \\[TODO\\]."),
            "Vedi nota [1] e [TODO]."
        );

        // Bare LaTeX commands in prose (outside code and paths).
        assert_eq!(
            paragraph_text(
                "**contratto di lavoro svizzero \\ge 12 mesi** (2 \\times 3, 2 \\time 4, A \\to B, \\frac{1}{2}, \\sqrt{2})"
            ),
            "contratto di lavoro svizzero ≥ 12 mesi (2 × 3, 2 × 4, A → B, 1/2, √2)"
        );
        // Code spans, fences, and Windows paths remain untouched.
        assert_eq!(
            paragraph_text("Usa `\\ge` e `\\times` e C:\\time\\bin e dir\\beta."),
            "Usa \\ge e \\times e C:\\time\\bin e dir\\beta."
        );
        let fence = parse_full("```sh\necho $HOME $USER \\ge 12\n```");
        assert_eq!(
            fence.blocks[0].block,
            Block::CodeBlock {
                language: Some("sh".into()),
                code: "echo $HOME $USER \\ge 12\n".into()
            }
        );

        // Unencoded spaces in file:// links still parse as clickable file links.
        let runs = paragraph_runs(
            "Vedi [Application_guidelines_CYD PoC Fellowships.pdf](file:///Users/mirko/Application_guidelines_CYD PoC Fellowships.pdf).",
        );
        assert!(
            runs.iter().any(|r| {
                r.text == "Application_guidelines_CYD PoC Fellowships.pdf"
                    && r.style.link.as_deref()
                        == Some(
                            "file:///Users/mirko/Application_guidelines_CYD%20PoC%20Fellowships.pdf"
                        )
            }),
            "expected encoded file:// link in {runs:?}"
        );

        // Stray space inside bold closes cleanly.
        let bold = paragraph_runs("Praticamente **1,50 – 2,50 ** in tutto.");
        assert!(
            bold.iter().any(|r| r.style.bold && r.text == "1,50 – 2,50"),
            "expected repaired bold in {bold:?}"
        );
        assert_eq!(
            bold.iter().map(|r| r.text.as_str()).collect::<String>(),
            "Praticamente 1,50 – 2,50 in tutto."
        );

        // `<br>` inside table cells turns into a line break instead of being dropped.
        let table = parse_full("| A |\n| - |\n| riga 1<br>riga 2<br/>riga 3 |");
        let Block::Table { rows, .. } = &table.blocks[0].block else {
            panic!("expected table, got {:?}", table.blocks);
        };
        let cell: String = rows[0][0].iter().map(|r| r.text.as_str()).collect();
        assert_eq!(cell, "riga 1\nriga 2\nriga 3");
    }

    #[test]
    fn shell_brace_expansions_in_prose_are_not_math() {
        for text in [
            "Set ${HOME}/bin:${PATH} and ${A}${B}.",
            "echo \"${A}\" \"${B}\"",
            "Use ${VAR:-x} then ${#VAR} or ${VAR%.txt}.",
        ] {
            assert!(
                paragraph_runs(text).iter().all(|r| !r.style.math),
                "shell expansions must stay literal: {text:?}"
            );
            assert_eq!(paragraph_text(text), text);
        }
        // Braced LaTeX groups remain math.
        assert!(
            paragraph_runs("Value ${x}^2$ ok")
                .iter()
                .any(|r| r.style.math)
        );
    }

    #[test]
    fn incremental_parser_matches_full_parse_with_currency_and_latex_preprocessing() {
        let source = "Intro **$1,50 – $2,50** (`$30/mese`).\n\n\
            Contratto \\ge 12 mesi e \\(x^2 + 1\\).\n\n\
            Vedi [doc.pdf](file:///Users/mirko/My Folder/doc.pdf).\n\n\
            ```bash\necho $HOME \\ge 1\n```\n\n\
            Fine **1,50 – 2,50 $** e 2 \\time 3.\n";
        let mut parser = MarkdownParser::default();
        for end in (0..=source.len()).filter(|&at| source.is_char_boundary(at)) {
            let prefix = &source[..end];
            parser.set_text(prefix);
            let inc: Vec<_> = parser.tree().blocks.iter().map(|b| &b.block).collect();
            let full_tree = parse_full(prefix);
            let full: Vec<_> = full_tree.blocks.iter().map(|b| &b.block).collect();
            assert_eq!(inc, full, "prefix {prefix:?}");
        }
    }
}

#[cfg(test)]
#[path = "markdown_model/streaming_tests.rs"]
mod streaming_tests;
