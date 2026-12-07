//! Incremental, UTF-8-safe transcript blocks. Even a giant single answer is virtualizable.
use crate::tool::ToolCall;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

pub mod attachments;
pub mod git_report;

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
    /// A composer `!command` run, stored as JSON.
    Shell,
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
            Self::Shell => "shell",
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
            "shell" => Self::Shell,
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
    /// The app action that started this user message, by id, so it is never
    /// inferred from the text. Only the first row of a message carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}
const YIELDED_ACTION: &str = "yielded";

impl Row {
    /// Opens a turn's prompt block. A composer `!command` belongs to the
    /// message it precedes, not to the previous turn's response.
    pub fn is_prompt(&self) -> bool {
        matches!(self.role, Role::User | Role::MonoSystem | Role::Shell)
    }
    /// Whether this assistant message was yielded while background work kept
    /// running, so later tool work never folds it away.
    pub fn is_yielded(&self) -> bool {
        self.role == Role::Assistant && self.action.as_deref() == Some(YIELDED_ACTION)
    }
    /// Mark this assistant message as yielded before background work resumed.
    pub fn mark_yielded(&mut self) {
        if self.role == Role::Assistant {
            self.action = Some(YIELDED_ACTION.into());
        }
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

/// The key of the turn that `rows` end in: the first row after its latest
/// prompt block, or 0 before any prompt. A turn's receipts, folds and groups
/// are all keyed by it.
pub fn turn_key(rows: &[Row]) -> usize {
    rows.iter().rposition(Row::is_prompt).map_or(0, |at| at + 1)
}

/// The key of the turn whose prompt block starts at or after `from`: the first
/// row that is not a prompt, or the end.
pub fn turn_after(rows: &[Row], from: usize) -> usize {
    rows.get(from..)
        .and_then(|rest| rest.iter().position(|row| !row.is_prompt()))
        .map_or(rows.len(), |next| from + next)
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

/// Files named by successful edit tools.
pub fn edited_paths(rows: &[Row]) -> Vec<String> {
    let mut paths = Vec::new();
    for (_, tool) in tool_calls(rows) {
        if tool.state != crate::tool::ToolState::Completed {
            continue;
        }
        let shown = tool.presentation();
        if shown.action.is_edit() {
            let input = serde_json::from_str::<serde_json::Value>(&tool.input).unwrap_or_default();
            let many = input["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|path| path.as_str());
            let desktop = tool.display.as_ref().unwrap_or(&input["__desktop"]);
            let desktop_paths = desktop["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|path| path.as_str());
            for path in shown
                .file_path
                .as_deref()
                .into_iter()
                .chain(many)
                .chain(desktop_paths)
            {
                if !path.is_empty() && !paths.iter().any(|p| p == path) {
                    paths.push(path.to_owned());
                }
            }
        }
    }
    paths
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
            action: None,
        });
        ix
    }

    /// Start a prompt message with its text. Without a `sent_at` it is sent now.
    pub fn begin_prompt(&mut self, role: Role, sent_at: Option<u64>, prompt: &str) -> usize {
        let ix = self.begin(role);
        if sent_at.is_some() {
            self.rows[ix].sent_at = sent_at;
        }
        self.append(prompt);
        ix
    }

    /// Start an interjection message: its note as one JSON document.
    pub fn begin_interjection(&mut self, note: &Interjection) -> usize {
        let ix = self.begin(Role::Interjection);
        self.append(&serde_json::to_string(note).expect("a note has only string keys"));
        ix
    }

    /// Start a visual message: its document as JSON, chunked like text.
    pub fn begin_visual(&mut self, document: &crate::visual::VisualDocument) -> usize {
        let ix = self.begin(Role::Visual);
        self.append(&serde_json::to_string(document).expect("a document has only strings"));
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
                    action: None,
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
                    action: None,
                });
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolState;
    use serde_json::json;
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
    fn a_prompt_keeps_its_send_time_or_is_sent_now() {
        let mut t = Transcript::default();
        let timed = t.begin_prompt(Role::User, Some(7), &"x".repeat(ROW_BYTES + 1));
        let now = t.begin_prompt(Role::MonoSystem, None, "hello");
        assert_eq!(t.rows[timed].sent_at, Some(7));
        assert!(t.rows[now].sent_at.is_some_and(|at| at > 7));
        assert_eq!(message_text(&t.rows, timed).len(), ROW_BYTES + 1);
        assert_eq!(t.rows[now].role, Role::MonoSystem);
    }

    #[test]
    fn successful_edits_keep_real_paths_across_the_whole_session() {
        let row = |name: &str, state, input: serde_json::Value| {
            let mut tool = ToolCall::new("tool", name);
            tool.state = state;
            tool.input = input.to_string();
            Row {
                role: Role::Tool,
                text: serde_json::to_string(&tool).unwrap(),
                first: true,
                sent_at: None,
                action: None,
            }
        };
        let rows = vec![
            row(
                "Edit",
                ToolState::Completed,
                json!({"file_path":"/repo/a.rs", "cwd":"/repo"}),
            ),
            row(
                "Read",
                ToolState::Completed,
                json!({"file_path":"/repo/read.rs"}),
            ),
            row(
                "Write",
                ToolState::Failed,
                json!({"file_path":"/repo/failed.rs"}),
            ),
            row(
                "Edit",
                ToolState::Running,
                json!({"file_path":"/repo/running.rs"}),
            ),
            Row {
                role: Role::User,
                text: "A plain question".into(),
                first: true,
                sent_at: None,
                action: None,
            },
            row(
                "fileChange",
                ToolState::Completed,
                json!({"path":"/repo/a.rs", "paths":["/repo/a.rs", "relative.rs"]}),
            ),
        ];
        assert_eq!(edited_paths(&rows), ["/repo/a.rs", "relative.rs"]);
    }

    #[test]
    fn claude_notebook_edits_count_as_edited_files() {
        let mut tool = ToolCall::new("tool", "NotebookEdit");
        tool.state = ToolState::Completed;
        tool.input =
            json!({"notebook_path":"/repo/analysis.ipynb", "new_source":"x = 1"}).to_string();
        let rows = [Row {
            role: Role::Tool,
            text: serde_json::to_string(&tool).unwrap(),
            first: true,
            sent_at: None,
            action: None,
        }];
        assert_eq!(edited_paths(&rows), ["/repo/analysis.ipynb"]);
    }

    #[test]
    fn interjections_and_visuals_are_whole_documents_in_chunked_rows() {
        let mut t = Transcript::default();
        let note = Interjection {
            text: "word ".repeat(1_000),
            custom_type: "advisor".into(),
            severity: None,
        };
        let at = t.begin_interjection(&note);
        assert!(t.rows.len() > 1, "a long note spans rows");
        assert!(t.rows[at].first && t.rows[at].role == Role::Interjection);
        assert_eq!(
            serde_json::from_str::<Interjection>(&message_text(&t.rows, at)).unwrap(),
            note
        );
        let document = crate::visual::VisualDocument {
            id: "totals".into(),
            title: "Totals".into(),
            source: "line ".repeat(1_000),
        };
        let visual = t.begin_visual(&document);
        assert_eq!(t.rows[visual].role, Role::Visual);
        assert_eq!(
            message_text(&t.rows, visual),
            serde_json::to_string(&document).unwrap()
        );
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
