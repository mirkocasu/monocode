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

/// Whether the assistant message at `at` was handed back to the user before
/// background work kept running — either marked `yielded` on the row itself
/// (`#888`) or followed before any other prose by a background tool row (`#1147`).
pub(crate) fn is_yielded_reply(source: &[Row], at: usize, limit: usize) -> bool {
    let limit = limit.min(source.len());
    if source
        .get(at)
        .is_none_or(|row| row.role != RowRole::Assistant)
    {
        return false;
    }
    if source[at].is_yielded() {
        return true;
    }
    let mut ix = monocode_core::transcript::message_end(source, at);
    while ix < limit && source[ix].is_prompt() {
        ix += 1;
    }
    while ix < limit && matches!(source[ix].role, RowRole::Tool | RowRole::Reasoning) {
        let end = monocode_core::transcript::message_end(source, ix).min(limit);
        if source[ix].role == RowRole::Tool
            && source[ix..end]
                .iter()
                .any(|r| r.text.contains("background"))
            && monocode_core::transcript::tool_call(source, ix)
                .is_some_and(|call| call.is_background())
        {
            return true;
        }
        ix = end;
    }
    false
}

/// The first visible assistant message outside the folded work trail of
/// `turn..turn_end`, if any:
/// 1. If the turn has a visible yielded reply (`#888`, `#1147`), folding stops
///    at the first such reply so it and everything after it stay outside the fold.
/// 2. Otherwise, once the turn has settled, folding stops at the first visible
///    assistant message after the last `Tool` row (`#952`), so Stop-hook
///    continuations without tools never fold an earlier complete answer away.
/// 3. While still live with no yielded reply, the latest visible assistant
///    message leads the tail (replacing earlier progress messages cleanly).
pub(crate) fn fold_answer(
    source: &[Row],
    turn: usize,
    turn_end: usize,
    settled: bool,
    mut visible: impl FnMut(usize) -> bool,
) -> Option<usize> {
    if let Some(yielded) = (turn..turn_end).find(|&i| {
        source[i].role == RowRole::Assistant
            && source[i].first
            && is_yielded_reply(source, i, turn_end)
            && visible(i)
    }) {
        return Some(yielded);
    }
    if settled
        && let Some(last_tool) = (turn..turn_end).rfind(|&i| source[i].role == RowRole::Tool)
        && let Some(first_after_tools) = (last_tool + 1..turn_end)
            .find(|&i| source[i].role == RowRole::Assistant && source[i].first && visible(i))
    {
        return Some(first_after_tools);
    }
    (turn..turn_end)
        .rev()
        .find(|&i| source[i].role == RowRole::Assistant && source[i].first && visible(i))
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
