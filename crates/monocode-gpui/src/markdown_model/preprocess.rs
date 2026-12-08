//! Pre-parser normalization for Markdown produced by LLMs (notably Antigravity /
//! Gemini): keeps currency and shell `$` from triggering `pulldown-cmark`'s
//! math parser, normalizes `\(...\)` / `\[...\]` LaTeX delimiters and bare
//! prose LaTeX commands, repairs unencoded spaces in `file://` links and stray
//! interior spaces before closing `**`, while preserving exact source byte
//! mappings for incremental reparsing.
use super::{format_math, math_symbol};
use std::borrow::Cow;

#[derive(Default)]
pub(super) struct SourceMap {
    edits: Vec<SourceEdit>,
}

struct SourceEdit {
    prep_start: usize,
    prep_end: usize,
    orig_start: usize,
    orig_end: usize,
}

impl SourceMap {
    pub(super) fn to_orig_start(&self, pos: usize) -> usize {
        if self.edits.is_empty() {
            return pos;
        }
        let ix = self.edits.partition_point(|e| e.prep_end <= pos);
        if let Some(edit) = self.edits.get(ix)
            && pos >= edit.prep_start
        {
            return edit.orig_start;
        }
        if ix == 0 {
            pos
        } else {
            let prev = &self.edits[ix - 1];
            prev.orig_end + (pos - prev.prep_end)
        }
    }

    pub(super) fn to_orig_end(&self, pos: usize) -> usize {
        if self.edits.is_empty() {
            return pos;
        }
        let ix = self.edits.partition_point(|e| e.prep_start < pos);
        if ix == 0 {
            return pos;
        }
        let prev = &self.edits[ix - 1];
        if pos <= prev.prep_end {
            prev.orig_end
        } else {
            prev.orig_end + (pos - prev.prep_end)
        }
    }
}

struct Builder<'a> {
    orig: &'a str,
    out: String,
    copied: usize,
    edits: Vec<SourceEdit>,
}

impl<'a> Builder<'a> {
    fn new(orig: &'a str) -> Self {
        Self {
            orig,
            out: String::new(),
            copied: 0,
            edits: Vec::new(),
        }
    }

    fn replace(&mut self, orig_start: usize, orig_end: usize, replacement: &str) {
        debug_assert!(
            orig_start >= self.copied && orig_start <= orig_end && orig_end <= self.orig.len()
        );
        if self.edits.is_empty() {
            self.out.reserve(self.orig.len() + 16);
        }
        self.out.push_str(&self.orig[self.copied..orig_start]);
        let prep_start = self.out.len();
        self.out.push_str(replacement);
        let prep_end = self.out.len();
        self.edits.push(SourceEdit {
            prep_start,
            prep_end,
            orig_start,
            orig_end,
        });
        self.copied = orig_end;
    }

    fn finish(mut self) -> (Cow<'a, str>, SourceMap) {
        if self.edits.is_empty() {
            return (Cow::Borrowed(self.orig), SourceMap::default());
        }
        self.out.push_str(&self.orig[self.copied..]);
        (Cow::Owned(self.out), SourceMap { edits: self.edits })
    }
}

pub(super) fn preprocess_markdown(text: &str) -> (Cow<'_, str>, SourceMap) {
    if !text.contains('$')
        && !text.contains('\\')
        && !text.contains("file://")
        && !text.contains(" **")
    {
        return (Cow::Borrowed(text), SourceMap::default());
    }

    let bytes = text.as_bytes();
    let mut builder = Builder::new(text);
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut prev_line_blank = true;
    let mut in_indented_code = false;
    let mut in_list_context = false;
    let mut fence: Option<(u8, usize, usize)> = None;
    let mut line_is_table = false;
    let mut bold_open: Option<usize> = None;
    let mut bold_has_content = false;

    while i < bytes.len() {
        if at_line_start {
            let line_end = text[i..].find('\n').map_or(bytes.len(), |rel| i + rel);
            let line = &text[i..line_end];
            let (bq_depth, rest) = strip_blockquote_prefix(line);
            let fence_info = detect_fence(rest);

            if let Some((f_marker, f_width, f_bq)) = fence {
                if bq_depth < f_bq {
                    fence = None;
                } else {
                    if let Some((marker, width, trailing)) = fence_info
                        && marker == f_marker
                        && width >= f_width
                        && trailing.trim().is_empty()
                    {
                        fence = None;
                    }
                    i = (line_end + 1).min(bytes.len());
                    prev_line_blank = false;
                    in_indented_code = false;
                    bold_open = None;
                    bold_has_content = false;
                    continue;
                }
            }

            if let Some((marker, width, _)) = fence_info {
                fence = Some((marker, width, bq_depth));
                i = (line_end + 1).min(bytes.len());
                prev_line_blank = false;
                in_indented_code = false;
                bold_open = None;
                bold_has_content = false;
                continue;
            }

            if bq_depth == 0 && rest.trim().is_empty() {
                prev_line_blank = true;
                bold_open = None;
                bold_has_content = false;
                i = (line_end + 1).min(bytes.len());
                continue;
            }

            if bq_depth == 0 {
                let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
                let indented = leading_spaces >= 4 || line.starts_with('\t');
                if indented && !in_list_context && (prev_line_blank || in_indented_code) {
                    in_indented_code = true;
                    prev_line_blank = false;
                    bold_open = None;
                    bold_has_content = false;
                    i = (line_end + 1).min(bytes.len());
                    continue;
                }
                in_indented_code = false;
                if starts_list_item(line) {
                    in_list_context = true;
                } else if leading_spaces < 2 && !line.starts_with('\t') {
                    in_list_context = false;
                }
            } else {
                in_indented_code = false;
                in_list_context = false;
            }

            prev_line_blank = false;
            line_is_table = rest.trim_start().starts_with('|');
            bold_open = None;
            bold_has_content = false;
            at_line_start = false;
        }

        match bytes[i] {
            b'\n' => {
                i += 1;
                at_line_start = true;
                bold_open = None;
                bold_has_content = false;
            }
            b'`' => {
                let width = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                if bold_open.is_some() {
                    bold_has_content = true;
                }
                if let Some(close) = find_code_span_close(text, i + width, width) {
                    if text[i..close + width].contains('\n') {
                        bold_open = None;
                        bold_has_content = false;
                    }
                    i = close + width;
                } else {
                    i += width;
                }
            }
            b']' if bytes.get(i + 1) == Some(&b'(') => {
                if bold_open.is_some() {
                    bold_has_content = true;
                }
                if let Some(next_i) = scan_link_destination(text, i + 2, &mut builder) {
                    if text[i..next_i].contains('\n') {
                        bold_open = None;
                        bold_has_content = false;
                    }
                    i = next_i;
                } else {
                    i += 2;
                }
            }
            b'<' => {
                if bold_open.is_some() {
                    bold_has_content = true;
                }
                if let Some(close) = find_autolink_close(text, i) {
                    i = close + 1;
                } else {
                    i += 1;
                }
            }
            b'h' | b'H' | b'w' | b'W' if starts_bare_url(text, i) => {
                if bold_open.is_some() {
                    bold_has_content = true;
                }
                i = scan_bare_url_end(text, i);
            }
            b'$' => {
                if bold_open.is_some() {
                    bold_has_content = true;
                }
                if bytes.get(i + 1) == Some(&b'$') {
                    // Display math `$$...$$`: keep verbatim when closed within the same block;
                    // escape unclosed `$$` (such as shell PIDs) so it stays literal.
                    if let Some(close) = find_display_math_close(text, i + 2)
                        && !text[i + 2..close].trim().is_empty()
                    {
                        if text[i..close + 2].contains('\n') {
                            bold_open = None;
                            bold_has_content = false;
                        }
                        i = close + 2;
                    } else {
                        builder.replace(i, i + 2, "\\$\\$");
                        i += 2;
                    }
                } else if let Some(close) = find_inline_math_close(text, i, line_is_table) {
                    i = close + 1;
                } else {
                    builder.replace(i, i + 1, "\\$");
                    i += 1;
                }
            }
            b'\\' => {
                if bold_open.is_some() {
                    bold_has_content = true;
                }
                if i + 1 >= bytes.len() {
                    i += 1;
                    continue;
                }
                match bytes[i + 1] {
                    b'\\' => {
                        i += 2;
                    }
                    b'(' => {
                        if let Some(close) = find_paren_math_close(text, i + 2) {
                            let inner = text[i + 2..close].trim();
                            if !inner.is_empty() && is_plausible_inline_math(inner) {
                                let escaped = escape_unescaped_dollars(inner);
                                builder.replace(i, close + 2, &format!("${escaped}$"));
                                i = close + 2;
                                continue;
                            }
                        }
                        i += 2;
                    }
                    b'[' => {
                        if let Some(close) = find_bracket_math_close(text, i + 2) {
                            let raw_inner = &text[i + 2..close];
                            let trimmed = raw_inner.trim();
                            if is_plausible_bracket_math(raw_inner, trimmed) {
                                let standalone = is_standalone_span(text, i, close + 2);
                                let replacement = if standalone || raw_inner.contains('\n') {
                                    format!("$${raw_inner}$$")
                                } else {
                                    let escaped = escape_unescaped_dollars(trimmed);
                                    format!("${escaped}$")
                                };
                                builder.replace(i, close + 2, &replacement);
                                if raw_inner.contains('\n') {
                                    bold_open = None;
                                    bold_has_content = false;
                                }
                                i = close + 2;
                                continue;
                            }
                        }
                        i += 2;
                    }
                    b if b.is_ascii_alphabetic() => {
                        let mut end = i + 1;
                        while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
                            end += 1;
                        }
                        let cmd = &text[i + 1..end];
                        if let Some((repl_end, replacement)) = rewrite_bare_latex(text, i, end, cmd)
                        {
                            builder.replace(i, repl_end, &replacement);
                            i = repl_end;
                        } else {
                            i = end;
                        }
                    }
                    _ => {
                        let ch = text[i + 1..].chars().next().unwrap();
                        i += 1 + ch.len_utf8();
                    }
                }
            }
            b'*' => {
                let width = bytes[i..].iter().take_while(|&&b| b == b'*').count();
                if width != 2 {
                    if bold_open.is_some() {
                        bold_has_content = true;
                    }
                    i += width;
                    continue;
                }
                let prev = text[..i].chars().next_back();
                let next = text[i + 2..].chars().next();
                if let Some(open_at) = bold_open {
                    if prev.is_some_and(|c| !c.is_whitespace()) {
                        bold_open = None;
                        bold_has_content = false;
                    } else if bold_has_content
                        && prev.is_some_and(|c| matches!(c, ' ' | '\t'))
                        && next.is_none_or(is_bold_closer_after)
                    {
                        let mut space_start = i;
                        while space_start > open_at + 2
                            && matches!(bytes[space_start - 1], b' ' | b'\t')
                        {
                            space_start -= 1;
                        }
                        if space_start > open_at + 2 && space_start >= builder.copied {
                            builder.replace(space_start, i + 2, "**");
                            bold_open = None;
                            bold_has_content = false;
                        }
                    }
                } else if is_bold_opener(prev, next) {
                    bold_open = Some(i);
                    bold_has_content = false;
                }
                i += 2;
            }
            _ => {
                let ch = text[i..].chars().next().unwrap();
                if bold_open.is_some() && !ch.is_whitespace() {
                    bold_has_content = true;
                }
                i += ch.len_utf8();
            }
        }
    }

    builder.finish()
}

fn is_bold_opener(prev: Option<char>, next: Option<char>) -> bool {
    let Some(next) = next else {
        return false;
    };
    if next.is_whitespace() || next == '*' {
        return false;
    }
    if next.is_ascii_punctuation() || is_unicode_punct(next) {
        prev.is_none_or(|c| c.is_whitespace() || c.is_ascii_punctuation() || is_unicode_punct(c))
    } else {
        true
    }
}

fn is_bold_closer_after(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | ')'
                | ']'
                | '}'
                | '—'
                | '–'
                | '»'
                | '”'
                | '’'
                | '…'
                | '。'
                | '，'
        )
}

fn is_unicode_punct(ch: char) -> bool {
    matches!(
        ch,
        '«' | '»'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '—'
            | '–'
            | '…'
            | '（'
            | '）'
            | '「'
            | '」'
            | '《'
            | '》'
            | '【'
            | '】'
            | '。'
            | '，'
            | '！'
            | '？'
            | '；'
            | '：'
            | '、'
    )
}

fn starts_list_item(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    if indent > 3 {
        return false;
    }
    let bytes = trimmed.as_bytes();
    if matches!(bytes.first(), Some(b'-' | b'*' | b'+'))
        && bytes.get(1).is_none_or(|b| matches!(b, b' ' | b'\t'))
    {
        return true;
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    digits > 0
        && digits <= 9
        && matches!(bytes.get(digits), Some(b'.' | b')'))
        && bytes
            .get(digits + 1)
            .is_none_or(|b| matches!(b, b' ' | b'\t'))
}

fn read_closed_braced(input: &str, pos: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut start = pos;
    while start < bytes.len() && matches!(bytes[start], b' ' | b'\t') {
        start += 1;
    }
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let limit = input[start + 1..]
        .find('\n')
        .map_or(bytes.len(), |rel| start + 1 + rel);
    let mut i = start + 1;
    let mut level = 1usize;
    while i < limit {
        match bytes[i] {
            b'\\' => {
                if i + 1 < limit {
                    let ch = input[i + 1..limit].chars().next().unwrap();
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
                    return Some(i + 1);
                }
                i += 1;
            }
            _ => {
                let ch = input[i..limit].chars().next().unwrap();
                i += ch.len_utf8();
            }
        }
    }
    None
}

fn strip_blockquote_prefix(mut line: &str) -> (usize, &str) {
    let mut depth = 0;
    loop {
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        if spaces <= 3 && line.as_bytes().get(spaces) == Some(&b'>') {
            depth += 1;
            line = &line[spaces + 1..];
            if let Some(rest) = line.strip_prefix(' ') {
                line = rest;
            }
        } else {
            break;
        }
    }
    (depth, line)
}

fn detect_fence(line: &str) -> Option<(u8, usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    if indent > 3 {
        return None;
    }
    let marker = *trimmed.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let width = trimmed.bytes().take_while(|&b| b == marker).count();
    if width < 3 {
        return None;
    }
    let trailing = &trimmed[width..];
    if marker == b'`' && trailing.contains('`') {
        return None;
    }
    Some((marker, width, trailing))
}

/// End of the current paragraph/block (stops at a blank line or code fence).
fn block_end(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let mut pos = from;
    while let Some(rel) = text[pos..].find('\n') {
        let next_line = pos + rel + 1;
        if next_line >= bytes.len() {
            return bytes.len();
        }
        let line_end = text[next_line..]
            .find('\n')
            .map_or(bytes.len(), |r| next_line + r);
        let line = &text[next_line..line_end];
        let (_, rest) = strip_blockquote_prefix(line);
        if rest.trim().is_empty() || detect_fence(rest).is_some() {
            return pos + rel;
        }
        pos = next_line;
    }
    bytes.len()
}

fn find_code_span_close(text: &str, from: usize, width: usize) -> Option<usize> {
    let limit = block_end(text, from);
    let bytes = text.as_bytes();
    let mut i = from;
    while i < limit {
        if bytes[i] == b'`' {
            let run = bytes[i..limit].iter().take_while(|&&b| b == b'`').count();
            if run == width {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn scan_link_destination(text: &str, start: usize, builder: &mut Builder<'_>) -> Option<usize> {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'<' {
        let mut i = start + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\n' => return None,
                b'\\' => i = (i + 2).min(bytes.len()),
                b'>' => {
                    let mut j = i + 1;
                    while j < bytes.len() && bytes[j] != b')' && bytes[j] != b'\n' {
                        j += 1;
                    }
                    return (bytes.get(j) == Some(&b')')).then_some(j + 1);
                }
                _ => i += 1,
            }
        }
        return None;
    }

    let limit = block_end(text, start);
    let mut i = start;
    let mut depth = 1usize;
    let mut saw_newline = false;
    while i < limit {
        match bytes[i] {
            b'\\' => i = (i + 2).min(limit),
            b'\n' => {
                saw_newline = true;
                i += 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    if !saw_newline {
                        let dest = &text[start..i];
                        if dest.starts_with("file://") && dest.contains(' ') {
                            let url_len = strip_link_title_len(dest);
                            let url = &dest[..url_len];
                            if url.contains(' ') && start >= builder.copied {
                                let encoded = url.replace(' ', "%20");
                                builder.replace(start, start + url_len, &encoded);
                            }
                        }
                    }
                    return Some(i + 1);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn strip_link_title_len(dest: &str) -> usize {
    let trimmed = dest.trim_end();
    for quote in ['"', '\''] {
        if let Some(without_end) = trimmed.strip_suffix(quote)
            && let Some(open) = without_end.rfind(quote)
            && open > 0
            && without_end.as_bytes()[open - 1].is_ascii_whitespace()
        {
            return without_end[..open].trim_end().len();
        }
    }
    trimmed.len()
}

fn find_autolink_close(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start + 1..];
    let close = rest.find(['>', '\n', ' ', '\t'])?;
    if rest.as_bytes()[close] != b'>' || close < 3 {
        return None;
    }
    let inner = &rest[..close];
    let is_uri = inner.contains("://")
        || inner.starts_with("mailto:")
        || (inner.contains('@') && inner.contains('.'));
    is_uri.then_some(start + 1 + close)
}

fn starts_bare_url(text: &str, at: usize) -> bool {
    if at > 0 {
        let prev = text[..at].chars().next_back().unwrap();
        if prev.is_ascii_alphabetic() || prev == '.' || prev == '/' {
            return false;
        }
    }
    let rest = &text[at..];
    let starts_scheme = rest
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        || rest
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("http://"));
    if starts_scheme {
        return true;
    }
    rest.get(..4)
        .is_some_and(|s| s.eq_ignore_ascii_case("www."))
        && rest[4..].chars().next().is_some_and(char::is_alphanumeric)
}

fn scan_bare_url_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut paren_depth = 0usize;
    while i < bytes.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch.is_whitespace() || matches!(ch, '<' | '`' | '"' | '\'' | ']') {
            break;
        }
        if ch == '(' {
            paren_depth += 1;
        } else if ch == ')' {
            if paren_depth == 0 {
                break;
            }
            paren_depth -= 1;
        }
        i += ch.len_utf8();
    }
    i
}

fn find_display_math_close(text: &str, from: usize) -> Option<usize> {
    let limit = block_end(text, from);
    let bytes = text.as_bytes();
    let mut i = from;
    while i + 1 < limit {
        match bytes[i] {
            b'\\' => i = (i + 2).min(limit),
            b'`' => {
                let width = bytes[i..limit].iter().take_while(|&&b| b == b'`').count();
                if let Some(close) = find_code_span_close(text, i + width, width) {
                    i = (close + width).min(limit);
                } else {
                    i += width;
                }
            }
            b'$' if bytes[i + 1] == b'$' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn find_inline_math_close(text: &str, open: usize, line_is_table: bool) -> Option<usize> {
    let prev = text[..open].chars().next_back();
    let next = text[open + 1..].chars().next()?;
    if prev.is_some_and(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    if next.is_whitespace()
        || matches!(
            next,
            '$' | '*' | '`' | ')' | ']' | ',' | ';' | ':' | '!' | '?'
        )
    {
        return None;
    }

    let bytes = text.as_bytes();
    let line_end = text[open + 1..]
        .find('\n')
        .map_or(bytes.len(), |rel| open + 1 + rel);
    let mut i = open + 1;
    while i < line_end {
        match bytes[i] {
            b'\\' => {
                i += 1;
                if i < line_end {
                    i += text[i..line_end].chars().next().unwrap().len_utf8();
                }
            }
            b'`' => return None,
            b'|' if line_is_table => return None,
            b'*' if bytes.get(i + 1) == Some(&b'*') => return None,
            b'_' if bytes.get(i + 1) == Some(&b'_') => return None,
            b'$' => {
                if bytes.get(i + 1) == Some(&b'$') {
                    return None;
                }
                let before_close = text[open + 1..i].chars().next_back()?;
                let after_close = text[i + 1..].chars().next();
                if before_close.is_whitespace()
                    || after_close.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    // An unescaped `$` inside single-dollar math is never valid LaTeX
                    // (currency like `$1,50–$2,50` or `$10 per $n$`). Stop immediately
                    // so we escape the opening `$` instead of swallowing past `$n`.
                    return None;
                }
                let inner = &text[open + 1..i];
                return is_plausible_inline_math(inner).then_some(i);
            }
            _ => {
                i += text[i..line_end].chars().next().unwrap().len_utf8();
            }
        }
    }
    None
}

fn find_paren_math_close(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let line_end = text[from..]
        .find('\n')
        .map_or(bytes.len(), |rel| from + rel);
    let mut i = from;
    while i < line_end {
        match bytes[i] {
            b'`' => return None,
            b'*' if bytes.get(i + 1) == Some(&b'*') => return None,
            b'\\' => {
                if bytes.get(i + 1) == Some(&b')') {
                    return Some(i);
                }
                i += 1;
                if i < line_end {
                    i += text[i..line_end].chars().next().unwrap().len_utf8();
                }
            }
            _ => i += text[i..line_end].chars().next().unwrap().len_utf8(),
        }
    }
    None
}

fn find_bracket_math_close(text: &str, from: usize) -> Option<usize> {
    let limit = block_end(text, from);
    let bytes = text.as_bytes();
    let mut i = from;
    while i < limit {
        match bytes[i] {
            b'`' => return None,
            b'\\' => {
                if bytes.get(i + 1) == Some(&b']') {
                    return Some(i);
                }
                i += 1;
                if i < limit {
                    i += text[i..limit].chars().next().unwrap().len_utf8();
                }
            }
            _ => i += text[i..limit].chars().next().unwrap().len_utf8(),
        }
    }
    None
}

fn is_standalone_span(text: &str, start: usize, end: usize) -> bool {
    let line_start = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let (_, before) = strip_blockquote_prefix(&text[line_start..start]);
    if !before.trim().is_empty() {
        return false;
    }
    let line_end = text[end..].find('\n').map_or(text.len(), |rel| end + rel);
    text[end..line_end].trim().is_empty()
}

fn contains_latex_command(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            if bytes[i + 1].is_ascii_alphabetic() {
                return true;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    false
}

fn is_plausible_bracket_math(raw: &str, trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if contains_latex_command(trimmed) {
        return true;
    }
    if trimmed.contains('^') || trimmed.contains('_') {
        return true;
    }
    if raw.contains('\n')
        && trimmed.chars().any(|c| {
            matches!(
                c,
                '=' | '<'
                    | '>'
                    | '+'
                    | '-'
                    | '≤'
                    | '≥'
                    | '≠'
                    | '≈'
                    | '±'
                    | '×'
                    | '→'
                    | '∑'
                    | '∫'
            )
        })
    {
        return true;
    }
    trimmed.chars().any(|c| {
        matches!(
            c,
            '=' | '≤'
                | '≥'
                | '≠'
                | '≈'
                | '±'
                | '×'
                | '÷'
                | '→'
                | '⇒'
                | '∈'
                | '∀'
                | '∃'
                | '∑'
                | '∫'
        )
    })
}

fn is_plausible_inline_math(inner: &str) -> bool {
    if inner.is_empty()
        || inner.contains('\n')
        || inner.contains('`')
        || inner.contains("**")
        || inner.contains("__")
        || inner.contains("](")
        || inner.contains("http://")
        || inner.contains("https://")
    {
        return false;
    }
    if contains_latex_command(inner) {
        return true;
    }
    // `${NAME}` shell expansions: a leading brace group with no script marks is prose.
    if inner.starts_with('{') && !inner.contains(['^', '_', '\\']) {
        return false;
    }
    // Reject obvious currency ranges / amounts without LaTeX commands:
    // e.g. `1,50 – 2,50`, `30/mese`, `100k`, `50 USD`, `10 o 20`.
    if inner.contains('–') || inner.contains('—') {
        return false;
    }
    if looks_like_currency_amount(inner) {
        return false;
    }
    if inner.contains('^') || inner.contains('_') || inner.contains('{') || inner.contains('}') {
        return true;
    }
    let has_math_op = inner.chars().any(|c| {
        matches!(
            c,
            '=' | '<'
                | '>'
                | '+'
                | '-'
                | '*'
                | '/'
                | '|'
                | '≤'
                | '≥'
                | '≠'
                | '≈'
                | '±'
                | '×'
                | '÷'
                | '→'
                | '⇒'
                | '∈'
                | '∀'
                | '∃'
        )
    });
    let multi_letter_words = count_multi_letter_words(inner);
    if has_math_op {
        // Allow expressions like `p < 0.05`, `n - 1`, `a / b`, `loss = prev + delta`,
        // while rejecting long natural-language sentences accidentally caught between `$`.
        return multi_letter_words <= 3;
    }
    // Without LaTeX commands or math operators, allow compact symbols, numbers,
    // tuples, or function calls (`x`, `O(n)`, `O(n log n)`, `f(x, y)`, `3.14`),
    // rejecting prose spans like `10 o 20` or `per month`.
    if inner.len() > 32 || multi_letter_words >= 2 {
        return false;
    }
    if inner.as_bytes()[0].is_ascii_digit() {
        return !inner.contains(' ')
            && inner
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | ','));
    }
    if inner.contains(' ') {
        // Space without math operators is only plausible in comma tuples (`x, y`)
        // or parenthesized calls (`O(n log n)`, `f(x, y)`).
        return inner.contains(',') || (inner.contains('(') && inner.contains(')'));
    }
    true
}

fn looks_like_currency_amount(inner: &str) -> bool {
    let trimmed = inner.trim_start_matches(['~', '+', '-']);
    if !trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return false;
    }
    // `<digits>/<word>` like `30/mese`, `10/mo`, `5/hr`, `0.05/1k`
    if let Some(slash) = trimmed.find('/') {
        let before = &trimmed[..slash];
        let after = &trimmed[slash + 1..];
        let before_num = !before.is_empty()
            && before
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | ' '));
        let after_word = after.chars().filter(|c| c.is_alphabetic()).count() >= 2;
        if before_num && after_word {
            return true;
        }
    }
    // `<digits><space><word>` without math operators (e.g. `50 USD`, `10 o 20`, `100 per month`)
    if let Some(space) = trimmed.find(' ') {
        let before = &trimmed[..space];
        let after = trimmed[space + 1..].trim_start();
        let before_num = !before.is_empty()
            && before
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | ','));
        if before_num && after.chars().next().is_some_and(char::is_alphabetic) {
            return true;
        }
    }
    // `<digits><currency unit>` like `100k`, `2.5M`, `50B`
    let digit_prefix = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_digit() || matches!(b, b'.' | b','))
        .count();
    let suffix = &trimmed[digit_prefix..];
    matches!(
        suffix,
        "k" | "K" | "m" | "M" | "B" | "USD" | "EUR" | "CHF" | "GBP"
    )
}

fn count_multi_letter_words(s: &str) -> usize {
    let mut count = 0usize;
    let mut run = 0usize;
    for ch in s.chars() {
        if ch.is_alphabetic() {
            run += 1;
        } else {
            if run >= 2 {
                count += 1;
            }
            run = 0;
        }
    }
    if run >= 2 {
        count += 1;
    }
    count
}

fn escape_unescaped_dollars(input: &str) -> Cow<'_, str> {
    if !input.contains('$') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() + 4);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let ch = input[i + 1..].chars().next().unwrap();
            out.push('\\');
            out.push(ch);
            i += 1 + ch.len_utf8();
        } else if bytes[i] == b'$' {
            out.push_str("\\$");
            i += 1;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Cow::Owned(out)
}

fn preceded_by_word(text: &str, at: usize) -> bool {
    let mut chars = text[..at].chars().rev();
    matches!(
        (chars.next(), chars.next()),
        (Some(a), Some(b)) if a.is_ascii_alphabetic() && b.is_ascii_alphabetic()
    )
}

fn rewrite_bare_latex(text: &str, start: usize, end: usize, cmd: &str) -> Option<(usize, String)> {
    let prev = text[..start].chars().next_back();
    let next = text[end..].chars().next();
    if matches!(prev, Some('\\' | '/' | ':' | '_')) || matches!(next, Some('\\' | '/' | '_')) {
        return None;
    }
    if preceded_by_word(text, start) {
        return None;
    }

    if matches!(cmd, "frac" | "dfrac" | "tfrac") && text[end..].starts_with('{') {
        let after_num = read_closed_braced(text, end)?;
        let after_den = read_closed_braced(text, after_num)?;
        return Some((after_den, format_math(&text[start..after_den])));
    }

    if cmd == "sqrt" && (text[end..].starts_with('{') || text[end..].starts_with('[')) {
        let mut pos = end;
        if text[pos..].starts_with('[') {
            let line_end = text[pos + 1..]
                .find('\n')
                .map_or(text.len(), |rel| pos + 1 + rel);
            let rel_close = text[pos + 1..line_end].find(']')?;
            pos += rel_close + 2;
        }
        let after_arg = read_closed_braced(text, pos)?;
        return Some((after_arg, format_math(&text[start..after_arg])));
    }

    if cmd == "time" {
        // Handle the common LLM typo `\time` for `\times` between numeric expressions
        // (e.g. `2 \time 3`), never touching paths or words.
        let prev_ok = prev.is_none_or(|c| !c.is_alphabetic());
        let after = &text[end..];
        let next_ok = after.starts_with([' ', '\t'])
            && after
                .trim_start_matches([' ', '\t'])
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit);
        return (prev_ok && next_ok).then(|| (end, "×".to_owned()));
    }

    if matches!(cmd, "to" | "in") {
        let prev_ok = prev
            .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '*' | '|' | ','));
        let next_ok = next.is_some_and(char::is_whitespace);
        if prev_ok && next_ok {
            return math_symbol(cmd).map(|sym| (end, sym.to_owned()));
        }
        return None;
    }

    if is_bare_prose_latex_symbol(cmd) {
        return math_symbol(cmd).map(|sym| (end, sym.to_owned()));
    }

    None
}

fn is_bare_prose_latex_symbol(cmd: &str) -> bool {
    matches!(
        cmd,
        "ge" | "geq"
            | "geqslant"
            | "le"
            | "leq"
            | "leqslant"
            | "neq"
            | "ne"
            | "approx"
            | "equiv"
            | "simeq"
            | "cong"
            | "propto"
            | "ll"
            | "gg"
            | "times"
            | "div"
            | "pm"
            | "mp"
            | "cdot"
            | "dots"
            | "ldots"
            | "cdots"
            | "infty"
            | "degree"
            | "oplus"
            | "otimes"
            | "sum"
            | "prod"
            | "int"
            | "rightarrow"
            | "leftarrow"
            | "leftrightarrow"
            | "Rightarrow"
            | "Leftarrow"
            | "Leftrightarrow"
            | "implies"
            | "iff"
            | "mapsto"
            | "longrightarrow"
            | "longleftarrow"
            | "longleftrightarrow"
            | "Longrightarrow"
            | "Longleftarrow"
            | "Longleftrightarrow"
            | "uparrow"
            | "downarrow"
            | "notin"
            | "subset"
            | "subseteq"
            | "supset"
            | "supseteq"
            | "cup"
            | "cap"
            | "emptyset"
            | "varnothing"
            | "forall"
            | "exists"
            | "neg"
            | "lnot"
            | "land"
            | "lor"
            | "partial"
            | "nabla"
            | "therefore"
            | "because"
            | "alpha"
            | "beta"
            | "gamma"
            | "delta"
            | "epsilon"
            | "varepsilon"
            | "zeta"
            | "eta"
            | "theta"
            | "vartheta"
            | "iota"
            | "kappa"
            | "lambda"
            | "mu"
            | "nu"
            | "xi"
            | "pi"
            | "varpi"
            | "rho"
            | "varrho"
            | "sigma"
            | "varsigma"
            | "tau"
            | "upsilon"
            | "phi"
            | "varphi"
            | "chi"
            | "psi"
            | "omega"
            | "Gamma"
            | "Delta"
            | "Theta"
            | "Lambda"
            | "Xi"
            | "Pi"
            | "Sigma"
            | "Upsilon"
            | "Phi"
            | "Psi"
            | "Omega"
    )
}
