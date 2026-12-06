//! The Markdown model of a message: blocks and inline runs parsed from text,
//! repaired while it streams.
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::{iter::Peekable, ops::Range, sync::Arc};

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
type Events<'a> = Peekable<std::vec::IntoIter<Event<'a>>>;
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
    let parser = Parser::new_ext(
        text,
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
        pending.push(if hard_breaks && matches!(event, Event::SoftBreak) {
            Event::HardBreak
        } else {
            event
        });
        if depth == 0 {
            let mut events = std::mem::take(&mut pending).into_iter().peekable();
            tree.blocks
                .extend(blocks(&mut events, None, 0).into_iter().map(|block| {
                    Arc::new(TopBlock {
                        range: base + start..base + range.end,
                        block,
                    })
                }));
        }
    }
    let definitions = events.reference_definitions().iter().next().is_some();
    (tree, definitions)
}
fn blocks(events: &mut Events<'_>, until: Option<TagEnd>, depth: usize) -> Vec<Block> {
    let mut out = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::End(end) if until == Some(end) => break,
            Event::Start(tag) if depth < 32 => match tag {
                Tag::Paragraph => {
                    if let Some(placed) = placed_visual(events) {
                        out.extend(placed);
                        continue;
                    }
                    out.push(Block::Paragraph {
                        runs: inlines(events, TagEnd::Paragraph),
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
                        runs: inlines(events, TagEnd::Heading(level)),
                    });
                }
                Tag::CodeBlock(kind) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(info) if !info.is_empty() => Some(info.into_string()),
                        _ => None,
                    };
                    let mut code = String::new();
                    for event in events.by_ref() {
                        match event {
                            Event::End(TagEnd::CodeBlock) => break,
                            Event::Text(text) => code.push_str(&text),
                            _ => {}
                        }
                    }
                    out.push(Block::CodeBlock { language, code });
                }
                Tag::BlockQuote(kind) => out.push(Block::BlockQuote {
                    children: blocks(events, Some(TagEnd::BlockQuote(kind)), depth + 1),
                }),
                Tag::List(start) => {
                    let mut items = Vec::new();
                    while let Some(event) = events.next() {
                        match event {
                            Event::End(TagEnd::List(_)) => break,
                            Event::Start(Tag::Item) => {
                                items.push(blocks(events, Some(TagEnd::Item), depth + 1))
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
                    while let Some(event) = events.next() {
                        match event {
                            Event::End(TagEnd::Table) => break,
                            Event::Start(Tag::TableHead) => head = true,
                            Event::Start(Tag::TableCell) => {
                                row.push(inlines(events, TagEnd::TableCell))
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
                tag @ (Tag::Strong | Tag::Emphasis | Tag::Strikethrough | Tag::Link { .. }) => {
                    let mut runs = Vec::new();
                    inline_span(events, tag, InlineStyle::default(), &mut runs);
                    if let Some(Block::Paragraph { runs: previous }) = out.last_mut() {
                        previous.extend(runs);
                    } else {
                        out.push(Block::Paragraph { runs });
                    }
                }
                _ => {}
            },
            Event::Rule => out.push(Block::Rule),
            Event::DisplayMath(tex) => out.push(Block::Math {
                tex: tex.into_string(),
            }),
            // Tight list items have no paragraph event around their inline runs.
            event @ (Event::Text(_)
            | Event::Code(_)
            | Event::TaskListMarker(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::InlineMath(_)) => {
                let mut runs = vec![];
                append_run(&mut runs, event, InlineStyle::default());
                while let Some(next) = events.peek() {
                    if matches!(
                        next,
                        Event::Start(
                            Tag::List(_) | Tag::BlockQuote(_) | Tag::CodeBlock(_) | Tag::Paragraph
                        ) | Event::End(TagEnd::Item)
                    ) {
                        break;
                    }
                    if matches!(next, Event::End(_)) {
                        break;
                    }
                    let next = events.next().unwrap();
                    match next {
                        Event::Start(tag) => {
                            inline_span(events, tag, InlineStyle::default(), &mut runs)
                        }
                        event => append_run(&mut runs, event, InlineStyle::default()),
                    }
                }
                if let Some(Block::Paragraph { runs: previous }) = out.last_mut() {
                    previous.extend(runs);
                } else {
                    out.push(Block::Paragraph { runs });
                }
            }
            Event::Start(
                tag @ (Tag::Strong | Tag::Emphasis | Tag::Strikethrough | Tag::Link { .. }),
            ) => {
                let mut runs = vec![];
                inline_span(events, tag, InlineStyle::default(), &mut runs);
                if let Some(Block::Paragraph { runs: previous }) = out.last_mut() {
                    previous.extend(runs);
                } else {
                    out.push(Block::Paragraph { runs });
                }
            }
            _ => {}
        }
    }
    out
}
/// A paragraph that starts with a `visual:` image places that visual, and
/// what follows the image on its line stays a paragraph. Consumes the
/// paragraph when it matches; leaves the events untouched otherwise.
fn placed_visual(events: &mut Events<'_>) -> Option<Vec<Block>> {
    let id = match events.peek()? {
        Event::Start(Tag::Image { dest_url, .. }) => dest_url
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
    events.next();
    let mut caption = String::new();
    for event in events.by_ref() {
        match event {
            Event::End(TagEnd::Image) => break,
            Event::Text(text) | Event::Code(text) => caption.push_str(&text),
            _ => {}
        }
    }
    let mut placed = vec![Block::Visual { id, caption }];
    let mut rest = inlines(events, TagEnd::Paragraph);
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
fn inlines(events: &mut Events<'_>, end: TagEnd) -> Vec<InlineRun> {
    let mut out = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::End(tag) if tag == end => break,
            Event::Start(tag) => inline_span(events, tag, InlineStyle::default(), &mut out),
            event => append_run(&mut out, event, InlineStyle::default()),
        }
    }
    out
}
fn inline_span(
    events: &mut Events<'_>,
    tag: Tag<'_>,
    mut style: InlineStyle,
    out: &mut Vec<InlineRun>,
) {
    let end = tag.to_end();
    match tag {
        Tag::Strong => style.bold = true,
        Tag::Emphasis => style.italic = true,
        Tag::Strikethrough => style.strikethrough = true,
        Tag::Link { dest_url, .. } if dest_url.as_ref() != "streamdown:incomplete-link" => {
            style.link = Some(dest_url.into_string());
        }
        _ => {}
    }
    while let Some(event) = events.next() {
        match event {
            Event::End(tag) if tag == end => break,
            Event::Start(tag) => inline_span(events, tag, style.clone(), out),
            event => append_run(out, event, style.clone()),
        }
    }
}
fn append_run(out: &mut Vec<InlineRun>, event: Event<'_>, mut style: InlineStyle) {
    let text = match event {
        Event::Text(text) => text.into_string(),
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
        Event::InlineMath(text) => {
            style.math = true;
            text.into_string()
        }
        _ => return,
    };
    out.push(InlineRun { text, style });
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
#[path = "markdown_model/streaming_tests.rs"]
mod streaming_tests;
