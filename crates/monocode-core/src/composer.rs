//! Composer tokens and turn preparation, independent of the UI.
use crate::skills::DiscoveredSkill;
use std::{
    io::Read,
    ops::Range,
    path::{Path, PathBuf},
};

pub const MAX_ATTACHMENTS: usize = 20;
pub const MAX_EMBED_BYTES: u64 = 20 * 1024 * 1024;

/// Appends selected rendered text as a quote, keeping whatever is already in the draft.
pub fn append_selection_quote(draft: &str, text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = normalized.trim();
    if text.is_empty() {
        return draft.into();
    }
    let quote = text
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                ">".to_owned()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let separator = if draft.is_empty() || draft.ends_with("\n\n") {
        ""
    } else if draft.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{draft}{separator}{quote}\n\n")
}

#[cfg(test)]
mod quote_tests {
    use super::*;
    #[test]
    fn quote_preserves_existing_draft_blank_lines_and_unicode() {
        assert_eq!(
            append_selection_quote("draft", " one\r\n\r\ncafé 🙂 "),
            "draft\n\n> one\n>\n> café 🙂\n\n"
        );
        assert_eq!(append_selection_quote("draft\n", "x"), "draft\n\n> x\n\n");
        assert_eq!(append_selection_quote("draft\n\n", "x"), "draft\n\n> x\n\n");
        assert_eq!(append_selection_quote("unchanged", " \r\n "), "unchanged");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Skill,
    Mention,
    /// `$` only finds skills; picking one still inserts its `/name`.
    SkillSearch,
    /// `#` finds Inbox work items: issues and pull requests.
    WorkItem,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub trigger: Trigger,
    pub range: Range<usize>,
    pub query: String,
}

/// Byte offsets match the native editor. A trigger must start on a word boundary;
/// paths, URLs, emails, selections and IME marked text never become commands.
pub fn token_at(text: &str, cursor: usize) -> Option<Token> {
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let start = text[..cursor]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let fragment = &text[start..cursor];
    let trigger = match fragment.chars().next()? {
        '/' => Trigger::Skill,
        '@' => Trigger::Mention,
        '$' => Trigger::SkillSearch,
        '#' => Trigger::WorkItem,
        _ => return None,
    };
    let query = &fragment[1..];
    // Prices and shell variables ($5, $HOME/x) and markdown headings (##) stay text.
    if query.contains(['@', '\n', '\r'])
        || (trigger != Trigger::Mention && query.contains(['/', '.', '\\']))
        || (trigger == Trigger::SkillSearch
            && (query.contains('$') || query.starts_with(|c: char| !c.is_ascii_alphabetic())))
        || (trigger == Trigger::WorkItem && query.contains('#'))
    {
        return None;
    }
    if !live_text(text)[start..].starts_with(['/', '@', '$', '#']) {
        return None;
    }
    let end = text[cursor..]
        .find(char::is_whitespace)
        .map_or(text.len(), |i| cursor + i);
    Some(Token {
        trigger,
        range: start..end,
        query: query.to_owned(),
    })
}

pub fn consume_command<'a>(text: &'a str, command: &str) -> Option<&'a str> {
    let text = text.trim_start();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    text[..end]
        .eq_ignore_ascii_case(&format!("/{command}"))
        .then(|| text[end..].trim_start())
}

pub fn validate_attachments(paths: &[PathBuf]) -> Result<(), String> {
    if paths.len() > MAX_ATTACHMENTS {
        return Err(format!("Attach up to {MAX_ATTACHMENTS} files at a time."));
    }
    let mut total = 0;
    for path in paths {
        let meta = path
            .metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // A folder travels as its path for the agent to list or read with its
        // own tools, so it has no size to count.
        if meta.is_dir() {
            continue;
        }
        if !meta.is_file() {
            return Err(format!("{} is not a file.", path.display()));
        }
        total += meta.len();
        if total > MAX_EMBED_BYTES {
            return Err("Attachments must total 20 MB or less.".into());
        }
    }
    Ok(())
}
pub fn image_mime(path: &Path) -> Option<&'static str> {
    // A folder can't be read as an image.
    if path.is_dir() {
        return None;
    }
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}
pub fn image_data(path: &Path) -> Result<String, String> {
    use base64::Engine;
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_EMBED_BYTES + 1).read_to_end(&mut data))
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > MAX_EMBED_BYTES {
        return Err("Image is larger than 20 MB.".into());
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(data))
}
/// Decode a saved desktop image attachment off the UI thread.
pub fn decode_image_data(data: &str) -> Result<Vec<u8>, String> {
    if crate::remote::attachments::is_attachment_source(data) {
        return crate::remote::attachments::read_attachment_source(data);
    }
    use base64::Engine;
    let data = data
        .strip_prefix("data:")
        .and_then(|data| data.split_once(',').map(|(_, data)| data))
        .unwrap_or(data);
    if data.len() as u64 > MAX_EMBED_BYTES.div_ceil(3) * 4 {
        return Err("Image is larger than 20 MB.".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_EMBED_BYTES {
        return Err("Image is larger than 20 MB.".into());
    }
    Ok(bytes)
}
/// Shrink an attachment until its shorter side just covers `side` pixels, so a
/// chip never holds a full screenshot in memory. BGRA, as GPU sprites expect.
pub fn thumbnail_bgra(bytes: &[u8], side: u32) -> Result<image::RgbaImage, String> {
    let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    let short = image.width().min(image.height()).max(1);
    Ok(scaled_bgra(image, f64::from(side) / f64::from(short)))
}
/// Shrink an image until its longer side fits `side` pixels, keeping its
/// shape, for photos shown whole rather than cropped into a chip. BGRA.
pub fn fit_bgra(bytes: &[u8], side: u32) -> Result<image::RgbaImage, String> {
    let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    let long = image.width().max(image.height()).max(1);
    Ok(scaled_bgra(image, f64::from(side) / f64::from(long)))
}
fn scaled_bgra(image: image::DynamicImage, scale: f64) -> image::RgbaImage {
    let (width, height) = (image.width(), image.height());
    let mut image = if scale < 1. {
        image.thumbnail_exact(
            ((f64::from(width) * scale).round() as u32).max(1),
            ((f64::from(height) * scale).round() as u32).max(1),
        )
    } else {
        image
    }
    .into_rgba8();
    for pixel in image.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    image
}
/// Resolve only exact, boundary-delimited known skill invocations. The original
/// draft remains the visible user message; these instructions travel on the wire.
/// Skills the user disabled are never expanded.
pub fn prepare_prompt(
    text: &str,
    cwd: &str,
    attachments: &[PathBuf],
    disabled_skills: &[String],
) -> Result<String, String> {
    expand_prompt(
        text,
        cwd,
        attachments,
        disabled_skills,
        crate::skills::list_skills,
    )
}
fn expand_prompt(
    text: &str,
    cwd: &str,
    attachments: &[PathBuf],
    disabled_skills: &[String],
    discover: impl FnOnce(String, Option<Vec<String>>) -> Result<Vec<DiscoveredSkill>, String>,
) -> Result<String, String> {
    validate_attachments(attachments)?;
    let live = live_text(text);
    let mut blocks = Vec::new();
    let mut context_bytes = 0;
    let invoked = invoked_skills(&live);
    if !invoked.is_empty() {
        for skill in discover(cwd.to_owned(), Some(disabled_skills.to_vec()))? {
            if invoked.contains(skill.name.as_str()) {
                let body = read_text(Path::new(&skill.path), 256 * 1024)?;
                context_bytes += body.len();
                if context_bytes > 512 * 1024 {
                    return Err(
                        "Selected skills and attachments exceed the 512 KB text context limit."
                            .into(),
                    );
                }
                blocks.push(format!("## /{}\nSkill location: {}\nFollow this skill's instructions; resolve its relative resources from its directory.\n\n{body}", skill.name, skill.path));
            }
        }
    }
    // Mentions use full project-relative paths, including quoted paths with spaces.
    for relative in mentions(&live) {
        let path = Path::new(cwd).join(&relative);
        if let (Ok(root), Ok(path)) = (Path::new(cwd).canonicalize(), path.canonicalize()) {
            if path.starts_with(&root) && path.is_file() {
                blocks.push(format!("Referenced project file: {}", path.display()));
            }
        }
    }
    for path in attachments {
        // A folder has no text to inline; the agent lists or reads it itself.
        if path.is_dir() {
            blocks.push(format!(
                "Attached folder (list or read the files inside from this path): {}",
                path.display()
            ));
            continue;
        }
        let mut block = format!("Attached file: {}", path.display());
        if image_mime(path).is_none() {
            if let Ok(body) = read_text(path, 128 * 1024) {
                if !body.contains('\0') {
                    context_bytes += body.len();
                    if context_bytes > 512 * 1024 {
                        return Err(
                            "Selected skills and attachments exceed the 512 KB text context limit."
                                .into(),
                        );
                    }
                    block.push_str(&format!("\n<attached_file>\n{body}\n</attached_file>"));
                }
            }
        }
        blocks.push(block);
    }
    let text = if text.trim().is_empty() && !attachments.is_empty() {
        "The user attached these files or folders. Use the conversation to determine what to do with them; ask if the intent is unclear."
    } else {
        text
    };
    if blocks.is_empty() {
        Ok(text.to_owned())
    } else {
        Ok(format!("{}\n\n---\n\n{text}", blocks.join("\n\n")))
    }
}
/// The skill names `/name` words of `live` text invoke. Words that cannot be a
/// skill name, such as absolute paths, need no skill discovery.
fn invoked_skills(live: &str) -> std::collections::HashSet<&str> {
    live.split_whitespace()
        .filter_map(|word| word.strip_prefix('/'))
        .map(|name| name.trim_end_matches([',', '.', ';', '!', '?']))
        .filter(|name| {
            let (namespace, skill) = name.split_once(':').unwrap_or(("", name));
            (namespace.is_empty() || crate::skills::is_valid_skill_name(namespace))
                && crate::skills::is_valid_skill_name(skill)
        })
        .collect()
}
/// What the composer treats as the user's own words. Quoted lines, fenced code
/// blocks and inline code spans are inert: their skill and mention tokens are
/// never expanded. Inert text is blanked with spaces byte for byte, so offsets
/// into the result are offsets into `text`.
pub fn live_text(text: &str) -> String {
    let mut live = String::with_capacity(text.len());
    let mut fence: Option<(u8, usize)> = None;
    for line in text.split_inclusive('\n') {
        let body = line.trim_start();
        let marker = fence_marker(body);
        let inert = if let Some((mark, open)) = fence {
            if marker.is_some_and(|(m, count)| {
                m == mark && count >= open && body[count..].trim().is_empty()
            }) {
                fence = None;
            }
            true
        } else if marker.is_some() {
            fence = marker;
            true
        } else {
            body.starts_with('>')
        };
        if inert {
            blank(line, &mut live);
        } else {
            live_line(line, &mut live);
        }
    }
    live
}
/// An opening or closing code fence: three or more backticks or tildes.
fn fence_marker(line: &str) -> Option<(u8, usize)> {
    let mark = *line
        .as_bytes()
        .first()
        .filter(|b| matches!(b, b'`' | b'~'))?;
    let count = line.bytes().take_while(|b| *b == mark).count();
    // A backtick fence's info string has no backticks; otherwise it's inline code.
    (count >= 3 && (mark == b'~' || !line[count..].contains('`'))).then_some((mark, count))
}
fn blank(text: &str, out: &mut String) {
    for ch in text.chars() {
        if matches!(ch, '\n' | '\r') {
            out.push(ch);
        } else {
            out.extend(std::iter::repeat_n(' ', ch.len_utf8()));
        }
    }
}
/// A line with its inline code spans blanked: a run of backticks up to the
/// next run of the same length. An unmatched run stays text.
fn live_line(line: &str, out: &mut String) {
    let bytes = line.as_bytes();
    let run = |at: usize| bytes[at..].iter().take_while(|b| **b == b'`').count();
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'`' {
            at += 1;
            continue;
        }
        let open = run(at);
        let mut close = at + open;
        let end = loop {
            match bytes[close..].iter().position(|b| *b == b'`') {
                Some(found) => {
                    let start = close + found;
                    let length = run(start);
                    if length == open {
                        break Some(start + length);
                    }
                    close = start + length;
                }
                None => break None,
            }
        };
        match end {
            Some(end) => {
                out.push_str(&line[copied..at]);
                blank(&line[at..end], out);
                copied = end;
                at = end;
            }
            None => at += open,
        }
    }
    out.push_str(&line[copied..]);
}
fn read_text(path: &Path, max: usize) -> Result<String, String> {
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(max as u64 + 1).read_to_end(&mut data))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if data.len() > max {
        return Err(format!(
            "{} exceeds the text attachment limit ({max} bytes).",
            path.display()
        ));
    }
    String::from_utf8(data).map_err(|e| e.to_string())
}
/// Opens the transport context that names the MCP servers a message selected.
/// Queued messages recognise it to keep that context through edits.
pub const MCP_CONTEXT: &str = "MCP context:";
pub fn with_mcp_context(servers: &[String], text: &str) -> String {
    format!(
        "{MCP_CONTEXT} Use the configured server{} {} when relevant to this request.\n\n{text}",
        if servers.len() == 1 { "" } else { "s" },
        servers.join(", ")
    )
}
pub fn mention_text(relative: &str) -> String {
    if relative.chars().any(char::is_whitespace) {
        format!("@\"{}\"", relative.replace('"', "\\\""))
    } else {
        format!("@{relative}")
    }
}
pub fn highlight_ranges(
    text: &str,
    known: &std::collections::HashSet<String>,
) -> Vec<Range<usize>> {
    highlight_ranges_with(text, |token| known.contains(token))
}
pub fn highlight_ranges_with(
    text: &str,
    mut is_known: impl FnMut(&str) -> bool,
) -> Vec<Range<usize>> {
    static TOKENS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = TOKENS.get_or_init(|| {
        regex::Regex::new(
            r#"(?m)(?:^|\s)(/[a-z0-9][a-z0-9:-]*|@"(?:\\.|[^"\r\n])*"|@[^\s]+|#[^\s]+)"#,
        )
        .expect("composer token pattern")
    });
    pattern
        .captures_iter(&live_text(text))
        .filter_map(|capture| {
            let token = capture.get(1)?;
            is_known(token.as_str()).then(|| token.range())
        })
        .collect()
}
fn mentions(live: &str) -> Vec<String> {
    live.lines().flat_map(mentions_in_line).collect()
}
fn mentions_in_line(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut chars = text.chars().peekable();
    let mut boundary = true;
    while let Some(c) = chars.next() {
        if c == '@' && boundary {
            let quoted = chars.peek() == Some(&'"');
            if quoted {
                chars.next();
            }
            let mut path = String::new();
            while let Some(&next) = chars.peek() {
                if (quoted && next == '"') || (!quoted && next.is_whitespace()) {
                    break;
                }
                path.push(next);
                chars.next();
            }
            if quoted {
                chars.next();
            }
            result.push(path);
        }
        boundary = c.is_whitespace();
    }
    result
}

/// Maximum number of sent prompts retained in shared composer prompt history.
pub const PROMPT_HISTORY_LIMIT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryDirection {
    Up,
    Down,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptHistoryCursor {
    /// Index into the stored prompt list, or `None` when showing the live draft.
    pub index: Option<usize>,
    pub stash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptHistoryStep {
    pub cursor: PromptHistoryCursor,
    pub text: String,
}

/// Normalizes CRLF/CR line endings, drops blank prompts and consecutive
/// duplicates, and retains the newest `limit` entries.
pub fn push_prompt_history(entries: &[String], text: &str, limit: usize) -> Vec<String> {
    let value = text.replace("\r\n", "\n").replace('\r', "\n");
    if value.trim().is_empty() || limit == 0 {
        return entries.to_vec();
    }
    if entries.last().is_some_and(|last| last == &value) {
        return entries.to_vec();
    }
    let mut next = entries.to_vec();
    next.push(value);
    if next.len() > limit {
        let excess = next.len() - limit;
        next.drain(..excess);
    }
    next
}

/// Parses a persisted JSON array of prompt history strings, discarding any
/// non-string or blank elements and enforcing the history limit.
pub fn parse_prompt_history(raw: &str) -> Vec<String> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str(raw) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in items {
        if let Some(text) = item.as_str() {
            entries = push_prompt_history(&entries, text, PROMPT_HISTORY_LIMIT);
        }
    }
    entries
}

/// Whether `cursor` is on the first logical line of `text`.
pub fn is_prompt_history_up_position(text: &str, cursor: usize) -> bool {
    let mut at = cursor.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    !text[..at].contains('\n')
}

/// Whether `cursor` is on the last logical line of `text`.
pub fn is_prompt_history_down_position(text: &str, cursor: usize) -> bool {
    let mut at = cursor.min(text.len());
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    !text[at..].contains('\n')
}

/// Steps through `entries` in `direction`, stashing the live draft on the
/// first Up step and restoring it when walking Down past the newest entry.
pub fn step_prompt_history(
    entries: &[String],
    cursor: &PromptHistoryCursor,
    direction: HistoryDirection,
    current_text: &str,
) -> PromptHistoryStep {
    if entries.is_empty() {
        return PromptHistoryStep {
            cursor: cursor.clone(),
            text: current_text.to_owned(),
        };
    }
    match direction {
        HistoryDirection::Up => match cursor.index {
            None => {
                let index = entries.len() - 1;
                PromptHistoryStep {
                    cursor: PromptHistoryCursor {
                        index: Some(index),
                        stash: current_text.to_owned(),
                    },
                    text: entries[index].clone(),
                }
            }
            Some(0) => PromptHistoryStep {
                cursor: cursor.clone(),
                text: current_text.to_owned(),
            },
            Some(index) => {
                let next = index.min(entries.len()).saturating_sub(1);
                PromptHistoryStep {
                    cursor: PromptHistoryCursor {
                        index: Some(next),
                        stash: cursor.stash.clone(),
                    },
                    text: entries[next].clone(),
                }
            }
        },
        HistoryDirection::Down => match cursor.index {
            None => PromptHistoryStep {
                cursor: cursor.clone(),
                text: current_text.to_owned(),
            },
            Some(index) if index + 1 >= entries.len() => PromptHistoryStep {
                cursor: PromptHistoryCursor::default(),
                text: cursor.stash.clone(),
            },
            Some(index) => {
                let next = index + 1;
                PromptHistoryStep {
                    cursor: PromptHistoryCursor {
                        index: Some(next),
                        stash: cursor.stash.clone(),
                    },
                    text: entries[next].clone(),
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn thumbnails_cover_the_chip_and_swap_to_bgra() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(2738, 1864, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let thumb = thumbnail_bgra(&png, 108).unwrap();
        assert_eq!(thumb.dimensions(), (159, 108));
        assert_eq!(thumb.get_pixel(0, 0).0, [30, 20, 10, 255]);
        let small = thumbnail_bgra(&png, 4000).unwrap();
        assert_eq!(small.dimensions(), (2738, 1864));
        assert!(thumbnail_bgra(b"not an image", 108).is_err());
    }
    #[test]
    fn token_boundaries_and_unicode() {
        let text = "漢字 /rev tail";
        assert_eq!(token_at(text, 11).unwrap().range, 7..11);
        assert!(token_at("https://host", 12).is_none());
        assert!(token_at("me@host", 7).is_none());
        assert!(token_at("> /review", 9).is_none());
        assert!(token_at("/tmp/file", 9).is_none());
        assert_eq!(token_at("@src/ma", 7).unwrap().trigger, Trigger::Mention);
    }
    #[test]
    fn dollar_finds_skills_but_not_prices_or_variables() {
        let token = token_at("use $rev", 8).unwrap();
        assert_eq!(token.trigger, Trigger::SkillSearch);
        assert_eq!((token.range, token.query.as_str()), (4..8, "rev"));
        assert_eq!(token_at("$", 1).unwrap().query, "");
        assert_eq!(token_at("$figma:use", 10).unwrap().query, "figma:use");
        for text in ["costs $5", "$1.99", "a$b", "$HOME/bin", "$$", "> $rev"] {
            assert!(token_at(text, text.len()).is_none(), "{text}");
        }
    }
    #[test]
    fn hash_finds_work_items_but_not_headings() {
        let token = token_at("fix #ENG-12", 11).unwrap();
        assert_eq!(token.trigger, Trigger::WorkItem);
        assert_eq!((token.range, token.query.as_str()), (4..11, "ENG-12"));
        assert_eq!(token_at("#", 1).unwrap().query, "");
        for text in ["##", "a#b", "#a.b", "> #12", "C#"] {
            assert!(token_at(text, text.len()).is_none(), "{text}");
        }
        let known = ["#12".to_owned()].into_iter().collect();
        assert_eq!(highlight_ranges("see #12 and #13", &known), vec![4..7]);
    }
    #[test]
    fn prompt_history_deduplicates_normalizes_caps_and_walks_with_draft_stash() {
        assert!(push_prompt_history(&[], "  \n", PROMPT_HISTORY_LIMIT).is_empty());
        assert_eq!(
            push_prompt_history(&["hello".into()], "hello", PROMPT_HISTORY_LIMIT),
            vec!["hello"]
        );
        assert_eq!(
            push_prompt_history(&["hello".into()], "Hello", PROMPT_HISTORY_LIMIT),
            vec!["hello", "Hello"]
        );
        assert_eq!(
            push_prompt_history(&[], "a\r\nb", PROMPT_HISTORY_LIMIT),
            vec!["a\nb"]
        );
        let filled: Vec<String> = (0..PROMPT_HISTORY_LIMIT).map(|i| format!("p{i}")).collect();
        let capped = push_prompt_history(&filled, "newest", PROMPT_HISTORY_LIMIT);
        assert_eq!(capped.len(), PROMPT_HISTORY_LIMIT);
        assert_eq!(capped[0], "p1");
        assert_eq!(capped.last().unwrap(), "newest");

        assert!(is_prompt_history_up_position("ab\ncd", 1));
        assert!(!is_prompt_history_up_position("ab\ncd", 3));
        assert!(is_prompt_history_down_position("ab\ncd", 4));
        assert!(!is_prompt_history_down_position("ab\ncd", 1));

        let entries: Vec<String> = ["first", "second", "third"]
            .into_iter()
            .map(String::from)
            .collect();
        let start = step_prompt_history(
            &entries,
            &PromptHistoryCursor::default(),
            HistoryDirection::Up,
            "draft",
        );
        assert_eq!(start.text, "third");
        assert_eq!(start.cursor.index, Some(2));
        assert_eq!(start.cursor.stash, "draft");

        let older = step_prompt_history(&entries, &start.cursor, HistoryDirection::Up, &start.text);
        assert_eq!(older.text, "second");

        let oldest =
            step_prompt_history(&entries, &older.cursor, HistoryDirection::Up, &older.text);
        assert_eq!(oldest.text, "first");
        assert_eq!(oldest.cursor.index, Some(0));

        let clamped =
            step_prompt_history(&entries, &oldest.cursor, HistoryDirection::Up, &oldest.text);
        assert_eq!(clamped, oldest);

        let back =
            step_prompt_history(&entries, &start.cursor, HistoryDirection::Down, &start.text);
        assert_eq!(back.text, "draft");
        assert_eq!(back.cursor, PromptHistoryCursor::default());

        assert_eq!(parse_prompt_history("{"), Vec::<String>::new());
        assert_eq!(parse_prompt_history("null"), Vec::<String>::new());
        assert_eq!(
            parse_prompt_history(r#"["ok", 1, "", "also"]"#),
            vec!["ok", "also"]
        );
    }
    #[test]
    fn replacement_and_commands_have_exact_boundaries() {
        assert_eq!(consume_command(" /PLAN fix this", "plan"), Some("fix this"));
        assert_eq!(consume_command("/plan-extra", "plan"), None);
        assert_eq!(
            mentions(&live_text("Use @\"src/my file.rs\" and @src/lib.rs")),
            vec!["src/my file.rs", "src/lib.rs"]
        );
        assert_eq!(
            mentions(&live_text(
                "> @quoted.rs\n  > @also-quoted.rs\nUse @actual.rs"
            )),
            vec!["actual.rs"]
        );
        assert!(crate::search::fuzzy_score("cpr", "src/composer.rs").is_some());
        assert!(crate::search::fuzzy_score("xyz", "src/composer.rs").is_none());
    }
    fn skill(root: &Path, name: &str, body: &str) -> DiscoveredSkill {
        let path = root.join(format!(".agents/skills/{name}/SKILL.md"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        DiscoveredSkill {
            name: name.into(),
            description: String::new(),
            path: path.to_string_lossy().into_owned(),
            scope: "project".into(),
            source: "agents".into(),
            origin: None,
        }
    }
    #[test]
    fn skills_and_text_attachments_reach_the_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let found = skill(root, "native-test-skill", "Inspect before edits.");
        let file = root.join("context.txt");
        std::fs::write(&file, "useful context").unwrap();
        let prompt = expand_prompt(
            "/native-test-skill do it",
            root.to_str().unwrap(),
            &[file],
            &[],
            |_, _| Ok(vec![found]),
        )
        .unwrap();
        assert!(prompt.contains("Inspect before edits."));
        assert!(prompt.contains("useful context"));
        assert!(prompt.ends_with("/native-test-skill do it"));
    }
    #[test]
    fn disabled_skills_are_not_expanded() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let disabled = skill(project.path(), "review", "Disabled project review.");
        skill(home.path(), "review", "Personal review.");
        // list_skills reads the real home folder; this discovery reads a
        // temporary one with the disabled list the prompt hands it.
        let prompt = expand_prompt(
            "/review this",
            project.path().to_str().unwrap(),
            &[],
            std::slice::from_ref(&disabled.path),
            |cwd, disabled| {
                Ok(crate::skills::list_skills_from(
                    Path::new(&cwd),
                    Some(home.path()),
                    None,
                    disabled.as_deref(),
                ))
            },
        )
        .unwrap();
        assert!(prompt.contains("Personal review."), "{prompt}");
        assert!(!prompt.contains("Disabled project review."), "{prompt}");
    }
    #[test]
    fn words_that_cannot_name_a_skill_skip_skill_discovery() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().to_str().unwrap();
        let discovers = |text: &str| {
            let mut discovered = false;
            expand_prompt(text, cwd, &[], &[], |_, _| {
                discovered = true;
                Ok(Vec::new())
            })
            .unwrap();
            discovered
        };
        assert!(!discovers("read /Users/me/notes.txt and /tmp/a.log"));
        assert!(!discovers(
            "```\n/deploy now\n```\n> /review\nrun `/deploy`"
        ));
        assert!(discovers("run /deploy, please"));
        assert!(discovers("/plugin:review"));
    }
    #[test]
    fn fenced_and_inline_code_never_expand_skills_or_mentions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let deploy = skill(root, "deploy", "Deploy instructions.");
        std::fs::write(root.join("secret.txt"), "x").unwrap();
        let text = "Explain this:\n```sh\n/deploy @secret.txt\n```\n~~~\n/deploy\n~~~\nand `run /deploy @secret.txt` ``a ` /deploy``";
        let prompt = expand_prompt(text, root.to_str().unwrap(), &[], &[], |_, _| {
            Ok(vec![deploy.clone()])
        })
        .unwrap();
        assert_eq!(prompt, text);
        let prompt = expand_prompt(
            "```\nunclosed\n```\n/deploy @secret.txt",
            root.to_str().unwrap(),
            &[],
            &[],
            |_, _| Ok(vec![deploy]),
        )
        .unwrap();
        assert!(prompt.contains("Deploy instructions."));
        assert!(prompt.contains("Referenced project file"));
    }
    #[test]
    fn live_text_keeps_offsets_and_blanks_only_inert_text() {
        let text = "café `/x` /y\n> @q 🙂\n```\n/z\n```\n/w";
        let live = live_text(text);
        assert_eq!(live.len(), text.len());
        assert_eq!(live, "café      /y\n         \n   \n  \n   \n/w");
        assert!(token_at("```\n/rev", 8).is_none());
        assert!(token_at("`/rev` /rev", 11).is_some());
        let known = ["/y".to_owned(), "/x".to_owned()].into();
        assert_eq!(highlight_ranges(text, &known), vec![11..13]);
    }
    #[test]
    fn attachments_accept_folders_without_counting_their_size() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("src");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("large.bin"),
            vec![0; MAX_EMBED_BYTES as usize + 1],
        )
        .unwrap();
        let file = temp.path().join("notes.txt");
        std::fs::write(&file, "notes").unwrap();
        assert!(validate_attachments(&[folder, file]).is_ok());
        let missing = temp.path().join("missing");
        assert!(validate_attachments(&[missing]).is_err());
    }
    #[test]
    fn folders_reach_the_prompt_as_paths() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("src");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("main.rs"), "fn secret_body() {}").unwrap();
        let prompt = prepare_prompt(
            "what is inside",
            temp.path().to_str().unwrap(),
            std::slice::from_ref(&folder),
            &[],
        )
        .unwrap();
        assert!(prompt.contains(&format!(
            "Attached folder (list or read the files inside from this path): {}",
            folder.display()
        )));
        assert!(!prompt.contains("Attached file:"));
        assert!(!prompt.contains("secret_body"));
        assert!(prompt.ends_with("what is inside"));
        let silent = prepare_prompt("", temp.path().to_str().unwrap(), &[folder], &[]).unwrap();
        assert!(silent.ends_with("The user attached these files or folders. Use the conversation to determine what to do with them; ask if the intent is unclear."));
    }
}
