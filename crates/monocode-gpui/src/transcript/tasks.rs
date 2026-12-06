//! Native task snapshots and delegated runs, driven only by structured metadata.
use super::{
    Presented, TranscriptView,
    live_phase::{LiveScroll, live_phase},
};
use crate::activity::Kind;
use crate::markdown::MarkdownRow;
use crate::theme::*;
use crate::ui::icon;
use crate::{markdown, markdown_model, motion::DisclosureMotion, reveal::Disclosure};
use gpui::{
    AnyElement, Context, Pixels, Role, SharedString, Transformation, div, percentage, prelude::*,
    px, rgb,
};
use monocode_core::tool::{
    ToolState,
    tasks::{AgentRun, AgentStep, Panel, PanelKind, TaskList, TaskStatus},
};
use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) fn render(
    view: &mut TranscriptView,
    call: &Presented,
    start: usize,
    width: Option<Pixels>,
    cx: &mut Context<TranscriptView>,
) -> Option<AnyElement> {
    Some(match call.panel()? {
        Panel::Tasks(list) => task_list(list, start),
        Panel::Agent(run) => agent(view, call, run, start, width, cx),
    })
}
fn task_list(list: &TaskList, start: usize) -> AnyElement {
    div()
        .id(("task-progress", start))
        .role(Role::Group)
        .aria_label(format!("Task progress: {}", list.progress()))
        .w_full()
        .min_w_0()
        .my_1()
        .rounded(px(10.))
        .border_1()
        .border_color(content(0.1))
        .bg(content(0.035))
        .child(
            div()
                .px_2p5()
                .py_2()
                .border_b_1()
                .border_color(content(0.1))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(icon("list-bullet", 16.).text_color(content(0.45)))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(12.))
                                .text_color(content(0.85))
                                .child("Tasks"),
                        )
                        .child(
                            div()
                                .rounded_full()
                                .px_2()
                                .py_0p5()
                                .bg(content(0.07))
                                .text_size(px(10.))
                                .text_color(content(0.5))
                                .child(list.progress()),
                        ),
                )
                .when(!list.explanation.is_empty(), |d| {
                    d.child(
                        div()
                            .mt_1()
                            .text_size(px(12.))
                            .text_color(content(0.5))
                            .child(list.explanation.clone()),
                    )
                }),
        )
        .child(
            div()
                .id(("task-items", start))
                .max_h(px(320.))
                .overflow_y_scroll()
                .py_1()
                .when(list.items.is_empty(), |d| {
                    d.child(
                        div()
                            .px_2p5()
                            .py_1()
                            .text_size(px(12.))
                            .text_color(content(0.5))
                            .child("No tasks"),
                    )
                })
                .children(
                    list.items
                        .iter()
                        .take(100)
                        .enumerate()
                        .map(|(index, task)| {
                            let (glyph, color) = match task.status {
                                TaskStatus::Completed => {
                                    ("check", rgb(crate::ui::SUCCESS_TEXT).into())
                                }
                                TaskStatus::InProgress => ("circle-dashed", rgb(0x7dd3fc).into()),
                                TaskStatus::Cancelled => ("minus", content(0.35)),
                                TaskStatus::Pending => ("context-ring", content(0.35)),
                            };
                            div()
                                .id(("task-item", index))
                                .role(Role::Label)
                                .aria_label(format!("{}: {}", task.status.label(), task.text))
                                .flex()
                                .items_start()
                                .gap_2p5()
                                .px_2p5()
                                .py_1p5()
                                .child(
                                    icon(glyph, 14.)
                                        .mt(px(2.))
                                        .text_color(color)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .text_size(px(13.))
                                        .line_height(px(18.))
                                        .text_color(content(match task.status {
                                            TaskStatus::Completed | TaskStatus::Cancelled => 0.4,
                                            TaskStatus::InProgress => 0.85,
                                            _ => 0.6,
                                        }))
                                        .when(
                                            matches!(
                                                task.status,
                                                TaskStatus::Completed | TaskStatus::Cancelled
                                            ),
                                            |d| d.line_through(),
                                        )
                                        .child(task.text.clone()),
                                )
                        }),
                )
                .when(list.items.len() > 100, |d| {
                    d.child(
                        div()
                            .px_2p5()
                            .py_1()
                            .text_size(px(11.))
                            .text_color(content(0.45))
                            .child(format!("Showing 100 of {} tasks", list.items.len())),
                    )
                }),
        )
        .into_any_element()
}

/// What a disclosure override belongs to: the run, phase or note of the source
/// row `start`. It reads as `kind:start:id`, which is also the element id.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct PanelKey {
    kind: &'static str,
    start: usize,
    id: String,
}
impl PanelKey {
    fn new(kind: &'static str, start: usize, id: impl Into<String>) -> Self {
        Self {
            kind,
            start,
            id: id.into(),
        }
    }
    fn element_id(&self) -> SharedString {
        format!("{}:{}:{}", self.kind, self.start, self.id).into()
    }
}

/// Disclosure overrides belong to the run/step identity, independently of the
/// surrounding work fold. Updating a streamed run never resets the reader's choice.
#[derive(Default)]
pub(super) struct AgentPanels {
    parts: HashMap<PanelKey, PanelPart>,
    scrolls: HashMap<PanelKey, LiveScroll>,
    groups: HashMap<PanelKey, StepGroup>,
    arrivals: HashMap<(PanelKey, String), StepArrival>,
    returned_at: Option<Instant>,
    /// Settled tool steps' phase kinds, by step: classifying one runs its
    /// presentation, and agent rows group their steps on every frame.
    kinds: HashMap<u64, (usize, Kind)>,
    /// Prose steps' one-line summaries and the hash of their text.
    summaries: HashMap<PanelKey, (u64, String)>,
    /// A tool step read as a call, by the run's call and the step's id.
    step_tools: HashMap<String, StepTool>,
    /// How many steps of a closed run were last marked as seen.
    observed: HashMap<PanelKey, usize>,
    /// Parsed report and note text, by identity.
    texts: HashMap<String, ParsedText>,
    #[cfg(test)]
    regrouped: usize,
}
struct StepTool {
    step: AgentStep,
    tool: Arc<Presented>,
    source: usize,
}
struct ParsedText {
    hash: u64,
    base: Option<String>,
    rows: Arc<[MarkdownRow]>,
    source: usize,
}
struct StepGroup {
    seen: HashSet<String>,
    next: Instant,
}
struct StepArrival {
    motion: DisclosureMotion,
}
#[derive(Default)]
struct PanelPart {
    open: Option<bool>,
    motion: Option<DisclosureMotion>,
}
impl AgentPanels {
    pub(super) fn animating(&self) -> bool {
        !self.arrivals.is_empty() || self.parts.values().any(|part| part.motion.is_some())
    }
    pub(super) fn animate(&mut self) -> Vec<usize> {
        let now = Instant::now();
        let mut changed = Vec::new();
        for (key, part) in &mut self.parts {
            if let Some(motion) = &part.motion {
                changed.push(key.start);
                if motion.finished(now) {
                    part.motion = None;
                }
            }
        }
        self.arrivals.retain(|(key, _), arrival| {
            changed.push(key.start);
            !arrival.motion.finished(now)
        });
        changed.sort_unstable();
        changed.dedup();
        changed
    }
    /// Follows the rows to their new numbers; `None` forgets a row's state.
    pub(super) fn renumber(&mut self, f: &dyn Fn(usize) -> Option<usize>) {
        fn rekey<K, V>(
            map: &mut HashMap<K, V>,
            f: &dyn Fn(usize) -> Option<usize>,
            start: impl Fn(&mut K) -> &mut usize,
        ) where
            K: Eq + Hash,
        {
            *map = std::mem::take(map)
                .into_iter()
                .filter_map(|(mut key, value)| {
                    let at = start(&mut key);
                    *at = f(*at)?;
                    Some((key, value))
                })
                .collect();
        }
        rekey(&mut self.parts, f, |key| &mut key.start);
        rekey(&mut self.scrolls, f, |key| &mut key.start);
        rekey(&mut self.groups, f, |key| &mut key.start);
        rekey(&mut self.arrivals, f, |key| &mut key.0.start);
        rekey(&mut self.summaries, f, |key| &mut key.start);
        rekey(&mut self.observed, f, |key| &mut key.start);
        self.kinds = std::mem::take(&mut self.kinds)
            .into_iter()
            .filter_map(|(key, (source, kind))| Some((key, (f(source)?, kind))))
            .collect();
        self.step_tools = std::mem::take(&mut self.step_tools)
            .into_iter()
            .filter_map(|(key, mut step)| {
                step.source = f(step.source)?;
                Some((key, step))
            })
            .collect();
        self.texts = std::mem::take(&mut self.texts)
            .into_iter()
            .filter_map(|(key, mut text)| {
                text.source = f(text.source)?;
                Some((key, text))
            })
            .collect();
    }
    /// Drops what is derived from the rows' text, which a suspended history
    /// no longer holds; the reader's choices stay.
    pub(super) fn release_derived(&mut self) {
        self.step_tools = HashMap::new();
        self.texts = HashMap::new();
    }
    fn summary(&mut self, key: &PanelKey, text: &str) -> String {
        let hash = {
            let mut hasher = std::hash::DefaultHasher::new();
            text.hash(&mut hasher);
            hasher.finish()
        };
        if let Some((known, summary)) = self.summaries.get(key)
            && *known == hash
        {
            return summary.clone();
        }
        let summary = prose_summary(text);
        self.summaries.insert(key.clone(), (hash, summary.clone()));
        summary
    }
    pub(super) fn settle(&mut self) {
        self.arrivals.clear();
        for part in self.parts.values_mut() {
            part.motion = None;
        }
        self.returned_at = Some(Instant::now());
        for scroll in self.scrolls.values_mut() {
            scroll.enable(false);
        }
    }
    fn observe_steps(&mut self, key: &PanelKey, steps: &[&AgentStep], animate: bool) {
        let now = Instant::now();
        let returning = self
            .returned_at
            .is_some_and(|returned| now.duration_since(returned) < Duration::from_millis(400));
        let mounted = self.groups.contains_key(key);
        let group = self.groups.entry(key.clone()).or_insert_with(|| StepGroup {
            seen: HashSet::new(),
            next: now,
        });
        for step in steps {
            if group.seen.contains(&step.id) {
                continue;
            }
            group.seen.insert(step.id.clone());
            if !mounted || !animate || returning {
                continue;
            }
            let queued = group.next.max(now);
            let wait = queued.duration_since(now).as_secs_f32();
            let pace = (0.48 * ((2. - wait) / (2. - 0.96)).min(1.)).max(0.16);
            let mut motion = DisclosureMotion::new(true, true, now);
            motion.start = queued;
            motion.duration = Duration::from_secs_f32(pace);
            group.next = queued + motion.duration;
            self.arrivals
                .insert((key.clone(), step.id.clone()), StepArrival { motion });
        }
    }
    pub(super) fn part_open(&self, key: &PanelKey, default: bool) -> bool {
        self.parts
            .get(key)
            .and_then(|part| part.open)
            .unwrap_or(default)
    }
    fn override_open(&self, key: &PanelKey) -> bool {
        self.parts.get(key).and_then(|part| part.open) == Some(true)
    }
    fn visible(&self, key: &PanelKey, open: bool) -> bool {
        open || self
            .parts
            .get(key)
            .is_some_and(|part| part.motion.is_some())
    }
    fn progress(&self, key: &PanelKey, open: bool) -> (f32, f32, f32) {
        self.parts
            .get(key)
            .and_then(|part| part.motion.as_ref())
            .map_or(if open { (1., 1., 1.) } else { (0., 0., 0.) }, |motion| {
                let now = Instant::now();
                let (height, opacity) = motion.value(now);
                (height, opacity, motion.rotation(now))
            })
    }
}

impl TranscriptView {
    /// A tool step of `parent`'s run as a call, read again only when the step
    /// or the folder its targets are shortened by changed.
    pub(super) fn step_tool(
        &mut self,
        parent: &Presented,
        step: &AgentStep,
        source: usize,
    ) -> Arc<Presented> {
        let key = format!("{}:{}", parent.id, step.id);
        let cwd = self.file_link_base.as_deref();
        if let Some(known) = self.agent_panels.step_tools.get(&key)
            && known.step == *step
            && known.tool.shown_against(cwd)
        {
            return known.tool.clone();
        }
        let mut call = step.to_tool_call();
        call.id = key.clone();
        let tool = Arc::new(Presented::new(call, cwd));
        self.agent_panels.step_tools.insert(
            key,
            StepTool {
                step: step.clone(),
                tool: tool.clone(),
                source,
            },
        );
        tool
    }
    pub(super) fn toggle_agent_part(&mut self, key: PanelKey, open: bool, cx: &mut Context<Self>) {
        let start = key.start;
        let part = self.agent_panels.parts.entry(key).or_default();
        part.open = Some(open);
        if self.visible && !cx.reduce_motion() {
            let now = Instant::now();
            part.motion = Some(part.motion.as_ref().map_or_else(
                || DisclosureMotion::phase(start, open, now),
                |motion| motion.redirect(open, now),
            ));
        } else {
            part.motion = None;
        }
        self.resize_source_rows(start, cx);
    }
    /// The rows of source row `start`, and the windowed phase holding them,
    /// change height: measure them again, without following the tail.
    pub(super) fn resize_source_rows(&mut self, start: usize, cx: &mut Context<Self>) {
        self.list.pause_following_tail();
        let phase = self
            .rows
            .iter()
            .find(|row| row.key.at == start && row.in_phase())
            .and_then(|row| row.phase_group());
        for (ix, row) in self.rows.iter().enumerate() {
            if row.key.at == start
                || matches!(row.body, super::Body::Phase { group, .. } if Some(group) == phase && self.windowed_phase(group))
            {
                self.list.remeasure_items(ix..ix + 1);
            }
        }
        cx.notify();
    }
}

/// The width the transcript gives a tool row's panel: work rows and phase
/// steps each sit one tile rail further in.
fn panel_width(view: &TranscriptView, start: usize) -> Pixels {
    let rail = crate::activity::TILE_RAIL_INDENT;
    let inset = view
        .rows
        .iter()
        .find(|row| row.key == super::RowKey::new(start, super::Slot::Tool))
        .map_or(0., |row| {
            (if row.work { rail } else { 0. }) + if row.in_phase() { rail } else { 0. }
        });
    px(
        (f32::from(view.viewport.size.width).min(COLUMN) - 2. * crate::theme::COLUMN_PAD - inset)
            .max(1.),
    )
}

fn disclosure(
    view: &TranscriptView,
    key: &PanelKey,
    open: bool,
    width: Pixels,
    body: AnyElement,
) -> AnyElement {
    let (height, opacity, _) = view.agent_panels.progress(key, open);
    if height >= 1. {
        return body;
    }
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .opacity(opacity)
        .child(Disclosure::new(body, width, height))
        .into_any_element()
}

fn agent(
    view: &mut TranscriptView,
    call: &Presented,
    run: &AgentRun,
    start: usize,
    available_width: Option<Pixels>,
    cx: &mut Context<TranscriptView>,
) -> AnyElement {
    let name = run.display_name();
    let failed = matches!(call.state, ToolState::Failed | ToolState::Cancelled);
    let active = view.streaming
        && call.state == ToolState::Running
        && view
            .source
            .iter()
            .rposition(monocode_core::transcript::Row::is_prompt)
            .is_none_or(|prompt| start > prompt);
    let report = call.agent_report();
    let omitted = call
        .display
        .as_ref()
        .is_some_and(|meta| meta["detailOmitted"] == true);
    let has_detail = !run.steps.is_empty() || report.is_some() || omitted;
    let key = PanelKey::new("agent", start, call.id.as_str());
    let open = view.agent_panels.part_open(&key, failed);
    // Work arriving behind a closed row is history when it opens again.
    if !open && view.agent_panels.observed.get(&key) != Some(&run.steps.len()) {
        #[cfg(test)]
        {
            view.agent_panels.regrouped += 1;
        }
        for phase in agent_phases(run, &mut view.agent_panels.kinds, start) {
            let phase_key =
                PanelKey::new("agent-phase", start, format!("{}:{}", call.id, phase.id));
            view.agent_panels
                .observe_steps(&phase_key, &phase.steps, false);
        }
        view.agent_panels
            .observed
            .insert(key.clone(), run.steps.len());
    }
    let rotation = view.agent_panels.progress(&key, open).2;
    let toggle_key = key.clone();
    let status = run.status_line(&call.state);
    let model = run.model_id().map(|id| {
        monocode_core::catalog::display_name(
            monocode_core::provider::Kind::from_id(&view.provider),
            id,
        )
    });
    let header = div()
        .id(key.element_id())
        .debug_selector(move || format!("subagent-{start}"))
        .role(if has_detail {
            Role::Button
        } else {
            Role::Label
        })
        .aria_label(if has_detail {
            format!("{} {name}'s work", if open { "Hide" } else { "Show" })
        } else {
            format!("Subagent: {name}")
        })
        .when(has_detail, |d| d.aria_expanded(open))
        .tooltip({
            let brief = run.display_brief();
            move |_, cx| cx.new(|_| AgentBrief(brief.clone())).into()
        })
        .group("subagent-row")
        .flex()
        .items_center()
        .gap_2()
        .w_full()
        .min_w_0()
        .mx(px(-6.))
        .px_1p5()
        .py_1()
        .rounded(px(6.))
        .text_size(px(14.))
        .line_height(px(20.))
        .when(has_detail, |d| {
            d.cursor_pointer().hover(|s| s.bg(content(0.08)))
        })
        .when(has_detail && open, |d| d.bg(content(0.08)))
        .child(super::mascot::subagent_mascot(
            &name,
            &call.state,
            active && view.visible,
        ))
        .child(
            div()
                .flex()
                .items_baseline()
                .gap_2()
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(if failed {
                            rgb(crate::ui::DANGER).into()
                        } else {
                            content(0.75)
                        })
                        .group_hover("subagent-row", |s| {
                            s.text_color(if failed {
                                rgb(crate::ui::DANGER).into()
                            } else {
                                content(1.)
                            })
                        })
                        .child(if active && view.visible && !cx.reduce_motion() {
                            crate::ui::live::shimmer(name.clone(), view.started_at)
                        } else {
                            div().child(name).into_any_element()
                        }),
                )
                .when(model.is_some() || !status.is_empty(), |d| {
                    d.child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .min_w_0()
                            .max_w(gpui::relative(0.55))
                            .flex_shrink_0()
                            .text_size(px(12.))
                            .text_color(content(0.4))
                            .when_some(model, |d, model| {
                                d.child(div().min_w_0().truncate().child(model))
                            })
                            .when(!status.is_empty(), |d| {
                                d.child(div().flex_shrink_0().child(status))
                            }),
                    )
                }),
        )
        .child(if has_detail {
            icon("chevron-right", 14.)
                .flex_shrink_0()
                .text_color(content(0.35))
                .with_transformation(Transformation::rotate(percentage(rotation * 0.25)))
                .into_any_element()
        } else {
            div().size(px(14.)).flex_shrink_0().into_any_element()
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            if has_detail {
                this.toggle_agent_part(toggle_key.clone(), !open, cx);
            }
        }));
    let mut panel = div().w_full().min_w_0().flex().flex_col().child(header);
    if has_detail && view.agent_panels.visible(&key, open) {
        let width = available_width.unwrap_or_else(|| panel_width(view, start));
        let trail = agent_trail(view, call, run, start, active, width, cx);
        let mut body = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .pb_1()
            .child(trail);
        if let Some(report) = report {
            let report = if failed {
                div()
                    .font_family(crate::fonts::mono())
                    .text_size(px(12.))
                    .line_height(px(20.))
                    .text_color({
                        let mut color: gpui::Hsla = rgb(crate::ui::DANGER).into();
                        color.a = 0.8;
                        color
                    })
                    .child(report.to_owned())
                    .into_any_element()
            } else {
                markdown_text(
                    view,
                    report,
                    &format!("{}:report", call.id),
                    markdown::Tone::Normal,
                    start,
                )
            };
            body = body.child(
                div()
                    .relative()
                    .pl(px(20.))
                    .py_1()
                    .child(crate::activity::rail(true))
                    .child(report),
            );
        }
        panel = panel.child(disclosure(view, &key, open, width, body.into_any_element()));
    }
    panel.into_any_element()
}

/// Prose titles the work that follows it; private reasoning remains a step, and
/// mixed tool kinds stay in one phase.
struct AgentPhase<'a> {
    id: &'a str,
    headline: Option<&'a AgentStep>,
    steps: Vec<&'a AgentStep>,
    kind: Kind,
    counts: [usize; 6],
}
/// The kind a tool step counts toward. A finished step, which no longer
/// changes, keeps its answer in `kinds`, under the source row `source` of its
/// agent row.
fn step_kind(
    kinds: &mut HashMap<u64, (usize, Kind)>,
    source: usize,
    run: &AgentRun,
    step: &AgentStep,
) -> Kind {
    let settled = matches!(
        step.state,
        Some(ToolState::Completed | ToolState::Failed | ToolState::Cancelled)
    );
    let key = {
        let mut hasher = std::hash::DefaultHasher::new();
        (&run.ids, &step.id, &step.text).hash(&mut hasher);
        hasher.finish()
    };
    if settled && let Some((_, kind)) = kinds.get(&key) {
        return *kind;
    }
    let kind = Kind::of_action(&step.to_tool_call().summary().0);
    if settled {
        kinds.insert(key, (source, kind));
    }
    kind
}
fn agent_phases<'a>(
    run: &'a AgentRun,
    kinds: &mut HashMap<u64, (usize, Kind)>,
    source: usize,
) -> Vec<AgentPhase<'a>> {
    let mut phases: Vec<AgentPhase<'_>> = Vec::new();
    for step in &run.steps {
        if step.kind != "tool" && step.text.trim().is_empty() {
            continue;
        }
        let prose = step.kind != "tool" && step.kind != "reasoning";
        let narrating = phases
            .last()
            .is_some_and(|phase| matches!(phase.kind, Kind::Think | Kind::Note));
        if phases.is_empty() || (prose && !narrating) {
            phases.push(AgentPhase {
                id: &step.id,
                headline: None,
                steps: Vec::new(),
                kind: if prose { Kind::Note } else { Kind::Think },
                counts: [0; 6],
            });
        }
        let current = phases.last_mut().unwrap();
        if prose && current.headline.is_none() {
            current.headline = Some(step);
            current.kind = Kind::Note;
            continue;
        }
        current.steps.push(step);
        if step.kind == "tool" {
            current.counts[step_kind(kinds, source, run, step) as usize] += 1;
            current.kind = Kind::dominant(|kind| current.counts[kind as usize]).unwrap();
        }
    }
    phases
}
pub(crate) fn prose_summary(text: &str) -> String {
    markdown::summary(&markdown_model::parse_full(text))
}

fn agent_trail(
    view: &mut TranscriptView,
    parent: &Presented,
    run: &AgentRun,
    start: usize,
    active: bool,
    width: Pixels,
    cx: &mut Context<TranscriptView>,
) -> AnyElement {
    let phases = agent_phases(run, &mut view.agent_panels.kinds, start);
    let count = phases.len();
    let mut trail = div().w_full().min_w_0().flex().flex_col().gap_1();
    for (index, phase) in phases.into_iter().enumerate() {
        let live = active && index + 1 == count;
        let key = PanelKey::new("agent-phase", start, format!("{}:{}", parent.id, phase.id));
        let open = view.agent_panels.part_open(&key, live);
        if let Some(scroll) = view.agent_panels.scrolls.get_mut(&key) {
            scroll.enable(live && open && view.visible);
        }
        view.agent_panels.observe_steps(
            &key,
            &phase.steps,
            live && open && view.visible && !cx.reduce_motion(),
        );
        let calls: Vec<_> = phase
            .steps
            .iter()
            .filter(|step| step.kind == "tool")
            .map(|step| view.step_tool(parent, step, start))
            .collect();
        let failed_agents = calls
            .iter()
            .filter(|call| {
                matches!(call.state, ToolState::Failed | ToolState::Cancelled)
                    && call.panel_kind() == Some(PanelKind::Agent)
            })
            .count();
        let title = if failed_agents > 0 {
            if failed_agents == 1 {
                "Subagent failed".to_owned()
            } else {
                format!("{failed_agents} subagents failed")
            }
        } else {
            phase
                .headline
                .map(|step| view.agent_panels.summary(&key, &step.text))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| {
                    if calls.is_empty() {
                        if live { "Thinking" } else { "Thought" }.to_owned()
                    } else {
                        crate::activity::summary(&calls, live).0
                    }
                })
        };
        let glyph = phase.kind.step_glyph();
        if phase.headline.is_none() && phase.steps.len() == 1 {
            let inset = if phase.kind == Kind::Think { 0. } else { 20. };
            let row = agent_step(
                view,
                parent,
                phase.steps[0],
                start,
                true,
                (width - px(inset)).max(px(1.)),
                cx,
            );
            trail = trail.child(
                div()
                    .flex()
                    .items_start()
                    .gap_1p5()
                    .when(phase.kind != Kind::Think, |d| {
                        d.child(icon(glyph, 14.).mt(px(7.)).text_color(content(0.45)))
                    })
                    .child(div().flex_1().min_w_0().child(row)),
            );
            continue;
        }
        let has_headline_detail = phase
            .headline
            .is_some_and(|step| step.text.trim().lines().any(|line| line.trim().is_empty()));
        let inert = phase.steps.is_empty() && !has_headline_detail;
        let toggle_key = key.clone();
        let rotation = view.agent_panels.progress(&key, open).2;
        let mut group = div()
            .id(key.element_id())
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("header")
                    .role(if inert { Role::Label } else { Role::Button })
                    .aria_label(format!(
                        "{} the steps for {title}",
                        if open { "Hide" } else { "Show" }
                    ))
                    .when(!inert, |d| d.aria_expanded(open).cursor_pointer())
                    .group("agent-phase")
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .py_1()
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .text_color(content(0.5))
                    .child(
                        div()
                            .relative()
                            .size(px(14.))
                            .flex_shrink_0()
                            .when(phase.kind != Kind::Think, |d| {
                                d.child(
                                    icon(glyph, 14.).group_hover("agent-phase", |s| s.opacity(0.)),
                                )
                            })
                            .when(!inert, |d| {
                                d.child(
                                    icon("chevron-right", 14.)
                                        .absolute()
                                        .top_0()
                                        .left_0()
                                        .opacity(0.)
                                        .with_transformation(Transformation::rotate(percentage(
                                            rotation * 0.25,
                                        )))
                                        .group_hover("agent-phase", |s| s.opacity(1.)),
                                )
                            }),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(
                        if live && view.visible && !cx.reduce_motion() {
                            crate::ui::live::shimmer(title, view.started_at)
                        } else {
                            div().child(title).into_any_element()
                        },
                    ))
                    .hover(|s| s.text_color(content(0.8)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !inert {
                            this.toggle_agent_part(toggle_key.clone(), !open, cx);
                        }
                    })),
            );
        if !inert && view.agent_panels.visible(&key, open) {
            let show_headline = has_headline_detail && view.agent_panels.override_open(&key);
            let mut steps = div().w_full().min_w_0().flex().flex_col();
            if show_headline {
                let headline = phase.headline.unwrap();
                let body = markdown_text(
                    view,
                    &headline.text,
                    &format!("{}:{}:headline", parent.id, phase.id),
                    markdown::Tone::Normal,
                    start,
                );
                steps = steps.child(
                    div()
                        .relative()
                        .pl(px(20.))
                        .py_1()
                        .child(crate::activity::rail(phase.steps.is_empty()))
                        .child(body),
                );
            }
            for (index, step) in phase.steps.iter().enumerate() {
                let row = agent_step(
                    view,
                    parent,
                    step,
                    start,
                    true,
                    (width - px(20.)).max(px(1.)),
                    cx,
                );
                let arrival = view
                    .agent_panels
                    .arrivals
                    .get(&(key.clone(), step.id.clone()))
                    .map(|arrival| {
                        let now = Instant::now();
                        if now < arrival.motion.start {
                            (0., 0.)
                        } else {
                            arrival.motion.value(now)
                        }
                    });
                let step_body = div()
                    .relative()
                    .pl(px(20.))
                    .child(crate::activity::rail(index + 1 == phase.steps.len()))
                    .child(
                        div()
                            .opacity(arrival.map_or(1., |(_, opacity)| opacity))
                            .child(row),
                    );
                let step_body = if let Some((height, _)) = arrival {
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .child(Disclosure::new(step_body, width, height))
                        .into_any_element()
                } else {
                    step_body.into_any_element()
                };
                steps = steps.child(step_body);
            }
            let body = if live || !open {
                live_phase(
                    steps.into_any_element(),
                    view.agent_panels.scrolls.entry(key.clone()).or_default(),
                    view.phase_max_height,
                    live && open && view.visible,
                    cx,
                )
            } else {
                if let Some(scroll) = view.agent_panels.scrolls.get_mut(&key) {
                    scroll.enable(false);
                }
                steps.into_any_element()
            };
            group = group.child(disclosure(view, &key, open, width, body));
        }
        trail = trail.child(group);
    }
    trail.into_any_element()
}

fn agent_step(
    view: &mut TranscriptView,
    parent: &Presented,
    step: &AgentStep,
    start: usize,
    bare: bool,
    width: Pixels,
    cx: &mut Context<TranscriptView>,
) -> AnyElement {
    let identity = format!("{}:{}", parent.id, step.id);
    if step.kind == "tool" {
        let call = view.step_tool(parent, step, start);
        return view.tool(&call, start, Some(&identity), Some(width), false, cx);
    }
    let reasoning = step.kind == "reasoning";
    let key = PanelKey::new("agent-note", start, identity.as_str());
    let open = view.agent_panels.part_open(&key, false);
    let toggle_key = key.clone();
    let summary = view.agent_panels.summary(&key, &step.text);
    let mut row = div()
        .id(key.element_id())
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .child(
            div()
                .id("toggle")
                .role(Role::Button)
                .aria_expanded(open)
                .aria_label(format!(
                    "{} {}: {summary}",
                    if open { "Hide" } else { "Show" },
                    if reasoning { "thinking" } else { "note" }
                ))
                .flex()
                .items_center()
                .gap_1p5()
                .py_1()
                .text_size(px(14.))
                .line_height(px(20.))
                .text_color(content(if reasoning { 0.5 } else { 0.7 }))
                .cursor_pointer()
                .hover(|s| s.text_color(content(0.8)))
                .when(!bare, |d| d.child(icon("minus", 14.)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(if open && reasoning {
                            "Thinking".to_owned()
                        } else {
                            summary
                        }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_agent_part(toggle_key.clone(), !open, cx)
                })),
        );
    if open {
        row = row.child(div().min_w_0().pb_2().when(!bare, |d| d.pl(px(20.))).child(
            markdown_text(
                view,
                &step.text,
                &identity,
                if reasoning {
                    markdown::Tone::Reasoning
                } else {
                    markdown::Tone::Normal
                },
                start,
            ),
        ));
    }
    row.into_any_element()
}

fn markdown_text(
    view: &mut TranscriptView,
    text: &str,
    identity: &str,
    tone: markdown::Tone,
    start: usize,
) -> AnyElement {
    let hash = {
        let mut hasher = std::hash::DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    };
    let rows = match view.agent_panels.texts.get(identity) {
        Some(parsed) if parsed.hash == hash && parsed.base == view.file_link_base => {
            parsed.rows.clone()
        }
        _ => {
            let rows: Arc<[MarkdownRow]> =
                markdown::document_rows(text, view.file_link_base.as_deref(), false).into();
            view.agent_panels.texts.insert(
                identity.to_owned(),
                ParsedText {
                    hash,
                    base: view.file_link_base.clone(),
                    rows: rows.clone(),
                    source: start,
                },
            );
            rows
        }
    };
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .children(rows.iter().enumerate().map(|(index, row)| {
            let id: SharedString = format!("agent-md:{identity}:{index}").into();
            let gap = if index == 0 { 0. } else { row.gap };
            markdown::frame(
                row,
                markdown::Frame::Chat,
                gap,
                markdown::body(row, id, tone, None, None, None),
            )
            .min_w_0()
        }))
        .into_any_element()
}

struct AgentBrief(String);
impl gpui::Render for AgentBrief {
    fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(480.))
            .px_2()
            .py_1p5()
            .rounded(px(6.))
            .bg(rgb(0x292929))
            .border_1()
            .border_color(content(0.12))
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(content(0.85))
            .child(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use monocode_core::tool::ToolCall;
    use monocode_core::transcript::Row;

    fn agent_view(cx: &mut TestAppContext) -> gpui::WindowHandle<TranscriptView> {
        agent_view_with_note(cx, "Looking at the **build** scripts")
    }

    fn agent_view_with_note(
        cx: &mut TestAppContext,
        note: &str,
    ) -> gpui::WindowHandle<TranscriptView> {
        cx.update(|cx| cx.set_reduce_motion(true));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|_| TranscriptView::new())
            })
            .unwrap()
        });
        window
            .update(cx, |view, _, cx| {
                let row = |role: &str, text: String| Row {
                    role: role.into(),
                    text,
                    first: true,
                    sent_at: None,
                    action: None,
                };
                let step = |id: &str, kind: &str, text: &str| AgentStep {
                    id: id.into(),
                    kind: kind.into(),
                    text: text.into(),
                    state: (kind == "tool").then_some(ToolState::Completed),
                    ..AgentStep::default()
                };
                let mut call = ToolCall::new("agent", "Agent");
                call.state = ToolState::Completed;
                call.panel = Some(Panel::Agent(AgentRun {
                    name: Some("Scout".into()),
                    steps: vec![
                        step("note", "text", note),
                        step("read", "tool", "Read src/main.rs"),
                    ],
                    ..AgentRun::default()
                }));
                view.patch(
                    0,
                    vec![
                        row("user", "Inspect".into()),
                        row("tool", serde_json::to_string(&call).unwrap()),
                        row("assistant", "Done".into()),
                    ],
                    cx,
                );
                view.indexed.work_folds.insert(1, true);
                view.indexed.phases.insert(1, true);
                view.rebuild(0, cx);
                view.toggle_agent_part(PanelKey::new("agent", 1, "agent"), true, cx);
            })
            .unwrap();
        window
    }

    #[gpui::test]
    fn an_older_page_keeps_an_open_agent_panel_open_on_the_same_run(cx: &mut TestAppContext) {
        let window = agent_view(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let older = vec![
            Row {
                role: "user".into(),
                text: "Earlier".into(),
                first: true,
                sent_at: None,
                action: None,
            },
            Row {
                role: "assistant".into(),
                text: "Earlier answer".into(),
                first: true,
                sent_at: None,
                action: None,
            },
        ];
        let k = older.len();
        window
            .update(visual, |view, _, cx| {
                view.set_history_pager(
                    Some(k as i64),
                    Some(Arc::new(move |_, _| {
                        Ok(monocode_core::store::HistoryPage {
                            rows: older.clone(),
                            turns: HashMap::new(),
                            before: None,
                        })
                    })),
                );
                view.load_older_history(cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |view, _, _| {
                assert_eq!(view.base, k);
                assert!(
                    view.agent_panels
                        .part_open(&PanelKey::new("agent", 1 + k, "agent"), false),
                    "the run opened by the reader is still open one page down"
                );
                assert_eq!(view.agent_panels.parts.len(), 1);
                assert!(
                    view.agent_panels.groups.keys().all(|key| key.start > k),
                    "what the open run grouped follows it"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_opened_subagent_note_draws_its_code_fence(cx: &mut TestAppContext) {
        let window = agent_view_with_note(
            cx,
            "The entry point:\n\n```rust\nfn main() {}\n```\n\n- first\n- second",
        );
        window
            .update(cx, |view, _, cx| {
                view.toggle_agent_part(PanelKey::new("agent-phase", 1, "agent:note"), true, cx);
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(700.), px(600.)));
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("code-line-0").is_some(),
            "the fence is drawn instead of panicking on a row that does not exist"
        );
    }

    #[gpui::test]
    fn an_agent_panel_is_measured_at_the_width_its_row_gives_it(cx: &mut TestAppContext) {
        let window = agent_view(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(700.), px(600.)));
        visual.run_until_parked();
        let panel = visual
            .debug_bounds("subagent-1")
            .expect("agent row")
            .size
            .width;
        let measured = window
            .update(visual, |view, _, _| panel_width(view, 1))
            .unwrap();
        assert_eq!(measured, panel);
    }

    #[gpui::test]
    fn agent_step_caches_live_in_the_view_and_go_with_their_rows(cx: &mut TestAppContext) {
        let window = agent_view(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |view, _, cx| {
                assert_eq!(view.agent_panels.kinds.len(), 1);
                assert!(!view.agent_panels.summaries.is_empty());
                assert!(!view.agent_panels.parts.is_empty());
                view.replace_history(Vec::new(), cx);
                assert!(view.agent_panels.kinds.is_empty());
                assert!(view.agent_panels.summaries.is_empty());
                assert!(view.agent_panels.parts.is_empty());
                assert!(view.agent_panels.groups.is_empty());
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_suspended_history_lets_go_of_its_presented_calls(cx: &mut TestAppContext) {
        let window = agent_view(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |view, _, cx| {
                assert!(!view.tool_cache.is_empty());
                assert!(!view.agent_panels.step_tools.is_empty());
                view.visible(false, cx);
                assert!(view.suspend_history(cx));
                assert!(view.tool_cache.is_empty());
                assert!(view.agent_panels.step_tools.is_empty());
                assert!(view.agent_panels.texts.is_empty());
                assert!(
                    !view.agent_panels.parts.is_empty(),
                    "the reader's choices stay"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_closed_run_is_not_grouped_again_until_it_gains_a_step(cx: &mut TestAppContext) {
        let window = agent_view(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |view, _, cx| {
                view.toggle_agent_part(PanelKey::new("agent", 1, "agent"), false, cx);
            })
            .unwrap();
        visual.run_until_parked();
        let grouped = window
            .update(visual, |view, _, cx| {
                cx.notify();
                view.agent_panels.regrouped
            })
            .unwrap();
        assert!(grouped >= 1);
        for _ in 0..3 {
            window.update(visual, |_, _, cx| cx.notify()).unwrap();
            visual.run_until_parked();
        }
        window
            .update(visual, |view, _, _| {
                assert_eq!(view.agent_panels.regrouped, grouped);
                assert!(view.agent_panels.observed.values().all(|&steps| steps == 2));
            })
            .unwrap();

        window
            .update(visual, |view, _, cx| {
                let step = |id: &str, kind: &str, text: &str| AgentStep {
                    id: id.into(),
                    kind: kind.into(),
                    text: text.into(),
                    state: (kind == "tool").then_some(ToolState::Completed),
                    ..AgentStep::default()
                };
                let run = AgentRun {
                    name: Some("Scout".into()),
                    steps: vec![
                        step("note", "text", "Looking at the **build** scripts"),
                        step("read", "tool", "Read src/main.rs"),
                        step("more", "tool", "Read src/lib.rs"),
                    ],
                    ..AgentRun::default()
                };
                let mut call = ToolCall::new("agent", "Agent");
                call.state = ToolState::Completed;
                call.panel = Some(Panel::Agent(run));
                view.patch(
                    1,
                    vec![Row {
                        role: "tool".into(),
                        text: serde_json::to_string(&call).unwrap(),
                        first: true,
                        sent_at: None,
                        action: None,
                    }],
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |view, _, _| {
                assert_eq!(view.agent_panels.regrouped, grouped + 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_open_run_keeps_its_step_calls_and_parsed_text_between_frames(cx: &mut TestAppContext) {
        let window = agent_view(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let (tool, rows) = window
            .update(visual, |view, _, _| {
                assert_eq!(view.agent_panels.step_tools.len(), 1);
                let tool = view.agent_panels.step_tools.values().next().unwrap();
                (tool.tool.clone(), view.agent_panels.texts.len())
            })
            .unwrap();
        for _ in 0..3 {
            window.update(visual, |_, _, cx| cx.notify()).unwrap();
            visual.run_until_parked();
        }
        window
            .update(visual, |view, _, _| {
                let again = view.agent_panels.step_tools.values().next().unwrap();
                assert!(Arc::ptr_eq(&tool, &again.tool));
                assert_eq!(view.agent_panels.texts.len(), rows);
            })
            .unwrap();
    }
}
