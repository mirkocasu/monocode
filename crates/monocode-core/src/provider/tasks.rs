//! Keep delegated traffic under its real parent, rather than merging it into
//! the assistant's answer or allowing a child completion to finish the turn.
use super::*;
use crate::tool::tasks::{AgentRun, AgentStep, Panel, TaskList};

/// Whether `value` serializes to at most `limit` bytes, without building the
/// text and giving up as soon as it is longer.
fn serializes_within(value: &Value, limit: usize) -> bool {
    struct Budget(usize);
    impl Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or(std::io::ErrorKind::OutOfMemory)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Budget(limit), value).is_ok()
}

#[derive(Default)]
pub(super) struct Activities {
    main_thread: Option<String>,
    owners: HashMap<String, String>,
    pending: Vec<Value>,
    reported_states: HashMap<String, ToolState>,
    pub(super) background_calls: std::collections::HashSet<String>,
    pub(super) claude_background: HashMap<String, String>,
    pub(super) claude_pending: std::collections::HashSet<String>,
    /// `task_id -> tool_use_id` for Claude tasks that can be released by a tool result.
    pub(super) claude_task_tools: HashMap<String, String>,
    /// Every running Claude task in start order.
    pub(super) claude_tasks: Vec<BackgroundTask>,
    /// What the UI was last told is running in the background.
    pub(super) published: Vec<BackgroundTask>,
    /// Whether the UI was last told the provider has yielded.
    pub(super) published_yielded: bool,
}
/// Publishes a changed yield flag, ahead of the turn's `Done` when it ends too.
pub(super) fn publish_yielded(published: &mut bool, yielded: bool, events: &mut Vec<Event>) {
    if *published == yielded {
        return;
    }
    *published = yielded;
    let event = Event::Yielded(yielded);
    match events.iter().position(|event| matches!(event, Event::Done)) {
        Some(at) => events.insert(at, event),
        None => events.push(event),
    }
}
fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}
impl Protocol {
    pub(super) fn activity(&mut self, value: &Value, events: &mut Vec<Event>) -> bool {
        match self.request.kind {
            Kind::Codex => self.codex_activity(value, events),
            Kind::Claude => self.claude_activity(value, events),
            _ => false,
        }
    }
    fn agent_step(
        &mut self,
        parent: &str,
        step: AgentStep,
        model: Option<&str>,
        events: &mut Vec<Event>,
    ) {
        let Some(tool) = self.tools.get_mut(parent) else {
            return;
        };
        let Some(run) = tool.agent_mut() else { return };
        if let Some(model) = model {
            run.model = Some(model.into());
        }
        run.upsert(step);
        events.push(Event::Tool(tool.clone()));
    }
    fn codex_activity(&mut self, value: &Value, events: &mut Vec<Event>) -> bool {
        if value["id"] == 2 {
            if let Some(id) = text(&value["result"]["thread"]["id"]) {
                self.activities.main_thread = Some(id.into());
            }
        }
        let p = &value["params"];
        let method = value["method"].as_str().unwrap_or("");
        // Approval/question requests still go through the shared approval UI.
        if value.get("id").is_some()
            && (method.ends_with("/requestApproval") || method == "item/tool/requestUserInput")
        {
            return false;
        }
        let thread = text(&p["threadId"])
            .or_else(|| text(&p["thread_id"]))
            .or_else(|| text(&p["thread"]["id"]));
        if let Some(parent) = thread
            .and_then(|id| self.activities.owners.get(id))
            .cloned()
        {
            self.codex_child(&parent, method, p, events);
            return true;
        }
        if let (Some(thread), Some(main)) = (thread, self.activities.main_thread.as_deref()) {
            if thread != main {
                // A child can speak before its spawn snapshot identifies it.
                if matches!(
                    method,
                    "item/started"
                        | "item/completed"
                        | "turn/completed"
                        | "turn/aborted"
                        | "thread/started"
                ) && self.activities.pending.len() < 64
                    && serializes_within(value, 16 * 1024)
                {
                    self.activities.pending.push(value.clone());
                }
                return true;
            }
        }
        if method == "turn/completed" {
            for item in p["turn"]["items"].as_array().into_iter().flatten() {
                if matches!(
                    item["type"].as_str(),
                    Some("collabAgentToolCall" | "subAgentActivity")
                ) {
                    self.codex_activity(&json!({"method":"item/completed","params":{"threadId":thread,"item":item}}), events);
                }
            }
        }
        if method == "turn/plan/updated" {
            let Some(list) = TaskList::from_value(p) else {
                return true;
            };
            let Some(turn) = text(&p["turnId"]).or(self.codex.active_turn.as_deref()) else {
                return true;
            };
            let id = format!("plan:{turn}");
            let tool = self
                .tools
                .entry(id.clone())
                .or_insert_with(|| ToolCall::new(&id, "update_plan"));
            tool.input = p.to_string();
            tool.panel = Some(Panel::Tasks(list));
            tool.state = ToolState::Completed; // A received snapshot, not a claim its tasks finished.
            events.push(Event::Tool(tool.clone()));
            return true;
        }
        if !matches!(method, "item/started" | "item/completed") {
            return false;
        }
        let item = &p["item"];
        if !matches!(
            item["type"].as_str(),
            Some("collabAgentToolCall" | "subAgentActivity")
        ) {
            return false;
        }
        let Some(id) = text(&item["id"]) else {
            return true;
        };
        let action = item["tool"].as_str().unwrap_or("");
        let mut ids: Vec<String> = ["agentThreadId", "agent_thread_id"]
            .iter()
            .filter_map(|key| text(&item[*key]).map(str::to_owned))
            .collect();
        for receiver in item
            .get("receiverThreadIds")
            .or_else(|| item.get("receiver_thread_ids"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(receiver) = text(receiver) {
                ids.push(receiver.into());
            }
        }
        let states = item
            .get("agentsStates")
            .or_else(|| item.get("agents_states"))
            .and_then(Value::as_object);
        if let Some(states) = states {
            ids.extend(states.keys().cloned());
        }
        ids.sort();
        ids.dedup();
        let spawn =
            matches!(action, "spawnAgent" | "resumeAgent") || item["type"] == "subAgentActivity";
        if spawn {
            let existing = ids
                .iter()
                .find_map(|id| self.activities.owners.get(id))
                .cloned();
            let owner = existing.as_deref().unwrap_or(id);
            let tool = self
                .tools
                .entry(owner.into())
                .or_insert_with(|| ToolCall::new(owner, "collabAgentToolCall"));
            if tool.panel.is_none() {
                tool.panel = Some(Panel::Agent(AgentRun::default()));
            }
            tool.input = item.to_string();
            if let Some(run) = tool.agent_mut() {
                for id in &ids {
                    if !run.ids.contains(id) {
                        run.ids.push(id.clone());
                    }
                    self.activities
                        .owners
                        .entry(id.clone())
                        .or_insert_with(|| owner.into());
                }
                // A second item may describe an already-named child. Keep the
                // original task title, but let it fill a missing path label.
                if owner == id || (run.name.is_none() && run.brief.is_empty()) {
                    if let Some(name) = AgentRun::from_input(item).name {
                        run.name = Some(name);
                    }
                }
                if let Some(model) = text(&item["model"]) {
                    run.model = Some(model.into());
                }
                if let Some(brief) = text(&item["prompt"]).or_else(|| text(&item["description"])) {
                    run.brief = brief.into();
                }
            }
            // The spawn RPC returning does not mean the agent has completed.
            if item["status"] == "failed" || item["kind"] == "interrupted" {
                tool.state = ToolState::Failed;
                if let Some(message) =
                    text(&item["error"]["message"]).or_else(|| text(&item["message"]))
                {
                    tool.output = message.into();
                }
            }
            events.push(Event::Tool(tool.clone()));
        }
        if let Some(states) = states {
            for (thread, reported) in states {
                if let Some(status) = reported["status"].as_str().and_then(ToolState::from_status) {
                    self.settle_child(thread, status, text(&reported["message"]), events);
                }
            }
        }
        let pending = std::mem::take(&mut self.activities.pending);
        for frame in pending {
            let thread =
                text(&frame["params"]["threadId"]).or_else(|| text(&frame["params"]["thread_id"]));
            if let Some(owner) = thread
                .and_then(|id| self.activities.owners.get(id))
                .cloned()
            {
                self.codex_child(
                    &owner,
                    frame["method"].as_str().unwrap_or(""),
                    &frame["params"],
                    events,
                );
            } else {
                self.activities.pending.push(frame);
            }
        }
        true
    }
    fn codex_child(&mut self, parent: &str, method: &str, params: &Value, events: &mut Vec<Event>) {
        if method == "thread/started" {
            if let Some(model) = text(&params["thread"]["model"]) {
                if let Some(tool) = self.tools.get_mut(parent) {
                    if let Some(run) = tool.agent_mut() {
                        run.model = Some(model.into());
                    }
                    events.push(Event::Tool(tool.clone()));
                }
            }
        } else if matches!(method, "item/started" | "item/completed") {
            let item = &params["item"];
            let Some(id) = text(&item["id"]) else { return };
            let kind = item["type"].as_str().unwrap_or("");
            if matches!(kind, "agentMessage" | "reasoning") {
                if method != "item/completed" {
                    return;
                }
                let narration = text(&item["text"]).map(str::to_owned).unwrap_or_else(|| {
                    item["summary"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|part| text(&part["text"]))
                        .collect::<Vec<_>>()
                        .join("\n")
                });
                if !narration.is_empty() {
                    self.agent_step(
                        parent,
                        AgentStep {
                            id: id.into(),
                            kind: if kind == "reasoning" {
                                "reasoning"
                            } else {
                                "message"
                            }
                            .into(),
                            text: narration,
                            state: None,
                            detail: String::new(),
                            ..AgentStep::default()
                        },
                        None,
                        events,
                    );
                }
            } else {
                let mut child_events = Vec::new();
                self.codex_tool(item, method == "item/completed", &mut child_events);
                for child in child_events {
                    if let Event::Tool(child) = child {
                        self.agent_step(parent, AgentStep::from_tool_call(&child), None, events);
                    }
                }
            }
        } else if matches!(method, "turn/completed" | "turn/aborted") {
            if let (Some(thread), Some(status)) = (
                text(&params["threadId"]).or_else(|| text(&params["thread_id"])),
                params["turn"]["status"]
                    .as_str()
                    .and_then(ToolState::from_status)
                    .or_else(|| (method == "turn/aborted").then_some(ToolState::Cancelled)),
            ) {
                self.settle_child(
                    thread,
                    status,
                    text(&params["turn"]["error"]["message"]),
                    events,
                );
            }
        }
    }
    fn settle_child(
        &mut self,
        thread: &str,
        status: ToolState,
        message: Option<&str>,
        events: &mut Vec<Event>,
    ) {
        self.activities
            .reported_states
            .insert(thread.into(), status);
        let Some(owner) = self.activities.owners.get(thread) else {
            return;
        };
        let Some(tool) = self.tools.get_mut(owner) else {
            return;
        };
        if let Some(run) = tool.agent_mut() {
            let states = &self.activities.reported_states;
            tool.state = if run
                .ids
                .iter()
                .any(|id| states.get(id) == Some(&ToolState::Failed))
            {
                ToolState::Failed
            } else if !run.ids.is_empty()
                && run.ids.iter().all(|id| {
                    matches!(
                        states.get(id),
                        Some(ToolState::Completed | ToolState::Cancelled)
                    )
                })
                && run
                    .ids
                    .iter()
                    .any(|id| states.get(id) == Some(&ToolState::Cancelled))
            {
                ToolState::Cancelled
            } else if !run.ids.is_empty()
                && run
                    .ids
                    .iter()
                    .all(|id| states.get(id) == Some(&ToolState::Completed))
            {
                ToolState::Completed
            } else {
                ToolState::Running
            };
        }
        if let Some(message) = message {
            tool.output = message.into();
        }
        events.push(Event::Tool(tool.clone()));
    }
    fn claude_activity(&mut self, value: &Value, events: &mut Vec<Event>) -> bool {
        self.claude_background_list(value);
        let parent = text(&value["parent_tool_use_id"]);
        if let Some(parent) = parent {
            match value["type"].as_str() {
                Some("assistant") => {
                    let model = text(&value["message"]["model"]);
                    let message_id = text(&value["message"]["id"]);
                    for (index, block) in value["message"]["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                    {
                        match block["type"].as_str() {
                            Some("tool_use") => {
                                let Some(id) = text(&block["id"]) else {
                                    continue;
                                };
                                let mut child =
                                    ToolCall::new(id, block["name"].as_str().unwrap_or("Tool"));
                                child.input = block["input"].to_string();
                                self.agent_step(
                                    parent,
                                    AgentStep::from_tool_call(&child),
                                    model,
                                    events,
                                );
                            }
                            Some("text" | "thinking") => {
                                let Some(message_id) = message_id else {
                                    continue;
                                };
                                let thinking = block["type"] == "thinking";
                                let narration = block[if thinking { "thinking" } else { "text" }]
                                    .as_str()
                                    .unwrap_or("");
                                if narration.is_empty() {
                                    continue;
                                }
                                self.agent_step(
                                    parent,
                                    AgentStep {
                                        id: format!("{message_id}:{index}"),
                                        kind: if thinking { "reasoning" } else { "message" }.into(),
                                        text: narration.into(),
                                        state: None,
                                        detail: String::new(),
                                        ..AgentStep::default()
                                    },
                                    model,
                                    events,
                                );
                            }
                            _ => {}
                        }
                    }
                }
                Some("user") => {
                    for block in value["message"]["content"].as_array().into_iter().flatten() {
                        if block["type"] != "tool_result" {
                            continue;
                        }
                        let Some(id) = text(&block["tool_use_id"]) else {
                            continue;
                        };
                        let Some(tool) = self.tools.get_mut(parent) else {
                            continue;
                        };
                        let Some(run) = tool.agent_mut() else {
                            continue;
                        };
                        let Some(step) = run.steps.iter_mut().find(|step| step.id == id) else {
                            continue;
                        };
                        step.state = Some(if block["is_error"] == true {
                            ToolState::Failed
                        } else {
                            ToolState::Completed
                        });
                        step.detail = text_content(&block["content"]);
                        step.bound();
                        events.push(Event::Tool(tool.clone()));
                    }
                }
                Some("tool_progress") => self.claude_progress(value, parent, events),
                _ => {}
            }
            // Including nested stream deltas: the completed assistant snapshot
            // supplies stable message IDs and avoids duplicate streamed narration.
            return true;
        }
        if value["type"] == "system"
            && matches!(
                value["subtype"].as_str(),
                Some("task_started" | "task_progress" | "task_updated" | "task_notification")
            )
            && value["ambient"] != true
        {
            let subtype = value["subtype"].as_str().unwrap_or("");
            let patch = if subtype == "task_updated" {
                &value["patch"]
            } else {
                value
            };
            // A subagent's own command is not the session's to wait on: only
            // the Agent task itself can wake the main thread.
            let tracked = text(&value["task_id"]).filter(|_| value["owned_by_subagent"] != true);
            if let Some(id) = tracked {
                if patch["is_backgrounded"] == true {
                    self.activities
                        .claude_background
                        .entry(id.into())
                        .or_insert_with(|| {
                            text(&patch["description"])
                                .unwrap_or("Background task")
                                .into()
                        });
                } else if patch["is_backgrounded"] == false {
                    self.activities.claude_background.remove(id);
                }
                if subtype == "task_started" {
                    let tool_use_id = text(&value["tool_use_id"]);
                    if let Some(tool_use_id) = tool_use_id {
                        self.activities
                            .claude_task_tools
                            .insert(id.into(), tool_use_id.into());
                    }
                    // Only hold the turn open on tasks that have a release path:
                    // backgrounded tasks release by task_id, and foreground tasks
                    // release by tool_result via tool_use_id.
                    if tool_use_id.is_some() || patch["is_backgrounded"] == true {
                        self.activities.claude_pending.insert(id.into());
                    }
                }
                self.track_claude_task(id, subtype, value, patch);
                let terminal =
                    subtype == "task_updated" && is_terminal_task_status(patch["status"].as_str());
                // Whichever of the terminal update and the notification comes
                // first releases the task and arms the wake; the other finds
                // nothing left to release.
                if terminal || subtype == "task_notification" {
                    let background = self.activities.claude_background.remove(id).is_some();
                    let pending = self.activities.claude_pending.remove(id);
                    if let Some(tool_id) = self.activities.claude_task_tools.remove(id) {
                        if terminal {
                            self.activities.background_calls.remove(&tool_id);
                        }
                    }
                    // A foreground task only wakes Claude once it has yielded.
                    if background || (pending && self.claude.result_seen) {
                        self.claude_expect_wake();
                    }
                }
            }
            let owner = text(&value["tool_use_id"]).map(str::to_owned).or_else(|| {
                text(&value["task_id"]).and_then(|id| self.activities.owners.get(id).cloned())
            });
            if let Some(tool) = owner.as_deref().and_then(|owner| self.tools.get_mut(owner)) {
                if tool.agent_mut().is_some() {
                    if let Some(id) = text(&value["task_id"]) {
                        if let Some(run) = tool.agent_mut() {
                            if !run.ids.iter().any(|old| old == id) {
                                run.ids.push(id.into());
                            }
                        }
                        self.activities.owners.insert(id.into(), tool.id.clone());
                    }
                    let subtype = value["subtype"].as_str().unwrap_or("");
                    let patch = if subtype == "task_updated" {
                        &value["patch"]
                    } else {
                        value
                    };
                    if patch["is_backgrounded"] == true {
                        self.activities.background_calls.insert(tool.id.clone());
                    } else if patch["is_backgrounded"] == false || subtype == "task_notification" {
                        self.activities.background_calls.remove(&tool.id);
                    }
                    if let Some(status) = patch["status"].as_str().and_then(ToolState::from_status)
                    {
                        tool.state = status;
                    } else if subtype == "task_started" {
                        tool.state = ToolState::Running;
                    }
                    if let Some(run) = tool.agent_mut() {
                        // Keep the run's name once its trail starts.
                        if run.steps.is_empty() {
                            if let Some(description) = text(&patch["description"]) {
                                run.brief = description.into();
                            }
                        }
                        if let Some(summary) =
                            text(&value["summary"]).filter(|_| subtype == "task_progress")
                        {
                            if let Some(id) = text(&value["task_id"]) {
                                run.upsert(AgentStep {
                                    id: format!("task:{id}"),
                                    kind: "message".into(),
                                    text: summary.into(),
                                    state: None,
                                    detail: String::new(),
                                    ..AgentStep::default()
                                });
                            }
                        }
                    }
                    if subtype == "task_notification" {
                        if let Some(summary) = text(&value["summary"]) {
                            tool.output = summary.into();
                        }
                    } else if let Some(error) = text(&patch["error"]) {
                        tool.output = error.into();
                    }
                    events.push(Event::Tool(tool.clone()));
                }
            }
            return true;
        }
        false
    }
    /// A background task ended, so Claude is about to start a query on its own
    /// to read the result. Before the parent `result` the window arms when that
    /// `result` arrives; afterwards it arms now. Either way the turn stays open
    /// until the wake's first frame, or until the window passes without one.
    pub(super) fn claude_expect_wake(&mut self) {
        self.claude.wake_completions += 1;
        if self.claude.result_seen {
            let until = Instant::now() + deadlines::CLAUDE_SELF_WAKE;
            self.claude.resume_at = Some(self.claude.resume_at.map_or(until, |at| at.max(until)));
        } else {
            self.claude.background_notified = true;
        }
    }
    /// A task runs from task_started until a terminal update, its
    /// notification, or a background_tasks_changed list that no longer has it.
    fn track_claude_task(&mut self, id: &str, subtype: &str, value: &Value, patch: &Value) {
        let tasks = &mut self.activities.claude_tasks;
        match subtype {
            "task_started" => {
                let source = text(&value["tool_use_id"]).and_then(|id| self.tools.get(id));
                let command = source
                    .filter(|tool| tool.name == "Bash")
                    .and_then(|tool| serde_json::from_str::<Value>(&tool.input).ok())
                    .and_then(|input| text(&input["command"]).map(str::to_owned));
                // The list can name a task before its own start frame does.
                if let Some(task) = tasks.iter_mut().find(|task| task.id == id) {
                    task.command = task.command.take().or(command);
                    return;
                }
                tasks.push(BackgroundTask {
                    id: id.into(),
                    description: text(&value["description"])
                        .unwrap_or(if command.is_some() {
                            "Background command"
                        } else {
                            "Background task"
                        })
                        .into(),
                    agent: is_agent_task(value["task_type"].as_str()),
                    command,
                    started_at: crate::time::now_ms(),
                });
            }
            "task_updated" => {
                if let Some(description) = text(&patch["description"]) {
                    if let Some(task) = tasks.iter_mut().find(|task| task.id == id) {
                        task.description = description.into();
                    }
                }
                if patch["is_backgrounded"] == true && !tasks.iter().any(|task| task.id == id) {
                    tasks.push(BackgroundTask {
                        id: id.into(),
                        description: text(&patch["description"])
                            .unwrap_or("Background task")
                            .into(),
                        agent: false,
                        command: None,
                        started_at: crate::time::now_ms(),
                    });
                }
                if is_terminal_task_status(patch["status"].as_str()) {
                    tasks.retain(|task| task.id != id);
                }
            }
            "task_notification" => tasks.retain(|task| task.id != id),
            _ => {}
        }
    }
    /// A foreground subagent/task is finished the moment its `tool_result`
    /// returns. Claude does not reliably send `task_notification` or
    /// `task_updated` afterwards, so clear its pending bookkeeping here to keep
    /// the turn from hanging in "Waiting for background tasks…".
    ///
    /// A non-error `tool_result` for a backgrounded task (e.g. Bash with
    /// `run_in_background`) is only its launch receipt, so leave tasks tracked
    /// in `claude_background` alone unless the tool call itself errored.
    pub(super) fn clear_claude_tool_tasks(&mut self, tool_use_id: &str, is_error: bool) {
        if is_error {
            self.activities.background_calls.remove(tool_use_id);
        }
        let matching: Vec<String> = self
            .activities
            .claude_task_tools
            .iter()
            .filter(|(task_id, owner)| {
                *owner == tool_use_id
                    && (is_error || !self.activities.claude_background.contains_key(*task_id))
            })
            .map(|(task_id, _)| task_id.clone())
            .collect();
        for task_id in matching {
            self.activities.claude_task_tools.remove(&task_id);
            self.activities.claude_pending.remove(&task_id);
            self.activities.claude_background.remove(&task_id);
            self.activities
                .claude_tasks
                .retain(|task| task.id != task_id);
        }
    }
    /// Claude's full list of running background tasks replaces the tracked one.
    /// It is authoritative: a task it no longer lists has ended, and a turn
    /// never outlives an empty list because of a task that never got a release
    /// frame.
    pub(super) fn claude_background_list(&mut self, value: &Value) {
        if value["type"] != "system" || value["subtype"] != "background_tasks_changed" {
            return;
        }
        let rows: Vec<&Value> = value["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["ambient"] != true && row["owned_by_subagent"] != true)
            .collect();
        let live_id = |id: &str| rows.iter().any(|row| row["task_id"] == id);
        let dropped = self
            .activities
            .claude_background
            .keys()
            .filter(|id| !live_id(id))
            .count();
        self.activities.claude_tasks.retain(|task| {
            live_id(&task.id) || !self.activities.claude_background.contains_key(&task.id)
        });
        self.activities
            .claude_background
            .retain(|id, _| live_id(id));
        self.activities.claude_pending.retain(|id| live_id(id));
        self.activities
            .claude_task_tools
            .retain(|id, _| live_id(id));
        // The list can report the ends before the tasks' own frames do; each
        // dropped task is a completion that wakes Claude, and its own end
        // frame then finds nothing left to count.
        for _ in 0..dropped {
            self.claude_expect_wake();
        }
        let tasks = &mut self.activities.claude_tasks;
        for row in rows {
            let Some(id) = text(&row["task_id"]) else {
                continue;
            };
            let description = text(&row["description"]).unwrap_or("Background task");
            self.activities
                .claude_background
                .entry(id.into())
                .or_insert_with(|| description.into());
            if !tasks.iter().any(|task| task.id == id) {
                tasks.push(BackgroundTask {
                    id: id.into(),
                    description: description.into(),
                    agent: is_agent_task(row["task_type"].as_str()),
                    command: None,
                    started_at: crate::time::now_ms(),
                });
            }
        }
    }
    /// Tell the UI which tasks are running in the background right now, from
    /// the moment they are backgrounded until they end, and whether Claude has
    /// yielded.
    pub(super) fn sync_background(&mut self, events: &mut Vec<Event>) {
        let running = if self.done {
            Vec::new()
        } else {
            self.activities
                .claude_tasks
                .iter()
                .filter(|task| self.activities.claude_background.contains_key(&task.id))
                .cloned()
                .collect()
        };
        if running != self.activities.published {
            self.activities.published = running.clone();
            events.push(Event::Background(running));
        }
        self.sync_yielded(events);
    }
    /// Claude has yielded once its `result` is in and the turn is still open;
    /// a frame that opens a woken query clears it. A steered message still
    /// waiting for its answer, a question and an approval all keep it false.
    pub(super) fn sync_yielded(&mut self, events: &mut Vec<Event>) {
        let yielded = self.claude.result_seen
            && !self.done
            && !self.claude.steer_owed
            && self.steering.is_empty()
            && self.approvals.is_empty()
            && self.questions.is_empty();
        publish_yielded(&mut self.activities.published_yielded, yielded, events);
    }
    fn claude_progress(&mut self, value: &Value, parent: &str, events: &mut Vec<Event>) {
        let (Some(id), Some(name)) = (text(&value["tool_use_id"]), text(&value["tool_name"]))
        else {
            return;
        };
        // Progress is a child's step, never the parent Agent's final report.
        self.agent_step(
            parent,
            AgentStep {
                id: id.into(),
                kind: "tool".into(),
                text: name.into(),
                state: Some(ToolState::Running),
                detail: String::new(),
                tool_kind: Some(name.into()),
                ..AgentStep::default()
            },
            None,
            events,
        );
    }
}
fn is_agent_task(task_type: Option<&str>) -> bool {
    matches!(
        task_type.map(str::to_lowercase).as_deref(),
        Some("local_agent" | "remote_agent")
    )
}
fn is_terminal_task_status(status: Option<&str>) -> bool {
    matches!(
        status.map(str::to_lowercase).as_deref(),
        Some("completed" | "failed" | "killed" | "stopped")
    )
}
fn text_content(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The self-wake window passes without a wake.
    fn expire_wake(p: &mut Protocol) {
        p.claude.resume_at = Instant::now().checked_sub(Duration::from_millis(1));
    }
    #[test]
    fn a_frame_is_measured_against_its_limit_without_being_serialized_whole() {
        let frame = json!({"text":"x".repeat(100)});
        let size = frame.to_string().len();
        assert!(serializes_within(&frame, size));
        assert!(!serializes_within(&frame, size - 1));
        assert!(!serializes_within(
            &json!({"text":"x".repeat(1 << 20)}),
            1024
        ));
    }
    fn protocol(kind: Kind) -> Protocol {
        Protocol::new(Request {
            owner: None,
            kind,
            binary: "unused".into(),
            cwd: "/tmp".into(),
            prompt: "Hello".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        })
    }
    fn tool(events: &[Event]) -> &ToolCall {
        events
            .iter()
            .rev()
            .find_map(|e| {
                if let Event::Tool(tool) = e {
                    Some(tool)
                } else {
                    None
                }
            })
            .unwrap()
    }
    fn spawn(p: &mut Protocol) {
        p.frame(json!({"method":"item/completed","params":{"threadId":"main","item":{"id":"spawn-id","type":"collabAgentToolCall","tool":"spawnAgent","status":"completed","receiverThreadIds":["child"],"prompt":"Audit correctness","model":"child-model"}}}), &mut Vec::new()).unwrap();
    }
    #[test]
    fn codex_path_titles_name_the_agent_for_both_item_formats() {
        for kind in ["collabAgentToolCall", "subAgentActivity"] {
            for (key, path, expected) in [
                ("agentPath", "/root/explore-auth", "Explore Auth subagent"),
                (
                    "agent_path",
                    "\\root\\pairing__dialog-parity\\",
                    "Pairing Dialog Parity subagent",
                ),
            ] {
                let mut p = protocol(Kind::Codex);
                let mut item = json!({
                    "id":"spawn-id", "type":kind, "tool":"spawnAgent", "kind":"started",
                    "receiverThreadIds":["child"], "agentThreadId":"child",
                    "prompt":"Full instructions for the delegated task.", "model":"child-model"
                });
                item[key] = json!(path);
                let events = p
                    .frame(
                        json!({"method":"item/completed","params":{"threadId":"main","item":item}}),
                        &mut Vec::new(),
                    )
                    .unwrap();
                let Some(Panel::Agent(run)) = tool(&events).panel() else {
                    panic!()
                };
                assert_eq!(run.display_name(), expected);
                assert_eq!(run.display_brief(), expected);
                assert_eq!(run.model.as_deref(), Some("child-model"));
                assert_eq!(tool(&events).state, ToolState::Running);

                // Sparse completion and child work must retain the title.
                let events = p
                    .frame(
                        json!({"method":"item/completed","params":{"threadId":"main","item":{
                            "id":"spawn-id", "type":kind, "tool":"spawnAgent", "kind":"interacted",
                            "receiverThreadIds":["child"], "agentThreadId":"child"
                        }}}),
                        &mut Vec::new(),
                    )
                    .unwrap();
                let Some(Panel::Agent(run)) = tool(&events).panel() else {
                    panic!()
                };
                assert_eq!(run.display_name(), expected);
                let events = p.frame(
                    json!({"method":"item/completed","params":{"threadId":"child","item":{
                        "id":"read", "type":"commandExecution", "command":"cat source.rs", "status":"completed"
                    }}}), &mut Vec::new(),
                ).unwrap();
                let Some(Panel::Agent(run)) = tool(&events).panel() else {
                    panic!()
                };
                assert_eq!(run.display_name(), expected);
                assert_eq!(run.steps.len(), 1);
            }
        }
    }
    #[test]
    fn codex_duplicate_path_items_keep_the_original_task_title() {
        let mut p = protocol(Kind::Codex);
        spawn(&mut p);
        let events = p
            .frame(
                json!({"method":"item/completed","params":{"threadId":"main","item":{
                    "id":"activity-id", "type":"subAgentActivity", "kind":"started",
                    "agentPath":"/root/explore-auth", "agentThreadId":"child"
                }}}),
                &mut Vec::new(),
            )
            .unwrap();
        assert_eq!(tool(&events).id, "spawn-id");
        let Some(Panel::Agent(run)) = tool(&events).panel() else {
            panic!()
        };
        assert_eq!(run.display_name(), "Audit correctness");
        assert!(!p.tools.contains_key("activity-id"));
    }
    #[test]
    fn codex_completed_spawn_wait_and_child_lifecycle_keep_actual_owner() {
        let mut p = protocol(Kind::Codex);
        spawn(&mut p);
        assert_eq!(p.tools["spawn-id"].state, ToolState::Running);
        p.codex.active_turn = Some("parent-turn".into());
        let child = p.frame(json!({"method":"item/completed","params":{"threadId":"child","item":{"id":"child-answer","type":"agentMessage","text":"Only the child said this"}}}), &mut Vec::new()).unwrap();
        assert_eq!(child.len(), 1);
        assert_eq!(tool(&child).id, "spawn-id");
        let Some(Panel::Agent(run)) = tool(&child).panel() else {
            panic!()
        };
        assert_eq!(run.ids, vec!["child"]);
        assert_eq!(run.display_name(), "Audit correctness");
        assert_eq!(run.model.as_deref(), Some("child-model"));
        assert_eq!(run.steps[0].id, "child-answer");
        assert_eq!(run.steps[0].text, "Only the child said this");
        let completed = p.frame(json!({"method":"turn/completed","params":{"threadId":"child","turn":{"id":"child-turn","status":"completed"}}}), &mut Vec::new()).unwrap();
        assert_eq!(tool(&completed).state, ToolState::Completed);
        assert_eq!(p.codex.active_turn.as_deref(), Some("parent-turn"));
        assert!(!p.done);
        let settled = p.frame(json!({"method":"item/completed","params":{"threadId":"main","item":{"id":"wait-id","type":"collabAgentToolCall","tool":"wait","agentsStates":{"child":{"status":"failed","message":"Provider failure"}}}}}), &mut Vec::new()).unwrap();
        assert_eq!(tool(&settled).id, "spawn-id");
        assert_eq!(tool(&settled).state, ToolState::Failed);
        assert_eq!(tool(&settled).output, "Provider failure");
        assert!(!p.tools.contains_key("wait-id"));
    }
    #[test]
    fn codex_early_child_snapshots_replay_and_do_not_finish_main_turn() {
        let mut p = protocol(Kind::Codex);
        p.frame(
            json!({"id":2,"result":{"thread":{"id":"main"}}}),
            &mut Vec::new(),
        )
        .unwrap();
        let events = p.frame(json!({"method":"item/completed","params":{"threadId":"child","item":{"id":"early","type":"agentMessage","text":"Early snapshot"}}}), &mut Vec::new()).unwrap();
        assert!(events.is_empty());
        spawn(&mut p);
        let Some(Panel::Agent(run)) = p.tools["spawn-id"].panel() else {
            panic!()
        };
        assert_eq!(run.steps[0].id, "early");
        assert!(p.activities.pending.is_empty());
        let approval = p.frame(json!({"id":88,"method":"item/commandExecution/requestApproval","params":{"threadId":"child","command":"write"}}), &mut Vec::new()).unwrap();
        assert!(approval
            .iter()
            .any(|event| matches!(event, Event::Approval(_))));
    }
    #[test]
    fn codex_plan_snapshots_update_one_real_turn_and_clear_explicitly() {
        let mut p = protocol(Kind::Codex);
        let a = p.frame(json!({"method":"turn/plan/updated","params":{"turnId":"real-turn","explanation":"Inspect first","plan":[{"step":"Inspect","status":"in_progress"}]}}), &mut Vec::new()).unwrap();
        assert_eq!(tool(&a).id, "plan:real-turn");
        let b = p
            .frame(
                json!({"method":"turn/plan/updated","params":{"turnId":"real-turn","plan":[]}}),
                &mut Vec::new(),
            )
            .unwrap();
        assert_eq!(tool(&a).id, tool(&b).id);
        let Some(Panel::Tasks(list)) = tool(&b).panel() else {
            panic!()
        };
        assert!(list.items.is_empty());
    }
    #[test]
    fn claude_child_work_never_leaks_into_parent_answer_or_metrics() {
        let mut p = protocol(Kind::Claude);
        p.frame(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"agent-call","name":"Agent","input":{"description":"Correctness review","model":"requested"}}]}}), &mut Vec::new()).unwrap();
        let child = json!({"type":"assistant","parent_tool_use_id":"agent-call","message":{"id":"child-message","model":"actual-child-model","usage":{"input_tokens":999999},"content":[{"type":"text","text":"Child narration"},{"type":"tool_use","id":"child-tool","name":"Read","input":{"file_path":"source.rs"}}]}});
        let events = p.frame(child.clone(), &mut Vec::new()).unwrap();
        assert!(events.iter().all(|event| matches!(event, Event::Tool(_))));
        let Some(Panel::Agent(run)) = tool(&events).panel() else {
            panic!()
        };
        assert_eq!(run.model.as_deref(), Some("actual-child-model"));
        assert_eq!(run.steps.len(), 2);
        assert_eq!(run.steps[0].id, "child-message:0");
        p.frame(json!({"type":"user","parent_tool_use_id":"agent-call","message":{"content":[{"type":"tool_result","tool_use_id":"child-tool","content":"Read result"}]}}), &mut Vec::new()).unwrap();
        p.frame(child, &mut Vec::new()).unwrap();
        let Some(Panel::Agent(run)) = p.tools["agent-call"].panel() else {
            panic!()
        };
        assert_eq!(run.steps.len(), 2);
        assert_eq!(run.steps[1].state, Some(ToolState::Completed));
        assert_eq!(run.steps[1].detail, "Read result");
        assert!(p.tools["agent-call"].output.is_empty());
    }
    #[test]
    fn claude_task_descriptions_keep_the_name_after_child_work_starts() {
        let mut p = protocol(Kind::Claude);
        p.frame(
            json!({"type":"assistant","message":{"content":[{
                "type":"tool_use","id":"agent-call","name":"Agent",
                "input":{"description":"Review implementation"}
            }]}}),
            &mut Vec::new(),
        )
        .unwrap();
        // Task metadata can refine the name before the child starts working.
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"review-task",
                "tool_use_id":"agent-call","description":"Correctness review"}),
            &mut Vec::new(),
        )
        .unwrap();
        p.frame(
            json!({"type":"assistant","parent_tool_use_id":"agent-call",
            "message":{"id":"child-message","content":[{
                "type":"tool_use","id":"child-read","name":"Read",
                "input":{"file_path":"source.rs"}
            }]}}),
            &mut Vec::new(),
        )
        .unwrap();

        for update in [
            json!({"type":"system","subtype":"task_progress","task_id":"review-task",
                "description":"Running cd /repo && cargo check",
                "summary":"Inspecting files"}),
            json!({"type":"system","subtype":"task_updated","task_id":"review-task",
                "patch":{"description":"Running Read phases."}}),
            json!({"type":"system","subtype":"task_notification","task_id":"review-task",
                "description":"Finished reviewing source.rs","status":"completed",
                "summary":"No regressions found."}),
        ] {
            let events = p.frame(update, &mut Vec::new()).unwrap();
            let call = tool(&events);
            let Some(Panel::Agent(run)) = call.panel() else {
                panic!()
            };
            assert_eq!(run.display_name(), "Correctness review");
            assert_eq!(run.display_brief(), "Correctness review");
            assert_eq!(run.status_line(&call.state), "1 step");
            assert!(run.steps.iter().any(|step| step.text == "Inspecting files"));
        }
        assert_eq!(p.tools["agent-call"].state, ToolState::Completed);
        assert_eq!(p.tools["agent-call"].output, "No regressions found.");
    }
    #[test]
    fn claude_task_ids_progress_and_reports_come_from_task_events() {
        let mut p = protocol(Kind::Claude);
        p.tools
            .insert("agent".into(), ToolCall::new("agent", "Agent"));
        p.frame(json!({"type":"system","subtype":"task_started","task_id":"actual-task","tool_use_id":"agent","description":"Review","is_backgrounded":true}), &mut Vec::new()).unwrap();
        p.frame(json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"agent","content":"Background launch receipt"}]}}), &mut Vec::new()).unwrap();
        assert_eq!(p.tools["agent"].state, ToolState::Running);
        assert!(p.tools["agent"].output.is_empty());
        let progress = p.frame(json!({"type":"system","subtype":"task_progress","task_id":"actual-task","summary":"Inspecting files"}), &mut Vec::new()).unwrap();
        let Some(Panel::Agent(run)) = tool(&progress).panel() else {
            panic!()
        };
        assert_eq!(run.ids, vec!["actual-task"]);
        assert_eq!(run.steps[0].text, "Inspecting files");
        assert!(tool(&progress).output.is_empty());
        let done = p.frame(json!({"type":"system","subtype":"task_notification","task_id":"actual-task","status":"failed","summary":"Provider reported failure"}), &mut Vec::new()).unwrap();
        assert_eq!(tool(&done).state, ToolState::Failed);
        assert_eq!(tool(&done).output, "Provider reported failure");
        let orphan = p.frame(json!({"type":"assistant","parent_tool_use_id":"unknown","message":{"id":"x","content":[{"type":"text","text":"Unattributed child"}]}}), &mut Vec::new()).unwrap();
        assert!(orphan.is_empty());
    }
    #[test]
    fn claude_background_tasks_show_once_the_answer_yields_and_clear_as_they_finish() {
        let mut p = protocol(Kind::Claude);
        let tick = |p: &mut Protocol| {
            p.lifecycle_tick(Instant::now(), &mut Vec::new())
                .unwrap()
                .into_iter()
                .find_map(|event| match event {
                    Event::Background(tasks) => Some(tasks),
                    _ => None,
                })
        };
        p.frame(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"dev-call","name":"Bash","input":{"command":"npm run dev","run_in_background":true}}]}}), &mut Vec::new()).unwrap();
        p.frame(json!({"type":"system","subtype":"task_started","task_id":"dev","tool_use_id":"dev-call","description":"Start dev server","task_type":"local_bash","is_backgrounded":true}), &mut Vec::new()).unwrap();
        p.frame(json!({"type":"system","subtype":"task_started","task_id":"review","description":"Review","task_type":"local_agent"}), &mut Vec::new()).unwrap();
        // The dev server is backgrounded; the agent's work is still foreground.
        let tasks = tick(&mut p).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].description, "Start dev server");
        assert_eq!(tasks[0].command.as_deref(), Some("npm run dev"));
        assert_eq!(tick(&mut p), None, "an unchanged list is not sent again");

        // Backgrounded later, the agent joins the list.
        p.frame(json!({"type":"system","subtype":"task_updated","task_id":"review","patch":{"is_backgrounded":true}}), &mut Vec::new()).unwrap();
        let tasks = tick(&mut p).unwrap();
        assert_eq!(tasks.len(), 2);
        assert!(!tasks[0].agent && tasks[1].agent);

        p.frame(
            json!({"type":"result","result":"Started it."}),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(tick(&mut p), None, "yielding does not change the list");

        p.frame(json!({"type":"system","subtype":"task_updated","task_id":"review","patch":{"status":"completed"}}), &mut Vec::new()).unwrap();
        let tasks = tick(&mut p).unwrap();
        assert_eq!(
            tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["dev"]
        );

        p.frame(
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[]}),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(tick(&mut p), Some(Vec::new()));
        // Claude may wake itself for the last result before the turn closes.
        assert!(!p.done);
        expire_wake(&mut p);
        tick(&mut p);
        assert!(p.done);
    }

    #[test]
    fn claude_foreground_subagent_tool_result_releases_turn_without_task_notification() {
        let mut p = protocol(Kind::Claude);
        p.frame(
            json!({"type":"assistant","message":{"content":[{
                "type":"tool_use","id":"toolu_agent","name":"Task",
                "input":{"description":"Generate translations"}
            }]}}),
            &mut Vec::new(),
        )
        .unwrap();
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"t_agent",
                "tool_use_id":"toolu_agent","description":"Generate translations",
                "task_type":"local_agent"}),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(p.activities.claude_pending.contains("t_agent"));

        // Foreground subagent finishes via tool_result with no task_notification.
        p.frame(
            json!({"type":"user","message":{"content":[{
                "type":"tool_result","tool_use_id":"toolu_agent",
                "content":"All locales pushed"
            }]}}),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(p.activities.claude_pending.is_empty());

        let events = p
            .frame(
                json!({"type":"result","subtype":"success","result":"Done."}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Done));
        assert!(p.done);
    }

    #[test]
    fn claude_foreground_task_without_tool_use_id_does_not_hang_the_turn() {
        let mut p = protocol(Kind::Claude);
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"t_orphan",
                "description":"Generate translations","task_type":"local_agent"}),
            &mut Vec::new(),
        )
        .unwrap();
        let events = p
            .frame(
                json!({"type":"result","subtype":"success","result":"Done."}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Done));
        assert!(p.done);
    }

    #[test]
    fn claude_terminal_task_updated_releases_pending_and_background_tasks() {
        let mut p = protocol(Kind::Claude);
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"bg_1",
                "description":"Long build","task_type":"local_bash","is_backgrounded":true}),
            &mut Vec::new(),
        )
        .unwrap();
        let events = p
            .frame(
                json!({"type":"result","subtype":"success","result":"Started."}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(!events.contains(&Event::Done));
        assert!(!p.done);

        p.frame(
            json!({"type":"system","subtype":"task_updated","task_id":"bg_1",
                "patch":{"status":"completed"}}),
            &mut Vec::new(),
        )
        .unwrap();
        // The ended task wakes Claude: the turn waits out the window.
        let tick_events = p.lifecycle_tick(Instant::now(), &mut Vec::new()).unwrap();
        assert!(!tick_events.contains(&Event::Done));
        assert!(!p.done);
        expire_wake(&mut p);
        let tick_events = p.lifecycle_tick(Instant::now(), &mut Vec::new()).unwrap();
        assert!(tick_events.contains(&Event::Done));
        assert!(p.done);
    }

    #[test]
    fn claude_background_bash_launch_receipt_keeps_turn_waiting() {
        let mut p = protocol(Kind::Claude);
        p.frame(
            json!({"type":"assistant","message":{"content":[{
                "type":"tool_use","id":"bash_bg","name":"Bash",
                "input":{"command":"sleep 30","run_in_background":true}
            }]}}),
            &mut Vec::new(),
        )
        .unwrap();
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"t_bash",
                "tool_use_id":"bash_bg","description":"Sleep",
                "task_type":"local_bash","is_backgrounded":true}),
            &mut Vec::new(),
        )
        .unwrap();
        p.frame(
            json!({"type":"user","message":{"content":[{
                "type":"tool_result","tool_use_id":"bash_bg",
                "content":"Started in background"
            }]}}),
            &mut Vec::new(),
        )
        .unwrap();
        let events = p
            .frame(
                json!({"type":"result","subtype":"success","result":"Running in background."}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(!events.contains(&Event::Done));
        assert!(!p.done);
    }

    #[test]
    fn claude_fast_background_task_notifying_before_result_arms_self_wake_window() {
        let mut p = protocol(Kind::Claude);
        p.frame(
            json!({"type":"system","subtype":"task_started","task_id":"fast_bg",
                "description":"Fast check","task_type":"local_bash","is_backgrounded":true}),
            &mut Vec::new(),
        )
        .unwrap();
        // Fast background task completes and notifies BEFORE parent result arrives.
        p.frame(
            json!({"type":"system","subtype":"task_notification","task_id":"fast_bg",
                "status":"completed","summary":"AUDIT_DONE"}),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(p.claude.background_notified);

        // Parent result arrives: turn stays open for Claude's self-wake follow-up.
        let first = p
            .frame(
                json!({"type":"result","subtype":"success","num_turns":1,"result":"Started"}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(!first.contains(&Event::Done));
        assert!(!p.done);
        assert!(p.claude.resume_at.is_some());

        // Claude wakes up and finishes the follow-up.
        p.frame(
            json!({"type":"system","subtype":"init","session_id":"sess-1"}),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!p.claude.result_seen);
        let second = p
            .frame(
                json!({"type":"result","subtype":"success","num_turns":1,"result":"Saw AUDIT_DONE"}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(second.contains(&Event::Done));
        assert!(p.done);
    }

    /// Feeds every frame through the entry point the run loop uses, with a
    /// lifecycle tick after each one, and returns the events of each step.
    fn replay(p: &mut Protocol, frames: &[Value]) -> Vec<Vec<Event>> {
        frames
            .iter()
            .map(|frame| {
                let mut events = p.frame(frame.clone(), &mut Vec::new()).unwrap();
                events.extend(p.lifecycle_tick(Instant::now(), &mut Vec::new()).unwrap());
                events
            })
            .collect()
    }
    fn done_steps(steps: &[Vec<Event>]) -> Vec<usize> {
        (0..steps.len())
            .filter(|&at| steps[at].contains(&Event::Done))
            .collect()
    }
    /// The ids of each published list; a row that only gains its command when
    /// its start frame arrives repeats the same ids.
    fn lists(steps: &[Vec<Event>]) -> Vec<Vec<String>> {
        let mut lists: Vec<Vec<String>> = steps
            .iter()
            .flatten()
            .filter_map(|event| match event {
                Event::Background(tasks) => {
                    Some(tasks.iter().map(|task| task.id.clone()).collect())
                }
                _ => None,
            })
            .collect();
        lists.dedup();
        lists
    }
    /// Each published yield flag with the step that carried it.
    fn yields(steps: &[Vec<Event>]) -> Vec<(usize, bool)> {
        steps
            .iter()
            .enumerate()
            .flat_map(|(at, events)| {
                events.iter().filter_map(move |event| match event {
                    Event::Yielded(yielded) => Some((at, *yielded)),
                    _ => None,
                })
            })
            .collect()
    }
    fn init() -> Value {
        json!({"type":"system","subtype":"init","parent_tool_use_id":null,"session_id":"s"})
    }
    fn requesting() -> Value {
        json!({"type":"system","subtype":"status","status":"requesting"})
    }
    fn message_start() -> Value {
        json!({"type":"stream_event","parent_tool_use_id":null,
            "event":{"type":"message_start","message":{"id":"m"}}})
    }
    fn say(text: &str) -> Value {
        json!({"type":"assistant","parent_tool_use_id":null,
            "message":{"id":"m","content":[{"type":"text","text":text}]}})
    }
    fn result(text: &str) -> Value {
        json!({"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":text})
    }
    fn list(tasks: Value) -> Value {
        json!({"type":"system","subtype":"background_tasks_changed","tasks":tasks})
    }
    fn row(id: &str, kind: &str) -> Value {
        json!({"task_id":id,"task_type":kind,"description":id})
    }
    fn ended(id: &str) -> Value {
        json!({"type":"system","subtype":"task_updated","task_id":id,"patch":{"status":"completed"}})
    }
    fn notified(id: &str) -> Value {
        json!({"type":"system","subtype":"task_notification","task_id":id,"status":"completed"})
    }
    fn started_background(id: &str, tool: &str, kind: &str) -> Value {
        json!({"type":"system","subtype":"task_started","task_id":id,"tool_use_id":tool,
            "description":id,"is_backgrounded":true,"task_type":kind})
    }
    fn receipt(tool: &str) -> Value {
        json!({"type":"user","parent_tool_use_id":null,"message":{"content":[
            {"type":"tool_result","tool_use_id":tool,"content":"running in background"}]}})
    }
    fn call(id: &str, name: &str, input: Value) -> Value {
        json!({"type":"assistant","parent_tool_use_id":null,"message":{"id":"m",
            "content":[{"type":"tool_use","id":id,"name":name,"input":input}]}})
    }

    /// Two background Bash tasks, the shape claude 2.1.339 wrote: each end is
    /// an update, a notification and the new list, then the woken query.
    #[test]
    fn claude_replayed_background_bash_tasks_wake_the_turn_after_every_completion() {
        let mut p = protocol(Kind::Claude);
        let frames = vec![
            init(),
            requesting(),
            message_start(),
            call(
                "ta",
                "Bash",
                json!({"command":"sleep 10; echo A","run_in_background":true}),
            ),
            call(
                "tb",
                "Bash",
                json!({"command":"sleep 35; echo B","run_in_background":true}),
            ),
            list(json!([row("a", "local_bash")])),
            started_background("a", "ta", "local_bash"),
            receipt("ta"),
            list(json!([row("a", "local_bash"), row("b", "local_bash")])),
            started_background("b", "tb", "local_bash"),
            receipt("tb"),
            requesting(),
            message_start(),
            say("waiting"),
            result("waiting"), // 14
            ended("a"),
            notified("a"),
            list(json!([row("b", "local_bash")])),
            init(),
            requesting(),
            message_start(),
            say("A finished"),
            result("A finished"), // 22
            ended("b"),
            notified("b"),
            list(json!([])),
            init(),
            requesting(),
            message_start(),
            say("B finished"),
            result("B finished"), // 30
        ];
        let steps = replay(&mut p, &frames);
        assert_eq!(done_steps(&steps), vec![30]);
        assert_eq!(
            lists(&steps),
            vec![vec!["a"], vec!["a", "b"], vec!["b"], Vec::<&str>::new()]
        );
        // The first list shows A while Claude is still working, before `result`.
        let first = steps
            .iter()
            .position(|s| s.iter().any(|e| matches!(e, Event::Background(_))));
        assert_eq!(first, Some(5));
        // Yielded at each `result` that leaves tasks running, picked back up by
        // each woken query; the closing `result` ends the turn without a flag.
        assert_eq!(
            yields(&steps),
            vec![(14, true), (18, false), (22, true), (26, false)]
        );
        assert!(p.done);
    }

    /// A background Agent whose own foreground Bash is reported as a task.
    #[test]
    fn claude_replayed_background_agent_ignores_its_own_foreground_command() {
        let mut p = protocol(Kind::Claude);
        let frames = vec![
            init(),
            requesting(),
            message_start(),
            call(
                "ag",
                "Agent",
                json!({"description":"sleeper","run_in_background":true}),
            ),
            list(json!([row("agent", "local_agent")])),
            started_background("agent", "ag", "local_agent"),
            receipt("ag"),
            requesting(),
            message_start(),
            say("waiting"),
            result("waiting"), // 10
            json!({"type":"assistant","parent_tool_use_id":"ag","message":{"id":"c","content":[
                {"type":"tool_use","id":"inner","name":"Bash","input":{"command":"sleep 20"}}]}}),
            json!({"type":"system","subtype":"task_started","task_id":"inner_task",
                "owned_by_subagent":true,"tool_use_id":"inner","description":"Sleep 20",
                "is_backgrounded":false,"parent_task_id":"agent","task_type":"local_bash"}),
            json!({"type":"system","subtype":"task_notification","task_id":"inner_task",
                "owned_by_subagent":true,"tool_use_id":"inner","status":"completed"}),
            json!({"type":"user","parent_tool_use_id":"ag","message":{"content":[
                {"type":"tool_result","tool_use_id":"inner","content":"done"}]}}),
            ended("agent"),
            notified("agent"),
            list(json!([])),
            init(),
            requesting(),
            message_start(),
            say("it said ok"),
            result("it said ok"), // 22
        ];
        let steps = replay(&mut p, &frames);
        assert_eq!(done_steps(&steps), vec![22]);
        assert_eq!(lists(&steps), vec![vec!["agent"], Vec::<&str>::new()]);
        assert_eq!(yields(&steps), vec![(10, true), (18, false)]);
        // Nothing of the subagent's own command armed a wake or held the turn.
        assert!(p.activities.claude_pending.is_empty());
    }

    /// Whichever completion frame comes first, and whichever frame shows the
    /// woken query first, the turn stays open until that query's own result.
    #[test]
    fn claude_completion_in_any_frame_order_keeps_the_turn_open_for_the_wake() {
        let completion = |order: [usize; 3]| -> Vec<Value> {
            let all = [ended("t"), notified("t"), list(json!([]))];
            order.iter().map(|&at| all[at].clone()).collect()
        };
        let wakes = [init(), requesting(), message_start(), say("woken")];
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for before_result in [false, true] {
            for order in orders {
                for wake in &wakes {
                    let mut p = protocol(Kind::Claude);
                    let mut frames = vec![
                        init(),
                        list(json!([row("t", "local_bash")])),
                        started_background("t", "tool", "local_bash"),
                    ];
                    let mut steps = Vec::new();
                    let label =
                        format!("before_result={before_result} order={order:?} wake={wake}");
                    if before_result {
                        frames.extend(completion(order));
                        frames.push(result("started"));
                    } else {
                        frames.push(result("started"));
                        frames.extend(completion(order));
                    }
                    steps.extend(replay(&mut p, &frames));
                    assert!(
                        done_steps(&steps).is_empty(),
                        "{label}: Done before the wake"
                    );
                    assert!(!p.done, "{label}");
                    let woken = replay(&mut p, std::slice::from_ref(wake));
                    assert!(!p.claude.result_seen, "{label}: wake not seen");
                    // The wake reports it before any text of the woken query.
                    let flag = woken[0]
                        .iter()
                        .position(|event| matches!(event, Event::Yielded(false)));
                    let text = woken[0]
                        .iter()
                        .position(|event| matches!(event, Event::Text(_)));
                    assert!(
                        flag.is_some() && flag < text.or(Some(usize::MAX)),
                        "{label}"
                    );
                    steps.extend(woken);
                    steps.extend(replay(&mut p, &[result("woken")]));
                    assert_eq!(done_steps(&steps), vec![steps.len() - 1], "{label}");
                    let flags: Vec<bool> = yields(&steps).into_iter().map(|(_, y)| y).collect();
                    assert_eq!(flags, vec![true, false], "{label}");
                }
            }
        }
    }

    /// Two tasks end after the parent `result`, the second before the first's
    /// wake begins. The CLI may serve the second in a separate query, so the
    /// first wake's `result` keeps the turn open for one more window.
    #[test]
    fn claude_two_completions_before_the_wake_keep_the_turn_open_for_a_second_wake() {
        let prefix = || {
            vec![
                init(),
                started_background("a", "ta", "local_bash"),
                started_background("b", "tb", "local_bash"),
                result("started"),
                ended("a"),
                ended("b"),
                init(),
                say("a done"),
            ]
        };
        // The second wake comes: no Done until its own result.
        let mut p = protocol(Kind::Claude);
        let mut frames = prefix();
        frames.extend([result("a done"), init(), say("b done"), result("b done")]);
        let steps = replay(&mut p, &frames);
        assert_eq!(done_steps(&steps), vec![frames.len() - 1]);
        assert!(p.done);
        let flags: Vec<bool> = yields(&steps).into_iter().map(|(_, y)| y).collect();
        assert_eq!(flags, vec![true, false, true, false]);

        // It does not: the window closes the turn once, after the first wake.
        let mut p = protocol(Kind::Claude);
        let mut frames = prefix();
        frames.push(result("a and b done"));
        let steps = replay(&mut p, &frames);
        assert!(done_steps(&steps).is_empty() && !p.done);
        assert!(p.claude.result_seen && p.claude.resume_at.is_some());
        p.claude.resume_at = Instant::now().checked_sub(Duration::from_millis(1));
        let tick = replay(
            &mut p,
            &[json!({"type":"system","subtype":"status","status":"idle"})],
        );
        let dones = tick.iter().flatten().filter(|e| **e == Event::Done).count();
        assert_eq!(dones, 1);
        assert!(p.done);

        // A single completion still ends at its wake's result.
        let mut p = protocol(Kind::Claude);
        let steps = replay(
            &mut p,
            &[
                init(),
                started_background("a", "ta", "local_bash"),
                result("started"),
                ended("a"),
                init(),
                result("a done"),
            ],
        );
        assert_eq!(done_steps(&steps), vec![5]);
    }

    /// One list frame drops two tasks before their own end frames: each is a
    /// completion with its own wake, and the end frames that follow count none
    /// of them again.
    #[test]
    fn claude_list_dropping_two_tasks_counts_a_wake_per_task() {
        let start = || {
            vec![
                init(),
                started_background("a", "ta", "local_bash"),
                started_background("b", "tb", "local_bash"),
                result("started"),
            ]
        };
        for late_end_frames in [false, true] {
            let mut p = protocol(Kind::Claude);
            let mut frames = start();
            frames.push(list(json!([])));
            if late_end_frames {
                frames.extend([ended("a"), ended("b"), notified("a"), notified("b")]);
            }
            frames.extend([init(), say("a done"), result("a done")]);
            let steps = replay(&mut p, &frames);
            assert!(
                done_steps(&steps).is_empty() && !p.done,
                "late_end_frames={late_end_frames}: the first wake's result ended the turn"
            );
            frames = vec![init(), say("b done"), result("b done")];
            let steps = replay(&mut p, &frames);
            assert_eq!(
                done_steps(&steps),
                vec![2],
                "late_end_frames={late_end_frames}"
            );
            assert!(p.done);
        }
    }

    #[test]
    fn claude_completion_without_a_wake_closes_the_turn_once_after_the_window() {
        let mut p = protocol(Kind::Claude);
        let steps = replay(
            &mut p,
            &[
                init(),
                started_background("t", "tool", "local_bash"),
                result("started"),
                ended("t"),
                notified("t"),
                list(json!([])),
            ],
        );
        assert!(done_steps(&steps).is_empty());
        let mut idle = Vec::new();
        expire_wake(&mut p);
        for _ in 0..3 {
            idle.push(p.lifecycle_tick(Instant::now(), &mut Vec::new()).unwrap());
        }
        assert_eq!(done_steps(&idle), vec![0]);
        // The turn's end clears the yield ahead of `Done`.
        assert_eq!(yields(&steps), vec![(2, true)]);
        assert_eq!(idle[0], vec![Event::Yielded(false), Event::Done]);
    }

    #[test]
    fn claude_result_that_ends_the_turn_never_reports_a_yield() {
        let mut p = protocol(Kind::Claude);
        let steps = replay(&mut p, &[init(), requesting(), say("hi"), result("hi")]);
        assert_eq!(done_steps(&steps), vec![3]);
        assert!(yields(&steps).is_empty());
    }

    #[test]
    fn claude_background_list_shows_only_session_background_tasks() {
        let mut p = protocol(Kind::Claude);
        let steps = replay(
            &mut p,
            &[
                // A main-thread foreground tool and a subagent's own command.
                json!({"type":"system","subtype":"task_started","task_id":"fg","tool_use_id":"x",
                    "description":"fg","is_backgrounded":false,"task_type":"local_bash"}),
                json!({"type":"system","subtype":"task_started","task_id":"own","tool_use_id":"y",
                    "owned_by_subagent":true,"description":"own","is_backgrounded":true,
                    "task_type":"local_bash"}),
                list(json!([])),
                // Backgrounded later by a patch.
                json!({"type":"system","subtype":"task_updated","task_id":"fg",
                    "patch":{"is_backgrounded":true}}),
                list(json!([row("fg", "local_bash")])),
            ],
        );
        assert_eq!(lists(&steps), vec![vec!["fg"]]);
        assert!(!p.activities.claude_background.contains_key("own"));
    }
}
