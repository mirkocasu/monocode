//! The phone's transcript: turns the desktop has already grouped and folded as
//! `TranscriptView` does, so the phone and the desktop follow one set of
//! rules. Pure: rows and turn provenance in, the phone's `Turn` JSON out.
//!
//! Known gaps, because native rows do not carry them: approvals are not
//! persisted, so only the live ones (`Source::pending`) get a "Waiting for
//! approval on desktop" notice; there are no Mono habits, operator prompts or
//! background-task labels; and assignment wrappers stay in user text, as the
//! desktop shows them.
use crate::activity::Kind;
pub(crate) use crate::notifications::approvals::PendingInput as Pending;
use crate::transcript::{self as desk, Presented, attachments, dates, phases, projection};
use monocode_core::{
    agent::TurnInfo,
    tool::{
        ToolCall, ToolState,
        tasks::{Panel, PanelKind, TaskStatus},
    },
    transcript::{Interjection, Role as RowRole, Row, message_end, turn_after},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, VecDeque},
    hash::{Hash, Hasher},
    sync::Arc,
};

const MAX_STEPS: usize = 40;
const MAX_MESSAGES: usize = 200;

pub(crate) struct Source<'a> {
    pub rows: &'a [Row],
    /// Provenance by turn: the first row after the turn's prompt block.
    pub turns: &'a HashMap<usize, TurnInfo>,
    pub cwd: &'a str,
    /// Provider id, e.g. "claude".
    pub harness: &'a str,
    /// The current model's display name.
    pub model_name: Option<String>,
    pub busy: bool,
    /// "Waiting for approval" or "Waiting for answers", for the live header.
    pub waiting: Option<&'a str>,
    /// The Mono's display name, for a Mono conversation (inline work).
    pub mono: Option<&'a str>,
    /// Approvals the live chat waits on. Rows never record them, so they
    /// come from the conversation and end the latest turn.
    pub pending: &'a [Pending],
    /// The sessions a Mono started, as the phone's cards show them, by
    /// session: where each runs and how it stands. Only these get cards.
    pub launches: &'a HashMap<i64, Value>,
}

/// One prompt block and the response under it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Run {
    /// The prompt block's first row.
    prompt: usize,
    /// The first row after the prompt block: the `turns` key.
    key: usize,
    end: usize,
}

/// A turn as the phone shows it: one run, or a Mono's run and the completion
/// runs that continue it.
struct Turn {
    runs: Vec<Run>,
}
impl Turn {
    fn id(&self) -> String {
        format!("t{}", self.runs[0].prompt)
    }
}

fn joined(rows: &[Row]) -> String {
    rows.iter().map(|r| r.text.as_str()).collect()
}
fn readable(rows: &[Row]) -> bool {
    rows.iter().any(|r| !r.text.trim().is_empty())
}
/// Each message's first row and end, in order.
fn messages_in(rows: &[Row], from: usize, to: usize) -> impl Iterator<Item = (usize, usize)> {
    let mut at = from;
    std::iter::from_fn(move || {
        (at < to).then(|| {
            let end = message_end(rows, at).min(to);
            let message = (at, end);
            at = end;
            message
        })
    })
}

fn runs(rows: &[Row]) -> Vec<Run> {
    let next_prompt = |from: usize| {
        (from..rows.len())
            .find(|&i| rows[i].is_prompt())
            .unwrap_or(rows.len())
    };
    let mut out = Vec::new();
    let mut at = 0;
    if rows.first().is_some_and(|r| !r.is_prompt()) {
        at = next_prompt(0);
        out.push(Run {
            prompt: 0,
            key: 0,
            end: at,
        });
    }
    while at < rows.len() {
        let key = turn_after(rows, at);
        let end = next_prompt(key);
        out.push(Run {
            prompt: at,
            key,
            end,
        });
        at = end;
    }
    out
}

fn turns(source: &Source) -> Vec<Turn> {
    let mut out: Vec<Turn> = Vec::new();
    let mut group = 0;
    for run in runs(source.rows) {
        let start = source
            .mono
            .map(|_| projection::group_start(source.rows, source.turns, run.key));
        match out.last_mut() {
            Some(turn) if start == Some(group) => turn.runs.push(run),
            _ => {
                group = start.unwrap_or(run.key);
                out.push(Turn { runs: vec![run] });
            }
        }
    }
    out
}

/// Precomputed turn ranges for a transcript snapshot so callers read IDs and
/// build turn JSON in one scan.
pub(crate) struct TurnList {
    turns: Vec<Turn>,
    ids: Vec<String>,
}

/// Settled built turns keyed by turn ID, reused across streaming pushes while
/// only the active turn changes.
#[derive(Default)]
pub(crate) struct TurnCache {
    entries: HashMap<String, CachedTurn>,
    #[cfg(test)]
    pub(crate) builds: usize,
}

struct CachedTurn {
    fingerprint: u64,
    turn: Arc<Value>,
}

/// Computes turn boundaries once for [`TurnList::ids`], [`TurnList::build`] and
/// [`TurnList::build_cached`].
pub(crate) fn prepare(source: &Source) -> TurnList {
    let turns = turns(source);
    let ids = turns.iter().map(Turn::id).collect();
    TurnList { turns, ids }
}

impl TurnList {
    pub(crate) fn ids(&self) -> &[String] {
        &self.ids
    }

    pub(crate) fn build(&self, source: &Source, range: std::ops::Range<usize>) -> Vec<Value> {
        let end = range.end.min(self.turns.len());
        let start = range.start.min(end);
        (start..end)
            .map(|index| build_turn(source, &self.turns, index))
            .collect()
    }

    pub(crate) fn build_cached(
        &self,
        source: &Source,
        range: std::ops::Range<usize>,
        cache: &mut TurnCache,
    ) -> Vec<Arc<Value>> {
        let end = range.end.min(self.turns.len());
        let start = range.start.min(end);
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        for index in start..end {
            let id = &self.ids[index];
            let settleable = !is_live_turn(source, &self.turns, index)
                && !(index + 1 == self.turns.len() && !source.pending.is_empty());
            if settleable {
                let fp = turn_fingerprint(source, &self.turns[index]);
                if let Some(entry) = cache.entries.get(id)
                    && entry.fingerprint == fp
                {
                    out.push(Arc::clone(&entry.turn));
                    continue;
                }
                #[cfg(test)]
                {
                    cache.builds += 1;
                }
                let built = Arc::new(build_turn(source, &self.turns, index));
                cache.entries.insert(
                    id.clone(),
                    CachedTurn {
                        fingerprint: fp,
                        turn: Arc::clone(&built),
                    },
                );
                out.push(built);
            } else {
                #[cfg(test)]
                {
                    cache.builds += 1;
                }
                cache.entries.remove(id);
                out.push(Arc::new(build_turn(source, &self.turns, index)));
            }
        }
        if cache.entries.len() > self.ids.len().saturating_add(16) {
            let active: std::collections::HashSet<&str> =
                self.ids.iter().map(String::as_str).collect();
            cache.entries.retain(|id, _| active.contains(id.as_str()));
        }
        out
    }
}

fn is_live_turn(source: &Source, turns: &[Turn], index: usize) -> bool {
    // A run that has finished stays settled while the desktop is busy
    // taking the next message in, before that message has a row; else
    // its reply would fold back into the live status for a moment.
    let finished = turns[index]
        .runs
        .last()
        .and_then(|&run| info(source, run))
        .is_some_and(|info| info.completed_at.is_some());
    source.busy && index + 1 == turns.len() && !finished
}

fn build_turn(source: &Source, turns: &[Turn], index: usize) -> Value {
    let live = is_live_turn(source, turns, index);
    let mut turn = if let Some(name) = source.mono {
        mono_turn(source, &turns[index], live, name)
    } else {
        agent_turn(source, &turns[index], live)
    };
    if index + 1 == turns.len()
        && let Some(items) = turn["items"].as_array_mut()
    {
        items.extend(source.pending.iter().map(|pending| {
            json!({
                "type": "notice",
                "id": format!("input:{}", pending.request_id),
                "text": format!("Waiting for approval on desktop: {}", pending.label),
            })
        }));
    }
    turn
}

fn hash_value(value: &Value, state: &mut impl Hasher) {
    std::mem::discriminant(value).hash(state);
    match value {
        Value::Null => {}
        Value::Bool(v) => v.hash(state),
        Value::Number(v) => v.to_string().hash(state),
        Value::String(v) => v.hash(state),
        Value::Array(items) => {
            items.len().hash(state);
            for item in items {
                hash_value(item, state);
            }
        }
        Value::Object(map) => {
            map.len().hash(state);
            for (k, v) in map {
                k.hash(state);
                hash_value(v, state);
            }
        }
    }
}

fn turn_fingerprint(source: &Source, turn: &Turn) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source.cwd.hash(&mut hasher);
    source.harness.hash(&mut hasher);
    source.mono.hash(&mut hasher);
    let rows = source.rows;
    let first = turn.runs[0];
    let stamp = (first.prompt..first.key)
        .find(|&i| rows[i].first && rows[i].role == RowRole::User)
        .unwrap_or(first.prompt);
    let stamp_at = rows
        .get(stamp)
        .filter(|_| dates::mono_opens_stretch(rows, stamp))
        .and_then(|row| row.sent_at);
    stamp_at.hash(&mut hasher);
    let mut has_choices = false;
    let mut has_launches = false;
    turn.runs.len().hash(&mut hasher);
    for &run in &turn.runs {
        run.prompt.hash(&mut hasher);
        run.key.hash(&mut hasher);
        run.end.hash(&mut hasher);
        if let Some(info) = source.turns.get(&run.key) {
            true.hash(&mut hasher);
            info.started_at.hash(&mut hasher);
            info.completed_at.hash(&mut hasher);
            info.duration_ms.hash(&mut hasher);
            info.provider.hash(&mut hasher);
            info.model.hash(&mut hasher);
            if let Some(m) = info.metrics {
                true.hash(&mut hasher);
                m.input_tokens.hash(&mut hasher);
                m.output_tokens.hash(&mut hasher);
                m.cache_read_tokens.hash(&mut hasher);
                m.cache_write_tokens.hash(&mut hasher);
                m.cache_hit_percent.map(f64::to_bits).hash(&mut hasher);
                m.api_duration_ms.hash(&mut hasher);
            } else {
                false.hash(&mut hasher);
            }
        } else {
            false.hash(&mut hasher);
        }
        for row in &rows[run.prompt..run.end] {
            row.role.as_str().hash(&mut hasher);
            row.first.hash(&mut hasher);
            row.sent_at.hash(&mut hasher);
            row.text.hash(&mut hasher);
            has_choices |= matches!(row.role, RowRole::MonoCard | RowRole::MonoNote);
            has_launches |= matches!(row.role, RowRole::MonoLaunch | RowRole::Tool);
        }
    }
    if has_choices
        && let Some(last_end) = turn.runs.last().map(|r| r.end)
        && let Some(reply_at) = (last_end..rows.len())
            .find(|&i| (i == 0 || rows[i].first) && rows[i].role == RowRole::User)
    {
        let reply_end = message_end(rows, reply_at);
        for row in &rows[reply_at..reply_end] {
            row.text.hash(&mut hasher);
        }
    }
    if has_launches && source.mono.is_some() {
        let mut keys: Vec<i64> = source.launches.keys().copied().collect();
        keys.sort_unstable();
        keys.len().hash(&mut hasher);
        for id in keys {
            id.hash(&mut hasher);
            hash_value(&source.launches[&id], &mut hasher);
        }
    }
    hasher.finish()
}

/// Every turn's stable ID in order. An ID is its first row's index, which
/// appends never move.
#[cfg(test)]
fn turn_ids(source: &Source) -> Vec<String> {
    prepare(source).ids
}

/// turns[range] as the phone's `Turn` objects.
#[cfg(test)]
fn build(source: &Source, range: std::ops::Range<usize>) -> Vec<Value> {
    prepare(source).build(source, range)
}

/// The last user or assistant message's text without materialising earlier rows.
pub(crate) fn last_message_text(rows: &[Row]) -> String {
    let Some(at) = (0..rows.len()).rev().find(|&at| {
        (at == 0 || rows[at].first) && matches!(rows[at].role, RowRole::User | RowRole::Assistant)
    }) else {
        return String::new();
    };
    let end = message_end(rows, at);
    joined(&rows[at..end])
}

/// The last 200 user and assistant messages.
pub(crate) fn messages(rows: &[Row]) -> Vec<Value> {
    let mut out: Vec<Value> = messages_in(rows, 0, rows.len())
        .filter(|&(at, _)| matches!(rows[at].role, RowRole::User | RowRole::Assistant))
        .map(|(at, end)| json!({"id": format!("r{at}"), "role": rows[at].role, "text": joined(&rows[at..end])}))
        .collect();
    out.drain(..out.len().saturating_sub(MAX_MESSAGES));
    out
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}
fn put(map: &mut Map<String, Value>, key: &str, value: Option<impl Into<Value>>) {
    if let Some(value) = value {
        map.insert(key.into(), value.into());
    }
}

/// The user bubbles of a prompt block; `mono-system` prompts are the app's.
fn user_items(rows: &[Row], run: Run, out: &mut Vec<Value>, by_row: &mut HashMap<usize, usize>) {
    for (at, end) in messages_in(rows, run.prompt, run.key) {
        if rows[at].role == RowRole::Shell {
            if let Some(shell) = monocode_core::shell_run::ShellRun::parse(&rows[at].text) {
                by_row.insert(at, out.len());
                let mut item = object(json!({
                    "type": "user",
                    "id": format!("r{at}"),
                    "text": format!("$ {}", shell.command),
                    "shell": true
                }));
                put(&mut item, "at", rows[at].sent_at);
                out.push(Value::Object(item));
            }
            continue;
        }
        if rows[at].role != RowRole::User {
            continue;
        }
        let raw = joined(&rows[at..end]);
        let (shown, files) = attachments::message(rows, end, &raw);
        let text = shown.unwrap_or(raw).trim_end().to_owned();
        if text.trim().is_empty() && files.is_empty() {
            continue;
        }
        let mut item = object(json!({"type": "user", "id": format!("r{at}"), "text": text}));
        put(&mut item, "at", rows[at].sent_at);
        if !text.trim().is_empty() && desk::is_emoji_only(&text) {
            item.insert("emojiOnly".into(), true.into());
        }
        if !files.is_empty() {
            item.insert("attachments".into(), files.len().into());
        }
        by_row.insert(at, out.len());
        out.push(Value::Object(item));
    }
}

/// Messages stacked one after another share the last one's time.
fn compact(items: &mut [Value]) {
    for at in 1..items.len() {
        if items[at]["type"] == "user" && items[at - 1]["type"] == "user" {
            items[at - 1]["compact"] = true.into();
        }
    }
}

/// A card the Mono put in its chat, as the phone shows it: suggested replies,
/// checked once one is sent, or a document. Other cards stay on the desktop.
fn mono_card(rows: &[Row], at: usize, end: usize) -> Option<Value> {
    let value: Value = serde_json::from_str(&joined(&rows[at..end])).ok()?;
    match value["type"].as_str()? {
        "choices" => {
            let options: Vec<&str> = value["options"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            if options.is_empty() {
                return None;
            }
            let mut item =
                object(json!({"type": "choices", "id": format!("r{at}"), "options": options}));
            // The reply sent after it answers it, as on the desktop.
            let reply = (end..rows.len())
                .find(|&i| (i == 0 || rows[i].first) && rows[i].role == RowRole::User)
                .map(|i| joined(&rows[i..message_end(rows, i)]));
            put(&mut item, "chosen", reply);
            Some(Value::Object(item))
        }
        "document" => document_item(&value, &format!("r{at}")),
        _ => None,
    }
}
/// A document the Mono wrote, opened in the phone's reader.
fn document_item(value: &Value, id: &str) -> Option<Value> {
    Some(json!({
        "type": "document",
        "id": id,
        "documentId": value["documentId"].as_str()?,
        "title": value["title"].as_str().unwrap_or("Document"),
        "kind": value["kind"].as_str().unwrap_or("document"),
    }))
}
/// The documents a run wrote, under its reply once it settles, each once at
/// its latest title, as the desktop's chat lists them.
fn run_documents(rows: &[Row], run: Run) -> Vec<Value> {
    projection::run_documents(rows, run.prompt..run.end)
        .iter()
        .filter_map(|value| {
            let id = format!("doc:{}", value["documentId"].as_str()?);
            document_item(value, &id)
        })
        .collect()
}

fn notice(rows: &[Row], at: usize, end: usize) -> Option<Value> {
    let text = joined(&rows[at..end]);
    let id = format!("r{at}");
    match rows[at].role {
        // Older native versions saved a user's stop as an error; the desktop hides it.
        RowRole::Error if text.trim() == "Stopped" => None,
        RowRole::Error if !text.trim().is_empty() => {
            Some(json!({"type": "notice", "id": id, "text": text, "error": true}))
        }
        RowRole::Interjection => serde_json::from_str::<Interjection>(&text)
            .ok()
            .filter(|note| !note.text.trim().is_empty())
            .map(|note| json!({"type": "notice", "id": id, "text": note.text})),
        RowRole::Visual => {
            let document = serde_json::from_str::<monocode_core::visual::VisualDocument>(&text)
                .ok()
                .filter(|document| document.validate().is_ok());
            // Drawn inline on the phone from its first render; its source and
            // its handlers stay here.
            if let Some(document) = &document
                && let Some(tree) = visual_tree(&document.source)
            {
                return Some(
                    json!({"type": "visual", "id": id, "title": document.title, "tree": tree}),
                );
            }
            let title = document
                .map(|document| document.title)
                .unwrap_or_else(|| "Interactive visual".into());
            Some(
                json!({"type": "notice", "id": id, "text": format!("{title} · Open on desktop to interact")}),
            )
        }
        RowRole::System if !text.trim().is_empty() => {
            Some(json!({"type": "notice", "id": id, "text": text}))
        }
        _ => None,
    }
}

/// How many visuals' first renders the phone's transcript keeps.
const VISUAL_TREES: usize = 64;

/// Recently used renders by source hash; the least recently used goes first.
struct TreeCache {
    order: VecDeque<u64>,
    trees: HashMap<u64, Option<Value>>,
}
impl TreeCache {
    fn get(&mut self, key: u64) -> Option<Option<Value>> {
        let tree = self.trees.get(&key)?.clone();
        self.order.retain(|k| *k != key);
        self.order.push_back(key);
        Some(tree)
    }
    fn insert(&mut self, key: u64, tree: Option<Value>) {
        self.order.retain(|k| *k != key);
        self.order.push_back(key);
        self.trees.insert(key, tree);
        while self.order.len() > VISUAL_TREES {
            if let Some(oldest) = self.order.pop_front() {
                self.trees.remove(&oldest);
            }
        }
    }
}

/// A visual's first render, kept by its source: the phone's transcript is
/// rebuilt on every push while a turn streams, and a render runs script.
fn visual_tree(source: &str) -> Option<Value> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::{LazyLock, Mutex};
    static RENDERED: LazyLock<Mutex<TreeCache>> = LazyLock::new(|| {
        Mutex::new(TreeCache {
            order: VecDeque::new(),
            trees: HashMap::new(),
        })
    });
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    let key = hasher.finish();
    if let Some(tree) = RENDERED.lock().ok()?.get(key) {
        return tree;
    }
    let tree = monocode_core::visual::VisualRuntime::new(source)
        .and_then(|mut runtime| runtime.render())
        .ok()
        .and_then(|tree| serde_json::to_value(tree).ok());
    RENDERED.lock().ok()?.insert(key, tree.clone());
    tree
}

fn tool_label(call: &ToolCall, cwd: &str) -> String {
    let shown = call.presentation_in(Some(cwd));
    let label = [shown.action.to_string(), shown.target]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if label.is_empty() {
        "Working".into()
    } else {
        label
    }
}

/// A call's kind, by the action `activity::summary` sorts calls by.
fn work_kind(call: &ToolCall) -> Kind {
    Kind::of_action(&call.summary().0)
}

/// The kind with the most calls; ties go to the kind that changed the most.
fn dominant_kind(calls: &[Arc<Presented>]) -> Kind {
    Kind::dominant(|kind| {
        calls
            .iter()
            .filter(|call| Kind::of_action(&call.summary().0) == kind)
            .count()
    })
    .unwrap_or(Kind::Think)
}

/// One phase as the desktop groups it (`phases::collect`), titled as its
/// header is (`activity::summary`). A lone step is its own row, not a group.
fn phase(
    source: &Source,
    activity: &phases::Phases,
    group: &phases::Group,
    active: bool,
    budget: &mut usize,
) -> Value {
    let rows = source.rows;
    let mut steps = Vec::new();
    let mut call_ix = 0;
    for (at, end) in messages_in(rows, group.start, group.last + 1) {
        if activity.at(at).is_none_or(|g| g.start != group.start) {
            continue;
        }
        let step = if rows[at].role == RowRole::Tool {
            let Some(call) = group.calls.get(call_ix) else {
                continue;
            };
            call_ix += 1;
            let mut step =
                object(json!({"id": format!("r{at}"), "label": tool_label(call, source.cwd)}));
            if matches!(call.state, ToolState::Failed | ToolState::Cancelled) {
                step.insert("failed".into(), true.into());
            }
            step
        } else {
            let text = joined(&rows[at..end]);
            let summary = desk::tasks::prose_summary(&text);
            object(json!({
                "id": format!("r{at}"),
                "label": if summary.is_empty() { "Thinking".into() } else { summary },
            }))
        };
        steps.push(Value::Object(step));
    }
    let id = format!("p{}", group.start);
    let kind = dominant_kind(&group.calls);
    if steps.len() == 1 {
        let title = steps[0]["label"].clone();
        *budget = budget.saturating_sub(1);
        return json!({"id": id, "kind": kind.name(), "title": title, "steps": []});
    }
    let latest_thought = active
        .then_some(group.latest_thought)
        .flatten()
        .map(|(from, to)| joined(&rows[from..to]));
    let title = crate::activity::phase_header(&group.calls, active, latest_thought.as_deref()).0;
    let keep = steps.len().min(*budget);
    *budget -= keep;
    steps.drain(..steps.len() - keep);
    json!({"id": id, "kind": kind.name(), "title": title, "steps": steps})
}

/// A standalone call: a delegated run pinned outside the work.
fn lone_phase(source: &Source, at: usize, call: &ToolCall) -> Value {
    json!({
        "id": format!("p{at}"),
        "kind": work_kind(call).name(),
        "title": tool_label(call, source.cwd),
        "steps": [],
    })
}

fn task_list(at: usize, call: &Presented) -> Option<Value> {
    let Some(Panel::Tasks(list)) = call.panel() else {
        return None;
    };
    (!list.items.is_empty()).then(|| {
        let text = list
            .items
            .iter()
            .map(|task| match task.status {
                TaskStatus::Completed => format!("- ~~{}~~", task.text),
                _ => format!("- {}", task.text),
            })
            .collect::<Vec<_>>()
            .join("\n");
        json!({"type": "text", "id": format!("r{at}"), "text": text})
    })
}

fn info<'a>(source: &'a Source, run: Run) -> Option<&'a TurnInfo> {
    source.turns.get(&run.key)
}
fn duration(source: &Source, run: Run) -> Option<u64> {
    info(source, run)
        .filter(|info| info.has_duration())
        .map(|info| info.duration_ms)
}
/// When the run started: its provenance, else the latest prompt it was sent with.
fn started_at(source: &Source, run: Run) -> Option<u64> {
    info(source, run)
        .and_then(|info| info.started_at)
        .or_else(|| {
            source.rows[run.prompt..run.key]
                .iter()
                .rev()
                .find_map(|row| row.sent_at.filter(|_| row.first))
        })
}
fn harness(source: &Source, run: Run) -> String {
    info(source, run)
        .map(|info| info.provider.trim())
        .filter(|provider| !provider.is_empty())
        .unwrap_or(source.harness)
        .to_owned()
}

/// A turn as `TranscriptView::rebuild` lays it out for an agent session: the
/// prompt, the work line, then the response with its work folded behind the
/// line once an answer follows it.
fn agent_turn(source: &Source, turn: &Turn, live: bool) -> Value {
    let rows = source.rows;
    let run = turn.runs[0];
    let mut items = Vec::new();
    user_items(rows, run, &mut items, &mut HashMap::new());
    let header_at = items.len();

    let tail = run.end == rows.len();
    let activity = phases::collect(&rows[..run.end], run.key, live && tail, |at| {
        desk::presented::read(rows, at)
    });
    let latest_assistant = (run.key..run.end)
        .rev()
        .find(|&i| rows[i].role == RowRole::Assistant && rows[i].first);
    let settled = !live || !tail;
    let answer = projection::fold_answer(rows, run.key, run.end, settled, |i| {
        !live || readable(&rows[i..message_end(rows, i)])
    });
    let fold = answer.filter(|&answer| {
        rows[run.key..answer]
            .iter()
            .any(|r| r.role == RowRole::Tool)
    });
    let active = |group: &phases::Group| {
        live && (group.end == rows.len()
            || (latest_assistant == Some(group.end)
                && !readable(&rows[group.end..message_end(rows, group.end)])))
    };

    let mut entries = Vec::new();
    let mut fold_budget = MAX_STEPS;
    let mut work: Option<(usize, Vec<Value>, bool, usize)> = None;
    let mut responded = false;
    let close = |work: &mut Option<(usize, Vec<Value>, bool, usize)>, items: &mut Vec<Value>| {
        if let Some((at, phases, live, _)) = work.take() {
            items.push(
                json!({"type": "work", "id": format!("w{at}"), "live": live, "phases": phases}),
            );
        }
    };
    for (at, end) in messages_in(rows, run.key, run.end) {
        let role = &rows[at].role;
        if matches!(
            role,
            RowRole::MonoCard
                | RowRole::MonoDocument
                | RowRole::MonoNote
                | RowRole::MonoLaunch
                | RowRole::Attachments
        ) || activity.hidden.contains(&at)
        {
            continue;
        }
        responded = true;
        if *role == RowRole::Visual {
            close(&mut work, &mut items);
            if let Some(notice) = notice(rows, at, end) {
                items.push(notice);
            }
            continue;
        }
        let group = activity.at(at);
        if fold.is_some_and(|answer| at < answer) && !activity.pinned.contains(&at) {
            if let Some(group) = group.filter(|g| g.start == at) {
                let mut entry = object(phase(source, &activity, group, false, &mut fold_budget));
                entry.insert("type".into(), "phase".into());
                entries.push(Value::Object(entry));
            } else if *role == RowRole::Assistant && readable(&rows[at..end]) {
                entries.push(json!({"type": "prose", "id": format!("r{at}"), "text": joined(&rows[at..end])}));
            }
            continue;
        }
        if let Some(group) = group {
            if group.start == at {
                let active = active(group);
                let (_, phases, live, budget) =
                    work.get_or_insert_with(|| (at, Vec::new(), false, MAX_STEPS));
                phases.push(phase(source, &activity, group, active, budget));
                *live |= active;
            }
            continue;
        }
        if *role == RowRole::Tool {
            let Some(call) = desk::presented::read(rows, at) else {
                continue;
            };
            if let Some(list) = task_list(at, &call) {
                close(&mut work, &mut items);
                items.push(list);
            } else if call.panel_kind() != Some(PanelKind::Tasks) {
                let (_, phases, _, _) =
                    work.get_or_insert_with(|| (at, Vec::new(), false, MAX_STEPS));
                phases.push(lone_phase(source, at, &call));
            }
            continue;
        }
        close(&mut work, &mut items);
        if *role == RowRole::Assistant {
            if readable(&rows[at..end]) {
                let mut item = object(
                    json!({"type": "text", "id": format!("r{at}"), "text": joined(&rows[at..end])}),
                );
                if live && end == rows.len() {
                    item.insert("streaming".into(), true.into());
                }
                items.push(Value::Object(item));
            }
        } else if let Some(notice) = notice(rows, at, end) {
            items.push(notice);
        }
    }
    close(&mut work, &mut items);

    let info = info(source, run);
    let started = started_at(source, run);
    let duration = duration(source, run).filter(|_| !live);
    if live || responded {
        let model = info
            .map(|info| info.model.trim().to_owned())
            .filter(|model| !model.is_empty())
            .or_else(|| source.model_name.clone().filter(|_| live));
        let mut header = object(json!({
            "type": "header",
            "id": format!("{}:header", turn.id()),
            "live": live,
            "harness": harness(source, run),
            "entries": entries,
        }));
        put(&mut header, "startedAt", started);
        put(&mut header, "durationMs", duration);
        put(&mut header, "model", model);
        if live {
            put(&mut header, "waiting", source.waiting);
        }
        items.insert(header_at, Value::Object(header));
    }
    compact(&mut items);

    let mut out = object(json!({"id": turn.id(), "items": items}));
    if !live && responded {
        out.insert("footer".into(), true.into());
        out.insert("handoffFrom".into(), harness(source, run).into());
        put(
            &mut out,
            "completedAt",
            info.and_then(|info| info.completed_at)
                .or_else(|| started.map(|at| at + duration.unwrap_or(0))),
        );
        out.insert(
            "copyText".into(),
            monocode_core::response::prose(&rows[run.prompt..run.end]).into(),
        );
        put(&mut out, "durationMs", duration);
        if let Some(metrics) = info.and_then(|info| info.metrics).filter(|m| m.reported()) {
            let mut value = object(json!({
                "inputTokens": metrics.input_tokens,
                "outputTokens": metrics.output_tokens,
                "cacheReadTokens": metrics.cache_read_tokens,
                "cacheWriteTokens": metrics.cache_write_tokens,
            }));
            put(&mut value, "cacheHitPercent", metrics.cache_hit_percent);
            put(&mut value, "apiDurationMs", metrics.api_duration_ms);
            out.insert("metrics".into(), Value::Object(value));
        }
    }
    Value::Object(out)
}

/// A Mono's turn, as its chat shows it: the user's messages, the Mono's
/// signature line, and the prose it settled on; its process stays in the
/// signature's live status.
fn mono_turn(source: &Source, turn: &Turn, live: bool, name: &str) -> Value {
    let rows = source.rows;
    let mut items = Vec::new();
    let mut by_row = HashMap::new();
    let mut reacted = false;
    let mut standalone = true;
    let mut has_prose = false;
    let mut copy = Vec::new();
    for (nth, &run) in turn.runs.iter().enumerate() {
        let before = items.len();
        user_items(rows, run, &mut items, &mut by_row);
        standalone &= items.len() == before;
        let run_live = live && run.end == rows.len();
        let internal = projection::internal_run(rows, run.key);
        // A steer that continues this run's turn leaves its prose in the
        // activity trail, as `mono_prose_hidden` does on the desktop.
        let steered = nth + 1 < turn.runs.len() && rows[run.end].role == RowRole::User;
        let last_work = (run.key..run.end).rfind(|&i| {
            rows[i].first
                && (matches!(rows[i].role, RowRole::Tool | RowRole::Reasoning)
                    || (internal && rows[i].role == RowRole::Assistant))
        });
        let mut saw_non_reasoning = false;
        for (at, end) in messages_in(rows, run.key, run.end) {
            let role = &rows[at].role;
            let opening = !internal && !saw_non_reasoning;
            saw_non_reasoning |= *role != RowRole::Reasoning;
            if *role == RowRole::Assistant {
                let text = joined(&rows[at..end]);
                if let Some(emoji) = projection::reaction(&text) {
                    // The emoji sits on the message it answers.
                    let prompt = projection::reaction_target(rows, at);
                    if let Some(&item) = prompt.and_then(|p| by_row.get(&p)) {
                        items[item]["reaction"] = emoji.into();
                        reacted = true;
                    }
                    continue;
                }
                if !readable(&rows[at..end]) {
                    continue;
                }
                has_prose = true;
                // As `mono_prose_hidden` does on the desktop: a
                // direct reply keeps its opening sentence once it's whole;
                // other prose said while working stays in the activity
                // trail, as does all of it while the run is live, except a
                // reply the Mono yielded with.
                let hidden = if projection::is_yielded_reply(rows, at, run.end) {
                    false
                } else if opening {
                    run_live && end == rows.len()
                } else {
                    run_live || steered || last_work.is_some_and(|last| last > at)
                };
                if hidden {
                    continue;
                }
                let mut item =
                    object(json!({"type": "text", "id": format!("r{at}"), "text": text}));
                if live && end == rows.len() {
                    item.insert("streaming".into(), true.into());
                }
                copy.push(text.replace("\r\n", "\n").trim().to_owned());
                items.push(Value::Object(item));
            } else if matches!(role, RowRole::MonoCard | RowRole::MonoNote) {
                items.extend(mono_card(rows, at, end));
            } else if let Some(notice) = notice(rows, at, end) {
                items.push(notice);
            }
        }
        if !run_live {
            items.extend(run_documents(rows, run));
        }
        // The sessions the run started, under its
        // reply once it settles, as the desktop's chat shows them.
        if !run_live {
            let sessions: Vec<Value> = desk::run_launches(rows, run.prompt, run.end, |id| {
                source.launches.contains_key(&id)
            })
            .into_iter()
            .filter_map(|id| source.launches.get(&id).cloned())
            .collect();
            if !sessions.is_empty() {
                items.push(json!({
                    "type": "sessions",
                    "id": format!("l{}", run.prompt),
                    "sessions": sessions,
                }));
            }
        }
    }
    let standalone = standalone && has_prose;
    let first = turn.runs[0];
    let last = *turn.runs.last().unwrap();
    let durations: Vec<u64> = turn
        .runs
        .iter()
        .filter_map(|&run| duration(source, run))
        .collect();
    let duration = (!durations.is_empty()).then(|| durations.iter().sum::<u64>());
    let started = started_at(source, first);
    let first_work = items.iter().position(|item| item["type"] != "user");
    let reacted_only = !live && first_work.is_none() && reacted;
    if !reacted_only && (standalone || live || duration.is_some() || first_work.is_some()) {
        let label = if live && !standalone {
            source
                .waiting
                .map(|waiting| format!("{waiting}…"))
                .unwrap_or_else(|| desk::mono_work_label(rows, first.key))
        } else {
            name.to_owned()
        };
        let mut header = object(json!({
            "type": "header",
            "id": format!("{}:header", turn.id()),
            "live": live,
            "label": label,
            "model": name,
            "harness": harness(source, first),
            "entries": [],
        }));
        put(&mut header, "startedAt", started);
        put(&mut header, "durationMs", duration);
        // While it works, its status trails the turn, under anything it has
        // already posted, as a messaging app's typing line.
        let at = if live {
            items.len()
        } else {
            first_work.unwrap_or(items.len())
        };
        items.insert(at, Value::Object(header));
    }
    compact(&mut items);

    // A user opens its stretch above its bubble; a run without one, above the
    // Mono's header.
    let stamp = (first.prompt..first.key)
        .find(|&i| rows[i].first && rows[i].role == RowRole::User)
        .unwrap_or(first.prompt);
    let stamp_at = rows
        .get(stamp)
        .filter(|_| dates::mono_opens_stretch(rows, stamp))
        .and_then(|row| row.sent_at);
    let mut out = object(json!({"id": turn.id(), "items": items}));
    put(&mut out, "stampAt", stamp_at);
    if !live && !reacted_only && (duration.is_some() || standalone || first_work.is_some()) {
        let completed = info(source, last)
            .and_then(|info| info.completed_at)
            .or_else(|| {
                if turn.runs.len() > 1 {
                    started_at(source, last).map(|at| at + duration_or_zero(source, last))
                } else {
                    started.map(|at| at + duration.unwrap_or(0))
                }
            });
        out.insert("footer".into(), true.into());
        put(&mut out, "completedAt", completed);
        out.insert(
            "copyText".into(),
            copy.into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
                .into(),
        );
        put(&mut out, "durationMs", duration);
    }
    Value::Object(out)
}
fn duration_or_zero(source: &Source, run: Run) -> u64 {
    duration(source, run).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::approvals::InputKind;

    #[test]
    fn waiting_approvals_end_the_latest_turn() {
        let rows = [row("user", "fix it"), row("assistant", "on it")];
        let turns = HashMap::new();
        let pending = [
            Pending {
                request_id: "a1".into(),
                kind: InputKind::Approval,
                label: "Run npm test".into(),
            },
            Pending {
                request_id: "a2".into(),
                kind: InputKind::Approval,
                label: "Delete build".into(),
            },
        ];
        let mut source = source(&rows, &turns, true);
        source.pending = &pending;
        let built = all(&source);
        let items = built.last().unwrap()["items"].as_array().unwrap();
        let notices: Vec<_> = items.iter().filter(|i| i["type"] == "notice").collect();
        assert_eq!(notices[0]["id"], "input:a1");
        assert_eq!(
            notices[0]["text"],
            "Waiting for approval on desktop: Run npm test"
        );
        assert_eq!(
            notices[1]["text"],
            "Waiting for approval on desktop: Delete build"
        );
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
    fn sent(role: &str, text: &str, at: u64) -> Row {
        Row {
            sent_at: Some(at),
            ..row(role, text)
        }
    }
    fn tool(name: &str, input: Value, state: ToolState) -> Row {
        let mut call = ToolCall::new("call", name);
        call.input = input.to_string();
        call.state = state;
        row("tool", &serde_json::to_string(&call).unwrap())
    }
    fn source<'a>(rows: &'a [Row], turns: &'a HashMap<usize, TurnInfo>, busy: bool) -> Source<'a> {
        Source {
            rows,
            turns,
            cwd: "/repo",
            harness: "claude",
            model_name: Some("Opus".into()),
            busy,
            waiting: None,
            mono: None,
            pending: &[],
            launches: Box::leak(Box::default()),
        }
    }
    fn all(source: &Source) -> Vec<Value> {
        build(source, 0..usize::MAX)
    }
    #[gpui::test]
    fn the_phone_and_the_desktop_group_the_same_turns(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        let steer = |at| TurnInfo {
            joined_turn: Some(at),
            ..Default::default()
        };
        let fixtures = [
            (
                "a steer sent before the Mono spoke joins the prompt",
                vec![
                    row("user", "what"),
                    row("assistant", ""),
                    row("user", "is"),
                    row("assistant", "Both answered"),
                ],
                HashMap::from([(3, steer(1))]),
                1,
            ),
            (
                "a steer sent after the Mono spoke reads as a new turn",
                vec![
                    row("user", "Check the changes"),
                    row("assistant", "I'll start a review."),
                    row("user", "thanks"),
                    row("assistant", "It is running."),
                ],
                HashMap::from([(3, steer(1))]),
                2,
            ),
            (
                "a completion run continues the turn it completes",
                vec![
                    row("user", "Start the review"),
                    row("assistant", "Started."),
                    row("mono-system", "The review finished"),
                    row("assistant", "It found nothing."),
                ],
                HashMap::new(),
                1,
            ),
            (
                "separate questions stay separate",
                vec![
                    row("user", "One"),
                    row("assistant", "First"),
                    row("user", "Two"),
                    row("assistant", "Second"),
                ],
                HashMap::new(),
                2,
            ),
        ];
        for (name, rows, turns, expected) in fixtures {
            let source = Source {
                mono: Some("Cat"),
                ..source(&rows, &turns, false)
            };
            let phone = turn_ids(&source);
            let desktop = cx.new(|_| {
                let mut view = desk::TranscriptView::new();
                view.mono_mode("cat", 0xe86b5f, "Cat", desk::cards::stub());
                view
            });
            let desktop: Vec<String> = desktop.update(cx, |view, cx| {
                view.set_turns_for_test(turns.clone());
                view.patch(0, rows.clone(), cx);
                let mut ids: Vec<String> = Vec::new();
                for run in runs(&rows) {
                    let group = view.mono_group_start(run.key);
                    let id = format!("t{}", desk::prompt_start(&rows, group));
                    if ids.last() != Some(&id) {
                        ids.push(id);
                    }
                }
                ids
            });
            assert_eq!(phone, desktop, "{name}");
            assert_eq!(phone.len(), expected, "{name}");
        }
    }
    #[test]
    fn native_visuals_keep_a_readable_phone_fallback_outside_folded_work() {
        let document = monocode_core::visual::VisualDocument {
            id: "phone-example".into(),
            title: "Capacity explorer".into(),
            source: "return () => visual.text('Example');".into(),
        };
        let rows = vec![
            row("user", "Show capacity"),
            tool("Read", json!({"path":"data.json"}), ToolState::Completed),
            row("visual", &serde_json::to_string(&document).unwrap()),
            row("assistant", "Ready"),
        ];
        let info = HashMap::new();
        let turns = all(&source(&rows, &info, false));
        // Drawn inline from its rendered tree; the source stays on the desktop.
        let visual = turns[0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "visual")
            .unwrap();
        assert_eq!(visual["title"], "Capacity explorer");
        assert_eq!(visual["tree"]["kind"], "text");
        assert!(!turns[0].to_string().contains("visual.text"));
    }
    fn types(turn: &Value) -> Vec<&str> {
        turn["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_finished_reply_stays_while_the_next_message_is_on_its_way() {
        let rows = [sent("user", "Hi", 1_000), row("assistant", "Hello!")];
        let mut infos = HashMap::new();
        infos.insert(
            1,
            TurnInfo {
                started_at: Some(1_000),
                completed_at: Some(2_000),
                ..TurnInfo::default()
            },
        );
        let mut mono = source(&rows, &infos, true);
        mono.mono = Some("Ada");
        let turn = &all(&mono)[0];
        assert_eq!(types(turn), ["user", "header", "text"]);
        assert_eq!(turn["items"][1]["live"], false);
    }

    #[test]
    fn prompt_and_answer_settle_with_a_footer() {
        let rows = [sent("user", "Hi 👋", 1_000), row("assistant", "Hello!")];
        let mut infos = HashMap::new();
        infos.insert(
            1,
            TurnInfo {
                provider: "codex".into(),
                model: "GPT".into(),
                duration_ms: 2_000,
                duration_known: true,
                started_at: Some(1_000),
                ..TurnInfo::default()
            },
        );
        let turns = all(&source(&rows, &infos, false));
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn["id"], "t0");
        assert_eq!(types(turn), ["user", "header", "text"]);
        let items = &turn["items"];
        assert_eq!(items[0]["text"], "Hi 👋");
        assert_eq!(items[0]["at"], 1_000);
        assert!(items[0].get("emojiOnly").is_none());
        assert_eq!(items[1]["harness"], "codex");
        assert_eq!(items[1]["model"], "GPT");
        assert_eq!(items[1]["durationMs"], 2_000);
        assert_eq!(items[1]["entries"], json!([]));
        assert!(items[1].get("label").is_none());
        assert_eq!(items[2]["text"], "Hello!");
        assert!(items[2].get("streaming").is_none());
        assert_eq!(turn["footer"], true);
        assert_eq!(turn["completedAt"], 3_000);
        assert_eq!(turn["copyText"], "Hello!");
        assert_eq!(turn["handoffFrom"], "codex");
        assert_eq!(turn["durationMs"], 2_000);
        assert!(turn.get("metrics").is_none());
        assert_eq!(
            messages(&rows),
            [
                json!({"id":"r0","role":"user","text":"Hi 👋"}),
                json!({"id":"r1","role":"assistant","text":"Hello!"})
            ]
        );
    }

    #[test]
    fn answered_work_folds_into_the_header() {
        let rows = [
            row("user", "Fix it"),
            row("assistant", "Let me look."),
            tool(
                "Read",
                json!({"file_path": "/repo/src/a.rs"}),
                ToolState::Completed,
            ),
            tool("Bash", json!({"command": "cargo test"}), ToolState::Failed),
            row("assistant", "Fixed."),
        ];
        let infos = HashMap::new();
        let turn = &all(&source(&rows, &infos, false))[0];
        assert_eq!(types(turn), ["user", "header", "text"]);
        let header = &turn["items"][1];
        let entries = header["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            json!({"type":"prose","id":"r1","text":"Let me look."})
        );
        assert_eq!(entries[1]["type"], "phase");
        assert_eq!(entries[1]["id"], "p2");
        // Ties go to the kind that changed the most: a run outranks a read.
        assert_eq!(entries[1]["kind"], "run");
        let steps = entries[1]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert!(steps[0]["label"].as_str().unwrap().starts_with("Read"));
        assert_eq!(steps[1]["failed"], true);
        assert_eq!(turn["items"][2]["text"], "Fixed.");
        assert_eq!(turn["copyText"], "Let me look.\n\nFixed.");
        // Legacy turns without timing still settle, without an invented duration.
        assert!(header.get("durationMs").is_none());
        assert_eq!(turn["footer"], true);
    }

    #[test]
    fn live_turn_streams_its_work_and_answer() {
        let mut rows = vec![
            row("user", "Go"),
            tool(
                "Read",
                json!({"file_path": "/repo/a.rs"}),
                ToolState::Completed,
            ),
            tool(
                "Read",
                json!({"file_path": "/repo/b.rs"}),
                ToolState::Running,
            ),
        ];
        let infos = HashMap::new();
        let mut live = source(&rows, &infos, true);
        live.waiting = Some("Waiting for approval");
        let turn = &all(&live)[0];
        assert_eq!(types(turn), ["user", "header", "work"]);
        let header = &turn["items"][1];
        assert_eq!(header["live"], true);
        assert_eq!(header["model"], "Opus");
        assert_eq!(header["waiting"], "Waiting for approval");
        let work = &turn["items"][2];
        assert_eq!(work["live"], true);
        assert_eq!(work["phases"][0]["title"], "Reading 2 files");
        assert!(turn.get("footer").is_none());

        rows.push(row("assistant", "Both read"));
        let turn = &all(&source(&rows, &infos, true))[0];
        assert_eq!(types(turn), ["user", "header", "text"]);
        assert_eq!(turn["items"][2]["streaming"], true);
        assert_eq!(turn["items"][1]["entries"].as_array().unwrap().len(), 1);

        // A lone call with no group is its own row.
        let rows = [
            row("user", "Go"),
            tool("Bash", json!({"command": "ls"}), ToolState::Running),
        ];
        let turn = &all(&source(&rows, &infos, true))[0];
        let phase = &turn["items"][2]["phases"][0];
        assert_eq!(phase["steps"], json!([]));
        assert_eq!(phase["kind"], "run");
        assert!(phase["title"].as_str().unwrap().contains("ls"));
    }

    #[test]
    fn live_phase_header_tracks_newest_thought_and_reverts_when_settled() {
        let mut rows = vec![
            row("user", "Investigate"),
            tool(
                "Read",
                json!({"file_path": "/repo/a.rs"}),
                ToolState::Completed,
            ),
            row("reasoning", "Reading the runbook to locate detection."),
        ];
        let infos = HashMap::new();
        let live = &all(&source(&rows, &infos, true))[0];
        assert_eq!(
            live["items"][2]["phases"][0]["title"],
            "Reading the runbook to locate detection."
        );

        rows.push(row("reasoning", "The tracker resets boxes at 40 m."));
        let updated = &all(&source(&rows, &infos, true))[0];
        assert_eq!(
            updated["items"][2]["phases"][0]["title"],
            "The tracker resets boxes at 40 m."
        );

        let settled = &all(&source(&rows, &infos, false))[0];
        assert_eq!(settled["items"][2]["phases"][0]["title"], "Read a.rs");
    }

    #[test]
    fn errors_and_interjections_are_notices() {
        let note = Interjection {
            text: "Heads up".into(),
            custom_type: "advisor".into(),
            severity: None,
        };
        let rows = [
            row("user", "Go"),
            row("interjection", &serde_json::to_string(&note).unwrap()),
            row("error", "Provider disconnected"),
            row("error", "Stopped"),
        ];
        let infos = HashMap::new();
        let turn = &all(&source(&rows, &infos, false))[0];
        assert_eq!(types(turn), ["user", "header", "notice", "notice"]);
        assert_eq!(
            turn["items"][2],
            json!({"type":"notice","id":"r1","text":"Heads up"})
        );
        assert_eq!(
            turn["items"][3],
            json!({"type":"notice","id":"r2","text":"Provider disconnected","error":true})
        );
    }

    #[test]
    fn turn_ids_survive_appends_and_ranges_slice() {
        let mut rows = vec![
            row("user", "One"),
            row("assistant", "A"),
            row("user", "Two"),
        ];
        let infos = HashMap::new();
        let before = turn_ids(&source(&rows, &infos, false));
        assert_eq!(before, ["t0", "t2"]);
        rows.push(row("assistant", "B"));
        rows.push(row("user", "Three"));
        let after = turn_ids(&source(&rows, &infos, false));
        assert_eq!(after[..2], before[..]);
        assert_eq!(after.len(), 3);
        let built = build(&source(&rows, &infos, false), 1..3);
        assert_eq!(built.len(), 2);
        assert_eq!(built[0]["id"], "t2");
    }

    #[test]
    fn stacked_prompts_compact_and_attachments_count() {
        let files = json!([{"name": "a.png", "kind": "image"}, {"name": "b.png", "kind": "image"}]);
        let rows = [
            row("user", "First"),
            row("user", "👍"),
            row(RowRole::Attachments.as_str(), &files.to_string()),
            row("assistant", "Ok"),
        ];
        let infos = HashMap::new();
        let all_turns = all(&source(&rows, &infos, false));
        let items = &all_turns[0]["items"];
        assert_eq!(items[0]["compact"], true);
        assert_eq!(items[1]["emojiOnly"], true);
        assert_eq!(items[1]["attachments"], 2);
    }

    #[test]
    fn mono_notifications_keep_only_the_final_message() {
        let rows = [
            row("user", "Review the heartbeat"),
            row("assistant", "Waiting for the review."),
            row("mono-system", "The review session finished"),
            row("assistant", "I'll verify the findings."),
            row("assistant", "Verification is complete."),
            row("assistant", "The review found three bugs."),
            Row {
                first: false,
                ..row("assistant", " The report is in Documents.")
            },
        ];
        let infos = HashMap::new();
        let mut mono = source(&rows, &infos, true);
        mono.mono = Some("Ada");
        let text_items = |turn: &Value| {
            turn["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "text")
                .map(|item| item["text"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(text_items(&all(&mono)[0]), ["Waiting for the review."]);
        mono.busy = false;
        let turns = all(&mono);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            text_items(&turns[0]),
            [
                "Waiting for the review.",
                "The review found three bugs. The report is in Documents.",
            ]
        );
        assert_eq!(
            turns[0]["copyText"],
            "Waiting for the review.\n\nThe review found three bugs. The report is in Documents."
        );
    }

    #[test]
    fn mono_turns_sign_their_header_and_keep_their_opening_sentence() {
        let rows = [
            sent("user", "Plan my day", 1_000),
            row("assistant", "Checking your calendar"),
            tool(
                "Read",
                json!({"file_path": "/repo/cal"}),
                ToolState::Completed,
            ),
            row("assistant", "You are free after 3."),
            sent("user", "Thanks", 2_000),
            row("assistant", "<reaction>🙌</reaction>"),
        ];
        let infos = HashMap::new();
        let mut mono = source(&rows, &infos, false);
        mono.mono = Some("Ada");
        let turns = all(&mono);
        assert_eq!(turns.len(), 2);
        assert_eq!(types(&turns[0]), ["user", "header", "text", "text"]);
        assert_eq!(turns[0]["items"][1]["label"], "Ada");
        assert_eq!(turns[0]["items"][2]["text"], "Checking your calendar");
        assert_eq!(turns[0]["items"][3]["text"], "You are free after 3.");
        assert_eq!(turns[0]["stampAt"], 1_000);
        assert_eq!(
            turns[0]["copyText"],
            "Checking your calendar\n\nYou are free after 3."
        );
        // A reply that is only a reaction leaves the message on its own.
        assert_eq!(types(&turns[1]), ["user"]);
        assert_eq!(turns[1]["items"][0]["reaction"], "🙌");
        assert!(turns[1].get("footer").is_none());

        let mut live = source(&rows[..3], &infos, true);
        live.mono = Some("Ada");
        let turn = &all(&live)[0];
        assert_eq!(types(turn), ["user", "text", "header"]);
        assert_eq!(turn["items"][2]["label"], "Reading file…");
    }

    #[test]
    fn a_monos_opening_sentence_stays_above_the_work_that_follows_it() {
        let rows = [
            sent("user", "Any PRs?", 1_000),
            row("assistant", "I'll check the latest PRs."),
            tool(
                "Bash",
                json!({"command": "gh pr list"}),
                ToolState::Completed,
            ),
            row("assistant", "Started a background check."),
        ];
        let infos = HashMap::new();
        let mut mono = source(&rows, &infos, false);
        mono.mono = Some("Ada");
        let turn = &all(&mono)[0];
        assert_eq!(types(turn), ["user", "header", "text", "text"]);
        assert_eq!(turn["items"][2]["text"], "I'll check the latest PRs.");

        // While it works: the opening shows, its status trails under it.
        let mut live = source(&rows[..3], &infos, true);
        live.mono = Some("Ada");
        let turn = &all(&live)[0];
        assert_eq!(types(turn), ["user", "text", "header"]);
    }

    #[test]
    fn a_monos_launched_sessions_land_on_cards_under_its_reply() {
        let rows = [
            sent("user", "Fix the composer", 1_000),
            tool(
                "Bash",
                json!({"command": "monocode app sessions.start --json {}"}),
                ToolState::Completed,
            ),
            row("assistant", "Started a session on it."),
        ];
        let mut call: ToolCall = serde_json::from_str(&rows[1].text).unwrap();
        call.output = r#"{"ok":true,"result":{"sessionId":7,"accepted":true}}"#.into();
        let rows = [
            rows[0].clone(),
            row("tool", &serde_json::to_string(&call).unwrap()),
            rows[2].clone(),
        ];
        let infos = HashMap::new();
        let card = json!({"id": "s-7", "projectId": "%2Frepo", "project": "repo",
            "title": "Fix the composer", "harness": "codex", "state": "working"});
        let launches = HashMap::from([(7, card.clone())]);
        let mut mono = source(&rows, &infos, false);
        mono.mono = Some("Ada");
        mono.launches = &launches;
        let turn = &all(&mono)[0];
        assert_eq!(types(turn), ["user", "header", "text", "sessions"]);
        assert_eq!(turn["items"][3]["sessions"], json!([card]));

        // Not while the run is still going, and never for an unknown session.
        let mut live = source(&rows, &infos, true);
        live.mono = Some("Ada");
        live.launches = &launches;
        assert!(!types(&all(&live)[0]).contains(&"sessions"));
        mono.launches = Box::leak(Box::default());
        assert!(!types(&all(&mono)[0]).contains(&"sessions"));
    }

    #[test]
    fn a_monos_choices_and_documents_come_as_cards() {
        let rows = [
            sent("user", "What next?", 1_000),
            row("assistant", "Pick one."),
            row(
                "mono-card",
                r#"{"id":"c","type":"choices","options":["Review it","Wait"]}"#,
            ),
            row(
                "mono-document",
                r#"{"id":"d1","type":"document","documentId":"doc","title":"Draft","kind":"document"}"#,
            ),
            row(
                "mono-document",
                r#"{"id":"d2","type":"document","documentId":"doc","title":"Report","kind":"document"}"#,
            ),
            sent("user", "Review it", 2_000),
        ];
        let infos = HashMap::new();
        let mut mono = source(&rows, &infos, false);
        mono.mono = Some("Ada");
        let turns = all(&mono);
        assert_eq!(
            types(&turns[0]),
            ["user", "header", "text", "choices", "document"]
        );
        let items = &turns[0]["items"];
        assert_eq!(items[3]["options"], json!(["Review it", "Wait"]));
        assert_eq!(items[3]["chosen"], "Review it");
        // A document written twice is listed once, at its latest title.
        assert_eq!(items[4]["documentId"], "doc");
        assert_eq!(items[4]["title"], "Report");

        // Unanswered until a reply follows.
        let mut open = source(&rows[..5], &infos, false);
        open.mono = Some("Ada");
        assert!(all(&open)[0]["items"][3].get("chosen").is_none());
    }

    #[test]
    fn the_visual_cache_drops_its_least_recently_used_render() {
        let mut cache = TreeCache {
            order: VecDeque::new(),
            trees: HashMap::new(),
        };
        for key in 0..VISUAL_TREES as u64 {
            cache.insert(key, Some(json!(key)));
        }
        assert_eq!(cache.get(0), Some(Some(json!(0))), "0 is now the newest");
        cache.insert(1_000, None);
        assert_eq!(cache.trees.len(), VISUAL_TREES);
        assert!(cache.get(0).is_some(), "a render in use survives");
        assert!(cache.get(1).is_none(), "the oldest went");
        assert_eq!(
            cache.get(1_000),
            Some(None),
            "a failed render is cached too"
        );
        assert!(cache.get(2).is_some(), "the rest stay");
    }

    #[test]
    fn turn_cache_skips_rebuilding_settled_turns_across_streaming_pushes() {
        let mut rows = vec![
            sent("user", "One", 1_000),
            row("assistant", "First answer"),
            sent("user", "Two", 2_000),
            row("assistant", "Streaming"),
        ];
        let infos = HashMap::new();
        let mut cache = TurnCache::default();
        let first = prepare(&source(&rows, &infos, true));
        let built1 = first.build_cached(&source(&rows, &infos, true), 0..2, &mut cache);
        assert_eq!(cache.builds, 2);

        rows[3].text.push_str(" more");
        let second = prepare(&source(&rows, &infos, true));
        let built2 = second.build_cached(&source(&rows, &infos, true), 0..2, &mut cache);
        assert_eq!(
            cache.builds, 3,
            "only the live turn should be rebuilt on a stream push"
        );
        assert!(Arc::ptr_eq(&built1[0], &built2[0]));
        assert_ne!(built1[1], built2[1]);
    }

    #[test]
    fn last_message_text_matches_trailing_user_or_assistant_message() {
        let rows = vec![
            row("user", "First"),
            row("assistant", "Reply"),
            Row {
                role: RowRole::Assistant,
                text: " chunk".into(),
                first: false,
                sent_at: None,
                action: None,
            },
            tool("Read", json!({"path":"a.rs"}), ToolState::Completed),
        ];
        assert_eq!(last_message_text(&rows), "Reply chunk");
        assert_eq!(
            last_message_text(&rows),
            messages(&rows)
                .pop()
                .map_or_else(String::new, |m| m["text"].as_str().unwrap().to_string())
        );
        assert_eq!(last_message_text(&[]), "");
    }
    #[test]
    fn a_steer_keeps_the_prose_before_it_in_the_trail_as_the_desktop_does() {
        let rows = vec![
            row("user", "Check the build"),
            tool("Read", json!({"path":"a.rs"}), ToolState::Completed),
            row("assistant", "Looking at the files."),
            row("user", "Also run the tests"),
            row("assistant", "All green."),
        ];
        let turns = HashMap::from([(
            4,
            TurnInfo {
                joined_turn: Some(1),
                ..Default::default()
            },
        )]);
        let source = Source {
            mono: Some("Cat"),
            ..source(&rows, &turns, false)
        };
        let built = all(&source);
        assert_eq!(built.len(), 1, "the steer joins the turn it steers");
        let texts: Vec<&str> = built[0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "text")
            .filter_map(|item| item["text"].as_str())
            .collect();
        assert_eq!(texts, ["All green."]);
    }

    #[test]
    fn mono_keeps_the_replies_it_yielded_with_before_waiting_in_the_background() {
        let wait = |id: &str| {
            let mut call = ToolCall::new(id, "Bash");
            call.input = json!({"command": "sleep 300"}).to_string();
            call.state = ToolState::Completed;
            row("tool", &serde_json::to_string(&call).unwrap())
        };
        let check = || {
            tool(
                "Bash",
                json!({"command": "git status"}),
                ToolState::Completed,
            )
        };
        let rows = [
            sent("user", "Run the tests", 1_000),
            check(),
            row("assistant", "Started; I'll report back."),
            wait("background:wait-1"),
            check(),
            row("assistant", "4 of 5 passed."),
            wait("background:wait-2"),
            check(),
        ];
        let infos = HashMap::new();
        let mut live = source(&rows, &infos, true);
        live.mono = Some("Ada");
        let turn = &all(&live)[0];
        assert_eq!(types(turn), ["user", "text", "text", "header"]);
        assert_eq!(turn["items"][1]["text"], "Started; I'll report back.");
        assert_eq!(turn["items"][2]["text"], "4 of 5 passed.");

        let mut settled = source(&rows, &infos, false);
        settled.mono = Some("Ada");
        let turn = &all(&settled)[0];
        assert_eq!(types(turn), ["user", "header", "text", "text"]);
        assert_eq!(turn["items"][2]["text"], "Started; I'll report back.");
        assert_eq!(turn["items"][3]["text"], "4 of 5 passed.");
    }

    #[test]
    fn settled_turn_projects_api_duration_ms_in_metrics() {
        let rows = [row("user", "Go"), row("assistant", "Done")];
        let mut infos = HashMap::new();
        infos.insert(
            1,
            TurnInfo {
                provider: "claude".into(),
                model: "Opus".into(),
                duration_ms: 30_000,
                duration_known: true,
                metrics: Some(monocode_core::agent::TurnMetrics {
                    input_tokens: 1_000,
                    output_tokens: 400,
                    api_duration_ms: Some(4_000),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let turn = &all(&source(&rows, &infos, false))[0];
        assert_eq!(turn["metrics"]["outputTokens"], 400);
        assert_eq!(turn["metrics"]["apiDurationMs"], 4_000);
    }
}
