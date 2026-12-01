//! Direct presentation port of AgentTranscript's ActivityPhaseGroup and PhaseStep.
use gpui::{AnyElement, prelude::*};
use monocode_core::tool::{ToolAction, ToolCall, ToolState};
use std::collections::HashSet;

pub(crate) fn file_icon(path: &str, side: f32) -> AnyElement {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    crate::file_icons::file_type_icon(name, false, false, side)
}
pub(crate) fn summary(tools: &[ToolCall], live: bool) -> (String, &'static str) {
    let mut order = Vec::new();
    let mut reads = HashSet::new();
    let mut edits = HashSet::new();
    let mut searches = 0;
    let mut read_calls = 0;
    let mut edit_calls = 0;
    let mut commands = 0;
    let mut agents = 0;
    let mut failed_agents = 0;
    let mut others = 0;
    let mut charts = 0;
    let mut chart_steps = 0;
    let mut current = "think";
    for tool in tools {
        let (action, target) = tool.summary();
        let visual = tool.visual_step();
        let kind = match action {
            _ if visual.is_some() => "visual",
            _ if action.is_research() => "research",
            _ if action.is_edit() => "edit",
            ToolAction::Run => "run",
            ToolAction::Agent => "agent",
            _ => "other",
        };
        if !order.contains(&kind) {
            order.push(kind);
        }
        if live {
            current = kind;
        }
        if let Some(step) = visual {
            chart_steps += 1;
            if step == monocode_core::tool::VisualStep::Show {
                charts += 1;
            }
            continue;
        }
        match action {
            ToolAction::Read => {
                read_calls += 1;
                reads.insert(target);
            }
            ToolAction::Edit | ToolAction::Write => {
                edit_calls += 1;
                edits.insert(target);
            }
            ToolAction::Search | ToolAction::Find | ToolAction::List => searches += 1,
            ToolAction::Run => commands += 1,
            ToolAction::Agent => {
                agents += 1;
                if matches!(tool.state, ToolState::Failed | ToolState::Cancelled) {
                    failed_agents += 1;
                }
            }
            _ => others += 1,
        }
    }
    if failed_agents > 0 {
        return (
            if failed_agents == 1 {
                "Subagent failed".into()
            } else {
                format!("{failed_agents} subagents failed")
            },
            "bot",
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
                "research" if searches > 0 && !reads.is_empty() => if live {
                    "Exploring the project"
                } else {
                    "Explored the project"
                }
                .into(),
                "research" if !reads.is_empty() => format!(
                    "{} {}",
                    if live { "Reading" } else { "Read" },
                    file_label(&reads)
                ),
                "research" => if live {
                    "Searching the project"
                } else {
                    "Searched the project"
                }
                .into(),
                "edit" => format!(
                    "{} {}",
                    if live { "Editing" } else { "Edited" },
                    file_label(&edits)
                ),
                "run" => format!(
                    "{} {}",
                    if live { "Running" } else { "Ran" },
                    if commands == 1 {
                        "a command".into()
                    } else {
                        format!("{commands} commands")
                    }
                ),
                "visual" if charts == 0 => if live {
                    "Planning a chart"
                } else {
                    "Planned a chart"
                }
                .into(),
                "visual" => format!(
                    "{} {}",
                    if live { "Drawing" } else { "Drew" },
                    if charts == 1 {
                        "a chart".into()
                    } else {
                        format!("{charts} charts")
                    }
                ),
                "agent" => format!(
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
    // React breaks equal call counts towards edit, run, agent, then research.
    let mut dominant = "terminal";
    let mut most = 0;
    for (count, icon) in [
        (edit_calls, "pencil-line"),
        (commands, "terminal"),
        (agents, "bot"),
        (read_calls + searches, "search"),
        (others, "terminal"),
        (chart_steps, "monocode"),
    ] {
        if count > most {
            most = count;
            dominant = icon;
        }
    }
    (title, dominant)
}
/// CSS .zen-phase-step: left 6px spine, 8px quarter curve, 20px content inset.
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
