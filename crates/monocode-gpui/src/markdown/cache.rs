//! Prepared text is shared across fade frames and bounded to the viewport's
//! working set. Font metrics and colors remain owned by GPUI/the current theme.
use super::*;
use crate::markdown_model::InlineStyle;
use gpui::ScrollHandle;
use std::{collections::HashMap, hash::Hash, rc::Rc};

#[cfg(test)]
thread_local! {
    pub(super) static PREPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) struct PreparedRun {
    pub range: Range<usize>,
    pub style: InlineStyle,
    pub word_start: usize,
    pub words: usize,
    pub pieces: Vec<(Range<usize>, Option<usize>)>,
}
pub(super) struct PreparedInline {
    pub text: SharedString,
    pub runs: Vec<PreparedRun>,
    pub fonts: Vec<(Range<usize>, SharedString)>,
    pub links: Vec<Range<usize>>,
    pub urls: Vec<String>,
}
impl PreparedInline {
    pub fn new(runs: &[InlineRun], heading: bool) -> Self {
        #[cfg(test)]
        PREPARED.with(|count| count.set(count.get() + 1));
        let mut text = String::new();
        let mut prepared = Vec::new();
        let mut fonts = Vec::new();
        let mut links = Vec::new();
        let mut urls = Vec::new();
        let mut word = 0;
        for run in runs {
            let start = text.len();
            let mut style = run.style.clone();
            style.bold |= heading;
            if let Some(task) = &style.task {
                text.push_str(if task.checked { "☑ " } else { "☐ " });
            }
            let mut cursor = text.len();
            text.push_str(&run.text);
            let range = start..text.len();
            let word_start = word;
            let mut pieces = Vec::new();
            if !style.code && !style.math && style.link.is_none() {
                for piece in run.text.split_inclusive(char::is_whitespace) {
                    let index = (!piece.trim().is_empty()).then(|| {
                        let index = word;
                        word += 1;
                        index
                    });
                    pieces.push((cursor..cursor + piece.len(), index));
                    cursor += piece.len();
                }
            }
            if style.code || style.math {
                fonts.push((range.clone(), crate::fonts::mono().into()));
            }
            if let Some(url) = &style.link {
                links.push(range.clone());
                urls.push(url.clone());
            }
            prepared.push(PreparedRun {
                range,
                style,
                word_start,
                words: word - word_start,
                pieces,
            });
        }
        Self {
            text: text.into(),
            runs: prepared,
            fonts,
            links,
            urls,
        }
    }
}

pub(super) struct PreparedCell {
    /// Where the cell starts in its table part's selection text.
    pub offset: usize,
    pub inline: Option<PreparedInline>,
}
pub(super) fn table_cells(cells: &[Vec<Vec<InlineRun>>]) -> Vec<Vec<PreparedCell>> {
    let mut offset = 0;
    cells
        .iter()
        .map(|row| {
            let prepared = row
                .iter()
                .map(|cell| {
                    let prepared = PreparedCell {
                        offset,
                        inline: (!cell.iter().any(|run| run.style.code))
                            .then(|| PreparedInline::new(cell, false)),
                    };
                    offset += runs_text(cell).len() + 1;
                    prepared
                })
                .collect();
            if row.is_empty() {
                offset += 1;
            }
            prepared
        })
        .collect()
}

pub(crate) struct PreparedRow {
    pub row: Arc<MarkdownRow>,
    pub selection: SharedString,
    pub(super) inline: Option<PreparedInline>,
    pub(super) cells: Vec<Vec<PreparedCell>>,
    /// Shared by every part of one code fence or table, so they scroll
    /// sideways together.
    pub scroll: Option<ScrollHandle>,
}
struct Search {
    at: usize,
    query: String,
    matcher: LiteralMatcher,
}
struct Entry {
    source: Arc<MarkdownRow>,
    prepared: Rc<PreparedRow>,
    frame: u64,
    bytes: usize,
}
/// How a host names its rows to the cache.
pub(crate) trait CacheKey: Copy + Eq + Hash {
    /// The source message the row belongs to, which a search match names.
    fn message(self) -> usize;
    /// The key of the row that opens the block `chunk` parts above this one.
    fn block_start(self, chunk: usize) -> Self;
}

/// How markdown file links and file chips are resolved when preparing rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum FileLinks {
    #[default]
    None,
    /// Mono chats: make inline file chips clickable without baking `$HOME`
    /// into relative targets; the link handler resolves them within the Mono's
    /// allowed roots.
    Relative,
    /// Regular chats: resolve relative links against uniquely touched files
    /// first (`#986`), falling back to `base`.
    Base {
        base: String,
        touched: Arc<[std::path::PathBuf]>,
    },
}

pub(crate) struct RenderCache<K> {
    entries: HashMap<K, Entry>,
    frame: u64,
    links: FileLinks,
    search: Option<Search>,
    scrolls: HashMap<K, (ScrollHandle, u64)>,
}
impl<K> Default for RenderCache<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            frame: 0,
            links: FileLinks::None,
            search: None,
            scrolls: HashMap::new(),
        }
    }
}
const CACHE_ROWS: usize = crate::memory_policy::MARKDOWN_ROWS;
const CACHE_BYTES: usize = crate::memory_policy::MARKDOWN_BYTES;
fn runs_bytes(runs: &[InlineRun]) -> usize {
    std::mem::size_of_val(runs)
        + runs
            .iter()
            .map(|run| run.text.capacity() + run.style.link.as_ref().map_or(0, String::capacity))
            .sum::<usize>()
}
fn row_bytes(row: &MarkdownRow) -> usize {
    std::mem::size_of::<MarkdownRow>()
        + row.marker.as_ref().map_or(0, String::capacity)
        + match &row.part {
            Part::Text { runs, .. } => runs_bytes(runs),
            Part::Table { cells, align, .. } => {
                cells
                    .iter()
                    .flatten()
                    .map(|runs| runs_bytes(runs))
                    .sum::<usize>()
                    + std::mem::size_of_val(align.as_slice())
            }
            Part::Math(text) => text.capacity(),
            _ => 0,
        }
}
fn inline_bytes(inline: &PreparedInline) -> usize {
    inline.text.len()
        + inline.runs.capacity() * std::mem::size_of::<PreparedRun>()
        + inline
            .runs
            .iter()
            .map(|run| {
                run.pieces.capacity() * std::mem::size_of::<(Range<usize>, Option<usize>)>()
                    + run.style.link.as_ref().map_or(0, String::capacity)
            })
            .sum::<usize>()
        + inline.urls.iter().map(String::capacity).sum::<usize>()
        + inline.fonts.capacity() * std::mem::size_of::<(Range<usize>, SharedString)>()
        + inline.links.capacity() * std::mem::size_of::<Range<usize>>()
}
impl<K: CacheKey> RenderCache<K> {
    pub fn retained_bytes(&self) -> usize {
        self.entries.values().map(|entry| entry.bytes).sum()
    }
    pub fn begin_frame(&mut self, base: &Option<String>, search: &Option<(usize, String)>) {
        let links = match base {
            Some(base) => FileLinks::Base {
                base: base.clone(),
                touched: Arc::from([]),
            },
            None => FileLinks::None,
        };
        self.begin_frame_with_links(&links, search);
    }
    pub fn begin_frame_with_links(
        &mut self,
        links: &FileLinks,
        search: &Option<(usize, String)>,
    ) {
        let same_search = match (&self.search, search) {
            (Some(old), Some((at, query))) => old.at == *at && old.query == *query,
            (None, None) => true,
            _ => false,
        };
        if &self.links != links || !same_search {
            self.entries.clear();
            self.links = links.clone();
        }
        if !same_search {
            self.search = search.as_ref().map(|(at, query)| Search {
                at: *at,
                query: query.clone(),
                matcher: LiteralMatcher::new(query),
            });
        }
        let previous = self.frame;
        self.entries.retain(|_, entry| entry.frame == previous);
        self.scrolls.retain(|_, (_, frame)| *frame == previous);
        self.frame = self.frame.wrapping_add(1);
    }
    /// The search query, and whether the message starting at `message`
    /// holds its current match.
    pub fn search_for(&self, message: usize) -> Option<(&LiteralMatcher, bool)> {
        self.search
            .as_ref()
            .map(|search| (&search.matcher, search.at == message))
    }
    /// The parts of one block are consecutive rows, so the block is named by
    /// its message and its first part's ordinal.
    fn scroll(&mut self, key: K, part: &Part, held: Option<&ScrollHandle>) -> Option<ScrollHandle> {
        let chunk = match part {
            Part::Code { lines, .. } => lines.start / PART_LINES,
            Part::Table { chunk, .. } => *chunk,
            _ => return None,
        };
        let frame = self.frame;
        let (handle, touched) = self
            .scrolls
            .entry(key.block_start(chunk))
            .or_insert_with(|| (held.cloned().unwrap_or_default(), frame));
        *touched = frame;
        Some(handle.clone())
    }
    pub fn get(&mut self, key: K, source: &Arc<MarkdownRow>) -> Rc<PreparedRow> {
        if let Some(entry) = self.entries.get_mut(&key)
            && (Arc::ptr_eq(&entry.source, source) || entry.source == *source)
        {
            entry.frame = self.frame;
            let prepared = entry.prepared.clone();
            self.scroll(key, &prepared.row.part, prepared.scroll.as_ref());
            return prepared;
        }
        if self.entries.len() >= CACHE_ROWS {
            // A large layout probe must not retain the whole transcript.
            self.entries.retain(|_, entry| entry.frame == self.frame);
            if self.entries.len() >= CACHE_ROWS {
                self.entries.clear();
            }
        }
        let row = if self.links != FileLinks::None || self.search.is_some() {
            let mut row = (**source).clone();
            if self.links != FileLinks::None {
                resolve_file_links_with(&mut row, &self.links);
            }
            if let Some((matcher, current)) = self.search_for(key.message()) {
                mark_row(&mut row, matcher, current);
            }
            Arc::new(row)
        } else {
            source.clone()
        };
        let inline = match &row.part {
            Part::Text { runs, heading } if !runs.iter().any(|run| run.style.code) => {
                Some(PreparedInline::new(runs, *heading > 0))
            }
            _ => None,
        };
        let cells = match &row.part {
            Part::Table { cells, .. } => table_cells(cells),
            _ => Vec::new(),
        };
        let prepared = Rc::new(PreparedRow {
            selection: selection_text(&row).into(),
            scroll: self.scroll(key, &row.part, None),
            row,
            inline,
            cells,
        });
        let bytes = std::mem::size_of::<Entry>()
            + prepared.selection.len()
            + prepared.inline.as_ref().map_or(0, inline_bytes)
            + prepared
                .cells
                .iter()
                .flatten()
                .map(|cell| {
                    std::mem::size_of::<PreparedCell>()
                        + cell.inline.as_ref().map_or(0, inline_bytes)
                })
                .sum::<usize>()
            + if Arc::ptr_eq(source, &prepared.row) {
                0
            } else {
                row_bytes(&prepared.row)
            };
        if bytes > CACHE_BYTES {
            return prepared;
        }
        if self.retained_bytes() + bytes > CACHE_BYTES {
            self.entries.clear();
        }
        self.entries.insert(
            key,
            Entry {
                source: source.clone(),
                prepared: prepared.clone(),
                frame: self.frame,
                bytes,
            },
        );
        prepared
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct RowKey {
        at: usize,
        part: usize,
    }
    impl RowKey {
        fn prose(at: usize, part: usize) -> Self {
            Self { at, part }
        }
    }
    impl CacheKey for RowKey {
        fn message(self) -> usize {
            self.at
        }
        fn block_start(self, chunk: usize) -> Self {
            Self::prose(self.at, self.part.saturating_sub(chunk))
        }
    }

    fn row(text: &str) -> Arc<MarkdownRow> {
        Arc::new(
            rows(&Block::Paragraph {
                runs: vec![InlineRun {
                    text: text.into(),
                    style: Default::default(),
                }],
            })
            .remove(0),
        )
    }

    fn first_row(text: &str) -> MarkdownRow {
        crate::markdown_model::parse_full(text)
            .blocks
            .iter()
            .flat_map(|block| rows(&block.block))
            .next()
            .unwrap()
    }

    #[test]
    fn prepared_text_is_reused_then_released_and_content_changes_invalidate_it() {
        let mut cache = RenderCache::<RowKey>::default();
        cache.begin_frame(&None, &None);
        let source = row("already here café");
        let first = cache.get(RowKey::prose(1, 0), &source);
        assert_eq!(&*first.inline.as_ref().unwrap().text, "already here café");
        cache.begin_frame(&None, &None);
        assert!(Rc::ptr_eq(&first, &cache.get(RowKey::prose(1, 0), &source)));
        let changed = cache.get(RowKey::prose(1, 0), &row("new text"));
        assert!(!Rc::ptr_eq(&first, &changed));
        cache.begin_frame(&None, &None);
        cache.begin_frame(&None, &None);
        assert!(
            !Rc::ptr_eq(&changed, &cache.get(RowKey::prose(1, 0), &source)),
            "a row unused for two frames is prepared again"
        );
    }

    #[test]
    fn prepared_cache_respects_memory_and_row_limits_and_resolves_new_searches() {
        let mut cache = RenderCache::<RowKey>::default();
        cache.begin_frame(&None, &None);
        for n in 0..500 {
            cache.get(RowKey::prose(n, 0), &row(&"many words ".repeat(150)));
            assert!(cache.entries.len() <= CACHE_ROWS);
            assert!(cache.retained_bytes() <= CACHE_BYTES);
        }
        cache.begin_frame(&None, &Some((2, "café".into())));
        let prepared = cache.get(RowKey::prose(2, 0), &row("read café"));
        assert!(
            prepared
                .inline
                .as_ref()
                .unwrap()
                .runs
                .iter()
                .any(|run| run.style.search == Some(true))
        );
    }

    #[test]
    fn the_search_query_is_compiled_once_and_again_only_when_it_changes() {
        let mut cache = RenderCache::<RowKey>::default();
        let search = Some((3, "needle".to_owned()));
        cache.begin_frame(&None, &search);
        let first: *const LiteralMatcher = cache.search_for(3).unwrap().0;
        assert!(cache.search_for(3).unwrap().1);
        assert!(!cache.search_for(4).unwrap().1);
        cache.begin_frame(&None, &search);
        assert!(std::ptr::eq(first, cache.search_for(3).unwrap().0));
        cache.begin_frame(&None, &Some((3, "other".into())));
        assert_eq!(
            cache.search_for(3).unwrap().0.ranges("an other one"),
            vec![3..8]
        );
        cache.begin_frame(&None, &None);
        assert!(cache.search_for(3).is_none());
    }

    #[test]
    fn the_parts_of_one_block_share_a_sideways_scroll() {
        let code = "let wide = 1;\n".repeat(PART_LINES * 2);
        let parts: Vec<_> = rows(&Block::CodeBlock {
            language: Some("rust".into()),
            code: code.clone(),
        })
        .into_iter()
        .map(Arc::new)
        .collect();
        assert_eq!(parts.len(), 2);
        let mut cache = RenderCache::<RowKey>::default();
        cache.begin_frame(&None, &None);
        let first = cache
            .get(RowKey::prose(1, 0), &parts[0])
            .scroll
            .clone()
            .unwrap();
        let second = cache
            .get(RowKey::prose(1, 1), &parts[1])
            .scroll
            .clone()
            .unwrap();
        first.set_offset(gpui::point(gpui::px(-40.), gpui::px(0.)));
        assert_eq!(second.offset().x, gpui::px(-40.));
        // Another block has its own, and the shared one outlives a rebuild of
        // the streaming fence.
        let other = cache
            .get(RowKey::prose(9, 0), &parts[0])
            .scroll
            .clone()
            .unwrap();
        assert_eq!(other.offset().x, gpui::px(0.));
        cache.begin_frame(&None, &None);
        let rebuilt = rows(&Block::CodeBlock {
            language: Some("rust".into()),
            code: code + "more\n",
        });
        let again = cache.get(RowKey::prose(1, 0), &Arc::new(rebuilt[0].clone()));
        assert_eq!(again.scroll.as_ref().unwrap().offset().x, gpui::px(-40.));
    }

    #[test]
    fn cached_table_parts_prepare_their_cells_once() {
        let row = Arc::new(first_row("| a | **b** |\n|---|---|\n| c | d |\n"));
        let mut cache = RenderCache::<RowKey>::default();
        cache.begin_frame(&None, &None);
        let prepared = cache.get(RowKey::prose(1, 0), &row);
        let Part::Table { cells, .. } = &prepared.row.part else {
            panic!("a table part")
        };
        for (row, prepared_row) in cells.iter().zip(&prepared.cells) {
            for (cell, prepared_cell) in row.iter().zip(prepared_row) {
                assert!(prepared.selection[prepared_cell.offset..].starts_with(&runs_text(cell)));
            }
        }
        let count = || PREPARED.with(std::cell::Cell::get);
        let before = count();
        for _ in 0..3 {
            let _ = body(
                &prepared.row,
                "t".into(),
                Tone::Normal,
                None,
                None,
                Some(&prepared),
            );
        }
        assert_eq!(count(), before, "rendering reuses the prepared cells");
        let _ = body(&row, "t".into(), Tone::Normal, None, None, None);
        assert_eq!(count(), before + 4, "an uncached table prepares each cell");
    }
}
