//! Incremental, UTF-8-safe transcript blocks. Even a giant single answer is virtualizable.
use crate::tool::ToolCall;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

pub mod attachments;

pub const ROW_BYTES: usize = 2048;

/// What a transcript row holds. Stored and sent as the string `as_str` gives.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    User,
    Assistant,
    Reasoning,
    /// A `ToolCall` as JSON.
    Tool,
    /// A `VisualDocument` as JSON.
    Visual,
    /// An `Interjection` as JSON.
    Interjection,
    Error,
    System,
    /// A prompt Monocode sends on the user's behalf.
    MonoSystem,
    MonoCard,
    MonoDocument,
    MonoNote,
    MonoLaunch,
    RemotePlan,
    /// The attachment manifest of the prompt before it.
    Attachments,
    /// A role this build does not know, kept as saved.
    Other(String),
}
impl Role {
    pub fn as_str(&self) -> &str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Reasoning => "reasoning",
            Self::Tool => "tool",
            Self::Visual => "visual",
            Self::Interjection => "interjection",
            Self::Error => "error",
            Self::System => "system",
            Self::MonoSystem => "mono-system",
            Self::MonoCard => "mono-card",
            Self::MonoDocument => "mono-document",
            Self::MonoNote => "mono-note",
            Self::MonoLaunch => "mono-launch",
            Self::RemotePlan => "remote-plan",
            Self::Attachments => "user-attachments",
            Self::Other(role) => role,
        }
    }
}
impl From<&str> for Role {
    fn from(role: &str) -> Self {
        match role {
            "user" => Self::User,
            "assistant" => Self::Assistant,
            "reasoning" => Self::Reasoning,
            "tool" => Self::Tool,
            "visual" => Self::Visual,
            "interjection" => Self::Interjection,
            "error" => Self::Error,
            "system" => Self::System,
            "mono-system" => Self::MonoSystem,
            "mono-card" => Self::MonoCard,
            "mono-document" => Self::MonoDocument,
            "mono-note" => Self::MonoNote,
            "mono-launch" => Self::MonoLaunch,
            "remote-plan" => Self::RemotePlan,
            "user-attachments" => Self::Attachments,
            other => Self::Other(other.into()),
        }
    }
}
impl From<String> for Role {
    fn from(role: String) -> Self {
        match Self::from(role.as_str()) {
            Self::Other(_) => Self::Other(role),
            known => known,
        }
    }
}
impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl Serialize for Role {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interjection {
    pub text: String,
    pub custom_type: String,
    pub severity: Option<String>,
}
impl Interjection {
    pub fn label(&self) -> &str {
        match self.custom_type.as_str() {
            "advisor" => "Advisor",
            "custom" => "Notice",
            label => label,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub role: Role,
    pub text: String,
    pub first: bool,
    /// Wall-clock send time on the first row; older histories may not have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<u64>,
}
impl Row {
    pub fn is_prompt(&self) -> bool {
        matches!(self.role, Role::User | Role::MonoSystem)
    }
}

fn encode_tool(call: &ToolCall) -> String {
    serde_json::to_string(call).expect("a tool call has only string keys")
}

/// Replace the call of the tool message starting at `at`. The call goes whole
/// into the first row and any continuation rows are emptied, so row indices
/// stay put and `tool_call` reads it back.
pub fn set_tool_call(rows: &mut [Row], at: usize, call: &ToolCall) {
    let end = message_end(rows, at);
    rows[at].text = encode_tool(call);
    for row in &mut rows[at + 1..end] {
        row.text.clear();
    }
}

/// Where the message starting at `at` ends: the next first row, or the end.
pub fn message_end(rows: &[Row], at: usize) -> usize {
    rows.get(at + 1..)
        .and_then(|rest| rest.iter().position(|row| row.first))
        .map_or(rows.len(), |next| at + 1 + next)
}

/// The text of the message starting at `at`, with its continuation rows.
pub fn message_text(rows: &[Row], at: usize) -> std::borrow::Cow<'_, str> {
    let end = message_end(rows, at);
    match &rows[at..end] {
        [row] => row.text.as_str().into(),
        chunks => chunks
            .iter()
            .map(|row| row.text.as_str())
            .collect::<String>()
            .into(),
    }
}

/// The call of the tool message starting at `at`, however many rows it spans.
pub fn tool_call(rows: &[Row], at: usize) -> Option<ToolCall> {
    let row = rows.get(at)?;
    if row.role != Role::Tool || !row.first {
        return None;
    }
    decode_tool(&message_text(rows, at))
}

/// Every tool message in `rows` with the index of its first row.
pub fn tool_calls(rows: &[Row]) -> impl Iterator<Item = (usize, ToolCall)> + '_ {
    (0..rows.len()).filter_map(|at| Some((at, tool_call(rows, at)?)))
}

/// A tool message's text, already joined.
pub fn decode_tool(text: &str) -> Option<ToolCall> {
    serde_json::from_str(text).ok()
}

#[derive(Default, Debug)]
pub struct Transcript {
    pub rows: Vec<Row>,
}

impl Transcript {
    pub fn begin(&mut self, role: Role) -> usize {
        let ix = self.rows.len();
        self.rows.push(Row {
            role,
            text: String::new(),
            first: true,
            sent_at: Some(crate::time::now_ms()),
        });
        ix
    }

    /// Start a tool message. A call is one JSON document, kept whole in one row.
    pub fn begin_tool(&mut self, call: &ToolCall) -> usize {
        let ix = self.begin(Role::Tool);
        self.rows[ix].text = encode_tool(call);
        ix
    }

    /// Returns the first changed row. Earlier rows retain their identities and content.
    pub fn append(&mut self, mut text: &str) -> usize {
        assert!(!self.rows.is_empty(), "begin a message before appending");
        let changed = self.rows.len() - 1;
        while !text.is_empty() {
            let last = self.rows.last_mut().unwrap();
            let lines = last.text.matches('\n').count();
            let room = if lines >= 12 {
                0
            } else {
                ROW_BYTES - last.text.len()
            };
            let mut end = room.min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            // Bound height as well as bytes, including pathological newline floods.
            if let Some((ix, _)) = text[..end].match_indices('\n').nth(11 - lines.min(11)) {
                end = ix + 1;
            }
            if end == 0 {
                let role = last.role.clone();
                self.rows.push(Row {
                    role,
                    text: String::new(),
                    first: false,
                    sent_at: None,
                });
                continue;
            }
            last.text.push_str(&text[..end]);
            text = &text[end..];
            if !text.is_empty() {
                let role = last.role.clone();
                self.rows.push(Row {
                    role,
                    text: String::new(),
                    first: false,
                    sent_at: None,
                });
            }
        }
        changed
    }
}

/// Port of integrations/harness/core/streamText.ts::snapshotRemainder.
/// Tokens append verbatim. Completed snapshots contribute only missing suffixes.
pub fn snapshot_remainder<'a>(already: &str, snapshot: &'a str) -> &'a str {
    if let Some(suffix) = snapshot.strip_prefix(already) {
        suffix
    } else if already.starts_with(snapshot) {
        ""
    } else {
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn giant_unicode_message_and_newline_flood_are_bounded() {
        let mut transcript = Transcript::default();
        transcript.begin(Role::Assistant);
        let source = "🙂e\u{301}漢字\n".repeat(40_000);
        transcript.append(&source);
        assert!(transcript.rows.iter().all(|r| r.text.len() <= ROW_BYTES));
        assert!(transcript
            .rows
            .iter()
            .all(|r| r.text.matches('\n').count() <= 12));
        assert_eq!(
            transcript
                .rows
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>(),
            source
        );
    }
    #[test]
    fn append_changes_only_tail_and_preserves_blank_lines() {
        let mut t = Transcript::default();
        t.begin(Role::Assistant);
        t.append(&"x".repeat(ROW_BYTES));
        let prefix = t.rows[0].clone();
        t.append("\n");
        t.append("\n");
        assert_eq!(t.rows[0], prefix);
        assert_eq!(t.rows[1].text, "\n\n");
        assert_eq!(snapshot_remainder("Hello", "Hello world"), " world");
        assert_eq!(snapshot_remainder("Hello world", "Hello"), "");
        assert_eq!(snapshot_remainder("Hello", "Hello"), "");
    }
    #[test]
    fn a_tool_row_split_across_chunks_reads_back_whole() {
        let mut call = ToolCall::new("run", "Bash");
        call.input = r#"{"command":"cargo test"}"#.into();
        call.output = "test result: ok\n".repeat(400).into();
        let mut t = Transcript::default();
        t.begin(Role::User);
        t.append("Run the tests");
        let at = t.begin(Role::Tool);
        t.append(&serde_json::to_string(&call).unwrap());
        let whole = t.begin_tool(&call);
        assert!(whole - at > 1, "the first call spans rows");
        assert_eq!(tool_call(&t.rows, at), Some(call.clone()));
        assert_eq!(tool_call(&t.rows, at + 1), None);
        assert_eq!(tool_call(&t.rows, 0), None);
        assert_eq!(
            tool_calls(&t.rows).map(|(at, _)| at).collect::<Vec<_>>(),
            [at, whole]
        );

        call.state = crate::tool::ToolState::Completed;
        let rows = t.rows.len();
        set_tool_call(&mut t.rows, at, &call);
        set_tool_call(&mut t.rows, whole, &call);
        assert_eq!(t.rows.len(), rows);
        assert_eq!(tool_call(&t.rows, at), Some(call.clone()));
        assert_eq!(tool_call(&t.rows, whole), Some(call));
    }
    #[test]
    fn roles_keep_their_saved_spelling() {
        for role in [
            "user",
            "assistant",
            "reasoning",
            "tool",
            "visual",
            "interjection",
            "error",
            "system",
            "mono-system",
            "mono-card",
            "mono-document",
            "mono-note",
            "mono-launch",
            "remote-plan",
            "user-attachments",
            "from-a-newer-build",
        ] {
            let parsed = Role::from(role);
            assert_eq!(parsed.as_str(), role);
            assert_eq!(
                matches!(parsed, Role::Other(_)),
                role == "from-a-newer-build"
            );
            let row: Row =
                serde_json::from_str(&format!(r#"{{"role":"{role}","text":"","first":true}}"#))
                    .unwrap();
            assert_eq!(row.role, parsed);
            assert!(serde_json::to_string(&row)
                .unwrap()
                .contains(&format!(r#""role":"{role}""#)));
        }
    }
}
