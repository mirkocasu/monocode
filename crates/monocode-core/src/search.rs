//! SearchView.tsx/appSearch.ts: fuzzy titles and paths, literal message/content
//! matches, stable identities, and the same per-scope ordering and limits.
pub mod project;
use crate::{
    files::{IndexedFile, ProjectFile, ProjectIndex},
    store::Session,
    transcript::{message_end, message_text, Role, Row},
};
use std::{
    collections::{BinaryHeap, HashMap},
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    All,
    Conversations,
    Files,
    Projects,
}
impl Scope {
    pub const ALL: [(Self, &'static str); 4] = [
        (Self::All, "All"),
        (Self::Conversations, "Conversations"),
        (Self::Files, "Files"),
        (Self::Projects, "Projects"),
    ];
    pub fn sessions(self) -> bool {
        matches!(self, Self::All | Self::Conversations)
    }
    pub fn files(self) -> bool {
        matches!(self, Self::All | Self::Files)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Conversation(i64),
    Message {
        session: i64,
        row: usize,
    },
    File {
        path: String,
        location: Option<(u32, u32)>,
    },
    Project(String),
}
#[derive(Clone, Debug)]
pub struct Hit {
    pub id: String,
    pub target: Target,
    pub title: String,
    pub meta: String,
    pub provider: String,
    pub highlights: Vec<Range<usize>>,
    pub score: i64,
    pub updated_at: u64,
}
impl Hit {
    fn group(&self) -> usize {
        match self.target {
            Target::Conversation(_) => 0,
            Target::Message { .. } => 1,
            Target::File { location: None, .. } => 2,
            Target::File {
                location: Some(_), ..
            } => 3,
            Target::Project(_) => 4,
        }
    }
}
pub fn grouped(lists: impl IntoIterator<Item = Hit>, scope: Scope) -> Vec<Hit> {
    let mut unique: HashMap<String, Hit> = HashMap::new();
    for hit in lists {
        if unique.get(&hit.id).is_none_or(|old| hit.score > old.score) {
            unique.insert(hit.id.clone(), hit);
        }
    }
    let mut groups: [Vec<Hit>; 5] = Default::default();
    for hit in unique.into_values() {
        groups[hit.group()].push(hit);
    }
    for (ix, group) in groups.iter_mut().enumerate() {
        group.sort_by(|a, b| {
            if ix == 3 {
                a.id.cmp(&b.id)
            } else {
                b.score
                    .cmp(&a.score)
                    .then(b.updated_at.cmp(&a.updated_at))
                    .then(a.meta.cmp(&b.meta))
                    .then(a.id.cmp(&b.id))
            }
        });
    }
    let limits = match scope {
        Scope::All => [8, 8, 10, 12, 6],
        Scope::Conversations => [24, 24, 0, 0, 0],
        Scope::Files => [0, 0, 40, 48, 0],
        Scope::Projects => [0, 0, 0, 0, 24],
    };
    groups
        .into_iter()
        .zip(limits)
        .flat_map(|(mut g, n)| {
            g.truncate(n);
            g
        })
        .collect()
}
pub fn recency(updated: u64) -> i64 {
    if updated == 0 {
        return 0;
    }
    let week = 7 * 24 * 60 * 60 * 1000;
    (24. * (1. - (crate::time::now_ms().saturating_sub(updated).min(week) as f64 / week as f64)))
        .round() as i64
}
fn is_boundary_byte(b: u8) -> bool {
    matches!(b, b'/' | b'\\' | b'-' | b'_' | b'.' | b' ')
}

fn is_boundary_char(ch: char) -> bool {
    matches!(ch, '/' | '\\' | '-' | '_' | '.' | ' ')
}

/// Pre-parsed, lowercased fuzzy query shared across all candidate checks in a search.
pub struct FuzzyQuery {
    tokens: Vec<Vec<char>>,
    ascii_tokens: Option<Vec<Vec<u8>>>,
}

impl FuzzyQuery {
    pub fn new(query: &str) -> Self {
        let mut tokens: Vec<Vec<char>> = Vec::new();
        let mut ascii = true;
        for token in query.split_whitespace() {
            if !token.is_ascii() {
                ascii = false;
            }
            tokens.push(token.chars().flat_map(char::to_lowercase).collect());
        }
        let ascii_tokens = ascii.then(|| {
            tokens
                .iter()
                .map(|t| t.iter().map(|&c| c as u8).collect())
                .collect()
        });
        Self {
            tokens,
            ascii_tokens,
        }
    }

    pub fn score(&self, text: &str) -> Option<i64> {
        self.score_internal(text, None)
    }

    pub fn score_prelowercased(&self, text: &str, text_lower: &str) -> Option<i64> {
        if self.tokens.is_empty() {
            return Some(0);
        }
        if text.is_ascii() {
            if let Some(ascii_tokens) = &self.ascii_tokens {
                return self.score_ascii(text.as_bytes(), ascii_tokens, None);
            }
        }
        for needle in &self.tokens {
            let mut qi = 0;
            for ch in text_lower.chars() {
                if ch == needle[qi] {
                    qi += 1;
                    if qi == needle.len() {
                        break;
                    }
                }
            }
            if qi != needle.len() {
                return None;
            }
        }
        self.score_internal(text, None)
    }

    pub fn score_with_ranges(&self, text: &str) -> Option<(i64, Vec<Range<usize>>)> {
        let mut ranges = Vec::new();
        let score = self.score_internal(text, Some(&mut ranges))?;
        ranges.sort_by_key(|r| r.start);
        ranges.dedup();
        Some((score, ranges))
    }

    fn score_ascii(
        &self,
        bytes: &[u8],
        ascii_tokens: &[Vec<u8>],
        mut ranges: Option<&mut Vec<Range<usize>>>,
    ) -> Option<i64> {
        let mut score = 0i64;
        for needle in ascii_tokens {
            if bytes.len() < needle.len() {
                return None;
            }
            let mut qi = 0;
            let mut consecutive = 0i64;
            for (ix, &b) in bytes.iter().enumerate() {
                if qi == needle.len() {
                    break;
                }
                if b.to_ascii_lowercase() != needle[qi] {
                    consecutive = 0;
                    continue;
                }
                consecutive += 1;
                score += 1 + consecutive * 4;
                if ix == 0 || is_boundary_byte(bytes[ix - 1]) {
                    score += 14;
                } else if b.is_ascii_uppercase() && !bytes[ix - 1].is_ascii_uppercase() {
                    score += 10;
                }
                if let Some(out) = ranges.as_deref_mut() {
                    out.push(ix..ix + 1);
                }
                qi += 1;
            }
            if qi != needle.len() {
                return None;
            }
            score -= bytes.len() as i64 - needle.len() as i64;
        }
        Some(score)
    }

    fn score_internal(
        &self,
        text: &str,
        mut ranges: Option<&mut Vec<Range<usize>>>,
    ) -> Option<i64> {
        if self.tokens.is_empty() {
            return Some(0);
        }
        if text.is_ascii() {
            if let Some(ascii_tokens) = &self.ascii_tokens {
                return self.score_ascii(text.as_bytes(), ascii_tokens, ranges);
            }
        }

        let mut total_lower_chars: Option<usize> = None;
        let mut score = 0i64;
        for needle in &self.tokens {
            let mut qi = 0;
            let mut consecutive = 0i64;
            let mut prev_ch: Option<char> = None;
            let mut lower_count = 0usize;
            for (at, ch) in text.char_indices() {
                if ch.is_ascii() {
                    lower_count += 1;
                    if qi < needle.len() {
                        if ch.to_ascii_lowercase() == needle[qi] {
                            consecutive += 1;
                            score += 1 + consecutive * 4;
                            if prev_ch.is_none_or(is_boundary_char) {
                                score += 14;
                            } else if ch.is_ascii_uppercase()
                                && prev_ch.is_some_and(|p| !p.is_ascii_uppercase())
                            {
                                score += 10;
                            }
                            if let Some(out) = ranges.as_deref_mut() {
                                out.push(at..at + 1);
                            }
                            qi += 1;
                            if qi == needle.len() && total_lower_chars.is_some() {
                                break;
                            }
                        } else {
                            consecutive = 0;
                        }
                    }
                    prev_ch = Some(ch);
                } else {
                    for lower in ch.to_lowercase() {
                        lower_count += 1;
                        if qi < needle.len() {
                            if lower == needle[qi] {
                                consecutive += 1;
                                score += 1 + consecutive * 4;
                                if prev_ch.is_none_or(is_boundary_char) {
                                    score += 14;
                                } else if ch.is_ascii_uppercase()
                                    && prev_ch.is_some_and(|p| !p.is_ascii_uppercase())
                                {
                                    score += 10;
                                }
                                if let Some(out) = ranges.as_deref_mut() {
                                    out.push(at..at + ch.len_utf8());
                                }
                                qi += 1;
                            } else {
                                consecutive = 0;
                            }
                        }
                        prev_ch = Some(ch);
                    }
                    if qi == needle.len() && total_lower_chars.is_some() {
                        break;
                    }
                }
            }
            if qi != needle.len() {
                return None;
            }
            let total = *total_lower_chars.get_or_insert(lower_count);
            score -= total as i64 - needle.len() as i64;
        }
        Some(score)
    }
}

/// Port of shared/lib/fuzzy.ts. Positions are native UTF-8 byte ranges.
pub fn fuzzy(query: &str, text: &str) -> Option<(i64, Vec<Range<usize>>)> {
    FuzzyQuery::new(query).score_with_ranges(text)
}

pub fn fuzzy_score(query: &str, text: &str) -> Option<i64> {
    FuzzyQuery::new(query).score(text)
}

pub fn titles(rows: &[Session], query: &str) -> Vec<Hit> {
    if query.trim().is_empty() {
        return vec![];
    }
    let fq = FuzzyQuery::new(query);
    rows.iter()
        .filter_map(|s| {
            let title = crate::session_title::display_title(&s.title, &s.provider);
            let (score, highlights) = fq.score_with_ranges(title)?;
            Some(Hit {
                id: format!("conversation:{}", s.id),
                target: Target::Conversation(s.id),
                title: title.into(),
                meta: crate::util::paths::basename(&s.cwd),
                provider: s.provider.clone(),
                highlights,
                score: score + recency(s.updated_at),
                updated_at: s.updated_at,
            })
        })
        .collect()
}
pub fn projects(paths: &[String], query: &str) -> Vec<Hit> {
    let fq = FuzzyQuery::new(query);
    paths
        .iter()
        .filter_map(|path| {
            let title = crate::util::paths::basename(path);
            let (score, highlights) = if let Some((s, h)) = fq.score_with_ranges(&title) {
                (s + 80, h)
            } else {
                (fq.score(path)?, vec![])
            };
            Some(Hit {
                id: format!("project:{path}"),
                target: Target::Project(path.clone()),
                title,
                meta: crate::util::paths::tilde(path),
                provider: String::new(),
                highlights,
                score,
                updated_at: 0,
            })
        })
        .collect()
}

struct HeapItem<'a, T> {
    item: &'a T,
    score: i64,
    relative: &'a str,
}

impl<T> HeapItem<'_, T> {
    fn cmp_worst(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| self.relative.len().cmp(&other.relative.len()))
            .then_with(|| self.relative.cmp(other.relative))
    }
}

impl<T> PartialEq for HeapItem<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_worst(other) == std::cmp::Ordering::Equal
    }
}
impl<T> Eq for HeapItem<'_, T> {}
impl<T> PartialOrd for HeapItem<'_, T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl<T> Ord for HeapItem<'_, T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.cmp_worst(other)
    }
}

fn recent_boosts<'a>(recent: &'a [String], root: Option<&str>) -> HashMap<&'a str, i64> {
    if recent.is_empty() {
        return HashMap::new();
    }
    let mut map = HashMap::with_capacity(recent.len());
    let root = root.map(|r| r.trim_end_matches('/'));
    for (ix, path) in recent.iter().enumerate() {
        let boost = (30 - ix.min(30)) as i64 * 8;
        if let Some(root) = root {
            if root.is_empty() {
                map.entry(path.as_str()).or_insert(boost);
            } else if let Some(rel) = path.strip_prefix(root).and_then(|s| s.strip_prefix('/')) {
                map.entry(rel).or_insert(boost);
            } else {
                map.entry(path.as_str()).or_insert(boost);
            }
        } else {
            map.entry(path.as_str()).or_insert(boost);
        }
    }
    map
}

fn rank_top_files<'a, T>(
    items: &'a [T],
    fq: &FuzzyQuery,
    limit: usize,
    cancel: Option<&AtomicBool>,
    score_item: impl Fn(&'a T, &FuzzyQuery) -> Option<(i64, &'a str)>,
    recent_boost: impl Fn(&T) -> i64,
) -> Vec<(&'a T, i64)> {
    if limit == 0 || items.is_empty() || cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Vec::new();
    }
    let mut heap: BinaryHeap<HeapItem<'a, T>> = BinaryHeap::with_capacity(limit);
    for (ix, item) in items.iter().enumerate() {
        if (ix & 255) == 0 && cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Vec::new();
        }
        let Some((base, relative)) = score_item(item, fq) else {
            continue;
        };
        let candidate = HeapItem {
            item,
            score: base + recent_boost(item),
            relative,
        };
        if heap.len() < limit {
            heap.push(candidate);
        } else if let Some(mut worst) = heap.peek_mut() {
            if candidate.cmp_worst(&worst) == std::cmp::Ordering::Less {
                *worst = candidate;
            }
        }
    }
    let mut winners = heap.into_vec();
    winners.sort_unstable_by(|a, b| a.cmp_worst(b));
    winners.into_iter().map(|w| (w.item, w.score)).collect()
}

/// Rank files from the shared per-root index using the single unified fuzzy
/// ranker, keeping only the top `limit` winners without sorting all candidates.
pub fn rank_files<'a>(
    index: &'a ProjectIndex,
    query: &str,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Vec<&'a IndexedFile> {
    let fq = FuzzyQuery::new(query);
    rank_top_files(
        index.files(),
        &fq,
        limit,
        cancel,
        |f, fq| {
            let s = fq
                .score_prelowercased(f.name(), f.name_lower())
                .map(|s| s + 400)
                .or_else(|| fq.score_prelowercased(f.relative(), f.relative_lower()))?;
            Some((s, f.relative()))
        },
        |_| 0,
    )
    .into_iter()
    .map(|(file, _)| file)
    .collect()
}

/// Build search [`Hit`]s for the top `limit` matching files in `index`.
pub fn file_hits(
    index: &ProjectIndex,
    query: &str,
    recent: &[String],
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Vec<Hit> {
    let fq = FuzzyQuery::new(query);
    let recent = recent_boosts(recent, Some(index.root()));
    rank_top_files(
        index.files(),
        &fq,
        limit,
        cancel,
        |f, fq| {
            let s = fq
                .score_prelowercased(f.name(), f.name_lower())
                .map(|s| s + 400)
                .or_else(|| fq.score_prelowercased(f.relative(), f.relative_lower()))?;
            Some((s, f.relative()))
        },
        |f| recent.get(f.relative()).copied().unwrap_or(0),
    )
    .into_iter()
    .map(|(f, score)| {
        let path = index.full_path(f);
        let highlights = fq
            .score_with_ranges(f.name())
            .map(|(_, h)| h)
            .unwrap_or_default();
        Hit {
            id: format!("file:{path}"),
            target: Target::File {
                path,
                location: None,
            },
            title: f.name().to_owned(),
            meta: f.relative().to_owned(),
            provider: String::new(),
            highlights,
            score,
            updated_at: 0,
        }
    })
    .collect()
}

pub fn filenames(files: &[ProjectFile], query: &str, recent: &[String]) -> Vec<Hit> {
    let fq = FuzzyQuery::new(query);
    let recent = recent_boosts(recent, None);
    rank_top_files(
        files,
        &fq,
        40,
        None,
        |f, fq| {
            let s = fq
                .score(&f.name)
                .map(|s| s + 400)
                .or_else(|| fq.score(&f.relative))?;
            Some((s, f.relative.as_str()))
        },
        |f| recent.get(f.path.as_str()).copied().unwrap_or(0),
    )
    .into_iter()
    .map(|(f, score)| Hit {
        id: format!("file:{}", f.path),
        target: Target::File {
            path: f.path.clone(),
            location: None,
        },
        title: f.name.clone(),
        meta: f.relative.clone(),
        provider: String::new(),
        highlights: fq
            .score_with_ranges(&f.name)
            .map(|(_, h)| h)
            .unwrap_or_default(),
        score,
        updated_at: 0,
    })
    .collect()
}
/// A search regex, counted in tests so they can see how often one is built.
pub(crate) fn compile(pattern: &str, case_insensitive: bool) -> Option<regex::Regex> {
    #[cfg(test)]
    COMPILED.with(|compiled| compiled.set(compiled.get() + 1));
    regex::RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
        .ok()
}

#[cfg(test)]
thread_local! {
    static COMPILED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Regexes this thread has built.
#[cfg(test)]
pub(crate) fn compiled() -> usize {
    COMPILED.with(std::cell::Cell::get)
}

/// A case-insensitive literal query, compiled once for many texts.
pub struct LiteralMatcher(Option<regex::Regex>);
impl LiteralMatcher {
    pub fn new(query: &str) -> Self {
        Self(if query.is_empty() {
            None
        } else {
            compile(&regex::escape(query), true)
        })
    }
    pub fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        self.0.as_ref().map_or_else(Vec::new, |regex| {
            regex.find_iter(text).map(|m| m.range()).collect()
        })
    }
    fn first(&self, text: &str) -> Option<Range<usize>> {
        self.0.as_ref()?.find(text).map(|m| m.range())
    }
    /// An empty query is found everywhere.
    fn is_match(&self, text: &str) -> bool {
        self.0.as_ref().is_none_or(|regex| regex.is_match(text))
    }
}
pub fn literal_ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    LiteralMatcher::new(query).ranges(text)
}
pub fn snippet(text: &str, matcher: &LiteralMatcher) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<_> = compact
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(compact.len()))
        .collect();
    let found = matcher.first(&compact);
    let (start, end) = if let Some(found) = found {
        let from = chars
            .partition_point(|&i| i < found.start)
            .saturating_sub(42);
        let to = (chars.partition_point(|&i| i < found.end) + 42).min(chars.len() - 1);
        (chars[from], chars[to])
    } else {
        (0, chars[(chars.len() - 1).min(84)])
    };
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        compact[start..end].trim(),
        if end < compact.len() { "…" } else { "" }
    )
}
pub fn message_hit(
    session: &Session,
    row: usize,
    role: &Role,
    text: &str,
    matcher: &LiteralMatcher,
    live: bool,
) -> Option<Hit> {
    if !matches!(role, Role::User | Role::Assistant | Role::Tool) {
        return None;
    }
    let decoded = (*role == Role::Tool)
        .then(|| crate::transcript::decode_tool(text))
        .flatten()
        .map(|tool| {
            let (a, b) = tool.summary();
            format!("{a}\n{b}\n{}\n{}", tool.input, tool.output)
        });
    let text = decoded.as_deref().unwrap_or(text);
    if !matcher.is_match(text) {
        return None;
    }
    let title = snippet(text, matcher);
    Some(Hit {
        id: format!("message:{}:{row}", session.id),
        target: Target::Message {
            session: session.id,
            row,
        },
        highlights: matcher.first(&title).into_iter().collect(),
        title,
        meta: crate::session_title::display_title(&session.title, &session.provider).into(),
        provider: session.provider.clone(),
        score: if live { 20 } else { 16 } + recency(session.updated_at),
        updated_at: session.updated_at,
    })
}
pub fn messages(session: &Session, rows: &[Row], query: &str, cancel: &AtomicBool) -> Vec<Hit> {
    let matcher = LiteralMatcher::new(query);
    let mut hits = vec![];
    let mut start = 0;
    while start < rows.len() && !cancel.load(Ordering::Acquire) {
        let text = message_text(rows, start);
        if let Some(hit) = message_hit(session, start, &rows[start].role, &text, &matcher, true) {
            hits.push(hit);
        }
        start = message_end(rows, start);
    }
    hits
}
pub fn content(matches: Vec<project::SearchMatch>, query: &str) -> Vec<Hit> {
    let matcher = LiteralMatcher::new(query);
    matches
        .into_iter()
        .map(|m| Hit {
            id: format!("content:{}:{:010}:{:010}", m.path, m.line, m.column),
            target: Target::File {
                path: m.path,
                location: Some((m.line, m.column)),
            },
            title: m.preview.trim_end().to_owned(),
            meta: format!("{}:{}", m.relative, m.line),
            provider: String::new(),
            highlights: matcher.first(&m.preview).into_iter().collect(),
            score: 0,
            updated_at: 0,
        })
        .collect()
}

#[cfg(test)]
mod tests;
