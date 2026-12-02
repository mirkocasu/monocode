//! Commit-message and PR prompts.
//! Lengths count UTF-16 code units, like the JavaScript originals.
use serde_json::{Map, Value};

use super::RangeContext;
use crate::util::text::{js_len, js_slice, js_space, js_trim};

type Record = Map<String, Value>;

const GIT_TEXT_KEYS: [&str; 5] = ["subject", "title", "message", "body", "branch"];

/// How much of each git output a prompt keeps, in UTF-16 units.
pub(super) const STAGED_FILES_UNITS: usize = 6_000;
pub(super) const RANGE_SECTION_UNITS: usize = 12_000;
pub(super) const PATCH_UNITS: usize = 40_000;

/// Bytes of UTF-8 that hold more than `units` UTF-16 units whenever the
/// text is longer: no character takes more than 3 bytes per unit.
pub(super) fn bytes_for_units(units: usize) -> usize {
    units * 3 + 4
}

/// Prompt asking a model for `{subject, body}` describing the staged change.
pub fn commit_message_prompt(
    branch: Option<&str>,
    staged_summary: &str,
    staged_patch: &str,
) -> String {
    [
        "You write concise git commit messages.",
        "Return a JSON object with keys: subject, body.",
        "Do not call tools. Reply with JSON only.",
        "Rules:",
        "- subject must be imperative, <= 72 chars, and no trailing period",
        "- body can be empty string or short bullet points",
        "- capture the primary user-visible or developer-visible change",
        "",
        &format!("Branch: {}", branch.unwrap_or("(detached)")),
        "",
        "Staged files:",
        &limit_section(staged_summary, STAGED_FILES_UNITS),
        "",
        "Staged patch:",
        &limit_section(staged_patch, PATCH_UNITS),
    ]
    .join("\n")
}

/// Prompt asking a model for `{title, body}` describing a branch range.
pub fn pr_content_prompt(range: &RangeContext) -> String {
    [
        "You write source control change request content.",
        "Return a JSON object with keys: title, body.",
        "Do not call tools. Reply with JSON only.",
        "Rules:",
        "- title should be concise and specific",
        "- body must be markdown and include headings '## Summary' and '## Testing'",
        "- under Summary, provide short bullet points",
        "- under Testing, include bullet points with concrete checks or 'Not run' where appropriate",
        "",
        &format!("Base branch: {}", range.base),
        &format!("Head branch: {}", range.head),
        "",
        "Commits:",
        &limit_section(&range.commit_summary, RANGE_SECTION_UNITS),
        "",
        "Diff stat:",
        &limit_section(&range.diff_summary, RANGE_SECTION_UNITS),
        "",
        "Diff patch:",
        &limit_section(&range.diff_patch, PATCH_UNITS),
    ]
    .join("\n")
}

/// The model's commit message formatted as `subject\n\nbody`, or the subject alone.
pub fn parse_commit_message(raw: &str) -> Option<String> {
    let rec = parse_json_object(raw)?;
    let subject = [
        string_field(&rec, "subject"),
        string_field(&rec, "title"),
        string_field(&rec, "message"),
    ]
    .into_iter()
    .find(|value| !value.is_empty())
    .unwrap_or("");
    let subject = sanitize_commit_subject(subject);
    if subject.is_empty() {
        return None;
    }
    let body = commit_body(&rec);
    Some(if body.is_empty() {
        subject
    } else {
        format!("{subject}\n\n{body}")
    })
}

/// The model's PR `(title, body)`; `None` without a usable title.
pub fn parse_pr_content(raw: &str) -> Option<(String, String)> {
    let rec = parse_json_object(raw)?;
    let title = sanitize_pr_title(string_field(&rec, "title"));
    let body = js_trim(string_field(&rec, "body")).to_string();
    if title.is_empty() {
        return None;
    }
    Some((title, body))
}

fn commit_body(rec: &Record) -> String {
    match rec.get("body") {
        Some(Value::String(value)) => js_trim(value).to_string(),
        Some(Value::Array(items)) => js_trim(
            &items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .to_string(),
        _ => String::new(),
    }
}

fn sanitize_commit_subject(raw: &str) -> String {
    let single_line = first_line(js_trim(raw));
    let without_period = js_trim(single_line.trim_end_matches('.'));
    if without_period.is_empty() {
        return String::new();
    }
    if js_len(without_period) <= 72 {
        return without_period.to_string();
    }
    js_slice(without_period, 72)
        .trim_end_matches(js_space)
        .to_string()
}

fn sanitize_pr_title(raw: &str) -> String {
    first_line(js_trim(raw)).to_string()
}

/// First line of `/\r?\n/`, trimmed.
fn first_line(text: &str) -> &str {
    let line = text.split('\n').next().unwrap_or("");
    js_trim(line.strip_suffix('\r').unwrap_or(line))
}

pub(crate) fn limit_section(value: &str, max_chars: usize) -> String {
    if js_len(value) <= max_chars {
        return value.to_string();
    }
    format!("{}\n\n[truncated]", js_slice(value, max_chars))
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = js_trim(raw);
    let start = trimmed.find('{')?;
    let mut depth = 0i64;
    let mut in_string = false;
    let mut escaping = false;
    for (index, ch) in trimmed[start..].char_indices() {
        if in_string {
            if escaping {
                escaping = false;
            } else if ch == '\\' {
                escaping = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&trimmed[start..start + index + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

/// First JSON object with a git text key, else the first object at all.
pub(crate) fn parse_json_object(raw: &str) -> Option<Record> {
    let trimmed = js_trim(raw);
    let mut search_from = 0;
    let mut fallback: Option<Record> = None;
    while search_from < trimmed.len() {
        let Some(offset) = trimmed[search_from..].find('{') else {
            break;
        };
        let start = search_from + offset;
        let Some(json) = extract_json_object(&trimmed[start..]) else {
            break;
        };
        search_from = start + 1;
        // Models often mention `{` in preamble; keep scanning for real JSON.
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(json) else {
            continue;
        };
        if GIT_TEXT_KEYS
            .iter()
            .any(|key| matches!(rec.get(*key), Some(Value::String(_))))
        {
            return Some(rec);
        }
        if fallback.is_none() {
            fallback = Some(rec);
        }
    }
    fallback
}

pub(crate) fn string_field<'a>(rec: &'a Record, key: &str) -> &'a str {
    rec.get(key).and_then(Value::as_str).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_section_truncates_with_marker() {
        assert_eq!(limit_section("abc", 3), "abc");
        assert_eq!(limit_section("abcdef", 3), "abc\n\n[truncated]");
        assert_eq!(limit_section("😀😀", 2), "😀\n\n[truncated]");
    }

    #[test]
    fn commit_prompt_carries_the_branch_files_and_patch_in_order() {
        let prompt = commit_message_prompt(Some("feature"), "a.txt | 1 +", "PATCH-BODY");
        let at = |needle: &str| prompt.find(needle).unwrap_or_else(|| panic!("{needle}"));
        assert!(at("feature") < at("a.txt | 1 +"));
        assert!(at("a.txt | 1 +") < at("PATCH-BODY"));
        assert!(prompt.contains("subject"));
        assert!(prompt.contains("body"));
        let detached = commit_message_prompt(None, "", "");
        assert!(!detached.contains("feature"));
    }

    #[test]
    fn pr_prompt_carries_the_range_and_its_summaries_in_order() {
        let prompt = pr_content_prompt(&RangeContext {
            base: "base-branch".into(),
            head: "head-branch".into(),
            commit_summary: "COMMITS".into(),
            diff_summary: "DIFFSTAT".into(),
            diff_patch: "PATCH-BODY".into(),
        });
        let at = |needle: &str| prompt.find(needle).unwrap_or_else(|| panic!("{needle}"));
        assert!(at("base-branch") < at("head-branch"));
        assert!(at("head-branch") < at("COMMITS"));
        assert!(at("COMMITS") < at("DIFFSTAT"));
        assert!(at("DIFFSTAT") < at("PATCH-BODY"));
    }

    #[test]
    fn parses_commit_message_from_noisy_output() {
        assert_eq!(
            parse_commit_message(r#"{"subject":"Update selected files","body":""}"#).as_deref(),
            Some("Update selected files")
        );
        assert_eq!(
            parse_commit_message(
                "Sure {not json} here:\n```json\n{\"subject\": \"Fix the {brace} parser.\", \"body\": \"- one\\n- two \"}\n```"
            )
            .as_deref(),
            Some("Fix the {brace} parser\n\n- one\n- two")
        );
        assert_eq!(
            parse_commit_message(r#"{"title":"Use title\nsecond line","body":["- a", 3, "- b"]}"#)
                .as_deref(),
            Some("Use title\n\n- a\n- b")
        );
        assert_eq!(
            parse_commit_message(r#"{"message":"..."}"#),
            None,
            "a subject of only periods is empty"
        );
        assert_eq!(parse_commit_message("no json"), None);
        assert_eq!(parse_commit_message(r#"{"other":1}"#), None);
    }

    #[test]
    fn commit_subject_is_capped_at_72() {
        let long = "a".repeat(71) + " b";
        let message = parse_commit_message(&format!(r#"{{"subject":"{long}c"}}"#)).unwrap();
        assert_eq!(message, "a".repeat(71));
    }

    #[test]
    fn json_object_prefers_git_text_keys() {
        let rec = parse_json_object(r#"{"x":1} then {"branch":"b"}"#).unwrap();
        assert_eq!(string_field(&rec, "branch"), "b");
        let rec = parse_json_object(r#"{"x":1} {"y":2}"#).unwrap();
        assert!(rec.contains_key("x"));
    }

    #[test]
    fn parses_pr_content() {
        assert_eq!(
            parse_pr_content(r###"{"title":" Add X \nmore","body":"## Summary\n- x\n"}"###),
            Some(("Add X".into(), "## Summary\n- x".into()))
        );
        assert_eq!(parse_pr_content(r#"{"body":"x"}"#), None);
    }
}
