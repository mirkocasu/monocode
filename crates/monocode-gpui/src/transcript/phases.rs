//! Reasoning and calls share a phase until assistant prose starts the next one.
use super::Presented;
use monocode_core::{
    tool::{ToolState, tasks::PanelKind},
    transcript::{Role as RowRole, Row, message_end, turn_key},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Default)]
pub(crate) struct Phases {
    groups: Vec<Group>,
    messages: HashMap<usize, usize>,
    pub hidden: HashSet<usize>,
    /// Delegated runs stay outside the work fold until their turn settles.
    /// Failed or cancelled runs retain that row so their report stays visible.
    pub pinned: HashSet<usize>,
}
pub(crate) struct Group {
    pub start: usize,
    pub end: usize,
    pub last: usize,
    pub steps: usize,
    pub calls: Vec<Arc<Presented>>,
    /// Source row range `(start, end)` of the newest readable reasoning message
    /// in this group, if any.
    pub latest_thought: Option<(usize, usize)>,
}
impl Phases {
    pub fn at(&self, message: usize) -> Option<&Group> {
        self.messages.get(&message).map(|&i| &self.groups[i])
    }
}

/// The key of the turn a stream is writing, while one is.
pub(crate) fn live_turn(rows: &[Row], streaming: bool) -> Option<usize> {
    streaming.then(|| turn_key(rows))
}

/// Whether the delegated run `call` at `at` stays outside the work fold: it is
/// live in the streaming turn, or it failed and its report must stay visible.
pub(crate) fn pins(call: &Presented, at: usize, live_turn: Option<usize>) -> bool {
    call.panel_kind() == Some(PanelKind::Agent)
        && (live_turn.is_some_and(|turn| at >= turn)
            || matches!(call.state, ToolState::Failed | ToolState::Cancelled))
}

/// `tool` reads the tool message starting at a source row. A tool call is one
/// row holding the whole call as JSON, so its message never spans rows.
pub(crate) fn collect(
    rows: &[Row],
    from: usize,
    streaming: bool,
    mut tool: impl FnMut(usize) -> Option<Arc<Presented>>,
) -> Phases {
    let mut result = Phases::default();
    let mut members = Vec::new();
    let mut calls = Vec::new();
    let mut latest_thought: Option<(usize, usize)> = None;
    let live_turn = live_turn(rows, streaming);
    let turn = turn_key(&rows[..from]);
    let mut leading = !rows[turn..from].iter().any(|r| {
        r.role == RowRole::Tool || (r.role == RowRole::Assistant && !r.text.trim().is_empty())
    });
    let flush = |end,
                 members: &mut Vec<usize>,
                 calls: &mut Vec<Arc<Presented>>,
                 latest_thought: &mut Option<(usize, usize)>,
                 result: &mut Phases| {
        if let (Some(&start), Some(&last)) = (members.first(), members.last()) {
            for &at in members.iter() {
                result.messages.insert(at, result.groups.len());
            }
            result.groups.push(Group {
                start,
                end,
                last,
                steps: members.len(),
                calls: std::mem::take(calls),
                latest_thought: latest_thought.take(),
            });
            members.clear();
        } else {
            *latest_thought = None;
        }
    };
    // Only rebuild the changed suffix; older tool payloads stay virtualized.
    let mut at = from;
    while at < rows.len() {
        let end = message_end(rows, at);
        let role = &rows[at].role;
        let readable = rows[at..end].iter().any(|r| !r.text.trim().is_empty());
        if matches!(role, RowRole::Reasoning | RowRole::Assistant) && !readable {
            result.hidden.insert(at);
        } else if *role == RowRole::Reasoning {
            members.push(at);
            latest_thought = Some((at, end));
        } else if *role == RowRole::Tool
            && let Some(call) = tool(at)
        {
            let standalone = if pins(&call, at, live_turn) {
                result.pinned.insert(at);
                true
            } else {
                call.panel_kind() == Some(PanelKind::Tasks)
            };
            if standalone {
                flush(
                    at,
                    &mut members,
                    &mut calls,
                    &mut latest_thought,
                    &mut result,
                );
                leading = false;
                at = end;
                continue;
            }
            // Keep compaction and handoffs visible as their own step instead of
            // burying them in an unrelated group of reads, commands or reasoning.
            let compaction = call.is_milestone();
            if compaction {
                flush(
                    at,
                    &mut members,
                    &mut calls,
                    &mut latest_thought,
                    &mut result,
                );
            }
            members.push(at);
            calls.push(call);
            leading = false;
            if compaction {
                flush(
                    end,
                    &mut members,
                    &mut calls,
                    &mut latest_thought,
                    &mut result,
                );
            }
        } else if *role == RowRole::Visual {
            // A visual published mid-work belongs to that work; it must not
            // split the group around the call that published it.
        } else {
            // The first assistant message replaces the initial private think.
            if *role == RowRole::Assistant && leading && calls.is_empty() {
                result.hidden.extend(members.drain(..));
                latest_thought = None;
            }
            flush(
                at,
                &mut members,
                &mut calls,
                &mut latest_thought,
                &mut result,
            );
            if rows[at].is_prompt() {
                leading = true;
            } else if *role != RowRole::System {
                leading = false;
            }
        }
        at = end;
    }
    flush(
        rows.len(),
        &mut members,
        &mut calls,
        &mut latest_thought,
        &mut result,
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::tool::ToolCall;
    fn build(rows: &[Row]) -> Phases {
        collect(rows, 0, false, |at| super::super::presented::read(rows, at))
    }
    fn row(role: &str, text: &str) -> Row {
        Row {
            role: role.into(),
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        }
    }
    fn tool() -> Row {
        row(
            "tool",
            &serde_json::to_string(&ToolCall::new("read", "Read")).unwrap(),
        )
    }
    #[test]
    fn empty_thoughts_are_invisible_and_do_not_split_calls() {
        let phases = build(&[
            row("user", "Check"),
            tool(),
            row("reasoning", " \n"),
            tool(),
        ]);
        assert!(phases.hidden.contains(&2));
        let group = phases.at(1).unwrap();
        assert_eq!(
            (group.start, group.last, group.steps, group.calls.len()),
            (1, 3, 2, 2)
        );
        assert_eq!(phases.at(3).unwrap().start, 1);
    }
    #[test]
    fn readable_thoughts_join_tools_and_prose_starts_another_phase() {
        let phases = build(&[
            row("user", "Check"),
            tool(),
            row("reasoning", "Check paths"),
            tool(),
            row("assistant", "Now test"),
            tool(),
        ]);
        let group = phases.at(2).unwrap();
        assert_eq!(
            (
                group.start,
                group.end,
                group.last,
                group.steps,
                group.calls.len()
            ),
            (1, 4, 3, 3, 2)
        );
        assert_eq!(phases.at(5).unwrap().start, 5);
    }
    #[test]
    fn a_delegated_run_is_pinned_by_one_rule_for_the_fold_and_the_rebuild() {
        let agent = |state| {
            let mut call = ToolCall::new("run", "Task");
            call.state = state;
            row("tool", &serde_json::to_string(&call).unwrap())
        };
        let rows = [
            row("user", "Delegate"),
            agent(ToolState::Running),
            agent(ToolState::Completed),
            agent(ToolState::Failed),
        ];
        for streaming in [false, true] {
            let live = live_turn(&rows, streaming);
            let phases = collect(&rows, 0, streaming, |at| {
                super::super::presented::read(&rows, at)
            });
            for at in 1..rows.len() {
                let call = super::super::presented::read(&rows, at).unwrap();
                assert_eq!(
                    pins(&call, at, live),
                    phases.pinned.contains(&at),
                    "row {at} while streaming={streaming}"
                );
            }
            assert_eq!(phases.pinned.len(), if streaming { 3 } else { 1 });
        }
    }

    #[test]
    fn initial_placeholder_is_replaced_by_prose_but_not_by_tools() {
        let phases = build(&[
            row("user", "Check"),
            row("reasoning", "Plan"),
            row("assistant", "Inspecting"),
            tool(),
        ]);
        assert!(phases.hidden.contains(&1));
        assert!(phases.at(1).is_none());
        let phases = build(&[row("user", "Check"), row("reasoning", "Plan"), tool()]);
        assert_eq!(phases.at(1).unwrap().steps, 2);
    }

    #[test]
    fn incremental_groups_preserve_source_ids_and_ignore_older_payloads() {
        let rows = [
            row("user", "Earlier"),
            tool(),
            row("assistant", "Done"),
            row("user", "Current"),
            row("assistant", "Checking"),
            row("reasoning", "Compare paths"),
            tool(),
        ];
        let mut read = Vec::new();
        let phases = collect(&rows, 5, false, |at| {
            read.push(at);
            super::super::presented::read(&rows, at)
        });
        assert_eq!(read, [6]);
        assert!(phases.at(1).is_none());
        let group = phases.at(5).unwrap();
        assert_eq!((group.start, group.last, group.steps), (5, 6, 2));
        assert!(!phases.hidden.contains(&5));
    }

    #[test]
    fn group_tracks_the_newest_readable_thought_and_resets_across_phases() {
        let mut second_continuation = row("reasoning", " more detail");
        second_continuation.first = false;
        let phases = build(&[
            row("user", "Investigate"),
            row("reasoning", "First thought"),
            tool(),
            row("reasoning", "Second thought"),
            second_continuation,
            row("reasoning", "  \n "),
            tool(),
            row("assistant", "Preamble"),
            tool(),
        ]);
        let first = phases.at(1).unwrap();
        assert_eq!(first.latest_thought, Some((3, 5)));
        let second = phases.at(8).unwrap();
        assert_eq!(second.latest_thought, None);
    }
}
