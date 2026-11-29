//! JSON with comments and trailing commas, as OpenCode and Devin configs allow.
use serde_json::Value;

/// Parse JSONC. Plain JSON stays on serde_json's fast path.
pub fn parse(raw: &str) -> serde_json::Result<Value> {
    serde_json::from_str(raw).or_else(|error| match strip(raw) {
        Some(clean) => serde_json::from_str(&clean),
        None => Err(error),
    })
}

/// `raw` with comments blanked and trailing commas removed, quoted strings
/// untouched. An unterminated block comment gives `None`, so a broken config
/// is never read as a shorter one.
pub fn strip(raw: &str) -> Option<String> {
    Some(strip_trailing_commas(&strip_comments(raw)?))
}

fn strip_comments(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match (ch, chars.peek().copied()) {
            ('"', _) => {
                in_string = true;
                out.push(ch);
            }
            ('/', Some('/')) => {
                let _ = chars.next();
                out.push(' ');
                for next in chars.by_ref() {
                    if matches!(next, '\n' | '\r') {
                        out.push(next);
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                let _ = chars.next();
                out.push(' ');
                let mut closed = false;
                while let Some(next) = chars.next() {
                    if next == '\n' {
                        out.push('\n');
                    }
                    if next == '*' && chars.next_if_eq(&'/').is_some() {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return None;
                }
            }
            _ => out.push(ch),
        }
    }
    Some(out)
}

fn strip_trailing_commas(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
            }
            ',' if matches!(
                chars.clone().find(|next| !next.is_whitespace()),
                Some('}' | ']')
            ) => {}
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_urls_and_removes_comments_and_trailing_commas() {
        let input = r#"{"mcp":{"servers":{"docs":{"url":"https://example.com/mcp",},},}, // comment
        /* block */ }"#;
        let value = parse(input).unwrap();
        assert_eq!(
            value["mcp"]["servers"]["docs"]["url"],
            "https://example.com/mcp"
        );
    }

    #[test]
    fn leaves_comment_and_comma_lookalikes_inside_strings() {
        let value = parse(r#"{"a":"x // y, }", "b":"/* z */",}"#).unwrap();
        assert_eq!(value["a"], "x // y, }");
        assert_eq!(value["b"], "/* z */");
    }

    #[test]
    fn an_unterminated_block_comment_is_an_error_not_a_truncated_config() {
        assert_eq!(strip(r#"{"a":1} /* open"#), None);
        assert!(parse(r#"{"a":1} /* open"#).is_err());
    }
}
