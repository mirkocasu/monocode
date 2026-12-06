//! The activity phase group and its steps: how a turn's tool calls are grouped,
//! titled and drawn.
use crate::transcript::Presented;
use gpui::{AnyElement, prelude::*};
use monocode_core::tool::{ToolAction, ToolState};
use std::{collections::HashSet, sync::Arc};

pub(crate) fn file_icon(path: &str, side: f32) -> AnyElement {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    crate::file_icons::file_type_icon(name, false, false, side)
}
/// The kind of work a call, a phase or a tile stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Edit,
    Run,
    Agent,
    Research,
    Other,
    /// One of the app's own chart tools.
    Visual,
    /// A phase of private reasoning only.
    Think,
    /// A phase that opens with the agent's prose.
    Note,
}
impl Kind {
    /// The kinds calls count toward, in the order a tie between counts
    /// resolves: the kind that changed the most comes first.
    const COUNTED: [Kind; 6] = [
        Kind::Edit,
        Kind::Run,
        Kind::Agent,
        Kind::Research,
        Kind::Other,
        Kind::Visual,
    ];

    pub(crate) fn of_action(action: &ToolAction) -> Self {
        match action {
            action if action.is_edit() => Self::Edit,
            ToolAction::Run => Self::Run,
            ToolAction::Agent => Self::Agent,
            action if action.is_research() => Self::Research,
            _ => Self::Other,
        }
    }
    /// The kind with the most calls, if any call counts.
    pub(crate) fn dominant(count: impl Fn(Kind) -> usize) -> Option<Self> {
        let mut best = None;
        let mut most = 0;
        for kind in Self::COUNTED {
            let count = count(kind);
            if count > most {
                most = count;
                best = Some(kind);
            }
        }
        best
    }
    /// The word the phone's transcript names this kind by.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Run => "run",
            Self::Agent => "agent",
            Self::Research => "research",
            Self::Other => "other",
            Self::Visual => "visual",
            Self::Think => "think",
            Self::Note => "note",
        }
    }
    /// The mark on a work tile.
    pub(crate) fn tile_glyph(self) -> &'static str {
        match self {
            Self::Edit => "pencil-line",
            Self::Run | Self::Other => "terminal",
            Self::Agent => "bot",
            Self::Research => "search",
            Self::Visual => "monocode",
            Self::Think | Self::Note => "minus",
        }
    }
    /// The mark beside a step in an agent's trail.
    pub(crate) fn step_glyph(self) -> &'static str {
        match self {
            Self::Other => "wrench",
            kind => kind.tile_glyph(),
        }
    }
}

pub(crate) fn summary(tools: &[Arc<Presented>], live: bool) -> (String, Kind) {
    let mut order = Vec::new();
    let mut reads = HashSet::new();
    let mut edits = HashSet::new();
    let mut searches = 0;
    let mut counts = [0usize; 6];
    let mut failed_agents = 0;
    let mut charts = 0;
    let mut current = Kind::Think;
    for tool in tools {
        let (action, target) = tool.summary();
        let kind = tool.kind();
        if !order.contains(&kind) {
            order.push(kind);
        }
        if live {
            current = kind;
        }
        counts[kind as usize] += 1;
        match kind {
            Kind::Visual => {
                if tool.visual_step() == Some(monocode_core::tool::VisualStep::Show) {
                    charts += 1;
                }
            }
            Kind::Research if *action == ToolAction::Read => {
                reads.insert(target.clone());
            }
            Kind::Research => searches += 1,
            Kind::Edit => {
                edits.insert(target.clone());
            }
            Kind::Agent => {
                if matches!(tool.state, ToolState::Failed | ToolState::Cancelled) {
                    failed_agents += 1;
                }
            }
            _ => {}
        }
    }
    let commands = counts[Kind::Run as usize];
    let agents = counts[Kind::Agent as usize];
    let others = counts[Kind::Other as usize];
    if failed_agents > 0 {
        return (
            if failed_agents == 1 {
                "Subagent failed".into()
            } else {
                format!("{failed_agents} subagents failed")
            },
            Kind::Agent,
        );
    }
    let file_label = |paths: &HashSet<String>| {
        if paths.len() == 1 {
            paths
                .iter()
                .next()
                .unwrap()
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_owned()
        } else {
            format!("{} files", paths.len())
        }
    };
    let title = order
        .iter()
        .map(|kind| {
            let live = *kind == current;
            match *kind {
                Kind::Research if searches > 0 && !reads.is_empty() => if live {
                    "Exploring the project"
                } else {
                    "Explored the project"
                }
                .into(),
                Kind::Research if !reads.is_empty() => format!(
                    "{} {}",
                    if live { "Reading" } else { "Read" },
                    file_label(&reads)
                ),
                Kind::Research => if live {
                    "Searching the project"
                } else {
                    "Searched the project"
                }
                .into(),
                Kind::Edit => format!(
                    "{} {}",
                    if live { "Editing" } else { "Edited" },
                    file_label(&edits)
                ),
                Kind::Run => format!(
                    "{} {}",
                    if live { "Running" } else { "Ran" },
                    if commands == 1 {
                        "a command".into()
                    } else {
                        format!("{commands} commands")
                    }
                ),
                Kind::Visual if charts == 0 => if live {
                    "Planning a chart"
                } else {
                    "Planned a chart"
                }
                .into(),
                Kind::Visual => format!(
                    "{} {}",
                    if live { "Drawing" } else { "Drew" },
                    if charts == 1 {
                        "a chart".into()
                    } else {
                        format!("{charts} charts")
                    }
                ),
                Kind::Agent => format!(
                    "{} {}",
                    if live { "Running" } else { "Ran" },
                    if agents == 1 {
                        "a subagent".into()
                    } else {
                        format!("{agents} subagents")
                    }
                ),
                _ => format!(
                    "{} {}",
                    if live { "Running" } else { "Ran" },
                    if others == 1 {
                        "a tool".into()
                    } else {
                        format!("{others} tools")
                    }
                ),
            }
        })
        .collect::<Vec<String>>()
        .join(" · ");
    // Equal call counts go to edit, run, agent, then research, in that order.
    (
        title,
        Kind::dominant(|kind| counts[kind as usize]).unwrap_or(Kind::Other),
    )
}

/// The first prose line of a reasoning block, collapsed onto one line.
/// Code-only or rule-only reasoning returns an empty string so a live phase
/// header falls back to counting calls rather than printing raw code.
pub(crate) fn thought_summary(text: &str) -> String {
    let tree = crate::markdown_model::parse_full(text);
    tree.blocks
        .iter()
        .flat_map(|block| crate::markdown::rows(&block.block))
        .filter_map(|row| match row.part {
            crate::markdown::Part::Text { runs, .. } => {
                Some(runs.iter().map(|r| r.text.as_str()).collect::<String>())
            }
            crate::markdown::Part::Table { cells, .. } => Some(
                cells
                    .iter()
                    .flatten()
                    .flatten()
                    .map(|r| r.text.as_str())
                    .collect::<String>(),
            ),
            _ => None,
        })
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The header title and dominant work kind for an activity phase group.
///
/// While a live group tracks `latest_thought`, its header follows the newest
/// readable thought instead of freezing on a static call count or `"Thinking…"`.
/// Failed subagents still take precedence, and settled or thought-free groups
/// keep their count / `"Thought"` label.
pub(crate) fn phase_header(
    tools: &[Arc<Presented>],
    live: bool,
    latest_thought: Option<&str>,
) -> (String, Kind) {
    let has_failed_agent = tools.iter().any(|tool| {
        tool.kind() == Kind::Agent && matches!(tool.state, ToolState::Failed | ToolState::Cancelled)
    });
    let (default_title, kind) = if tools.is_empty() {
        (
            if live { "Thinking…" } else { "Thought" }.into(),
            Kind::Think,
        )
    } else {
        summary(tools, live)
    };
    if live
        && !has_failed_agent
        && let Some(thought) = latest_thought
    {
        let line = thought_summary(thought);
        if !line.is_empty() {
            return (line, kind);
        }
    }
    (default_title, kind)
}
/// A phase step's rail: a spine 6px from the left, an 8px quarter curve and a
/// 20px content inset.
pub(crate) fn rail(last: bool) -> impl IntoElement {
    rail_from(6., last, true, 0.)
}
/// The same rail for a step whose content sits `offset` lower, as the
/// sidebar's `.orchestration-tree-step` does with its 2px padding.
pub(crate) fn rail_branch_at(last: bool, branch: bool, offset: f32) -> impl IntoElement {
    rail_from(6., last, branch, offset)
}
/// Where a 1px line under an activity tile starts so it is centred on the
/// tile: half a pixel either side of its middle, which lands on whole device
/// pixels on a 2x screen.
pub(crate) const TILE_RAIL_X: f32 = crate::tab_tile::ACTIVITY_TILE.w / 2. - 0.5;
/// The rail under a work phase's tile, dropping from the tile's centre; a
/// step may not branch off it.
pub(crate) fn tile_rail_branch(last: bool, branch: bool) -> impl IntoElement {
    rail_from(TILE_RAIL_X, last, branch, 0.)
}
/// Children of a [`tile_rail_branch`] start where the group's title does: past the
/// tile and its gap.
pub(crate) const TILE_RAIL_INDENT: f32 = crate::tab_tile::ACTIVITY_TILE.w + 8.;
fn rail_from(left: f32, last: bool, branch: bool, offset: f32) -> impl IntoElement {
    let color = crate::theme::rail_color();
    gpui::div()
        .absolute()
        .top_0()
        .left(gpui::px(left))
        .w(gpui::px(9.))
        .h_full()
        .child(
            gpui::div()
                .absolute()
                .top_0()
                .left_0()
                .w(gpui::px(1.))
                .map(|d| {
                    if last {
                        d.h(gpui::px(7. + offset))
                    } else {
                        d.h_full()
                    }
                })
                .bg(color),
        )
        .when(branch, |d| {
            d.child(
                gpui::svg()
                    .path("tool-branch")
                    .absolute()
                    .left_0()
                    .top(gpui::px(6. + offset))
                    .size(gpui::px(9.))
                    .text_color(color),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::tool::ToolCall;
    use serde_json::json;

    fn presented(name: &str, input: serde_json::Value) -> Arc<Presented> {
        let mut call = ToolCall::new(name, name);
        call.input = input.to_string();
        call.state = ToolState::Completed;
        Arc::new(Presented::new(call, None))
    }

    #[test]
    fn every_action_counts_toward_one_kind() {
        for (action, kind) in [
            (ToolAction::Edit, Kind::Edit),
            (ToolAction::Write, Kind::Edit),
            (ToolAction::Run, Kind::Run),
            (ToolAction::Agent, Kind::Agent),
            (ToolAction::Read, Kind::Research),
            (ToolAction::List, Kind::Research),
            (ToolAction::Find, Kind::Research),
            (ToolAction::Search, Kind::Research),
            (ToolAction::Tasks, Kind::Other),
            (ToolAction::Other("Chart".into()), Kind::Other),
        ] {
            assert_eq!(Kind::of_action(&action), kind, "{action}");
        }
    }

    #[test]
    fn equal_counts_go_to_the_kind_that_changed_the_most() {
        let counts = |edit, run, agent, research, other| {
            Kind::dominant(move |kind| match kind {
                Kind::Edit => edit,
                Kind::Run => run,
                Kind::Agent => agent,
                Kind::Research => research,
                Kind::Other => other,
                _ => 0,
            })
        };
        assert_eq!(counts(0, 0, 0, 0, 0), None);
        assert_eq!(counts(1, 1, 1, 1, 1), Some(Kind::Edit));
        assert_eq!(counts(0, 2, 2, 2, 2), Some(Kind::Run));
        assert_eq!(counts(0, 0, 1, 1, 1), Some(Kind::Agent));
        assert_eq!(counts(0, 0, 0, 3, 3), Some(Kind::Research));
        assert_eq!(counts(1, 0, 0, 0, 4), Some(Kind::Other));
    }

    #[test]
    fn a_kind_keeps_its_mark_and_its_name_on_the_phone() {
        let marks = [
            (Kind::Edit, "edit", "pencil-line", "pencil-line"),
            (Kind::Run, "run", "terminal", "terminal"),
            (Kind::Agent, "agent", "bot", "bot"),
            (Kind::Research, "research", "search", "search"),
            (Kind::Other, "other", "terminal", "wrench"),
            (Kind::Visual, "visual", "monocode", "monocode"),
            (Kind::Think, "think", "minus", "minus"),
            (Kind::Note, "note", "minus", "minus"),
        ];
        for (kind, name, tile, step) in marks {
            assert_eq!(
                (kind.name(), kind.tile_glyph(), kind.step_glyph()),
                (name, tile, step)
            );
        }
    }

    #[test]
    fn a_header_is_titled_by_every_kind_and_marked_by_the_dominant_one() {
        let read = presented("Read", json!({"file_path": "/repo/src/a.rs"}));
        let edit = presented("Edit", json!({"file_path": "/repo/src/b.rs"}));
        let run = presented("Bash", json!({"command": "cargo test"}));
        assert_eq!(
            summary(&[read.clone(), run.clone()], false),
            ("Read a.rs · Ran a command".into(), Kind::Run)
        );
        assert_eq!(
            summary(&[read.clone(), edit.clone(), run.clone()], true),
            (
                "Read a.rs · Edited b.rs · Running a command".into(),
                Kind::Edit
            )
        );
        assert_eq!(
            summary(&[read.clone(), read.clone(), run], false).1,
            Kind::Research
        );
        assert_eq!(summary(&[edit], false).1, Kind::Edit);
        assert_eq!(summary(&[], false).1, Kind::Other);
    }

    #[test]
    fn live_phase_header_follows_newest_prose_thought_with_safe_fallbacks() {
        let read = presented("Read", json!({"file_path": "/repo/src/a.rs"}));
        assert_eq!(
            phase_header(
                std::slice::from_ref(&read),
                true,
                Some("**Checking the tracker.**\n\nNext line.")
            ),
            ("Checking the tracker.".into(), Kind::Research)
        );
        // Reasoning-only live phase replaces static "Thinking…" with the thought.
        assert_eq!(
            phase_header(&[], true, Some("Comparing both parsers")),
            ("Comparing both parsers".into(), Kind::Think)
        );
        // Code-only thought falls back to counting tool calls.
        assert_eq!(
            phase_header(
                std::slice::from_ref(&read),
                true,
                Some("```sh\nnpm test\n```")
            ),
            ("Reading a.rs".into(), Kind::Research)
        );
        // Settled phases never expose private thoughts.
        assert_eq!(
            phase_header(
                std::slice::from_ref(&read),
                false,
                Some("Checking the tracker.")
            ),
            ("Read a.rs".into(), Kind::Research)
        );
        assert_eq!(
            phase_header(&[], false, Some("Checking the tracker.")),
            ("Thought".into(), Kind::Think)
        );
        // Failed subagent summary still takes precedence over a thought.
        let mut failed_agent = ToolCall::new("agent", "Task");
        failed_agent.state = ToolState::Failed;
        let failed = Arc::new(Presented::new(failed_agent, None));
        assert_eq!(
            phase_header(&[failed], true, Some("Checking what failed")),
            ("Subagent failed".into(), Kind::Agent)
        );
    }
}
