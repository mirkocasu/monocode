//! Short recaps of a transcript, for prompts that must not resend a chat.
use crate::transcript::{Role, Row};

/// One prompt and the reply it got, whole.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exchange {
    pub prompt: String,
    pub reply: String,
}

/// The transcript as prompt and reply pairs. A prompt starts an exchange; a
/// new reply replaces the earlier one in it, so tool steps between the
/// agent's messages leave only its last message.
pub fn exchanges(rows: &[Row], is_prompt: impl Fn(&Row) -> bool) -> Vec<Exchange> {
    let mut exchanges: Vec<Exchange> = Vec::new();
    for row in rows {
        if is_prompt(row) {
            if row.first || exchanges.is_empty() {
                exchanges.push(Exchange {
                    prompt: row.text.clone(),
                    reply: String::new(),
                });
            } else if let Some(last) = exchanges.last_mut() {
                last.prompt.push_str(&row.text);
            }
        } else if row.role == Role::Assistant {
            if let Some(last) = exchanges.last_mut() {
                if row.first {
                    last.reply = row.text.clone();
                } else {
                    last.reply.push_str(&row.text);
                }
            }
        }
    }
    exchanges
}

/// The rows from the start of the `count`-th last exchange on.
pub fn last_turns(rows: &[Row], count: usize) -> &[Row] {
    let start = rows
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, row)| row.role == Role::User && row.first)
        .nth(count.saturating_sub(1))
        .map_or(0, |(index, _)| index);
    &rows[start..]
}

/// `text` on one line, with runs of whitespace as single spaces.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// [`one_line`], cut to `n` characters with an ellipsis.
pub fn clip(text: &str, n: usize) -> String {
    crate::util::text::truncate(&one_line(text), n)
}

/// The last `n` characters of [`one_line`].
pub fn tail(text: &str, n: usize) -> String {
    let text = one_line(text);
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(role: &str, text: &str, first: bool) -> Row {
        Row {
            role: role.into(),
            text: text.into(),
            first,
            sent_at: None,
            action: None,
        }
    }

    #[test]
    fn exchanges_follow_the_prompt_rule_they_are_given() {
        let rows = vec![
            row("user", "ask", true),
            row("assistant", "draft", true),
            row("tool", "{}", true),
            row("assistant", "final ", true),
            row("assistant", "answer", false),
            row("mono-system", "[Heartbeat]", true),
            row("assistant", "quiet", true),
        ];
        let users = exchanges(&rows, |r| r.role == Role::User);
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].reply, "quiet");
        let prompts = exchanges(&rows, Row::is_prompt);
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0].reply, "final answer");
    }

    #[test]
    fn last_turns_start_at_the_counted_prompt() {
        let rows = vec![
            row("user", "one", true),
            row("assistant", "a", true),
            row("user", "two", true),
            row("user", " more", false),
            row("assistant", "b", true),
        ];
        assert_eq!(last_turns(&rows, 1).len(), 3);
        assert_eq!(last_turns(&rows, 2).len(), 5);
        assert_eq!(last_turns(&rows, 9).len(), 5);
        assert!(last_turns(&[], 1).is_empty());
    }
}
