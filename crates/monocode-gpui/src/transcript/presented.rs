//! A tool call read once: what the transcript derives from its JSON, kept for
//! as long as the row's text stays the same.
use crate::activity::Kind;
use monocode_core::{
    tool::{
        ToolAction, ToolCall, ToolPresentation,
        tasks::{Panel, PanelKind},
    },
    transcript::{Role as RowRole, Row, message_text},
};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    ops::Deref,
    sync::{Arc, OnceLock},
};

#[cfg(test)]
thread_local! {
    /// How many calls this thread has presented.
    pub(super) static PRESENTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) struct Presented {
    call: ToolCall,
    /// The panel the input describes, when the call stores none.
    derived: Option<Panel>,
    /// Shown against `cwd`, which its file targets are shortened by.
    pub presentation: ToolPresentation,
    cwd: Option<String>,
    summary: OnceLock<(ToolAction, String)>,
}
impl Presented {
    pub(crate) fn new(call: ToolCall, cwd: Option<&str>) -> Self {
        #[cfg(test)]
        PRESENTED.with(|count| count.set(count.get() + 1));
        let derived = if call.panel.is_none() {
            call.panel()
        } else {
            None
        };
        Self {
            presentation: call.presentation_in(cwd),
            derived,
            call,
            cwd: cwd.map(str::to_owned),
            summary: OnceLock::new(),
        }
    }
    pub(crate) fn panel(&self) -> Option<&Panel> {
        self.call.panel.as_ref().or(self.derived.as_ref())
    }
    pub(crate) fn panel_kind(&self) -> Option<PanelKind> {
        self.panel().map(Panel::kind)
    }
    /// The caption's verb and target, as `ToolCall::summary` has them.
    pub(crate) fn summary(&self) -> &(ToolAction, String) {
        self.summary.get_or_init(|| match self.panel() {
            Some(panel) => panel.summary(),
            None if self.cwd.is_none() => (
                self.presentation.action.clone(),
                self.presentation.target.clone(),
            ),
            None => self.call.summary(),
        })
    }
    /// The same call, shown the same way.
    pub(super) fn same_as(&self, other: &Presented) -> bool {
        self.call == other.call && self.cwd == other.cwd
    }
    /// Whether its file targets are shortened by `cwd`.
    pub(super) fn shown_against(&self, cwd: Option<&str>) -> bool {
        self.cwd.as_deref() == cwd
    }
    pub(crate) fn kind(&self) -> Kind {
        if self.call.visual_step().is_some() {
            Kind::Visual
        } else {
            Kind::of_action(&self.summary().0)
        }
    }
}
impl Deref for Presented {
    type Target = ToolCall;
    fn deref(&self) -> &ToolCall {
        &self.call
    }
}

/// Presented tool rows by the source row each starts at. An entry holds for as
/// long as the message's text and the folder its targets are shortened by
/// stay the same, so a patch or an animation frame reads only the rows it
/// changed.
#[derive(Default)]
pub(super) struct ToolCache {
    entries: HashMap<usize, Entry>,
    #[cfg(test)]
    pub(super) decoded: usize,
}
struct Entry {
    hash: u64,
    cwd: Option<String>,
    tool: Option<Arc<Presented>>,
}
impl ToolCache {
    /// The tool message starting at `at`.
    pub(super) fn get(
        &mut self,
        rows: &[Row],
        at: usize,
        cwd: Option<&str>,
    ) -> Option<Arc<Presented>> {
        let row = rows.get(at)?;
        if row.role != RowRole::Tool || !row.first {
            return None;
        }
        let text = message_text(rows, at);
        let hash = {
            let mut hasher = std::hash::DefaultHasher::new();
            text.hash(&mut hasher);
            hasher.finish()
        };
        if let Some(entry) = self.entries.get(&at)
            && entry.hash == hash
            && entry.cwd.as_deref() == cwd
        {
            return entry.tool.clone();
        }
        #[cfg(test)]
        {
            self.decoded += 1;
        }
        let tool = monocode_core::transcript::decode_tool(&text)
            .map(|call| Arc::new(Presented::new(call, cwd)));
        self.entries.insert(
            at,
            Entry {
                hash,
                cwd: cwd.map(str::to_owned),
                tool: tool.clone(),
            },
        );
        tool
    }
    /// Lets go of rows before `from` that no transcript row shows.
    pub(super) fn keep_from(&mut self, from: usize) {
        self.entries.retain(|&at, entry| {
            at >= from
                || entry
                    .tool
                    .as_ref()
                    .is_some_and(|tool| Arc::strong_count(tool) > 1)
        });
    }
    /// Forgets rows from source row `len` on, which a new history no longer has.
    pub(super) fn retain_sources(&mut self, len: usize) {
        self.entries.retain(|&at, _| at < len);
    }
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A tool message as the phone and the phases read it: no folder to shorten by.
pub(crate) fn read(rows: &[Row], at: usize) -> Option<Arc<Presented>> {
    let row = rows.get(at)?;
    if row.role != RowRole::Tool || !row.first {
        return None;
    }
    monocode_core::transcript::decode_tool(&message_text(rows, at))
        .map(|call| Arc::new(Presented::new(call, None)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::tool::{ToolState, tasks::AgentRun};
    use serde_json::json;

    fn call(name: &str, input: serde_json::Value) -> ToolCall {
        let mut call = ToolCall::new(name, name);
        call.input = input.to_string();
        call.state = ToolState::Completed;
        call
    }
    fn row(call: &ToolCall) -> Row {
        Row {
            role: RowRole::Tool,
            text: serde_json::to_string(call).unwrap(),
            first: true,
            sent_at: None,
            action: None,
        }
    }

    #[test]
    fn a_presented_tool_says_what_the_call_says_for_every_action() {
        let mut agent = call("Agent", json!({"description": "Review the parser"}));
        agent.panel = Some(Panel::Agent(AgentRun::default()));
        let calls = [
            (
                call("Read", json!({"file_path": "/repo/src/a.rs"})),
                ToolAction::Read,
                Kind::Research,
            ),
            (
                call(
                    "Write",
                    json!({"file_path": "/repo/src/a.rs", "content": "x"}),
                ),
                ToolAction::Write,
                Kind::Edit,
            ),
            (
                call(
                    "Edit",
                    json!({"file_path": "/repo/src/a.rs", "old_string": "a", "new_string": "b"}),
                ),
                ToolAction::Edit,
                Kind::Edit,
            ),
            (
                call("Glob", json!({"pattern": "**/*.rs"})),
                ToolAction::List,
                Kind::Research,
            ),
            (
                call("Grep", json!({"pattern": "needle"})),
                ToolAction::Find,
                Kind::Research,
            ),
            (
                call("WebSearch", json!({"query": "gpui list"})),
                ToolAction::Search,
                Kind::Research,
            ),
            (
                call("Bash", json!({"command": "cargo test"})),
                ToolAction::Run,
                Kind::Run,
            ),
            (agent, ToolAction::Agent, Kind::Agent),
            (
                call(
                    "TodoWrite",
                    json!({"todos": [{"content": "Ship", "status": "pending"}]}),
                ),
                ToolAction::Tasks,
                Kind::Other,
            ),
        ];
        for (call, action, kind) in calls {
            let shown = Presented::new(call.clone(), Some("/repo"));
            assert_eq!(shown.presentation, call.presentation_in(Some("/repo")));
            assert_eq!(*shown.summary(), call.summary(), "{}", call.name);
            assert_eq!(shown.panel().cloned(), call.panel(), "{}", call.name);
            assert_eq!(shown.panel_kind(), call.panel_kind(), "{}", call.name);
            assert_eq!(shown.summary().0, action, "{}", call.name);
            assert_eq!(shown.kind(), kind, "{}", call.name);
        }
        let chart = call("visual_show", json!({"title": "Totals"}));
        assert_eq!(Presented::new(chart.clone(), None).kind(), Kind::Visual);
    }

    #[test]
    fn a_tool_row_is_read_again_only_when_its_text_or_folder_changes() {
        let mut cache = ToolCache::default();
        let mut call = call("Bash", json!({"command": "ls"}));
        let mut rows = vec![row(&call)];
        let first = cache.get(&rows, 0, Some("/repo")).unwrap();
        assert_eq!(cache.decoded, 1);
        for _ in 0..3 {
            let again = cache.get(&rows, 0, Some("/repo")).unwrap();
            assert!(Arc::ptr_eq(&first, &again));
        }
        assert_eq!(cache.decoded, 1);

        call.output = "Cargo.toml\n".into();
        rows[0] = row(&call);
        let changed = cache.get(&rows, 0, Some("/repo")).unwrap();
        assert_eq!(changed.output.as_str(), "Cargo.toml\n");
        assert_eq!(cache.decoded, 2);

        cache.get(&rows, 0, Some("/other")).unwrap();
        assert_eq!(cache.decoded, 3);
        assert!(cache.get(&rows, 1, None).is_none());
        assert_eq!(cache.decoded, 3);
    }

    #[test]
    fn a_tool_message_split_across_rows_is_one_call() {
        let mut call = call("Bash", json!({"command": "ls"}));
        call.output = "line\n".repeat(900).into();
        let text = serde_json::to_string(&call).unwrap();
        let mut transcript = monocode_core::transcript::Transcript::default();
        transcript.begin(RowRole::Tool);
        transcript.append(&text);
        assert!(transcript.rows.len() > 1);
        let mut cache = ToolCache::default();
        let shown = cache.get(&transcript.rows, 0, None).unwrap();
        assert_eq!(shown.output, call.output);
        assert!(cache.get(&transcript.rows, 1, None).is_none());
        assert_eq!(read(&transcript.rows, 0).unwrap().id, call.id);
    }

    #[test]
    fn rows_before_the_rebuilt_turn_stay_only_while_shown() {
        let mut cache = ToolCache::default();
        let rows: Vec<Row> = (0..3)
            .map(|ix| row(&call(&format!("t{ix}"), json!({"command": "ls"}))))
            .collect();
        let shown = cache.get(&rows, 0, None).unwrap();
        cache.get(&rows, 1, None).unwrap();
        cache.get(&rows, 2, None).unwrap();
        cache.keep_from(2);
        assert_eq!(cache.entries.keys().copied().collect::<Vec<_>>().len(), 2);
        assert!(cache.entries.contains_key(&0), "a shown row stays");
        drop(shown);
        cache.keep_from(2);
        assert_eq!(cache.entries.len(), 1);
        cache.retain_sources(2);
        assert!(cache.entries.is_empty());
    }
}
