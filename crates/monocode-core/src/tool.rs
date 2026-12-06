//! Provider-neutral tool presentation, persisted as a native `tool` row.
use serde::{Deserialize, Serialize};
use std::fmt;
mod presentation;
pub mod tasks;
pub use presentation::{
    app_cli_action, app_tool, visual_tool, CommandStep, ToolPresentation, VisualStep,
};

/// The app's own step while a conversation carries over from another model.
pub const HANDOFF: &str = "providerHandoff";
/// The tool name of a context compaction, as Codex names its item.
pub const COMPACTION: &str = "contextCompaction";
/// The call id prefix of a command left running after the provider yielded,
/// as claude.ts's showBackgroundRows names it.
pub const BACKGROUND: &str = "background:";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolState {
    Running,
    Completed,
    Failed,
    Cancelled,
}
impl ToolState {
    /// A status string as providers and saved desktop blocks spell it.
    pub fn from_status(status: &str) -> Option<Self> {
        Some(match status.to_lowercase().as_str() {
            "completed" | "complete" | "success" | "succeeded" | "done" | "finished" | "closed"
            | "stopped" => Self::Completed,
            "failed" | "error" | "errored" | "declined" | "notfound" | "not_found" => Self::Failed,
            "cancelled" | "canceled" | "interrupted" | "killed" | "aborted" => Self::Cancelled,
            "running" | "inprogress" | "in_progress" | "pending" => Self::Running,
            _ => return None,
        })
    }
    /// The status string saved desktop blocks use for this state.
    pub fn status(&self) -> &'static str {
        match self {
            Self::Running => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The verb a tool step's caption leads with.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ToolAction {
    Read,
    Write,
    Edit,
    List,
    Find,
    Search,
    Run,
    /// A delegated subagent run.
    Agent,
    /// A structured task list.
    Tasks,
    /// Any other caption: Monocode's own app and chart steps, session
    /// milestones, or a provider's tool name with no known verb.
    Other(String),
}
impl ToolAction {
    pub fn label(&self) -> &str {
        match self {
            Self::Read => "Read",
            Self::Write => "Write",
            Self::Edit => "Edit",
            Self::List => "List",
            Self::Find => "Find",
            Self::Search => "Search",
            Self::Run => "Run",
            Self::Agent => "Agent",
            Self::Tasks => "Tasks",
            Self::Other(caption) => caption,
        }
    }
    /// The verb a caption spells, or the caption itself.
    pub(crate) fn from_caption(caption: &str) -> Self {
        match caption {
            "Read" => Self::Read,
            "Write" => Self::Write,
            "Edit" => Self::Edit,
            "List" => Self::List,
            "Find" => Self::Find,
            "Search" => Self::Search,
            "Run" => Self::Run,
            "Agent" => Self::Agent,
            "Tasks" => Self::Tasks,
            other => Self::Other(other.into()),
        }
    }
    /// Changes a file.
    pub fn is_edit(&self) -> bool {
        matches!(self, Self::Edit | Self::Write)
    }
    /// Looks around the project or the web without changing anything.
    pub fn is_research(&self) -> bool {
        matches!(self, Self::Read | Self::List | Self::Find | Self::Search)
    }
}
impl fmt::Display for ToolAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A tool's output. Only a tail is retained, so a chatty command cannot grow
/// the UI's memory without bound; every way of writing it applies that bound.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolOutput(String);
impl ToolOutput {
    const LIMIT: usize = 64 * 1024;
    /// Appends past the limit trim to this size, so the next deltas reuse the
    /// buffer instead of copying the whole tail again.
    const KEEP: usize = 48 * 1024;
    const OMITTED: &'static str = "… earlier output omitted …\n";

    /// Text that restored history holds in full and shows whole: an agent's
    /// report, or the detail of one of its steps.
    pub fn whole(text: String) -> Self {
        Self(text)
    }
    pub fn push(&mut self, delta: &str) {
        self.0.push_str(delta);
        keep_tail(&mut self.0, Self::LIMIT, Self::KEEP, Self::OMITTED);
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn into_string(self) -> String {
        self.0
    }
}
impl From<String> for ToolOutput {
    fn from(mut text: String) -> Self {
        keep_tail(&mut text, Self::LIMIT, Self::LIMIT, Self::OMITTED);
        Self(text)
    }
}
impl From<&str> for ToolOutput {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}
impl std::ops::Deref for ToolOutput {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for ToolOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl PartialEq<str> for ToolOutput {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}
impl PartialEq<&str> for ToolOutput {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: String,
    pub output: ToolOutput,
    pub state: ToolState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel: Option<tasks::Panel>,
    /// Descriptive provider/desktop metadata, separate from actual arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<serde_json::Value>,
}
impl ToolCall {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            input: String::new(),
            output: ToolOutput::default(),
            state: ToolState::Running,
            panel: None,
            display: None,
        }
    }
    pub fn is_compaction(&self) -> bool {
        self.name == COMPACTION
    }
    pub fn is_handoff(&self) -> bool {
        self.name == HANDOFF
    }
    /// Session milestones read as a status line rather than a tool step.
    pub fn is_milestone(&self) -> bool {
        self.is_compaction() || self.is_handoff()
    }
    /// A command still running after the provider yielded its answer. Desktop
    /// history also marks the row's tool `background`.
    pub fn is_background(&self) -> bool {
        self.id.starts_with(BACKGROUND)
            || self
                .display
                .as_ref()
                .is_some_and(|display| display["background"] == true)
    }
    pub fn append_output(&mut self, delta: &str) {
        self.output.push(delta);
    }
    /// One of Monocode's own visual tools, under any provider's naming.
    pub fn visual_step(&self) -> Option<VisualStep> {
        visual_tool(&self.name)
    }
    pub fn summary(&self) -> (ToolAction, String) {
        if let Some(panel) = &self.panel {
            return panel.summary();
        }
        if let Some(panel) = self.derived_panel() {
            return panel.summary();
        }
        let shown = self.presentation();
        (shown.action, shown.target)
    }
}

impl ToolCall {
    /// Provider metadata affects display only. The persisted arguments stay intact.
    pub fn presentation(&self) -> ToolPresentation {
        presentation::present(self, None)
    }
    pub fn presentation_in(&self, cwd: Option<&str>) -> ToolPresentation {
        presentation::present(self, cwd)
    }
    /// Show the provider's actual input rather than the desktop adapter envelope.
    pub fn input_detail(&self) -> String {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&self.input) else {
            return self.input.clone();
        };
        let raw = if value["__desktop"].is_object() {
            value
                .get("rawInput")
                .filter(|raw| !raw.is_null())
                .unwrap_or(&value["__desktop"])
        } else {
            &value
        };
        raw.as_str().map(str::to_owned).unwrap_or_else(|| {
            serde_json::to_string_pretty(raw).unwrap_or_else(|_| self.input.clone())
        })
    }
}

/// The native tool a desktop or ACP tool kind stands for.
pub fn native_name(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "search" => "Grep",
        "execute" | "shell" | "bash" => "Bash",
        _ => return None,
    })
}

/// Once `text` is longer than `limit`, keep its last `keep` bytes behind `marker`.
fn keep_tail(text: &mut String, limit: usize, keep: usize, marker: &str) {
    if text.len() <= limit {
        return;
    }
    let mut at = text.len() - keep;
    while !text.is_char_boundary(at) {
        at += 1;
    }
    text.replace_range(..at, marker);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_status_spelling_reads_back_from_the_string_it_writes() {
        for state in [
            ToolState::Running,
            ToolState::Completed,
            ToolState::Failed,
            ToolState::Cancelled,
        ] {
            assert_eq!(ToolState::from_status(state.status()), Some(state));
        }
        for (status, state) in [
            ("error", ToolState::Failed),
            ("declined", ToolState::Failed),
            ("canceled", ToolState::Cancelled),
            ("interrupted", ToolState::Cancelled),
            ("inProgress", ToolState::Running),
            ("success", ToolState::Completed),
        ] {
            assert_eq!(ToolState::from_status(status), Some(state), "{status}");
        }
        assert_eq!(ToolState::from_status("something new"), None);
    }

    #[test]
    fn output_keeps_a_bounded_tail_however_it_is_written() {
        let long = format!("start{}end", "x".repeat(ToolOutput::LIMIT));
        let set = ToolOutput::from(long.as_str());
        assert!(set.starts_with(ToolOutput::OMITTED));
        assert!(set.ends_with("end"));
        assert!(set.len() <= ToolOutput::LIMIT + ToolOutput::OMITTED.len());

        let mut call = ToolCall::new("1", "Bash");
        call.output = long.clone().into();
        assert_eq!(call.output, set);
        assert_eq!(ToolOutput::whole(long.clone()).as_str(), long);

        let mut streamed = ToolOutput::default();
        for _ in 0..40 {
            streamed.push(&"🙂".repeat(1000));
        }
        assert!(streamed.starts_with(ToolOutput::OMITTED));
        assert!(streamed.len() <= ToolOutput::LIMIT + ToolOutput::OMITTED.len());
        assert!(streamed.ends_with('🙂'));
    }

    #[test]
    fn appending_past_the_bound_reuses_one_buffer() {
        let mut output = ToolOutput::default();
        output.push(&"x".repeat(ToolOutput::LIMIT + 1));
        let mut buffer = output.as_ptr();
        let mut reallocations = 0;
        for line in 0..20_000 {
            output.push(&format!("line {line}\n"));
            if output.as_ptr() != buffer {
                reallocations += 1;
                buffer = output.as_ptr();
            }
        }
        assert!(reallocations <= 1, "{reallocations} copies of the tail");
        assert!(output.ends_with("line 19999\n"));
        assert!(output.len() <= ToolOutput::LIMIT + ToolOutput::OMITTED.len());
    }

    #[test]
    fn summaries_of_panels_do_not_need_the_input() {
        let mut call = ToolCall::new("1", "Agent");
        call.input = r#"{"description":"Review the parser"}"#.into();
        assert_eq!(
            call.summary(),
            (ToolAction::Agent, "Review the parser".into())
        );
        let mut tasks = ToolCall::new("2", "TodoWrite");
        tasks.input = r#"{"todos":[{"content":"Ship","status":"completed"}]}"#.into();
        assert_eq!(tasks.summary(), (ToolAction::Tasks, "Complete".into()));
        assert_eq!(tasks.panel_kind(), Some(tasks::PanelKind::Tasks));
        assert_eq!(ToolCall::new("3", "Read").panel_kind(), None);
    }
}
