//! Rules that decide what a chat shows, read from the rows alone. The
//! desktop's chat and the phone's projection both ask them, so the two agree.
use super::{mono_continues, mono_spoke, prompt_start};
use monocode_core::{
    agent::TurnInfo,
    transcript::{Role as RowRole, Row},
};
use serde_json::Value;
use std::collections::HashMap;

/// The emoji of a `<reaction>` message.
pub(crate) fn reaction(text: &str) -> Option<&str> {
    text.trim()
        .strip_prefix("<reaction>")
        .and_then(|s| s.strip_suffix("</reaction>"))
        .filter(|emoji| emoji.chars().count() <= 16)
}

/// The user message a reaction at `at` sits on: the first row of the latest
/// prompt before it.
pub(crate) fn reaction_target(source: &[Row], at: usize) -> Option<usize> {
    let prompt = source[..at].iter().rposition(Row::is_prompt)?;
    source[..=prompt].iter().rposition(|r| r.first)
}

/// The documents a run wrote, each once at its latest title.
pub(crate) fn run_documents(source: &[Row], run: std::ops::Range<usize>) -> Vec<Value> {
    let mut documents: Vec<Value> = Vec::new();
    for row in &source[run] {
        if row.role == RowRole::MonoDocument
            && let Ok(value) = serde_json::from_str::<Value>(&row.text)
        {
            match documents
                .iter_mut()
                .find(|old| old["documentId"] == value["documentId"])
            {
                Some(old) => *old = value,
                None => documents.push(value),
            }
        }
    }
    documents
}

/// Whether the run keyed `turn` answers a notification rather than the user.
pub(crate) fn internal_run(source: &[Row], turn: usize) -> bool {
    turn > 0 && source[turn - 1].role == RowRole::MonoSystem
}

/// Whether nothing but thinking comes before the message at `start` in its
/// run: a direct reply keeps its opening sentence for the conversation.
pub(crate) fn opens_reply(source: &[Row], turn: usize, start: usize) -> bool {
    source[turn..start]
        .iter()
        .all(|r| !r.first || r.role == RowRole::Reasoning)
}

/// Whether work follows in `after..end`, which keeps the prose before it in
/// the activity trail. A notification run counts its own messages as work.
pub(crate) fn work_follows(source: &[Row], after: usize, end: usize, internal: bool) -> bool {
    source[after..end].iter().any(|r| {
        r.first
            && (matches!(r.role, RowRole::Tool | RowRole::Reasoning)
                || (internal && r.role == RowRole::Assistant))
    })
}

/// The turn that `turn` reads under: a steer stays beside the prompt it joined
/// until the Mono has replied in words, and a completion run continues the
/// turn it completes.
pub(crate) fn group_parent(
    source: &[Row],
    turns: &HashMap<usize, TurnInfo>,
    turn: usize,
) -> Option<usize> {
    turns
        .get(&turn)
        .and_then(|info| info.joined_turn)
        .filter(|&root| root < turn && !mono_spoke(source, root, prompt_start(source, turn)))
        .or_else(|| mono_continues(source, turn))
}

/// The turn that opens the group `turn` belongs to.
pub(crate) fn group_start(
    source: &[Row],
    turns: &HashMap<usize, TurnInfo>,
    mut turn: usize,
) -> usize {
    while let Some(parent) = group_parent(source, turns, turn) {
        turn = parent;
    }
    turn
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(role: &str, text: &str) -> Row {
        Row {
            role: role.into(),
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        }
    }

    #[test]
    fn a_reaction_sits_on_the_message_it_answers() {
        assert_eq!(reaction(" <reaction>👍</reaction> "), Some("👍"));
        assert_eq!(reaction("<reaction>not an emoji at all</reaction>"), None);
        let rows = [
            row("user", "One"),
            row("assistant", "Sure"),
            row("user", "Two"),
            row("assistant", "<reaction>🎉</reaction>"),
        ];
        assert_eq!(reaction_target(&rows, 3), Some(2));
        assert_eq!(reaction_target(&rows, 0), None);
    }

    #[test]
    fn a_document_written_twice_is_listed_once_at_its_latest_title() {
        let rows = [
            row("user", "Write"),
            row("mono-document", r#"{"documentId":"a","title":"Draft"}"#),
            row("mono-document", r#"{"documentId":"b","title":"Other"}"#),
            row("mono-document", r#"{"documentId":"a","title":"Final"}"#),
        ];
        let documents = run_documents(&rows, 0..rows.len());
        let titles: Vec<_> = documents.iter().map(|d| d["title"].as_str()).collect();
        assert_eq!(titles, [Some("Final"), Some("Other")]);
    }
}
