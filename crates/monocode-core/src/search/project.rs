//! Project content search.
use crate::files::list_project_files_sync_cancellable;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
const MAX_MATCHES: usize = 500;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const MAX_GIT_GREP_BYTES: usize = 4 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchOptions {
    pub cwd: String,
    pub query: String,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub whole_word: bool,
    #[serde(default)]
    pub regex: bool,
    pub include: Option<String>,
    pub exclude: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SearchMatch {
    pub path: String,
    pub relative: String,
    pub line: u32,
    pub column: u32,
    pub preview: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
}

/// Byte ranges for the first highlighted match in each project-search preview.
/// Compile once for the complete result set, away from the UI's paint path.
pub fn preview_ranges(
    matches: &[SearchMatch],
    options: &SearchOptions,
) -> Vec<Option<std::ops::Range<usize>>> {
    let matcher = matcher(options);
    matches
        .iter()
        .map(|m| {
            first_match(m.preview.trim_end(), matcher.as_ref()?, options.whole_word)
                .map(|found| found.range())
        })
        .collect()
}

/// The query as the app reads it, for columns and highlights alike; `None`
/// for a regex the app cannot read.
fn matcher(options: &SearchOptions) -> Option<regex::Regex> {
    let query = options.query.trim();
    let pattern = if options.regex {
        query.to_owned()
    } else {
        regex::escape(query)
    };
    super::compile(&pattern, !options.case_sensitive)
}

pub fn search_project(
    root: &Path,
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> Result<SearchResult, String> {
    if crate::files::remote::is_remote(root) {
        if options.query.trim().is_empty() || cancel.load(Ordering::Acquire) {
            return Ok(SearchResult {
                matches: Vec::new(),
                truncated: false,
            });
        }
        let mut options = serde_json::to_value(options).map_err(|error| error.to_string())?;
        options["cwd"] = serde_json::json!(root);
        let result = crate::files::remote::command(
            crate::files::remote::Command::SearchProject,
            serde_json::json!({"options":options}),
        )?;
        return Ok(if cancel.load(Ordering::Acquire) {
            SearchResult {
                matches: Vec::new(),
                truncated: false,
            }
        } else {
            result
        });
    }
    let expanded = crate::util::env::expand_home(root);
    let root = expanded.as_path();
    let query = options.query.trim();
    if query.is_empty() || cancel.load(Ordering::Acquire) || !crate::files::is_indexable_root(root)
    {
        return Ok(SearchResult {
            matches: Vec::new(),
            truncated: false,
        });
    }

    if let Some(result) = git_grep(root, options, query, cancel) {
        return Ok(result);
    }

    scan_files(root, options, cancel)
}

fn git_grep(
    root: &Path,
    options: &SearchOptions,
    query: &str,
    cancel: &AtomicBool,
) -> Option<SearchResult> {
    git_grep_capped(root, options, query, MAX_GIT_GREP_BYTES, cancel)
}

fn git_grep_capped(
    root: &Path,
    options: &SearchOptions,
    query: &str,
    max_bytes: usize,
    cancel: &AtomicBool,
) -> Option<SearchResult> {
    // -I: a binary file's "Binary file X matches" line has no NUL fields to
    // parse. --untracked: files an agent just created are searched too.
    let mut args = ["grep", "-z", "-n", "-I", "--untracked"]
        .map(String::from)
        .to_vec();
    if !options.case_sensitive {
        args.push("-i".to_string());
    }
    if options.whole_word {
        args.push("-w".to_string());
    }
    // Perl syntax is the closest git has to the regex the columns and
    // highlights are found with; a git built without it falls back to the scan.
    args.push(if options.regex { "-P" } else { "-F" }.to_string());
    args.push("-e".to_string());
    args.push(query.to_string());

    // Terminate option parsing so an include glob starting with `-` is treated
    // as a pathspec instead of a git grep flag.
    args.push("--".to_string());
    args.extend(pathspecs(&options.include, &options.exclude));

    let git = crate::util::git::git(root).default_pathspecs().args(&args);
    let output = match crate::files::git_output_capped(git, max_bytes, Some(cancel)) {
        Some(output) => output,
        None if cancel.load(Ordering::Acquire) => {
            return Some(SearchResult {
                matches: Vec::new(),
                truncated: false,
            });
        }
        None => return None,
    };
    // Exit code 1 is grep's "no match".
    if !output.truncated && !output.status.success() && output.status.code() != Some(1) {
        return None;
    }
    let (mut raw, mut truncated) = (output.stdout, output.truncated);
    if truncated {
        // The cap can land inside a match record. Keep only complete lines so the
        // parser never invents a match from a partial path, number, or preview.
        if let Some(line_end) = raw.iter().rposition(|byte| *byte == b'\n') {
            raw.truncate(line_end + 1);
        } else {
            raw.clear();
        }
    }

    let root = root.to_path_buf();
    let matcher = matcher(options);
    let mut matches = Vec::new();
    let mut offset = 0;
    while offset < raw.len() {
        let Some((path_bytes, next)) = read_until(&raw[offset..], 0) else {
            break;
        };
        offset += next;
        if path_bytes.is_empty() {
            continue;
        }

        let Some((line_bytes, next)) = read_until(&raw[offset..], 0) else {
            break;
        };
        offset += next;

        let line_end = raw[offset..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| offset + index)
            .unwrap_or(raw.len());
        let preview_bytes = &raw[offset..line_end];
        offset = line_end + (usize::from(line_end < raw.len()));

        let relative = String::from_utf8_lossy(path_bytes).replace('\\', "/");
        let line = std::str::from_utf8(line_bytes)
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(1);
        let preview = String::from_utf8_lossy(preview_bytes).to_string();
        let path = crate::util::paths::path_to_js(&root.join(&relative));
        let column = matcher
            .as_ref()
            .and_then(|matcher| find_with_matcher(&preview, matcher, options.whole_word))
            .unwrap_or(1);
        matches.push(SearchMatch {
            path,
            relative,
            line,
            column,
            preview,
        });
        if matches.len() >= MAX_MATCHES {
            truncated = true;
            break;
        }
    }

    Some(SearchResult { matches, truncated })
}

fn read_until(bytes: &[u8], delimiter: u8) -> Option<(&[u8], usize)> {
    let end = bytes.iter().position(|byte| *byte == delimiter)?;
    Some((&bytes[..end], end + 1))
}

fn scan_files(
    root: &Path,
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> Result<SearchResult, String> {
    let Some(matcher) = matcher(options).filter(|_| !cancel.load(Ordering::Acquire)) else {
        return Ok(SearchResult {
            matches: Vec::new(),
            truncated: false,
        });
    };

    let files = list_project_files_sync_cancellable(&root.to_string_lossy(), Some(cancel))?;
    if cancel.load(Ordering::Acquire) {
        return Ok(SearchResult {
            matches: Vec::new(),
            truncated: false,
        });
    }
    let include = glob_tokens(&options.include);
    let exclude = glob_tokens(&options.exclude);
    let mut matches = Vec::new();
    let mut truncated = false;

    'files: for file in files {
        if cancel.load(Ordering::Acquire) {
            return Ok(SearchResult {
                matches: Vec::new(),
                truncated: false,
            });
        }
        if !matches_pathspec(&file.relative, &include, &exclude) {
            continue;
        }
        let path = PathBuf::from(&file.path);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };

        for (index, line) in content.lines().enumerate() {
            if cancel.load(Ordering::Acquire) {
                return Ok(SearchResult {
                    matches: vec![],
                    truncated: false,
                });
            }
            if let Some(column) = find_with_matcher(line, &matcher, options.whole_word) {
                matches.push(SearchMatch {
                    path: file.path.clone(),
                    relative: file.relative.clone(),
                    line: (index + 1) as u32,
                    column,
                    preview: line.to_string(),
                });
                if matches.len() >= MAX_MATCHES {
                    truncated = true;
                    break 'files;
                }
            }
        }
    }

    Ok(SearchResult { matches, truncated })
}

fn find_with_matcher(line: &str, matcher: &regex::Regex, whole_word: bool) -> Option<u32> {
    first_match(line, matcher, whole_word).map(|m| (line[..m.start()].chars().count() + 1) as u32)
}

fn first_match<'a>(
    line: &'a str,
    matcher: &regex::Regex,
    whole_word: bool,
) -> Option<regex::Match<'a>> {
    matcher
        .find_iter(line)
        .find(|m| !whole_word || is_word_boundary(line, m.start(), m.len()))
}

fn is_word_boundary(line: &str, start: usize, len: usize) -> bool {
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    !line[..start].chars().next_back().is_some_and(word)
        && !line[start + len..].chars().next().is_some_and(word)
}

fn glob_tokens(value: &Option<String>) -> Vec<String> {
    value
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn matches_pathspec(relative: &str, include: &[String], exclude: &[String]) -> bool {
    if !include.is_empty() && !include.iter().any(|glob| glob_match(glob, relative)) {
        return false;
    }
    !exclude.iter().any(|glob| glob_match(glob, relative))
}

/// `path` against one pathspec as git reads it without magic: the path
/// itself, a folder holding it, or a glob where `*` also crosses folders.
fn glob_match(glob: &str, path: &str) -> bool {
    let glob = glob.trim_start_matches("./");
    if !glob.contains(['*', '?', '[']) {
        let glob = glob.trim_end_matches('/');
        return path == glob || path.starts_with(&format!("{glob}/"));
    }
    let pattern: Vec<char> = glob.chars().collect();
    let text: Vec<char> = path.chars().collect();
    path == glob || wildmatch(&pattern, &text)
}

/// fnmatch without FNM_PATHNAME: `*` any run, `?` one character, `[...]`
/// a class (`!` or `^` negates), `\` takes the next character literally.
fn wildmatch(glob: &[char], text: &[char]) -> bool {
    let (mut g, mut t) = (0, 0);
    let mut star = None;
    while t < text.len() {
        let next = match glob.get(g) {
            Some('*') => {
                star = Some((g + 1, t));
                g += 1;
                continue;
            }
            Some('?') => Some(g + 1),
            Some('[') => class(glob, g, text[t]),
            Some('\\') if g + 1 < glob.len() => (glob[g + 1] == text[t]).then_some(g + 2),
            Some(&ch) => (ch == text[t]).then_some(g + 1),
            None => None,
        };
        match (next, star) {
            (Some(next), _) => {
                g = next;
                t += 1;
            }
            (None, Some((after, from))) => {
                g = after;
                t = from + 1;
                star = Some((after, t));
            }
            (None, None) => return false,
        }
    }
    glob[g..].iter().all(|ch| *ch == '*')
}

/// Where the glob goes on after the class at `glob[at]` when `ch` is in it.
fn class(glob: &[char], at: usize, ch: char) -> Option<usize> {
    let mut i = at + 1;
    let negated = matches!(glob.get(i), Some('!' | '^'));
    if negated {
        i += 1;
    }
    let mut found = false;
    let mut first = true;
    while let Some(&member) = glob.get(i) {
        if member == ']' && !first {
            return (found != negated).then_some(i + 1);
        }
        first = false;
        let start = if member == '\\' {
            i += 1;
            *glob.get(i)?
        } else {
            member
        };
        if glob.get(i + 1) == Some(&'-') && glob.get(i + 2).is_some_and(|end| *end != ']') {
            found |= (start..=glob[i + 2]).contains(&ch);
            i += 3;
        } else {
            found |= start == ch;
            i += 1;
        }
    }
    // An unclosed `[` is a literal bracket.
    (ch == '[').then_some(at + 1)
}

fn pathspecs(include: &Option<String>, exclude: &Option<String>) -> Vec<String> {
    let mut specs = glob_tokens(include);
    for glob in glob_tokens(exclude) {
        specs.push(format!(":(exclude){glob}"));
    }
    specs
}

#[cfg(test)]
mod tests {
    use super::*;
    fn options(query: &str) -> SearchOptions {
        SearchOptions {
            cwd: String::new(),
            query: query.into(),
            case_sensitive: false,
            whole_word: false,
            regex: false,
            include: None,
            exclude: None,
        }
    }
    fn git(root: &Path, args: &[&str]) {
        assert!(crate::util::git::git(root).isolated().args(args).succeeds());
    }
    fn init_repo(root: &Path) {
        git(root, &["init", "--quiet"]);
        git(root, &["config", "core.excludesFile", ""]);
        git(
            root,
            &[
                "config",
                "core.hooksPath",
                root.join(".git/hooks").to_str().unwrap(),
            ],
        );
    }
    #[test]
    fn fallback_finds_literal_content_and_unicode_columns_and_skips_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "first\né🙂 Needle.*\n").unwrap();
        std::fs::write(dir.path().join("binary"), b"\0Needle.*").unwrap();
        let result =
            search_project(dir.path(), &options("needle.*"), &AtomicBool::new(false)).unwrap();
        assert_eq!(result.matches.len(), 1);
        assert_eq!((result.matches[0].line, result.matches[0].column), (2, 4));
        assert!(!result.truncated);
        assert!(
            search_project(dir.path(), &options("absent"), &AtomicBool::new(false))
                .unwrap()
                .matches
                .is_empty()
        );
        assert!(
            search_project(dir.path(), &options("needle"), &AtomicBool::new(true))
                .unwrap()
                .matches
                .is_empty()
        );
    }
    #[test]
    fn git_search_honors_filters_and_never_parses_partial_records_at_cap() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("many.txt"), "needle\n".repeat(2000)).unwrap();
        std::fs::write(dir.path().join("other.rs"), "needle\n").unwrap();
        git(dir.path(), &["add", "."]);
        let cancel = AtomicBool::new(false);
        let mut opts = options("needle");
        opts.include = Some("*.rs".into());
        let found = search_project(dir.path(), &opts, &cancel).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(found.matches[0].relative, "other.rs");
        let capped =
            git_grep_capped(dir.path(), &options("needle"), "needle", 256, &cancel).unwrap();
        assert!(capped.truncated);
        assert!(!capped.matches.is_empty());
        assert!(capped
            .matches
            .iter()
            .all(|m| m.preview == "needle" && m.line > 0));
        let limited = search_project(dir.path(), &options("needle"), &cancel).unwrap();
        assert_eq!(limited.matches.len(), 500);
        assert!(limited.truncated);
        assert!(search_project(dir.path(), &options("nothing"), &cancel)
            .unwrap()
            .matches
            .is_empty());
    }
    #[test]
    fn whole_word_highlight_skips_occurrences_inside_words() {
        let found = SearchMatch {
            path: String::new(),
            relative: String::new(),
            line: 1,
            column: 10,
            preview: "foobar = foo\n".into(),
        };
        let mut opts = options("foo");
        assert_eq!(
            preview_ranges(std::slice::from_ref(&found), &opts),
            vec![Some(0..3)]
        );
        opts.whole_word = true;
        assert_eq!(preview_ranges(&[found], &opts), vec![Some(9..12)]);
    }
    #[test]
    fn whole_word_unicode_does_not_slice_inside_utf8() {
        let mut opts = options("é");
        opts.whole_word = true;
        let matcher = matcher(&opts).unwrap();
        assert_eq!(find_with_matcher("café é!", &matcher, true), Some(6));
    }
    fn found(root: &Path, opts: &SearchOptions) -> Vec<(String, u32, u32)> {
        let mut found: Vec<_> = search_project(root, opts, &AtomicBool::new(false))
            .unwrap()
            .matches
            .into_iter()
            .map(|m| (m.relative, m.line, m.column))
            .collect();
        found.sort();
        found
    }
    #[test]
    fn git_search_skips_binary_matches_and_finds_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("asset.bin"), b"needle\0binary").unwrap();
        std::fs::write(dir.path().join("tracked.rs"), "let needle = 1;\n").unwrap();
        git(dir.path(), &["add", "."]);
        std::fs::write(dir.path().join("new.rs"), "fn needle() {}\n").unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(dir.path().join("ignored.rs"), "needle\n").unwrap();
        assert_eq!(
            found(dir.path(), &options("needle")),
            [("new.rs".into(), 1, 4), ("tracked.rs".into(), 1, 5)]
        );
    }
    #[test]
    fn regex_search_finds_columns_with_the_highlight_regex_with_or_without_git() {
        let plain = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        for dir in [plain.path(), repo.path()] {
            std::fs::write(dir.join("a.txt"), "version: v12 and v3\nnone here\n").unwrap();
        }
        git(repo.path(), &["add", "."]);
        let mut opts = options(r"v\d+");
        opts.regex = true;
        for dir in [plain.path(), repo.path()] {
            assert_eq!(found(dir, &opts), [("a.txt".into(), 1, 10)]);
        }
        opts.query = "(?i)NONE".into();
        opts.case_sensitive = true;
        for dir in [plain.path(), repo.path()] {
            assert_eq!(found(dir, &opts), [("a.txt".into(), 2, 1)]);
        }
        opts.query = "(".into();
        assert!(found(plain.path(), &opts).is_empty());
    }
    #[test]
    fn include_filters_match_the_same_files_with_or_without_git() {
        let plain = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let files = [
            "a.rs",
            "x.rsx",
            "a.rs.bak",
            "src/b.ts",
            "src/deep/c.ts",
            "src/deep/c.tsx",
            "docs/[id].md",
            "docs/i.md",
        ];
        for dir in [plain.path(), repo.path()] {
            for file in files {
                let path = dir.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "needle\n").unwrap();
            }
        }
        git(repo.path(), &["add", "."]);
        for include in [
            "*.rs",
            "src/**/*.ts",
            "src/*.ts",
            "src",
            "src/",
            "docs/[!i]*",
            "docs/[a-z].md",
            "*.t?",
            "*.rs,src/deep",
        ] {
            let mut opts = options("needle");
            opts.include = Some(include.into());
            let in_git = found(repo.path(), &opts);
            assert!(!in_git.is_empty(), "{include}");
            assert_eq!(found(plain.path(), &opts), in_git, "{include}");
        }
        assert!(!glob_match("*.rs", "x.rsx"));
        assert!(!glob_match("*.rs", "a.rs.bak"));
        assert!(glob_match("src/**/*.ts", "src/deep/c.ts"));
        assert!(glob_match(r"docs/\[id].md", "docs/[id].md"));
        assert!(!glob_match(r"docs/\[id].md", "docs/i.md"));
    }
    #[test]
    fn one_search_compiles_its_matcher_once() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("many.txt"), "a needle\n".repeat(50)).unwrap();
        git(dir.path(), &["add", "."]);
        let before = crate::search::compiled();
        let result = search_project(dir.path(), &options("needle"), &AtomicBool::new(false));
        assert_eq!(result.unwrap().matches.len(), 50);
        assert_eq!(crate::search::compiled() - before, 1);
    }
    #[test]
    fn test_repo_ignores_global_excludes_and_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let ignore = temp.path().join("global-ignore");
        let bad_hooks = temp.path().join("bad-hooks");
        let global_config = temp.path().join("global-gitconfig");
        std::fs::write(&ignore, "*.rs\n").unwrap();
        std::fs::create_dir(&bad_hooks).unwrap();
        let git_path = |p: &Path| p.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &global_config,
            format!(
                "[core]\n\texcludesFile = {}\n\thooksPath = {}\n",
                git_path(&ignore),
                git_path(&bad_hooks),
            ),
        )
        .unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        init_repo(&root);
        std::fs::write(root.join("new.rs"), "fn needle() {}\n").unwrap();

        let found = crate::util::git::git(&root)
            .env("GIT_CONFIG_GLOBAL", &global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .default_pathspecs()
            .args([
                "grep",
                "-z",
                "-n",
                "-I",
                "--untracked",
                "-F",
                "-e",
                "needle",
            ])
            .text()
            .unwrap_or_default();
        assert!(
            found.contains("new.rs"),
            "global excludesFile hid test fixture: {found:?}"
        );
        assert_eq!(
            crate::util::git::git(&root)
                .env("GIT_CONFIG_GLOBAL", &global_config)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["config", "core.hooksPath"])
                .value()
                .as_deref(),
            Some(root.join(".git/hooks").to_str().unwrap())
        );
    }
}
