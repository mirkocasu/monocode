//! The unified review's diff model and hunk staging. Files are compared line
//! by line (each line with its newline, as git does), then grouped into chunks
//! the way CodeMirror's `Chunk.build` with `presentableDiff` does: changes less
//! than three UTF-16 units apart merge, and chunks cover whole lines.
use similar::{capture_diff_deadline, Algorithm, DiffOp};
use std::{
    fmt,
    ops::Deref,
    sync::Arc,
    time::{Duration, Instant},
};

pub const CONTEXT_DEFAULT: usize = 3;
/// Time budget of the line-level pass.
const LINE_PASS_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineKind {
    Add,
    Del,
    Context,
    Hunk,
}

/// A line's text: a range of the text it was read from, which every line
/// of that text shares, so a diff holds its files' text once.
#[derive(Clone)]
pub struct Text {
    source: Arc<str>,
    start: u32,
    end: u32,
}
impl Text {
    /// `part`, which must be a slice of `source`.
    pub fn within(source: &Arc<str>, part: &str) -> Self {
        let start = (part.as_ptr() as usize).wrapping_sub(source.as_ptr() as usize);
        assert!(
            start <= source.len() && part.len() <= source.len() - start,
            "the text is not part of its source"
        );
        Self {
            source: source.clone(),
            start: offset(start),
            end: offset(start + part.len()),
        }
    }
    pub fn as_str(&self) -> &str {
        &self.source[self.start as usize..self.end as usize]
    }
}
impl Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self {
            end: offset(text.len()),
            source: text.into(),
            start: 0,
        }
    }
}
impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for Text {}
impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}
impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
/// Diffed texts stay far below 4 GiB (`MAX_TEXT_FILE_BYTES`).
fn offset(at: usize) -> u32 {
    u32::try_from(at).expect("diffed text over 4 GiB")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub kind: LineKind,
    pub text: Text,
    pub old_number: Option<u32>,
    pub new_number: Option<u32>,
    /// The change chunk an added or deleted line belongs to; staging that hunk
    /// is addressed by it.
    pub chunk: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Hunk {
        lines: Vec<Line>,
        chunk: Option<usize>,
    },
    Fold {
        id: String,
        lines: Vec<Line>,
    },
}
impl Block {
    pub fn lines(&self) -> &[Line] {
        match self {
            Self::Hunk { lines, .. } | Self::Fold { lines, .. } => lines,
        }
    }
}

/// A diff as the review shows it: each line once, in its block.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct UnifiedFile {
    pub additions: u32,
    pub deletions: u32,
    pub blocks: Vec<Block>,
    /// The ranges each line's `chunk` names, kept so a hunk is staged
    /// exactly as it was shown.
    pub chunks: Vec<Chunk>,
}
impl UnifiedFile {
    pub fn lines(&self) -> impl Iterator<Item = &Line> {
        self.blocks.iter().flat_map(Block::lines)
    }
}

/// The changed range of one hunk, in both files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk(Change);

/// Each line's text is a range of `original` or `current`.
pub fn build_unified_file(original: &Arc<str>, current: &Arc<str>, context: usize) -> UnifiedFile {
    let (lines, chunks) = unified(original, current);
    let additions = lines.iter().filter(|l| l.kind == LineKind::Add).count() as u32;
    let deletions = lines.iter().filter(|l| l.kind == LineKind::Del).count() as u32;
    UnifiedFile {
        additions,
        deletions,
        blocks: fold_unified_lines(lines, context),
        chunks: chunks.into_iter().map(Chunk).collect(),
    }
}

/// The diff's lines, without folding them into blocks.
pub fn unified_lines(original: &Arc<str>, current: &Arc<str>) -> Vec<Line> {
    unified(original, current).0
}

/// Context beyond `context` lines from any change folds away; the rest
/// form hunks, each carrying its first line's chunk.
pub fn fold_unified_lines(lines: Vec<Line>, context: usize) -> Vec<Block> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut visible: Vec<bool> = lines.iter().map(|l| l.kind != LineKind::Context).collect();
    if context > 0 {
        for (index, line) in lines.iter().enumerate() {
            if matches!(line.kind, LineKind::Context | LineKind::Hunk) {
                continue;
            }
            let from = index.saturating_sub(context);
            let to = index.saturating_add(context).min(lines.len() - 1);
            for inner in from..=to {
                if lines[inner].kind == LineKind::Context {
                    visible[inner] = true;
                }
            }
        }
    }
    let hidden: Vec<bool> = lines
        .iter()
        .zip(&visible)
        .map(|(line, visible)| line.kind == LineKind::Context && !visible)
        .collect();
    let mut blocks = Vec::new();
    let mut fold_id = 0;
    let mut lines = lines.into_iter().zip(hidden).peekable();
    while let Some(&(_, fold)) = lines.peek() {
        let mut run = Vec::new();
        while let Some((line, _)) = lines.next_if(|(_, hidden)| *hidden == fold) {
            run.push(line);
        }
        if fold {
            blocks.push(Block::Fold {
                id: format!("fold-{fold_id}"),
                lines: run,
            });
            fold_id += 1;
        } else {
            let chunk = run.iter().find_map(|line| line.chunk);
            blocks.push(Block::Hunk { lines: run, chunk });
        }
    }
    blocks
}

/// `original` with only that chunk of `current` applied.
/// The chunk comes from the diff that was shown: diffing again could split
/// the files differently once the line pass runs out of time.
pub fn stage_chunk(original: &str, current: &str, chunk: Chunk) -> String {
    let old = Doc::new(original);
    let new = Doc::new(current);
    let range = chunk.0;
    // The chunk's lines without their last newline, plus one
    // when the replaced range ends inside the original.
    let mut insert = new.slice(range.from_b, range.from_b.max(range.to_b.saturating_sub(1)));
    if range.from_b != range.to_b && range.to_a <= old.len {
        insert.push('\n');
    }
    let from = old.byte(range.from_a);
    let to = old.byte(range.to_a.min(old.len));
    format!("{}{}{}", &original[..from], insert, &original[to..])
}

/// `path:line`.
pub fn comment_location(path: &str, line: &Line) -> String {
    let number = if line.kind == LineKind::Del {
        line.old_number
    } else {
        line.new_number
    };
    match number {
        Some(n) => format!("{path}:{n}"),
        None => path.to_owned(),
    }
}

/// A quoted line and the comment, for the composer.
pub fn format_comment(path: &str, line: &Line, comment: &str) -> String {
    let body = comment.replace("\r\n", "\n").replace('\r', "\n");
    let body = body.trim();
    if body.is_empty() {
        return String::new();
    }
    let marker = match line.kind {
        LineKind::Add => "+",
        LineKind::Del => "-",
        _ => " ",
    };
    let deleted = if line.kind == LineKind::Del {
        " (deleted line)"
    } else {
        ""
    };
    let location = comment_location(path, line).replace('`', "\\`");
    format!(
        "Diff comment on `{location}`{deleted}:\n\n> {marker}{}\n\n{body}",
        line.text
    )
}

/// Monospace columns: tab stops of 4, wide CJK and emoji 2, marks 0.
pub fn visual_columns(text: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    let mut columns = 0;
    for ch in text.chars() {
        columns += match ch {
            '\t' => 4 - columns % 4,
            c if (c as u32) < 128 => 1,
            c => c.width().unwrap_or(1),
        };
    }
    columns
}

/// CodeMirror's `Text` over `value.split("\n")`, addressed in UTF-16 units.
struct Doc<'a> {
    source: &'a str,
    lines: Vec<&'a str>,
    /// UTF-16 offset of each line's start.
    starts: Vec<usize>,
    /// Byte offset of each line's start.
    bytes: Vec<usize>,
    len: usize,
}
impl<'a> Doc<'a> {
    fn new(source: &'a str) -> Self {
        let lines: Vec<&str> = source.split('\n').collect();
        let mut starts = Vec::with_capacity(lines.len());
        let mut bytes = Vec::with_capacity(lines.len());
        let (mut at, mut byte) = (0, 0);
        for line in &lines {
            starts.push(at);
            bytes.push(byte);
            at += utf16_len(line) + 1;
            byte += line.len() + 1;
        }
        Self {
            source,
            len: at - 1,
            lines,
            starts,
            bytes,
        }
    }
    /// The 0-based line containing `pos`.
    fn line_at(&self, pos: usize) -> usize {
        self.starts
            .partition_point(|start| *start <= pos)
            .saturating_sub(1)
    }
    fn line_to(&self, line: usize) -> usize {
        self.starts[line] + utf16_len(self.lines[line])
    }
    /// The byte offset of a UTF-16 offset.
    fn byte(&self, pos: usize) -> usize {
        let line = self.line_at(pos);
        let mut units = self.starts[line];
        let mut byte = self.bytes[line];
        for ch in self.lines[line].chars() {
            if units >= pos {
                break;
            }
            units += ch.len_utf16();
            byte += ch.len_utf8();
        }
        if units < pos {
            // Past the line's end: its newline.
            byte += 1;
        }
        byte.min(self.source.len())
    }
    fn slice(&self, from: usize, to: usize) -> String {
        self.source[self.byte(from)..self.byte(to.min(self.len))].to_owned()
    }
    /// 1-based numbers and texts of the lines `from..to` touches.
    fn lines_in_range(&self, from: usize, to: usize) -> Vec<(u32, &'a str)> {
        if from >= to || self.len == 0 {
            return Vec::new();
        }
        let end = from.max(to - 1).min(self.len.saturating_sub(1));
        let first = self.line_at(from.min(self.len));
        let last = self.line_at(end);
        (first..=last)
            .map(|i| (i as u32 + 1, self.lines[i]))
            .collect()
    }
}
fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Change {
    from_a: usize,
    to_a: usize,
    from_b: usize,
    to_b: usize,
}

/// Each line with its newline is one symbol; the result maps back to UTF-16
/// offsets.
fn line_changes(old: &Doc, new: &Doc) -> Vec<Change> {
    fn tokens(source: &str) -> Vec<&str> {
        source.split_inclusive('\n').collect()
    }
    fn offsets(tokens: &[&str]) -> Vec<usize> {
        let mut out = Vec::with_capacity(tokens.len() + 1);
        let mut at = 0;
        out.push(0);
        for token in tokens {
            at += utf16_len(token);
            out.push(at);
        }
        out
    }
    let (a, b) = (tokens(old.source), tokens(new.source));
    let (oa, ob) = (offsets(&a), offsets(&b));
    #[cfg(test)]
    LINE_PASSES.with(|passes| passes.set(passes.get() + 1));
    let deadline = Instant::now() + LINE_PASS_TIMEOUT;
    let ops = capture_diff_deadline(
        Algorithm::Myers,
        &a,
        0..a.len(),
        &b,
        0..b.len(),
        Some(deadline),
    );
    let mut changes: Vec<Change> = Vec::new();
    for op in ops {
        let (old_range, new_range) = match op {
            DiffOp::Equal { .. } => continue,
            DiffOp::Delete {
                old_index,
                old_len,
                new_index,
            } => (old_index..old_index + old_len, new_index..new_index),
            DiffOp::Insert {
                old_index,
                new_index,
                new_len,
            } => (old_index..old_index, new_index..new_index + new_len),
            DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => (
                old_index..old_index + old_len,
                new_index..new_index + new_len,
            ),
        };
        let change = Change {
            from_a: oa[old_range.start],
            to_a: oa[old_range.end],
            from_b: ob[new_range.start],
            to_b: ob[new_range.end],
        };
        match changes.last_mut() {
            Some(last) if last.to_a == change.from_a && last.to_b == change.from_b => {
                last.to_a = change.to_a;
                last.to_b = change.to_b;
            }
            _ => changes.push(change),
        }
    }
    changes
}

#[cfg(test)]
thread_local! {
    static LINE_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Merges changes less than `min_gap` apart, as CodeMirror's `presentableDiff`.
fn merge_adjacent(changes: &mut Vec<Change>, min_gap: usize) {
    let mut kept = 0;
    for i in 0..changes.len() {
        let cur = changes[i];
        match changes[..kept].last_mut() {
            Some(prev) if prev.to_a + min_gap > cur.from_a && prev.to_b + min_gap > cur.from_b => {
                prev.to_a = cur.to_a;
                prev.to_b = cur.to_b;
            }
            _ => {
                changes[kept] = cur;
                kept += 1;
            }
        }
    }
    changes.truncate(kept);
}

/// Changes widened to whole lines, merging those that touch.
fn chunks(old: &Doc, new: &Doc) -> Vec<Change> {
    let mut changes = line_changes(old, new);
    merge_adjacent(&mut changes, 3);
    let from_line = |fa: usize, fb: usize| {
        let (la, lb) = (old.line_at(fa), new.line_at(fb));
        if old.line_to(la) == fa && new.line_to(lb) == fb && fa < old.len && fb < new.len {
            (fa + 1, fb + 1)
        } else {
            (old.starts[la], new.starts[lb])
        }
    };
    let to_line = |ta: usize, tb: usize| {
        let (la, lb) = (old.line_at(ta), new.line_at(tb));
        if old.starts[la] == ta && new.starts[lb] == tb {
            (ta, tb)
        } else {
            (old.line_to(la) + 1, new.line_to(lb) + 1)
        }
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < changes.len() {
        let change = changes[i];
        let (from_a, from_b) = from_line(change.from_a, change.from_b);
        let (mut to_a, mut to_b) = to_line(change.to_a, change.to_b);
        while i + 1 < changes.len() {
            let next = changes[i + 1];
            let (next_a, next_b) = from_line(next.from_a, next.from_b);
            if next_a > to_a + 1 && next_b > to_b + 1 {
                break;
            }
            (to_a, to_b) = to_line(next.to_a, next.to_b);
            i += 1;
        }
        out.push(Change {
            from_a,
            to_a: from_a.max(to_a),
            from_b,
            to_b: from_b.max(to_b),
        });
        i += 1;
    }
    out
}

/// The unified lines of the two texts, with the chunks they name.
fn unified(original: &Arc<str>, current: &Arc<str>) -> (Vec<Line>, Vec<Change>) {
    let old = Doc::new(original);
    let new = Doc::new(current);
    let context = |from_b: usize, to_b: usize, from_a: usize| -> Vec<Line> {
        let inserted = new.lines_in_range(from_b, to_b);
        if inserted.is_empty() {
            return Vec::new();
        }
        let deleted = old.lines_in_range(from_a, from_a + (to_b - from_b));
        inserted
            .iter()
            .enumerate()
            .map(|(i, (number, text))| Line {
                kind: LineKind::Context,
                text: Text::within(current, text),
                old_number: Some(deleted.get(i).map_or(*number, |d| d.0)),
                new_number: Some(*number),
                chunk: None,
            })
            .collect()
    };
    if original == current {
        return (context(0, new.len, 0), Vec::new());
    }
    let chunks = chunks(&old, &new);
    if chunks.is_empty() {
        return (context(0, new.len, 0), chunks);
    }
    let mut lines = Vec::new();
    let (mut old_pos, mut new_pos) = (0, 0);
    for (index, chunk) in chunks.iter().enumerate() {
        if new_pos < chunk.from_b {
            lines.extend(context(new_pos, chunk.from_b, old_pos));
        }
        for (number, text) in old.lines_in_range(chunk.from_a, chunk.to_a) {
            lines.push(Line {
                kind: LineKind::Del,
                text: Text::within(original, text),
                old_number: Some(number),
                new_number: None,
                chunk: Some(index),
            });
        }
        for (number, text) in new.lines_in_range(chunk.from_b, chunk.to_b) {
            lines.push(Line {
                kind: LineKind::Add,
                text: Text::within(current, text),
                old_number: None,
                new_number: Some(number),
                chunk: Some(index),
            });
        }
        old_pos = chunk.to_a;
        new_pos = chunk.to_b;
    }
    if new_pos < new.len {
        lines.extend(context(new_pos, new.len, old_pos));
    }
    (lines, chunks)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn build(original: &str, current: &str, context: usize) -> UnifiedFile {
        build_unified_file(&original.into(), &current.into(), context)
    }
    fn changed(file: &UnifiedFile) -> Vec<(LineKind, &str, Option<u32>, Option<u32>)> {
        file.lines()
            .filter(|l| l.kind != LineKind::Context)
            .map(|l| (l.kind, l.text.as_str(), l.old_number, l.new_number))
            .collect()
    }
    fn context(from: u32, to: u32) -> Vec<Line> {
        (from..=to)
            .map(|n| Line {
                kind: LineKind::Context,
                text: format!("c{n}").as_str().into(),
                old_number: Some(n),
                new_number: Some(n),
                chunk: None,
            })
            .collect()
    }

    #[test]
    fn replacement_is_a_delete_then_an_add() {
        let diff = build("alpha\nbeta\ngamma\n", "alpha\nBETA\ngamma\n", 3);
        assert_eq!((diff.additions, diff.deletions), (1, 1));
        assert_eq!(
            changed(&diff),
            [
                (LineKind::Del, "beta", Some(2), None),
                (LineKind::Add, "BETA", None, Some(2))
            ]
        );
    }
    #[test]
    fn new_deleted_and_identical_files() {
        let added = build("", "one\ntwo\n", 3);
        assert!(added.additions > 0 && added.deletions == 0);
        assert!(added.lines().all(|l| l.kind == LineKind::Add));
        let deleted = build("one\ntwo\n", "", 3);
        assert!(deleted.deletions > 0 && deleted.additions == 0);
        assert!(deleted.lines().all(|l| l.kind == LineKind::Del));
        let same = build("same\nfile\n", "same\nfile\n", 3);
        assert_eq!((same.additions, same.deletions), (0, 0));
        assert!(same.lines().all(|l| l.kind == LineKind::Context));
    }
    #[test]
    fn unmodified_runs_fold_outside_the_context() {
        let original = (1..=20)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let current = original.replace("line-10", "LINE-10");
        let diff = build(&original, &current, 3);
        let folds: Vec<_> = diff
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Fold { .. }))
            .collect();
        assert_eq!(folds.len(), 2);
        assert_eq!(folds[0].lines()[0].text, "line-1");
        assert_eq!(folds[0].lines().last().unwrap().text, "line-6");
        assert_eq!(folds[1].lines()[0].text, "line-14");
        let tiny = build("a\nb\nc\n", "a\nB\nc\n", 3);
        assert!(tiny.blocks.iter().all(|b| matches!(b, Block::Hunk { .. })));
    }
    #[test]
    fn folding_keeps_context_around_changes() {
        let mut lines = context(1, 8);
        lines.push(Line {
            kind: LineKind::Del,
            text: "old".into(),
            old_number: Some(9),
            new_number: None,
            chunk: Some(0),
        });
        lines.push(Line {
            kind: LineKind::Add,
            text: "new".into(),
            old_number: None,
            new_number: Some(9),
            chunk: Some(0),
        });
        lines.extend(context(10, 16));
        let blocks = fold_unified_lines(lines.clone(), 2);
        let kinds: Vec<_> = blocks
            .iter()
            .map(|b| matches!(b, Block::Hunk { .. }))
            .collect();
        assert_eq!(kinds, [false, true, false]);
        let texts: Vec<_> = blocks[1].lines().iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["c7", "c8", "old", "new", "c10", "c11"]);
        assert!(matches!(blocks[1], Block::Hunk { chunk: Some(0), .. }));
        assert_eq!(fold_unified_lines(lines, usize::MAX).len(), 1);
    }
    #[test]
    fn missing_final_newline_shows_as_a_change() {
        let diff = build("a\nb", "a\nb\n", 3);
        assert_eq!(
            changed(&diff),
            [
                (LineKind::Del, "b", Some(2), None),
                (LineKind::Add, "b", None, Some(2))
            ]
        );
    }
    #[test]
    fn nearby_short_lines_merge_into_one_chunk() {
        // `}` is shorter than CodeMirror's 3-unit gap, so the two edits
        // around it read as one hunk.
        let diff = build("a\n}\nb\n", "A\n}\nB\n", 0);
        assert!(diff
            .lines()
            .all(|l| l.chunk == Some(0) || l.kind == LineKind::Context));
        assert_eq!(diff.deletions, 3);
        let apart = build("a\nkeep\nb\n", "A\nkeep\nB\n", 0);
        assert_eq!(apart.deletions, 2);
        assert!(apart.lines().any(|l| l.chunk == Some(1)));
    }
    fn stage(original: &str, current: &str, chunk: usize) -> Option<String> {
        let file = build(original, current, CONTEXT_DEFAULT);
        let chunk = *file.chunks.get(chunk)?;
        Some(stage_chunk(original, current, chunk))
    }
    #[test]
    fn staging_one_chunk_leaves_the_others() {
        let original = "one\ntwo\nthree\nfour\nfive\nsix\n";
        let current = "ONE\ntwo\nthree\nfour\nfive\nSIX\n";
        assert_eq!(
            stage(original, current, 0).as_deref(),
            Some("ONE\ntwo\nthree\nfour\nfive\nsix\n")
        );
        assert_eq!(
            stage(original, current, 1).as_deref(),
            Some("one\ntwo\nthree\nfour\nfive\nSIX\n")
        );
        assert_eq!(stage(original, current, 2), None);
        // Insertions, deletions and a new final line without a newline.
        assert_eq!(
            stage("a\nc\n", "a\nb\nc\n", 0).as_deref(),
            Some("a\nb\nc\n")
        );
        assert_eq!(stage("a\nb\nc\n", "a\nc\n", 0).as_deref(), Some("a\nc\n"));
        assert_eq!(stage("a\n", "a\nz", 0).as_deref(), Some("a\nz"));
        assert_eq!(stage("", "x\ny\n", 0).as_deref(), Some("x\ny\n"));
        assert_eq!(stage("é\nb\n", "é\nB\n", 0).as_deref(), Some("é\nB\n"));
    }
    #[test]
    fn staging_a_shown_hunk_applies_its_lines_without_diffing_again() {
        let original: String = (0..40).map(|i| format!("line {i}\n")).collect();
        let current = original
            .replace("line 5\n", "line five\n")
            .replace("line 30\n", "line thirty\nline 30b\n");
        let before = LINE_PASSES.with(std::cell::Cell::get);
        let file = build(&original, &current, CONTEXT_DEFAULT);
        let shown: Vec<_> = file
            .lines()
            .filter(|line| line.chunk == Some(1))
            .map(|line| (line.kind, line.text.clone()))
            .collect();
        assert_eq!(
            shown,
            [
                (LineKind::Del, "line 30".into()),
                (LineKind::Add, "line thirty".into()),
                (LineKind::Add, "line 30b".into()),
            ]
        );
        let staged = stage_chunk(&original, &current, file.chunks[1]);
        assert_eq!(
            staged,
            original.replace("line 30\n", "line thirty\nline 30b\n")
        );
        assert_eq!(LINE_PASSES.with(std::cell::Cell::get) - before, 1);
    }
    #[test]
    fn a_unified_file_holds_each_line_once() {
        let original: String = (0..40).map(|i| format!("line {i}\n")).collect();
        let current = original.replace("line 20\n", "line twenty\n");
        let file = build(&original, &current, CONTEXT_DEFAULT);
        let shown: Vec<_> = file.lines().cloned().collect();
        assert_eq!(
            shown,
            unified_lines(&original.as_str().into(), &current.as_str().into())
        );
        assert_eq!(shown.len(), 41);
    }
    #[test]
    fn lines_are_ranges_of_the_texts_they_came_from() {
        let original: Arc<str> = (0..400)
            .map(|i| format!("line {i}\n"))
            .collect::<String>()
            .into();
        let current: Arc<str> = original
            .replace("line 7\n", "seven\n")
            .replace("line 300\n", "")
            .into();
        let within = |source: &Arc<str>, text: &str| {
            let at = text.as_ptr() as usize;
            let start = source.as_ptr() as usize;
            at >= start && at + text.len() <= start + source.len()
        };
        let file = build_unified_file(&original, &current, usize::MAX);
        assert_eq!(file.lines().count(), 401);
        for line in file.lines() {
            let source = if line.kind == LineKind::Del {
                &original
            } else {
                &current
            };
            assert!(within(source, &line.text), "{line:?} is a copy");
        }
        assert_eq!(Arc::strong_count(&original), 3, "two deleted lines");
        assert_eq!(Arc::strong_count(&current), 400);
    }
    #[test]
    fn line_texts_keep_carriage_returns_and_a_missing_final_newline() {
        let diff = build("a\r\nb\r\nc", "a\r\nB\r\nc\r\n", 0);
        let texts: Vec<_> = diff
            .lines()
            .map(|l| (l.kind, l.text.as_str(), l.old_number, l.new_number))
            .collect();
        assert_eq!(
            texts,
            [
                (LineKind::Context, "a\r", Some(1), Some(1)),
                (LineKind::Del, "b\r", Some(2), None),
                (LineKind::Del, "c", Some(3), None),
                (LineKind::Add, "B\r", None, Some(2)),
                (LineKind::Add, "c\r", None, Some(3)),
            ]
        );
        let empty = build("", "", 3);
        assert!(empty.blocks.is_empty());
    }
    #[test]
    fn adjacent_changes_merge_in_one_pass() {
        let change = |at: usize| Change {
            from_a: at,
            to_a: at + 1,
            from_b: at,
            to_b: at + 1,
        };
        let mut changes: Vec<_> = (0..10_000).map(|i| change(i * 3)).collect();
        changes.push(change(100_000));
        merge_adjacent(&mut changes, 3);
        assert_eq!(
            changes,
            [
                Change {
                    from_a: 0,
                    to_a: 29_998,
                    from_b: 0,
                    to_b: 29_998
                },
                change(100_000)
            ]
        );
    }
    #[test]
    fn comments_quote_the_line() {
        let line = Line {
            kind: LineKind::Del,
            text: "let x = 1;".into(),
            old_number: Some(4),
            new_number: None,
            chunk: Some(0),
        };
        assert_eq!(comment_location("src/a`b.rs", &line), "src/a`b.rs:4");
        assert_eq!(
            format_comment("src/a`b.rs", &line, "  why?\r\n "),
            "Diff comment on `src/a\\`b.rs:4` (deleted line):\n\n> -let x = 1;\n\nwhy?"
        );
        assert_eq!(format_comment("a", &line, "  "), "");
    }
    #[test]
    fn columns_count_tabs_and_wide_characters() {
        assert_eq!(visual_columns("ab\tc"), 5);
        assert_eq!(visual_columns("漢字"), 4);
        assert_eq!(visual_columns("e\u{301}"), 1);
    }
    #[test]
    fn large_files_diff_into_one_hunk_per_edit() {
        let original: String = (0..50_000).map(|i| format!("line {i}\n")).collect();
        let mut current_lines: Vec<String> = (0..50_000).map(|i| format!("line {i}")).collect();
        for i in (0..50_000).step_by(5_000) {
            current_lines[i] = format!("edited {i}");
        }
        let current = current_lines.join("\n") + "\n";
        let diff = build(&original, &current, 3);
        assert_eq!((diff.additions, diff.deletions), (10, 10));
        assert_eq!(
            diff.blocks
                .iter()
                .filter(|b| matches!(b, Block::Hunk { .. }))
                .count(),
            10
        );
    }
}
