//! Text helpers: JavaScript string semantics, which the desktop app and the
//! mobile host measure text by, and cutting text to a length.

/// JavaScript `\s`: Unicode white space plus the BOM.
pub fn js_space(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(js_space)
}

pub fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Longest prefix of at most `units` UTF-16 code units, without splitting a pair.
pub fn js_slice(text: &str, units: usize) -> &str {
    let mut count = 0;
    for (index, ch) in text.char_indices() {
        count += ch.len_utf16();
        if count > units {
            return &text[..index];
        }
    }
    text
}

/// `text` cut to at most `max_chars` characters, ending in "…" when cut.
pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.into();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut cut: String = text.chars().take(max_chars - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

/// `text` cut to at most `count` characters, ending in a "[truncated]" line
/// when cut.
pub fn limit(text: &str, count: usize) -> String {
    if text.chars().count() <= count {
        text.into()
    } else {
        format!(
            "{}\n\n[truncated]",
            text.chars()
                .take(count.saturating_sub(13))
                .collect::<String>()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_keeps_short_text_and_ends_cut_text_with_an_ellipsis() {
        assert_eq!(truncate("short", 5), "short");
        assert_eq!(truncate("one two three", 8), "one two…");
        assert_eq!(truncate("one two three", 9), "one two…");
        assert_eq!(truncate("ééééé", 3), "éé…");
        assert_eq!(truncate("text", 0), "");
    }

    #[test]
    fn js_slice_never_splits_a_surrogate_pair() {
        assert_eq!(js_len("a😀"), 3);
        assert_eq!(js_slice("a😀b", 2), "a");
        assert_eq!(js_slice("a😀b", 3), "a😀");
        assert_eq!(js_trim("\u{feff} x \n"), "x");
    }
}
