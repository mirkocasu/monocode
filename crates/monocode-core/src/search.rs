//! SearchView.tsx/appSearch.ts: fuzzy titles and paths, literal message/content
//! matches, stable identities, and the same per-scope ordering and limits.
pub mod project;
use crate::{
    files::ProjectFile,
    store::Session,
    transcript::{message_end, message_text, Role, Row},
};
use std::{
    collections::HashMap,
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
pub fn project_name(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_owned()
}
/// Port of shared/lib/fuzzy.ts. Positions are native UTF-8 byte ranges.
pub fn fuzzy(query: &str, text: &str) -> Option<(i64, Vec<Range<usize>>)> {
    let chars: Vec<_> = text
        .char_indices()
        .flat_map(|(at, ch)| ch.to_lowercase().map(move |lower| (at, ch, lower)))
        .collect();
    let mut score = 0;
    let mut ranges = Vec::new();
    for token in query.split_whitespace() {
        let needle: Vec<_> = token.chars().flat_map(char::to_lowercase).collect();
        let mut qi = 0;
        let mut consecutive = 0;
        for (ix, &(at, ch, lower)) in chars.iter().enumerate() {
            if qi == needle.len() {
                break;
            }
            if lower != needle[qi] {
                consecutive = 0;
                continue;
            }
            consecutive += 1;
            score += 1 + consecutive * 4;
            if ix == 0 || "/\\-_. ".contains(chars[ix - 1].1) {
                score += 14;
            } else if ch.is_ascii_uppercase() && !chars[ix - 1].1.is_ascii_uppercase() {
                score += 10;
            }
            ranges.push(at..at + ch.len_utf8());
            qi += 1;
        }
        if qi != needle.len() {
            return None;
        }
        score -= chars.len() as i64 - needle.len() as i64;
    }
    ranges.sort_by_key(|r| r.start);
    ranges.dedup();
    Some((score, ranges))
}
pub fn titles(rows: &[Session], query: &str) -> Vec<Hit> {
    if query.trim().is_empty() {
        return vec![];
    }
    rows.iter()
        .filter_map(|s| {
            let title = crate::session_title::display_title(&s.title, &s.provider);
            let (score, highlights) = fuzzy(query, title)?;
            Some(Hit {
                id: format!("conversation:{}", s.id),
                target: Target::Conversation(s.id),
                title: title.into(),
                meta: project_name(&s.cwd),
                provider: s.provider.clone(),
                highlights,
                score: score + recency(s.updated_at),
                updated_at: s.updated_at,
            })
        })
        .collect()
}
pub fn projects(paths: &[String], query: &str) -> Vec<Hit> {
    paths
        .iter()
        .filter_map(|path| {
            let title = project_name(path);
            let (score, highlights) = if let Some((s, h)) = fuzzy(query, &title) {
                (s + 80, h)
            } else {
                (fuzzy(query, path)?.0, vec![])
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
pub fn filenames(files: &[ProjectFile], query: &str, recent: &[String]) -> Vec<Hit> {
    let mut hits: Vec<_> = files
        .iter()
        .filter_map(|f| {
            let (mut score, highlights) = if let Some((s, h)) = fuzzy(query, &f.name) {
                (s + 400, h)
            } else {
                (fuzzy(query, &f.relative)?.0, vec![])
            };
            if let Some(ix) = recent.iter().position(|p| p == &f.path) {
                score += (30 - ix.min(30)) as i64 * 8;
            }
            Some(Hit {
                id: format!("file:{}", f.path),
                target: Target::File {
                    path: f.path.clone(),
                    location: None,
                },
                title: f.name.clone(),
                meta: f.relative.clone(),
                provider: String::new(),
                highlights,
                score,
                updated_at: 0,
            })
        })
        .collect();
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(a.meta.len().cmp(&b.meta.len()))
            .then(a.meta.cmp(&b.meta))
    });
    hits.truncate(40);
    hits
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
