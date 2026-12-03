//! A paired phone's project pages: worktrees, files, search, file reading with
//! syntax colours, changes and the commit sheet's Git actions, replying with
//! the JSON the phone reads.
//!
//! Everything here blocks: callers run it on a background executor. This
//! module neither dedupes nor times out Git actions, and does not tell the
//! Changes panel that Git changed after one; the caller does.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, atomic::AtomicBool},
};

use monocode_core::{
    diff::{self, Line, LineKind},
    files::{self, IndexedFile},
    git,
    provider::Kind,
    scm, search as core_search,
};
use serde_json::{Value, json};

use crate::syntax::{LineHighlighter, Syntax, SyntaxKind};

// ---------------------------------------------------------------------------
// Roots and worktrees

/// The project's checkout, or one of its other worktrees when the phone names
/// one, checked against the project's list rather than trusted.
pub(crate) fn resolve_root(cwd: &Path, worktree: Option<&str>) -> Result<PathBuf, String> {
    let Some(wanted) = worktree else {
        return Ok(cwd.to_path_buf());
    };
    let wanted = files::path_key(wanted);
    git::worktrees(cwd)
        .ok()
        .and_then(|trees| {
            trees
                .into_iter()
                .find(|tree| !tree.main && !tree.missing && files::path_key(&tree.path) == wanted)
        })
        .map(|tree| PathBuf::from(tree.path))
        .ok_or_else(|| "That worktree is no longer available".to_string())
}

/// The other working copies a phone can start a session in, as the desktop
/// composer's workspace picker lists them.
pub(crate) fn worktrees(cwd: &Path) -> Result<Value, String> {
    let worktrees: Vec<Value> = git::worktrees(cwd)?
        .into_iter()
        .filter(|tree| !tree.main && !tree.missing)
        .map(|tree| {
            let name = tree
                .branch
                .unwrap_or_else(|| monocode_core::util::paths::basename(&tree.path));
            json!({ "path": tree.path, "name": name })
        })
        .collect();
    Ok(json!({ "worktrees": worktrees }))
}

// ---------------------------------------------------------------------------
// Files

/// A path a phone named under a working copy, refused when it resolves outside
/// it, through `..`, an absolute path or a symlink alike.
pub(crate) fn inside_root(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let root = root
        .canonicalize()
        .map_err(|_| "Project folder is unavailable".to_string())?;
    let path = root
        .join(relative)
        .canonicalize()
        .map_err(|_| "No such file or folder".to_string())?;
    if !path.starts_with(&root) {
        return Err("That is outside the project".into());
    }
    Ok(path)
}

/// One folder of a working copy, by its path relative to the root, without
/// the repository's own `.git`.
pub(crate) fn files(root: &Path, relative: &str) -> Result<Value, String> {
    let dir = inside_root(root, relative)?;
    let entries: Vec<Value> = files::list_dir(&dir)?
        .into_iter()
        .filter(|entry| entry.name != ".git")
        .map(|entry| json!({ "name": entry.name, "isDir": entry.is_dir, "ignored": entry.ignored }))
        .collect();
    Ok(json!({ "entries": entries }))
}

/// The search each phone has running, so a phone's new search cancels its own
/// previous one and no other phone's.
static SEARCH_CANCEL: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    LazyLock::new(Mutex::default);

fn next_search_cancel(device: &str) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let mut slots = SEARCH_CANCEL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = slots.insert(device.to_owned(), cancel.clone()) {
        prev.store(true, std::sync::atomic::Ordering::Release);
    }
    cancel
}

fn finish_search(device: &str, cancel: &Arc<AtomicBool>) {
    let mut slots = SEARCH_CANCEL.lock().unwrap_or_else(|e| e.into_inner());
    if slots
        .get(device)
        .is_some_and(|current| Arc::ptr_eq(current, cancel))
    {
        slots.remove(device);
    }
}

/// Files whose paths match a phone's search, best first, from the same index
/// and ranking as the desktop's quick open. The index lists files only.
pub(crate) fn search(device: &str, root: &Path, query: &str) -> Result<Value, String> {
    let cancel = next_search_cancel(device);
    let reply = search_with_cancel(root, query, &cancel);
    finish_search(device, &cancel);
    reply
}

fn search_with_cancel(root: &Path, query: &str, cancel: &AtomicBool) -> Result<Value, String> {
    if query.trim().is_empty() {
        return Ok(json!({ "results": [] }));
    }
    let index = files::project_index(&root.to_string_lossy(), Some(cancel))?;
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(json!({ "results": [] }));
    }
    let results: Vec<Value> = core_search::rank_files(&index, query, 50, Some(cancel))
        .into_iter()
        .map(|file| json!({ "path": file.relative(), "name": file.name() }))
        .collect();
    Ok(json!({ "results": results }))
}

/// Enough of a file to read on a phone: tens of thousands of lines, well
/// inside a reply's 8MB. Its colours, being larger, come separately.
const MOBILE_FILE_BYTES: usize = 1024 * 1024;

/// One text file of a working copy, by its path relative to the root or as a
/// transcript names it (`Composer.rs`, `app.rs:12`), with the path it was
/// found at and its syntax colours. A large file comes plain with a
/// background highlight's ID for `file_highlight`.
pub(crate) fn file(root: &Path, relative: &str) -> Result<Value, String> {
    let read = |relative: &str| inside_root(root, relative).and_then(|path| read_text(&path));
    let (path, full) = match read(relative) {
        Ok(text) => (relative.to_string(), text),
        Err(error) => {
            let resolved = resolve_openable(root, relative)
                .filter(|resolved| resolved != relative)
                .ok_or(error)?;
            let text = read(&resolved)?;
            (resolved, text)
        }
    };
    let mut cut = full.len().min(MOBILE_FILE_BYTES);
    while !full.is_char_boundary(cut) {
        cut -= 1;
    }
    let text = &full[..cut];
    let mut reply = json!({ "path": path, "text": text, "truncated": cut < full.len() });
    if let Some(highlighted) = highlight_file(&path, text) {
        reply["highlighted"] = highlighted.to_json();
    } else if text.len() > MAX_HIGHLIGHT_BYTES
        && let Some(job) = highlight_in_background(&path, text.to_string())
    {
        reply["highlightJob"] = json!(job);
    }
    Ok(reply)
}

/// read_text_file_sync: a reasonably sized UTF-8 file, refusing binaries.
fn read_text(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err("Not a file".into());
    }
    if meta.len() > monocode_core::util::limits::MAX_TEXT_FILE_BYTES {
        return Err(format!(
            "File is too large to edit (maximum {} MB).",
            monocode_core::util::limits::MAX_TEXT_FILE_BYTES / 1024 / 1024
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.contains(&0) {
        return Err("Binary files cannot be edited.".into());
    }
    String::from_utf8(bytes).map_err(|_| "File is not valid UTF-8.".into())
}

/// A reference as a transcript writes it,
/// without its `:line[:col]` or `#L` suffix, matched exactly, then by a unique
/// suffix, then by file name against the project index. Relative to `root`.
fn resolve_openable(root: &Path, href: &str) -> Option<String> {
    let hint = openable_hint(root, href);
    if hint.is_empty() {
        return None;
    }
    let index = files::project_index(&root.to_string_lossy(), None).ok();
    let matched = index
        .as_deref()
        .and_then(|idx| pick_openable(idx.files(), &hint));
    Some(matched.unwrap_or(hint))
}

fn openable_hint(root: &Path, href: &str) -> String {
    let mut value = href.trim().replace('\\', "/");
    if let Some(rest) = value.strip_prefix("file://") {
        value = rest.to_string();
    }
    value = crate::file_editor::split_location(&value).0.to_string();
    let base = root.to_string_lossy().replace('\\', "/");
    let base = base.trim_end_matches('/');
    if !base.is_empty()
        && let Some(rest) = value.strip_prefix(&format!("{base}/"))
    {
        return rest.to_string();
    }
    value
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn pick_openable(files: &[IndexedFile], hint: &str) -> Option<String> {
    if let Some(file) = files.iter().find(|file| file.relative() == hint) {
        return Some(file.relative().to_owned());
    }
    let suffix = format!("/{hint}");
    let ends = |file: &&IndexedFile| file.relative().ends_with(&suffix);
    let mut suffixed: Vec<_> = files
        .iter()
        .filter(|file| ends(file) || hint.ends_with(file.relative()))
        .collect();
    if suffixed.len() == 1 {
        return Some(suffixed[0].relative().to_owned());
    }
    let name = hint.rsplit('/').find(|part| !part.is_empty())?;
    let mut named: Vec<_> = files.iter().filter(|file| file.name() == name).collect();
    if named.len() == 1 {
        return Some(named[0].relative().to_owned());
    }
    suffixed.retain(ends);
    let candidates = if suffixed.is_empty() {
        &mut named
    } else {
        &mut suffixed
    };
    candidates.sort_by_key(|file| file.relative().len());
    candidates.first().map(|file| file.relative().to_owned())
}

// ---------------------------------------------------------------------------
// Changes and Git

/// The uncommitted changes in a working copy, each with its unified diff and
/// syntax colours while a budget lasts. Echoes the worktree, so the phone can
/// tell these are the changes it asked for.
pub(crate) fn changes(root: &Path, worktree_echo: Option<&str>) -> Result<Value, String> {
    let index = scm::diff_files(root)?;
    let mut budget: usize = 1_000_000;
    let mut files = Vec::new();
    for file in &index.files {
        let mut lines: Vec<Value> = Vec::new();
        let mut palette = None;
        if budget > 0 && files.len() < 30 {
            let diff = scm::file_diff(root, &file.relative, !file.unstaged).ok();
            if let Some(diff) = diff.filter(|diff| {
                !diff.binary
                    && !diff.too_large
                    && diff.original.len() + diff.current.len() <= budget
            }) {
                budget -= diff.original.len() + diff.current.len();
                let unified = diff::unified_lines(&diff.original, &diff.current);
                // Its syntax colours too; the diff is still worth sending without them.
                let highlighted =
                    highlight_diff(&file.relative, &diff.original, &diff.current, &unified);
                let runs = match highlighted {
                    Some((colors, runs)) => {
                        palette = Some(colors);
                        runs
                    }
                    None => vec![None; unified.len()],
                };
                lines = unified
                    .iter()
                    .zip(runs)
                    .map(|(line, runs)| diff_line_json(line, runs))
                    .collect();
            }
        }
        let status = crate::git_status::FileStatus::parse(&file.status).as_str();
        let mut entry = json!({
            "relative": file.relative,
            "status": status,
            "additions": file.additions,
            "deletions": file.deletions,
            "staged": file.staged,
            "unstaged": file.unstaged,
            "lines": lines,
        });
        if let Some(palette) = palette {
            entry["palette"] = json!(palette);
        }
        files.push(entry);
    }
    let mut reply = json!({ "branch": index.branch.unwrap_or_default(), "files": files });
    if let Some(worktree) = worktree_echo {
        reply["worktreePath"] = json!(worktree);
    }
    Ok(reply)
}

fn diff_line_json(line: &Line, runs: Option<Runs>) -> Value {
    let kind = match line.kind {
        LineKind::Add => "add",
        LineKind::Del => "del",
        LineKind::Context => "context",
        LineKind::Hunk => "hunk",
    };
    let mut value = json!({
        "kind": kind,
        "text": line.text.as_str(),
        "oldNumber": line.old_number,
        "newNumber": line.new_number,
    });
    if let Some(runs) = runs {
        value["runs"] = runs_json(&runs);
    }
    value
}

/// What the phone's commit sheet needs to offer what the desktop's Changes
/// panel would: the remote, how the branch stands, and its open pull request.
pub(crate) fn git(root: &Path) -> Result<Value, String> {
    let (index, pr) = std::thread::scope(|scope| {
        let pr = scope.spawn(|| scm::pr_status(root).ok().flatten());
        let index = scm::diff_index(root);
        (index, pr.join().ok().flatten())
    });
    let index = index?;
    let pr = pr.filter(|pr| pr.state == "open").map_or(
        Value::Null,
        |pr| json!({ "number": pr.number, "url": pr.url }),
    );
    Ok(json!({
        "branch": index.branch.unwrap_or_default(),
        "files": index.files.len(),
        "remote": index.remote.is_some(),
        "upstream": index.upstream.is_some(),
        "defaultBranch": index.default_branch.unwrap_or_default(),
        "ahead": index.ahead,
        "behind": index.behind,
        "aheadOfDefault": index.ahead_of_default,
        // The native app has no remote projects, so it can always generate.
        "canGenerate": true,
        "pr": pr,
    }))
}

/// A Changes page action from the phone, as the desktop's Changes panel runs
/// it: staging, then committing what is staged, pushing and pull requests.
/// Replies `{}`, `{ message }` or `{ url }`.
/// `chosen` is the background model picked in Settings.
pub(crate) fn git_action(
    root: &Path,
    params: &Value,
    outside: Option<&dyn crate::outside::Outside>,
    chosen: Option<(Kind, Option<String>)>,
    cancel: Arc<AtomicBool>,
) -> Result<Value, String> {
    use std::sync::atomic::Ordering;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    // The harness picked in the phone's composer writes the commit message and
    // pull request, as the desktop's panel uses its session's.
    let preferred = params["harness"]
        .as_str()
        .and_then(Kind::parse)
        .unwrap_or(Kind::Claude);
    let harness = || crate::git_actions::pick_text_harness(outside, preferred, chosen.clone());
    let paths = params["paths"]
        .as_array()
        .map(|paths| paths.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    // Pushes and pull requests are not recorded as inbox self-activity.
    match params["action"].as_str().unwrap_or_default() {
        "stage" => crate::git_status::mutate(root, || {
            paths
                .iter()
                .try_for_each(|path| scm::stage_file(root, path))
        })
        .map(|()| json!({})),
        "unstage" => crate::git_status::mutate(root, || {
            paths
                .iter()
                .try_for_each(|path| scm::unstage_file(root, path))
        })
        .map(|()| json!({})),
        "stageAll" => crate::git_status::mutate(root, || scm::stage_all(root)).map(|()| json!({})),
        "unstageAll" => {
            crate::git_status::mutate(root, || scm::unstage_all(root)).map(|()| json!({}))
        }
        "generate" => {
            let harness =
                harness().ok_or("No provider CLI is installed to write a commit message.")?;
            let message =
                crate::git_actions::generate_commit_message(harness, root.to_path_buf(), cancel)?;
            Ok(json!({ "message": message }))
        }
        "commit" => {
            let message = params["message"].as_str().unwrap_or_default();
            let create_pr = params["createPr"] == true;
            let push = params["push"] == true || create_pr;
            crate::git_status::mutate(root, || {
                crate::git_actions::commit_and_push(root, message, false, push)
            })?;
            if create_pr {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Cancelled".into());
                }
                Ok(json!({ "url": create_pr_url(root, harness())? }))
            } else {
                Ok(json!({}))
            }
        }
        "sync" => crate::git_status::mutate(root, || scm::sync(root)).map(|()| json!({})),
        "pr" => {
            if scm::diff_index(root)?.ahead > 0 {
                crate::git_status::mutate(root, || scm::push(root))?;
            }
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            Ok(json!({ "url": create_pr_url(root, harness())? }))
        }
        _ => Err("Unsupported git action".into()),
    }
}

/// The Changes panel's generated title and body (or the
/// commits, when no provider can write them), then `gh pr create`.
fn create_pr_url(
    root: &Path,
    harness: Option<crate::git_actions::TextHarness>,
) -> Result<String, String> {
    crate::git_actions::create_pr_blocking(harness, root).map(|url| url.trim().to_string())
}

// ---------------------------------------------------------------------------
// Highlighting

/// Past this, highlighting at once would hold up the reply for too long;
/// larger files are highlighted in the background instead.
const MAX_HIGHLIGHT_BYTES: usize = 120_000;
/// Longer lines (minified bundles, say) stay plain, as in the desktop editor.
const MAX_LINE_LENGTH: usize = 1_000;
/// A background highlight works through the file this many bytes at a time,
/// publishing each chunk as it finishes.
const CHUNK_BYTES: usize = 100_000;
/// Lines highlighted up front to tell whether a large file has colours at all.
const PROBE_LINES: usize = 400;
/// Background highlights kept for phones to collect, oldest dropped first.
const MAX_JOBS: usize = 4;
const CACHE_ENTRIES: usize = 60;
const CACHE_BYTES: usize = 2_000_000;
/// The phone's plain foreground, which is all an unknown language gets.
const PLAIN: u32 = 0xD4D4D4;

/// A line as runs of one colour: (text, index into the palette).
type Runs = Vec<(String, usize)>;

/// A file's lines as runs of one colour, the colours sent once in `palette`.
#[derive(Clone, Debug, Default)]
struct Highlighted {
    palette: Vec<String>,
    lines: Vec<Runs>,
}
impl Highlighted {
    fn to_json(&self) -> Value {
        json!({
            "palette": self.palette,
            "lines": self.lines.iter().map(runs_json).collect::<Vec<_>>(),
        })
    }
}

fn runs_json(runs: &Runs) -> Value {
    Value::Array(
        runs.iter()
            .map(|(text, color)| json!([text, color]))
            .collect(),
    )
}

#[derive(Default)]
struct Palette {
    colors: Vec<String>,
    index: HashMap<u32, usize>,
}
impl Palette {
    fn index(&mut self, color: u32) -> usize {
        *self.index.entry(color).or_insert_with(|| {
            self.colors.push(format!("#{color:06X}"));
            self.colors.len() - 1
        })
    }
}

fn phone_color(kind: SyntaxKind) -> u32 {
    crate::theme::default_dark_syntax_rgb(kind).unwrap_or(PLAIN)
}

/// Lines (split on `\n`, as the phone and the diff split them) as runs, or
/// None when highlighting fails. The highlighter carries the grammar's state,
/// so a document fed in pieces colours as it would whole. Long lines are
/// skipped, so they cost nothing, and come back as one plain run.
fn highlight_lines(
    highlighter: &mut LineHighlighter,
    lines: &[&str],
    palette: &mut Palette,
) -> Option<Vec<Runs>> {
    let long = |line: &str| line.len() > MAX_LINE_LENGTH;
    let mut document = Vec::with_capacity(lines.len());
    for line in lines {
        document.push(highlighter.line(if long(line) { "" } else { line }).ok()?);
    }
    let mut out = Vec::with_capacity(lines.len());
    for (number, line) in lines.iter().enumerate() {
        let mut runs: Runs = Vec::new();
        let mut push = |text: &str, color: u32, palette: &mut Palette| {
            if text.is_empty() {
                return;
            }
            let color = palette.index(color);
            match runs.last_mut() {
                Some(last) if last.1 == color => last.0.push_str(text),
                _ => runs.push((text.to_string(), color)),
            }
        };
        let spans = document.get(number).filter(|_| !long(line));
        let mut offset = 0;
        for span in spans.into_iter().flatten() {
            let (start, end) = (
                span.range.start.min(line.len()),
                span.range.end.min(line.len()),
            );
            if start < offset || !line.is_char_boundary(start) || !line.is_char_boundary(end) {
                continue;
            }
            push(&line[offset..start], PLAIN, palette);
            push(&line[start..end], phone_color(span.kind), palette);
            offset = end;
        }
        push(&line[offset..], PLAIN, palette);
        out.push(runs);
    }
    Some(out)
}

fn colourful(palette: &Palette) -> bool {
    palette.index.keys().any(|color| *color != PLAIN)
}

#[derive(PartialEq, Eq)]
struct CacheKey {
    language: String,
    len: usize,
    hash: u64,
}
impl CacheKey {
    fn new(syntax: &Syntax, text: &str) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        Self {
            language: syntax.extension.clone(),
            len: text.len(),
            hash: hasher.finish(),
        }
    }
}

impl Highlighted {
    /// What the lines and colours hold in memory, roughly.
    fn bytes(&self) -> usize {
        self.palette
            .iter()
            .map(|color| color.len() + 24)
            .sum::<usize>()
            + self
                .lines
                .iter()
                .map(|runs| {
                    24 + runs
                        .iter()
                        .map(|(text, _)| text.len() + std::mem::size_of::<(String, usize)>())
                        .sum::<usize>()
                })
                .sum::<usize>()
    }
}

/// Recent results, which the phone asks for again, oldest dropped first and
/// bounded by what the highlighted lines take, not by the files they came from.
#[derive(Default)]
struct HighlightCache {
    entries: VecDeque<(CacheKey, Option<Arc<Highlighted>>, usize)>,
    bytes: usize,
}
impl HighlightCache {
    fn get(&mut self, key: &CacheKey) -> Option<Option<Arc<Highlighted>>> {
        let at = self.entries.iter().position(|(cached, ..)| cached == key)?;
        let entry = self.entries.remove(at)?;
        let value = entry.1.clone();
        self.entries.push_back(entry);
        Some(value)
    }
    fn insert(&mut self, key: CacheKey, value: Option<Arc<Highlighted>>) {
        let bytes = value.as_ref().map_or(0, |value| value.bytes());
        self.bytes += bytes;
        self.entries.push_back((key, value, bytes));
        while self.entries.len() > CACHE_ENTRIES || self.bytes > CACHE_BYTES {
            let Some((.., dropped)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= dropped;
        }
    }
}

static CACHE: LazyLock<Mutex<HighlightCache>> = LazyLock::new(Default::default);

/// A file highlighted whole for the phone's viewer, or None when it is too
/// large, in a language the desktop doesn't colour, or highlighting fails.
/// Recent results are kept, since the phone asks for the same files again.
fn highlight_file(path: &str, text: &str) -> Option<Arc<Highlighted>> {
    let syntax = Syntax::for_path(path)?;
    if text.len() > MAX_HIGHLIGHT_BYTES {
        return None;
    }
    let key = CacheKey::new(&syntax, text);
    if let Some(value) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return value;
    }
    let mut palette = Palette::default();
    let lines: Vec<&str> = text.split('\n').collect();
    let mut highlighter = LineHighlighter::new(&syntax);
    let value = highlight_lines(&mut highlighter, &lines, &mut palette)
        .filter(|_| colourful(&palette))
        .map(|lines| {
            Arc::new(Highlighted {
                palette: palette.colors,
                lines,
            })
        });
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, value.clone());
    value
}

/// A diff's lines' syntax colours, for the phone's diff sheet: both versions
/// highlighted whole, each line taking its colours from its side (removed
/// lines from the old version, the rest from the new), in one palette. Only
/// runs that spell the line out exactly are kept. None when neither side
/// could be highlighted.
fn highlight_diff(
    path: &str,
    original: &str,
    current: &str,
    lines: &[Line],
) -> Option<(Vec<String>, Vec<Option<Runs>>)> {
    let before = highlight_file(path, original);
    let after = highlight_file(path, current);
    if before.is_none() && after.is_none() {
        return None;
    }
    let mut palette = after
        .as_ref()
        .map(|after| after.palette.clone())
        .unwrap_or_default();
    let remap: Vec<usize> = before
        .iter()
        .flat_map(|before| before.palette.iter())
        .map(|color| {
            palette
                .iter()
                .position(|known| known == color)
                .unwrap_or_else(|| {
                    palette.push(color.clone());
                    palette.len() - 1
                })
        })
        .collect();
    let line_at = |side: &Option<Arc<Highlighted>>, number: Option<u32>| {
        let index = (number? as usize).checked_sub(1)?;
        side.as_ref()?.lines.get(index).cloned()
    };
    let runs = lines
        .iter()
        .map(|line| {
            let from_before =
                line.kind == LineKind::Del || (line.kind == LineKind::Context && after.is_none());
            let runs = match line.kind {
                LineKind::Hunk => None,
                _ if from_before => line_at(&before, line.old_number).map(|runs| {
                    runs.into_iter()
                        .map(|(text, color)| (text, remap.get(color).copied().unwrap_or(0)))
                        .collect()
                }),
                _ => line_at(&after, line.new_number),
            }?;
            let spelled: String = runs.iter().map(|(text, _)| text.as_str()).collect();
            (spelled == *line.text).then_some(runs)
        })
        .collect();
    Some((palette, runs))
}

#[derive(Default)]
struct Job {
    palette: Vec<String>,
    lines: Vec<Runs>,
    done: bool,
}

#[derive(Default)]
struct Jobs {
    next: u64,
    order: VecDeque<String>,
    jobs: HashMap<String, Job>,
}

static JOBS: LazyLock<Mutex<Jobs>> = LazyLock::new(Default::default);

fn jobs() -> std::sync::MutexGuard<'static, Jobs> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts highlighting a file too large to highlight at once on its own
/// thread, a chunk at a time, for the phone to collect with `file_highlight`.
/// None for a file without colours (judged by its first lines).
fn highlight_in_background(path: &str, text: String) -> Option<String> {
    let (id, work) = begin_highlight(path, text)?;
    let spawned = std::thread::Builder::new()
        .name("mobile-highlight".into())
        .spawn(work);
    if spawned.is_err() {
        jobs().jobs.remove(&id);
        return None;
    }
    Some(id)
}
/// Registers the job and returns its id with the work that fills it in.
fn begin_highlight(path: &str, text: String) -> Option<(String, impl FnOnce() + Send + 'static)> {
    let syntax = Syntax::for_path(path)?;
    let mut probe = Palette::default();
    let head: Vec<&str> = text.split('\n').take(PROBE_LINES).collect();
    highlight_lines(&mut LineHighlighter::new(&syntax), &head, &mut probe)?;
    if !colourful(&probe) {
        return None;
    }
    let id = {
        let mut jobs = jobs();
        jobs.next += 1;
        let id = jobs.next.to_string();
        jobs.jobs.insert(id.clone(), Job::default());
        jobs.order.push_back(id.clone());
        while jobs.order.len() > MAX_JOBS {
            if let Some(oldest) = jobs.order.pop_front() {
                jobs.jobs.remove(&oldest);
            }
        }
        id
    };
    let job = id.clone();
    let work = move || {
        let mut palette = Palette::default();
        // One highlighter for the whole file: a comment or string that
        // spans a chunk boundary keeps its colour.
        let mut highlighter = LineHighlighter::new(&syntax);
        let lines: Vec<&str> = text.split('\n').collect();
        let mut start = 0;
        while start < lines.len() {
            // A phone that stopped asking: the job was dropped, so stop.
            if !jobs().jobs.contains_key(&job) {
                return;
            }
            let mut end = start;
            let mut bytes = 0;
            while end < lines.len() && (end == start || bytes + lines[end].len() < CHUNK_BYTES) {
                bytes += lines[end].len() + 1;
                end += 1;
            }
            // What was highlighted stays; the rest of the file stays plain.
            let Some(chunk) = highlight_lines(&mut highlighter, &lines[start..end], &mut palette)
            else {
                break;
            };
            let mut jobs = jobs();
            let Some(entry) = jobs.jobs.get_mut(&job) else {
                return;
            };
            entry.palette.clone_from(&palette.colors);
            entry.lines.extend(chunk);
            start = end;
        }
        if let Some(entry) = jobs().jobs.get_mut(&job) {
            entry.done = true;
        }
    };
    Some((id, work))
}

/// A background highlight's palette and the lines finished from `from` on.
/// A job that has handed over its last line is dropped with the reply.
pub(crate) fn file_highlight(id: &str, from: usize) -> Value {
    let mut jobs = jobs();
    let Some(job) = jobs.jobs.get(id) else {
        return json!({ "palette": [], "lines": [], "done": true });
    };
    let lines: Vec<Value> = job.lines.iter().skip(from).map(runs_json).collect();
    let reply = json!({ "palette": job.palette, "lines": lines, "done": job.done });
    if job.done {
        jobs.jobs.remove(id);
        jobs.order.retain(|queued| queued != id);
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Temp(PathBuf);
    impl Temp {
        fn new(label: &str) -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "monocode-mobile-{label}-{}-{stamp}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn reconstructs(runs: &Runs, line: &str) -> bool {
        runs.iter()
            .map(|(text, _)| text.as_str())
            .collect::<String>()
            == line
    }

    #[test]
    fn inside_root_refuses_paths_that_leave_the_project() {
        let dir = Temp::new("inside-root");
        let project = dir.0.join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.0.join("secret"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.0.join("secret"), project.join("link")).unwrap();

        assert!(inside_root(&project, "src/main.rs").is_ok());
        assert!(inside_root(&project, "").is_ok());
        assert!(inside_root(&project, "../secret").is_err());
        assert!(inside_root(&project, "src/../../secret").is_err());
        assert!(inside_root(&project, &dir.0.join("secret").to_string_lossy()).is_err());
        #[cfg(unix)]
        assert!(inside_root(&project, "link").is_err());
        assert!(file(&project, "../secret").is_err());
    }

    #[test]
    fn existing_worktrees_are_listed_and_resolve_to_their_own_root() {
        let dir = Temp::new("worktree-parity");
        let root = &dir.0;
        run_git(root, &["init", "-q"]);
        run_git(root, &["commit", "--allow-empty", "-qm", "init"]);
        let linked = root.join("linked");
        run_git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "feature/mobile",
                linked.to_str().unwrap(),
            ],
        );
        let result = worktrees(root).unwrap();
        assert_eq!(
            result["worktrees"],
            json!([{ "path": linked, "name": "feature/mobile" }])
        );
        assert_eq!(resolve_root(root, linked.to_str()).unwrap(), linked);
        let mut branches = HashMap::new();
        super::super::catalog::checkout_branch(root.to_str().unwrap(), &mut branches);
        assert_eq!(
            super::super::catalog::checkout_branch(linked.to_str().unwrap(), &mut branches),
            "feature/mobile"
        );
        std::fs::remove_dir_all(&linked).unwrap();
        assert_eq!(worktrees(root).unwrap()["worktrees"], json!([]));
        assert!(resolve_root(root, linked.to_str()).is_err());
    }

    #[test]
    fn a_repository_lists_its_files_changes_and_shortened_paths() {
        let dir = Temp::new("repo");
        let root = &dir.0;
        run_git(root, &["init", "-q"]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/app.rs"),
            "fn main() {\n    let a = 1;\n    println!(\"{a}\");\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("notes.txt"), "hello\n").unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "init"]);

        let listing = files(root, "").unwrap();
        let entries = listing["entries"].as_array().unwrap();
        assert!(entries.iter().all(|entry| entry["name"] != ".git"));
        assert_eq!(entries[0]["name"], "src");
        assert_eq!(entries[0]["isDir"], true);
        assert!(entries.iter().any(|entry| entry["name"] == "notes.txt"
            && entry["isDir"] == false
            && entry["ignored"] == false));

        std::fs::write(
            root.join("src/app.rs"),
            "fn main() {\n    let a = 2;\n    println!(\"{a}\");\n}\n",
        )
        .unwrap();
        let reply = changes(root, Some("/wt")).unwrap();
        assert_eq!(reply["worktreePath"], "/wt");
        let changed = &reply["files"][0];
        assert_eq!(changed["relative"], "src/app.rs");
        assert_eq!(changed["status"], "modified");
        assert_eq!(changed["unstaged"], true);
        let lines = changed["lines"].as_array().unwrap();
        let kinds: Vec<&str> = lines
            .iter()
            .map(|line| line["kind"].as_str().unwrap())
            .collect();
        assert!(kinds.contains(&"add") && kinds.contains(&"del") && kinds.contains(&"context"));
        let del = lines.iter().find(|line| line["kind"] == "del").unwrap();
        assert_eq!(del["text"], "    let a = 1;");
        assert_eq!(del["oldNumber"], 2);
        assert_eq!(del["newNumber"], Value::Null);
        assert!(changed["palette"].as_array().is_some_and(|p| !p.is_empty()));
        for line in lines.iter().filter(|line| line.get("runs").is_some()) {
            let spelled: String = line["runs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|run| run[0].as_str().unwrap())
                .collect();
            assert_eq!(spelled, line["text"].as_str().unwrap());
        }

        let read = file(root, "app.rs:2").unwrap();
        assert_eq!(read["path"], "src/app.rs");
        assert_eq!(read["truncated"], false);
        assert!(read["highlighted"]["lines"].is_array());
        let plain = file(root, "notes.txt").unwrap();
        assert!(plain.get("highlighted").is_none() && plain.get("highlightJob").is_none());

        let found = search("browsing-phone", root, "app").unwrap();
        assert_eq!(found["results"][0]["path"], "src/app.rs");
        assert_eq!(found["results"][0]["name"], "app.rs");
        assert_eq!(
            search("browsing-phone", root, "  ").unwrap()["results"],
            json!([])
        );

        let status = git(root).unwrap();
        assert_eq!(status["files"], 1);
        assert_eq!(status["remote"], false);
        assert_eq!(status["canGenerate"], true);

        let cancel = Arc::new(AtomicBool::new(false));
        git_action(
            root,
            &json!({ "action": "stageAll" }),
            None,
            None,
            cancel.clone(),
        )
        .unwrap();
        assert_eq!(changes(root, None).unwrap()["files"][0]["staged"], true);
        assert!(git_action(root, &json!({ "action": "nope" }), None, None, cancel).is_err());
        let cancelled = Arc::new(AtomicBool::new(true));
        assert!(
            git_action(
                root,
                &json!({ "action": "stageAll" }),
                None,
                None,
                cancelled
            )
            .is_err()
        );
        assert!(resolve_root(root, Some("/not/a/worktree")).is_err());
        assert_eq!(worktrees(root).unwrap()["worktrees"], json!([]));
    }

    #[test]
    fn a_file_highlighted_in_pieces_colours_as_it_does_whole() {
        // The comment opens in the first piece and closes in the second.
        let text = "/* opens here\nstill a comment\n*/ const x = 1;\nlet y = \"s\";";
        let lines: Vec<&str> = text.split('\n').collect();
        let mut palette = Palette::default();
        let js = Syntax::for_path("a.js").unwrap();
        let whole = highlight_lines(&mut LineHighlighter::new(&js), &lines, &mut palette).unwrap();
        let mut highlighter = LineHighlighter::new(&js);
        let mut pieces = highlight_lines(&mut highlighter, &lines[..1], &mut palette).unwrap();
        pieces.extend(highlight_lines(&mut highlighter, &lines[1..], &mut palette).unwrap());
        assert_eq!(pieces, whole);
        let comment = whole[0][0].1;
        assert_eq!(whole[1], vec![("still a comment".to_string(), comment)]);
    }

    #[test]
    fn the_highlight_cache_is_keyed_by_a_digest_and_bounded_by_what_it_holds() {
        let syntax = Syntax::for_path("a.rs").unwrap();
        let key = |text: &str| CacheKey::new(&syntax, text);
        assert!(key("fn a() {}") == key("fn a() {}"));
        assert!(
            key("fn a() {}") != key("fn b() {}"),
            "same length, other text"
        );
        assert!(key("let a;") != CacheKey::new(&Syntax::for_path("a.py").unwrap(), "let a;"));

        let value = |bytes: usize| {
            Some(Arc::new(Highlighted {
                palette: Vec::new(),
                lines: vec![vec![("x".repeat(bytes), 0)]],
            }))
        };
        let mut cache = HighlightCache::default();
        cache.insert(key("one"), value(CACHE_BYTES / 2));
        cache.insert(key("two"), value(CACHE_BYTES / 2));
        assert!(
            cache.get(&key("one")).is_none(),
            "values count against the budget, whatever the keys weigh"
        );
        assert!(cache.get(&key("two")).is_some());
        assert!(cache.bytes <= CACHE_BYTES);
        assert_eq!(
            cache.bytes,
            cache.entries.iter().map(|(.., bytes)| bytes).sum::<usize>()
        );

        let mut cache = HighlightCache::default();
        for n in 0..CACHE_ENTRIES + 5 {
            cache.insert(key(&n.to_string()), None);
        }
        assert_eq!(cache.entries.len(), CACHE_ENTRIES);
        assert!(cache.get(&key("0")).is_none());
        assert!(
            matches!(cache.get(&key("64")), Some(None)),
            "a file without colours is remembered"
        );
    }

    #[test]
    fn highlight_runs_spell_out_each_line() {
        let long = format!("let x = \"{}\";", "a".repeat(2_000));
        let text = format!(
            "/* a comment\n spanning */\r\nconst s = \"héllo\"; // ünïcode\n\n{long}\nfunction f() {{ return 1; }}"
        );
        let highlighted = highlight_file("x.ts", &text).unwrap();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(highlighted.lines.len(), lines.len());
        for (runs, line) in highlighted.lines.iter().zip(&lines) {
            assert!(reconstructs(runs, line), "{runs:?} vs {line:?}");
            assert!(
                runs.iter()
                    .all(|(_, color)| *color < highlighted.palette.len())
            );
        }
        assert_eq!(highlighted.lines[4].len(), 1, "long lines stay plain");
        assert!(
            highlighted
                .palette
                .iter()
                .all(|c| c.len() == 7 && c.starts_with('#'))
        );
        assert!(highlight_file("notes.txt", "hello").is_none());
        assert!(highlight_file("LICENSE", "hello").is_none());
    }

    #[test]
    fn large_files_highlight_in_the_background() {
        let text = "fn main() { let s = \"x\"; }\n".repeat(8_000);
        assert!(text.len() > MAX_HIGHLIGHT_BYTES);
        let (job, work) = begin_highlight("big.rs", text.clone()).unwrap();
        work();
        let progress = file_highlight(&job, 0);
        assert_eq!(progress["done"], true);
        let lines = progress["lines"].as_array().unwrap();
        assert_eq!(lines.len(), text.split('\n').count());
        let first: String = lines[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| run[0].as_str().unwrap())
            .collect();
        assert_eq!(first, "fn main() { let s = \"x\"; }");
        assert_eq!(file_highlight(&job, lines.len())["lines"], json!([]));
        assert_eq!(file_highlight("missing", 0)["done"], true);
    }

    #[test]
    fn a_finished_highlight_is_dropped_once_the_phone_has_read_it() {
        let text = "fn main() { let s = \"x\"; }\n".repeat(8_000);
        let (job, work) = begin_highlight("big.rs", text).unwrap();
        work();
        assert!(jobs().jobs.contains_key(&job), "kept until it is read");
        assert_eq!(file_highlight(&job, 0)["done"], true);
        assert!(!jobs().jobs.contains_key(&job));
        assert!(!jobs().order.contains(&job));
    }

    #[test]
    fn locations_are_stripped_from_references() {
        let strip = |path| crate::file_editor::split_location(path).0;
        assert_eq!(strip("src/app.ts:12"), "src/app.ts");
        assert_eq!(strip("src/app.ts:12:3"), "src/app.ts");
        assert_eq!(strip("src/app.ts#L4-L9"), "src/app.ts");
        assert_eq!(strip("src/app.ts"), "src/app.ts");
    }

    #[test]
    fn mobile_search_shares_cached_index_and_cancels_superseded_requests() {
        let dir = Temp::new("search-cancel");
        let root = &dir.0;
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/widget.rs"), "fn widget() {}").unwrap();

        let shared = files::project_index(&root.to_string_lossy(), None).unwrap();
        let reply = search("phone", root, "widget").unwrap();
        assert_eq!(reply["results"][0]["path"], "src/widget.rs");
        assert!(Arc::ptr_eq(
            &shared,
            &files::cached_project_index(&root.to_string_lossy()).unwrap()
        ));

        let first = next_search_cancel("phone");
        assert!(!first.load(std::sync::atomic::Ordering::Acquire));
        let other = next_search_cancel("tablet");
        assert!(!first.load(std::sync::atomic::Ordering::Acquire));
        let second = next_search_cancel("phone");
        assert!(first.load(std::sync::atomic::Ordering::Acquire));
        assert!(!second.load(std::sync::atomic::Ordering::Acquire));
        assert!(!other.load(std::sync::atomic::Ordering::Acquire));
        let cancelled = search_with_cancel(root, "widget", &first).unwrap();
        assert_eq!(cancelled["results"], json!([]));
        let kept = search_with_cancel(root, "widget", &other).unwrap();
        assert_eq!(kept["results"][0]["path"], "src/widget.rs");
        finish_search("phone", &second);
        finish_search("tablet", &other);
    }

    #[test]
    fn a_finished_search_leaves_no_slot_and_a_superseded_one_leaves_the_newer() {
        let dir = Temp::new("search-slots");
        let root = &dir.0;
        std::fs::write(root.join("widget.rs"), "").unwrap();
        let slot = |device: &str| SEARCH_CANCEL.lock().unwrap().get(device).cloned();

        search("slot-phone", root, "widget").unwrap();
        assert!(slot("slot-phone").is_none());

        let older = next_search_cancel("slot-tablet");
        let newer = next_search_cancel("slot-tablet");
        finish_search("slot-tablet", &older);
        assert!(Arc::ptr_eq(&slot("slot-tablet").unwrap(), &newer));
        finish_search("slot-tablet", &newer);
        assert!(slot("slot-tablet").is_none());
    }
}
