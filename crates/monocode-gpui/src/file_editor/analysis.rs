//! The Tauri editor's CodeMirror/Lezer analysis, without a web view. The bundled
//! parsers and editorLint.ts run in a bounded interpreter off the UI thread,
//! on the lanes of `crate::js_service`. Languages with a Tree-sitter grammar
//! are analysed natively by `file_editor::syntax`.
use super::limits;
use crate::{
    js_service::{ANALYSIS, EDITOR, FORMAT},
    syntax::SyntaxKind,
};
use rquickjs::{Function, Promise};
use serde::Deserialize;
use std::ops::Range;

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Analysis {
    pub diagnostics: Vec<Diagnostic>,
    pub changes: Vec<Change>,
    pub folds: Vec<Fold>,
    pub tokens: Vec<Token>,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Token {
    pub from: usize,
    pub to: usize,
    pub kind: SyntaxKind,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Diagnostic {
    pub from: usize,
    pub to: usize,
    pub severity: Severity,
    pub message: String,
}
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Severity {
    Error,
    Warning,
    Info,
    Hint,
    #[serde(other)]
    Other,
}
/// How a line range differs from the git baseline.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChangeKind {
    Add,
    Del,
    Mod,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Change {
    pub kind: ChangeKind,
    pub from: usize,
    pub to: usize,
    pub deleted: usize,
    pub original: String,
    pub old_line: usize,
    pub tokens: Vec<Token>,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Fold {
    pub from: usize,
    pub to: usize,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Completion {
    pub label: String,
    pub detail: String,
    pub kind: String,
    pub from: usize,
    pub to: usize,
    pub insert: String,
    pub cursor: usize,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct SearchMatch {
    pub from: usize,
    pub to: usize,
    pub insert: String,
}
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct SearchResult {
    pub matches: Vec<SearchMatch>,
    pub invalid: bool,
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Formatted {
    pub formatted: String,
    #[serde(rename = "cursorOffset")]
    pub cursor: usize,
}
fn utf16(source: &str, at: usize) -> usize {
    source[..at].encode_utf16().count()
}
/// Rewrites the UTF-16 offsets the script counts in as byte offsets, in one
/// pass over the text whatever order they come in (nested folds and
/// overlapping ranges go back and forth). An offset inside a surrogate pair
/// maps to the start of its character, one past the end to the end.
fn to_bytes<'o>(source: &str, offsets: impl IntoIterator<Item = &'o mut usize>) {
    let mut offsets: Vec<&mut usize> = offsets.into_iter().collect();
    offsets.sort_unstable_by_key(|offset| **offset);
    let (mut units, mut at) = (0, 0);
    let mut chars = source.chars().peekable();
    for offset in offsets {
        while let Some(ch) = chars.next_if(|ch| units + ch.len_utf16() <= *offset) {
            #[cfg(test)]
            offset_tests::STEPS.set(offset_tests::STEPS.get() + 1);
            units += ch.len_utf16();
            at += ch.len_utf8();
        }
        *offset = at;
    }
}
pub(crate) fn complete(
    path: &str,
    source: &str,
    at: usize,
    explicit: bool,
) -> Result<Vec<Completion>, String> {
    let (job_path, job_source, offset) = (path.to_owned(), source.to_owned(), utf16(source, at));
    let json = EDITOR.call(limits::QUICKJS_TIME, move |ctx| {
        let function: Function = ctx.globals().get("monocodeComplete")?;
        function
            .call::<_, Promise>((job_path, job_source, offset, explicit))?
            .finish()
    })?;
    let mut options: Vec<Completion> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    to_bytes(
        source,
        options
            .iter_mut()
            .flat_map(|option| [&mut option.from, &mut option.to]),
    );
    for option in &mut options {
        to_bytes(&option.insert, [&mut option.cursor]);
    }
    Ok(options)
}
pub(crate) fn search(
    source: &str,
    query: &str,
    replacement: &str,
    case: bool,
    word: bool,
    regex: bool,
) -> Result<SearchResult, String> {
    let (job_source, query, replacement) =
        (source.to_owned(), query.to_owned(), replacement.to_owned());
    let json = EDITOR.call(limits::QUICKJS_TIME, move |ctx| {
        let function: Function = ctx.globals().get("monocodeSearch")?;
        function.call((job_source, query, replacement, case, word, regex))
    })?;
    let mut result: SearchResult = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    to_bytes(
        source,
        result
            .matches
            .iter_mut()
            .flat_map(|m| [&mut m.from, &mut m.to]),
    );
    Ok(result)
}
pub(crate) fn chunk_action(
    original: &str,
    current: &str,
    at: usize,
    selection: Range<usize>,
    stage: bool,
) -> Result<Option<String>, String> {
    let (original, job_current) = (original.to_owned(), current.to_owned());
    let (at, start, end) = (
        utf16(current, at),
        utf16(current, selection.start),
        utf16(current, selection.end),
    );
    let json = EDITOR.call(limits::QUICKJS_TIME, move |ctx| {
        let function: Function = ctx.globals().get("monocodeChunkAction")?;
        function.call((original, job_current, at, start, end, stage))
    })?;
    serde_json::from_str(&json).map_err(|e| e.to_string())
}
pub(crate) fn format(path: &str, source: &str, at: usize) -> Result<Option<Formatted>, String> {
    transform(&FORMAT, "monocodeFormat", path, source, at)
}
pub(crate) fn emmet(path: &str, source: &str, at: usize) -> Result<Option<Formatted>, String> {
    transform(&EDITOR, "monocodeEmmet", path, source, at)
}
fn transform(
    lane: &'static crate::js_service::Lane,
    name: &'static str,
    path: &str,
    source: &str,
    at: usize,
) -> Result<Option<Formatted>, String> {
    let (path, job_source, offset) = (path.to_owned(), source.to_owned(), utf16(source, at));
    let json = lane.call(limits::QUICKJS_TIME, move |ctx| {
        let function: Function = ctx.globals().get(name)?;
        function
            .call::<_, Promise>((path, job_source, offset))?
            .finish()
    })?;
    let mut result: Option<Formatted> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    if let Some(result) = &mut result {
        to_bytes(&result.formatted, [&mut result.cursor]);
    }
    Ok(result)
}
/// The one contiguous replacement between two texts, found by trimming their
/// common prefix and suffix. Typing, undo, reloads and IME all reduce to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Edit {
    pub start: usize,
    pub old_end: usize,
    pub new_end: usize,
}
impl Edit {
    pub(crate) fn between(old: &str, new: &str) -> Option<Self> {
        if old == new {
            return None;
        }
        let (a, b) = (old.as_bytes(), new.as_bytes());
        let mut start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let room = a.len().min(b.len()) - start;
        let suffix = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take(room)
            .take_while(|(x, y)| x == y)
            .count();
        // The shared bytes are identical, so both texts agree on boundaries.
        while !old.is_char_boundary(start) {
            start -= 1;
        }
        let (mut old_end, mut new_end) = (a.len() - suffix, b.len() - suffix);
        while !old.is_char_boundary(old_end) {
            old_end += 1;
            new_end += 1;
        }
        Some(Self {
            start,
            old_end,
            new_end,
        })
    }
    /// Where `from..to` lands after the edit. Ranges around the edit stretch
    /// over the new text, ranges cut by it are trimmed, and ranges inside the
    /// replaced text are gone.
    pub(crate) fn map(&self, from: usize, to: usize) -> Option<(usize, usize)> {
        let shift = |at: usize| at - self.old_end + self.new_end;
        if to <= self.start {
            return Some((from, to));
        }
        if from >= self.old_end {
            return Some((shift(from), shift(to)));
        }
        let from = if from <= self.start {
            from
        } else {
            self.new_end
        };
        let to = if to >= self.old_end {
            shift(to)
        } else {
            self.start
        };
        (from < to).then_some((from, to))
    }
}
impl Analysis {
    /// Last results moved through an edit, so the buffer keeps its colours,
    /// markers and gutter until fresh analysis arrives instead of flashing.
    pub(crate) fn remapped(&self, edit: Edit) -> Self {
        let tokens = self
            .tokens
            .iter()
            .filter_map(|t| {
                let (from, to) = edit.map(t.from, t.to)?;
                Some(Token {
                    from,
                    to,
                    kind: t.kind,
                })
            })
            .collect();
        let diagnostics = self
            .diagnostics
            .iter()
            .filter_map(|d| {
                let (from, to) = edit.map(d.from, d.to)?;
                Some(Diagnostic {
                    from,
                    to,
                    ..d.clone()
                })
            })
            .collect();
        let changes = self
            .changes
            .iter()
            .filter_map(|c| {
                let (from, to) = edit.map(c.from, c.to)?;
                Some(Change {
                    from,
                    to,
                    ..c.clone()
                })
            })
            .collect();
        let folds = self
            .folds
            .iter()
            .filter_map(|f| {
                let (from, to) = edit.map(f.from, f.to)?;
                Some(Fold { from, to })
            })
            .collect();
        Self {
            diagnostics,
            changes,
            folds,
            tokens,
        }
    }
}
impl Diagnostic {
    pub fn range(&self) -> Range<usize> {
        self.from..self.to
    }
    pub fn priority(&self) -> u8 {
        match self.severity {
            Severity::Error => 3,
            Severity::Warning => 2,
            Severity::Info => 1,
            Severity::Hint | Severity::Other => 0,
        }
    }
}

pub(crate) fn analyze(
    path: &str,
    source: &str,
    original: Option<&str>,
) -> Result<Analysis, String> {
    let bytes = source.len().saturating_add(
        original
            .filter(|original| *original != source)
            .map_or(0, str::len),
    );
    let (path, job_source, original) = (
        path.to_owned(),
        source.to_owned(),
        original.map(str::to_owned),
    );
    let json = ANALYSIS.call(limits::analysis_time(bytes), move |ctx| {
        let function: Function = ctx.globals().get("monocodeAnalyze")?;
        function
            .call::<_, Promise>((path, job_source, original))?
            .finish()
    })?;
    let mut analysis: Analysis = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    // CodeMirror offsets are UTF-16, while native selection/IME uses UTF-8.
    for change in &mut analysis.changes {
        to_bytes(
            &change.original,
            change
                .tokens
                .iter_mut()
                .flat_map(|t| [&mut t.from, &mut t.to]),
        );
    }
    let Analysis {
        diagnostics,
        changes,
        tokens,
        folds,
    } = &mut analysis;
    to_bytes(
        source,
        (diagnostics.iter_mut().map(|d| [&mut d.from, &mut d.to]))
            .chain(changes.iter_mut().map(|c| [&mut c.from, &mut c.to]))
            .chain(tokens.iter_mut().map(|t| [&mut t.from, &mut t.to]))
            .chain(folds.iter_mut().map(|f| [&mut f.from, &mut f.to]))
            .flatten(),
    );
    Ok(analysis)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frontend_parsers_report_real_syntax_errors_and_keep_grammar_gap_filters() {
        for (path, source) in [
            ("a.tsx", "export const App = () => <div>hello</div>;"),
            (
                "a.ts",
                "const isKey = (x: unknown): x is [string, number] => true;",
            ),
            ("a.css", "@source '../src';"),
            ("a.rs", "fn main() { let Some(a) = None else { return }; }"),
        ] {
            assert!(
                analyze(path, source, None).unwrap().diagnostics.is_empty(),
                "{path}"
            );
        }
        for (path, source) in [
            ("a.json", "{\"x\": }"),
            ("a.js", "const x = ;"),
            ("a.py", "def broken(:\n pass"),
        ] {
            let errors = analyze(path, source, None).unwrap().diagnostics;
            assert!(!errors.is_empty(), "{path}");
            assert!(errors.iter().all(|d| d.from < d.to
                && source.is_char_boundary(d.from)
                && source.is_char_boundary(d.to)));
        }
    }
    #[test]
    fn frontend_chunks_and_diagnostics_keep_unicode_byte_positions() {
        let source = "const emoji = '🙂';\nconst x = ;\n";
        let result = analyze("a.js", source, Some("const emoji = '🙂';\nconst x = 1;\n")).unwrap();
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].kind, ChangeKind::Mod);
        assert_eq!(result.changes[0].from, source.find("const x").unwrap());
        assert!(result.diagnostics[0].from >= source.find("const x").unwrap());
        assert!(source.is_char_boundary(result.diagnostics[0].to));
    }
    #[test]
    fn severities_and_change_kinds_parse_into_their_variants() {
        let diagnostics: Vec<Diagnostic> = serde_json::from_str(
            r#"[{"from":0,"to":1,"severity":"error","message":""},
                {"from":0,"to":1,"severity":"hint","message":""},
                {"from":0,"to":1,"severity":"lint","message":""}]"#,
        )
        .unwrap();
        let severities: Vec<_> = diagnostics.iter().map(|d| d.severity).collect();
        assert_eq!(
            severities,
            [Severity::Error, Severity::Hint, Severity::Other]
        );
        assert!(diagnostics[0].priority() > diagnostics[1].priority());
        let kinds: Vec<ChangeKind> = serde_json::from_str(r#"["add","del","mod"]"#).unwrap();
        assert_eq!(kinds, [ChangeKind::Add, ChangeKind::Del, ChangeKind::Mod]);
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    #[test]
    fn search_and_replace_share_codemirror_unicode_captures_and_word_boundaries() {
        let source = "🙂 café CAFE caféine\nCAFÉ";
        let found = search(source, "café", "tea", false, true, false).unwrap();
        assert_eq!(found.matches.len(), 2);
        assert_eq!(&source[found.matches[0].from..found.matches[0].to], "café");
        assert_eq!(&source[found.matches[1].from..found.matches[1].to], "CAFÉ");
        let found = search(source, "(caf)(é)", "$2$1", false, true, true).unwrap();
        assert_eq!(found.matches[0].insert, "écaf");
        assert!(search(source, "[", "", false, false, true).unwrap().invalid);
        assert!(
            search(source, "^", "x", false, false, true)
                .unwrap()
                .matches
                .is_empty()
        );
        assert_eq!(
            search("a\\nb", "a\\nb", "$1", true, false, false)
                .unwrap()
                .matches[0]
                .insert,
            "$1"
        );
    }
    #[test]
    fn prettier_and_emmet_keep_cursor_bytes_and_the_frontend_defaults() {
        let source = "const emoji='🙂';const value={x:1}";
        let result = format("a.ts", source, source.find("value").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            result.formatted,
            "const emoji = \"🙂\";\nconst value = { x: 1 };\n"
        );
        assert!(result.formatted[result.cursor..].starts_with("value"));
        for (path, source) in [
            ("a.json", "{\"x\":1}"),
            ("a.css", "a{color:red}"),
            ("a.html", "<div><p>hello</p></div>"),
            ("a.md", "# heading\n\nhello   world"),
        ] {
            assert!(format(path, source, 0).unwrap().is_some(), "{path}");
        }
        assert!(format("a.json", "{bad", 0).unwrap().is_none());
        assert!(format("a.rs", "fn main(){}", 0).unwrap().is_none());
        let result = emmet("a.tsx", ".container>span", 15).unwrap().unwrap();
        assert!(result.formatted.contains("className=\"container\""));
        assert!(result.formatted[result.cursor..].starts_with("</span>"));
    }
    #[test]
    fn completions_snippets_and_folds_use_the_frontend_languages() {
        let options = complete("a.ts", "// 🙂\ncons", "// 🙂\ncons".len(), true).unwrap();
        let keyword = options.iter().find(|o| o.label == "const").unwrap();
        assert_eq!(keyword.from, "// 🙂\n".len());
        assert!(options.iter().all(|o| o.insert.is_char_boundary(o.cursor)));
        let source = "fn main() {\n    let emoji = \"🙂\";\n}\n";
        let analysis = analyze("a.rs", source, None).unwrap();
        assert!(!analysis.folds.is_empty());
        assert!(
            analysis
                .folds
                .iter()
                .all(|f| source.is_char_boundary(f.from) && source.is_char_boundary(f.to))
        );
        assert!(
            !analyze("a.md", "# Heading\n\nparagraph\n\n## Next\ntext", None)
                .unwrap()
                .folds
                .is_empty()
        );
    }
    #[test]
    fn tokens_and_folds_cover_files_past_the_initial_parse_viewport() {
        let source = "function f() {\n  return 1;\n}\n".repeat(200);
        let analysis = analyze("a.ts", &source, None).unwrap();
        let last = analysis.tokens.iter().map(|t| t.to).max().unwrap();
        assert!(
            last > source.len() - 20,
            "tokens stop at {last} of {}",
            source.len()
        );
        assert_eq!(analysis.folds.len(), 200);
    }
    /// About half a megabyte of TSX: the size of the web app's shell, which a
    /// fixed time budget used to cut short.
    fn large_tsx() -> String {
        (0..900)
            .map(|i| {
                format!(
                    r#"import {{ helper{i} }} from "./helpers/{i}";
export function Panel{i}({{ title, count }}: {{ title: string; count: number }}) {{
  const [open, setOpen] = useState(false);
  const label = `${{title}} #{i}`;
  useEffect(() => {{
    if (count > {i}) setOpen(true);
  }}, [count]);
  return (
    <section className="panel-{i}" aria-label={{label}}>
      <button onClick={{() => setOpen(!open)}}>{{open ? "Hide" : "Show"}}</button>
      {{open && <p>{{helper{i}(count)}}</p>}}
    </section>
  );
}}
"#
                )
            })
            .collect()
    }
    #[test]
    fn large_tsx_analysis_highlights_the_end_of_the_current_and_original_file() {
        let source = &large_tsx();
        let original = format!("{source}\nexport const previousHighlightTail = \"tail\";\n");
        let analysis = analyze("panels.tsx", source, Some(&original)).unwrap();
        let last = analysis
            .tokens
            .iter()
            .map(|token| token.to)
            .max()
            .unwrap_or(0);
        assert!(
            last > source.len() - 1_024,
            "highlighting stops at {last} of {} bytes",
            source.len()
        );
        let tail = analysis
            .changes
            .iter()
            .find(|change| change.original.contains("previousHighlightTail"))
            .unwrap();
        assert!(
            tail.tokens
                .iter()
                .any(|token| token.kind == SyntaxKind::Keyword)
        );
        assert!(
            tail.tokens
                .iter()
                .any(|token| token.kind == SyntaxKind::String)
        );
        assert!(
            analysis
                .tokens
                .iter()
                .all(|token| source.is_char_boundary(token.from)
                    && source.is_char_boundary(token.to))
        );
        assert!(
            analysis
                .folds
                .iter()
                .any(|fold| fold.to > source.len() - 1_024)
        );
    }
    #[test]
    fn hunk_actions_preserve_eof_newlines_and_selected_line_scope() {
        for (original, current) in [
            ("a\nb\n", "a\nx\nb\n"),
            ("a", "a\nx"),
            ("🙂\nb\n", "🙂\nc\n"),
            ("old\n", ""),
            ("", "new"),
        ] {
            let changes = analyze("a.txt", current, Some(original)).unwrap().changes;
            let at = changes[0].from;
            assert_eq!(
                chunk_action(original, current, at, at..at, false)
                    .unwrap()
                    .as_deref(),
                Some(original)
            );
            assert_eq!(
                chunk_action(original, current, at, at..at, true)
                    .unwrap()
                    .as_deref(),
                Some(current)
            );
        }
        let original = "one\ntwo\nthree\n";
        let current = "ONE\nTWO\nthree\n";
        assert_eq!(
            chunk_action(original, current, 0, 0..3, true)
                .unwrap()
                .as_deref(),
            Some("ONE\ntwo\nthree\n")
        );
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;

    #[test]
    fn edits_trim_shared_text_on_character_boundaries() {
        assert_eq!(Edit::between("abc", "abc"), None);
        assert_eq!(
            Edit::between("let a;", "let ab;"),
            Some(Edit {
                start: 5,
                old_end: 5,
                new_end: 6
            })
        );
        // é and è share their first UTF-8 byte; the edit covers whole chars.
        assert_eq!(
            Edit::between("aéb", "aèb"),
            Some(Edit {
                start: 1,
                old_end: 3,
                new_end: 3
            })
        );
    }

    #[test]
    fn remapping_keeps_colours_through_an_edit() {
        let token = |from, to| Token {
            from,
            to,
            kind: SyntaxKind::String,
        };
        let analysis = Analysis {
            tokens: vec![token(0, 3), token(4, 9), token(10, 12)],
            ..Default::default()
        };
        // Typing inside the middle token stretches it; later ones shift.
        let typed = Edit::between("let \"abc\" x;", "let \"abXc\" x;").unwrap();
        let spans: Vec<_> = analysis
            .remapped(typed)
            .tokens
            .iter()
            .map(|t| (t.from, t.to))
            .collect();
        assert_eq!(spans, [(0, 3), (4, 10), (11, 13)]);
        // Deleting a token's whole text drops it.
        let gone = Edit {
            start: 4,
            old_end: 9,
            new_end: 4,
        };
        assert_eq!(analysis.remapped(gone).tokens.len(), 2);
    }
}

#[cfg(test)]
mod offset_tests {
    use super::*;

    thread_local! {
        /// Characters `to_bytes` has stepped over on this thread.
        pub(super) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// One byte offset per UTF-16 unit, the table the walk replaces.
    fn table(source: &str) -> Vec<usize> {
        let mut offsets = Vec::new();
        for (at, ch) in source.char_indices() {
            offsets.extend(std::iter::repeat_n(at, ch.len_utf16()));
        }
        offsets.push(source.len());
        offsets
    }

    #[test]
    fn offsets_map_like_the_full_table_in_any_order() {
        let source = "a🙂é\n中🙂🙂z";
        let table = table(source);
        let expected = |offset: usize| table[offset.min(table.len() - 1)];
        let units = table.len() + 3;
        let mut offsets: Vec<usize> = (0..units)
            .chain((0..units).rev())
            .chain([5, 2, 9, 0, 7, 7, 3, units])
            .collect();
        let wanted: Vec<usize> = offsets.iter().map(|&o| expected(o)).collect();
        to_bytes(source, offsets.iter_mut());
        assert_eq!(offsets, wanted);
        let mut past = 4;
        to_bytes("", [&mut past]);
        assert_eq!(past, 0);
    }

    #[test]
    fn nested_folds_in_a_large_file_map_in_one_pass() {
        // Each fold opens before the previous one closes, the order that sent
        // a walk back to the start of the text for every fold.
        let source = "{🙂\n".repeat(20_000) + &"}\n".repeat(20_000);
        let table = table(&source);
        let units = table.len() - 1;
        let mut folds: Vec<Fold> = (0..20_000)
            .map(|line| Fold {
                from: line * 4 + 1,
                to: units - line * 2 - 2,
            })
            .collect();
        let wanted: Vec<(usize, usize)> =
            folds.iter().map(|f| (table[f.from], table[f.to])).collect();
        STEPS.set(0);
        to_bytes(
            &source,
            folds.iter_mut().flat_map(|f| [&mut f.from, &mut f.to]),
        );
        assert!(
            STEPS.get() <= source.chars().count(),
            "one pass over the text"
        );
        let got: Vec<(usize, usize)> = folds.iter().map(|f| (f.from, f.to)).collect();
        assert_eq!(got, wanted);
        assert_eq!(&source[got[0].0..got[0].1], &source[1..source.len() - 2]);
        assert_eq!(&source[got[19_999].0..got[19_999].1], "🙂\n");
    }

    #[test]
    fn search_positions_stay_exact_in_a_large_file() {
        let source = "🙂 find me\n".repeat(20_000);
        let found = search(&source, "find", "", true, false, false).unwrap();
        assert_eq!(found.matches.len(), 20_000);
        let last = found.matches.last().unwrap();
        assert_eq!(&source[last.from..last.to], "find");
    }
}
