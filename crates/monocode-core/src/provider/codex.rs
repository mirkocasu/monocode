//! Codex `app-server` JSON-RPC.
use super::*;

#[derive(Default)]
pub(super) struct State {
    pub active_turn: Option<String>,
    /// The turn a warm process ran before this one; its late frames are
    /// dropped.
    pub previous_turn: Option<String>,
    pub usage_total: u64,
    /// Answers to async questions sent through `turn/steer`, by request id,
    /// kept until Codex accepts them.
    pub async_answers: HashMap<String, (Value, QuestionReply, Value, crate::agent::Question)>,
}

pub(super) fn initialize_params() -> Value {
    json!({"clientInfo":{"name":"monocode_native","title":"MonoCode Native","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}})
}

pub(super) fn initialized() -> Value {
    json!({"method":"initialized"})
}

/// A Mono's conversations live in the Mono's own Codex home, so every Codex
/// process that touches one of its threads must start there.
pub(super) fn use_mono_home(command: &mut Command, request: &Request) -> Result<(), String> {
    let Some(mono) = &request.settings.mono else {
        return Ok(());
    };
    if let Some(home) = crate::mono::codex_home(&mono.root, &request.settings.account.id)? {
        let sqlite_home = serde_json::to_string(&home).map_err(|e| e.to_string())?;
        command
            .env("CODEX_HOME", &home)
            .env("CODEX_SQLITE_HOME", &home)
            .args(["-c", &format!("sqlite_home={sqlite_home}")]);
    }
    Ok(())
}

/// Codex asks for the client's clock at any time, even before `thread/start`
/// has replied. Answers `v` when it is that request.
pub(super) fn answer_clock(v: &Value, stdin: &mut impl Write) -> Result<bool, String> {
    if v["method"] != "currentTime/read" || v.get("id").is_none() {
        return Ok(false);
    }
    write_json(
        stdin,
        json!({"id":v["id"],"result":{"currentTimeAt":crate::time::now_ms()/1000}}),
    )?;
    Ok(true)
}

impl Protocol {
    /// Frames Codex answers before the turn sees them: the clock, late frames
    /// of the previous turn, and replies to the host's own requests.
    pub(super) fn codex_intercept(
        &mut self,
        v: &Value,
        stdin: &mut impl Write,
    ) -> Result<Option<Vec<Event>>, String> {
        if answer_clock(v, stdin)? {
            return Ok(Some(Vec::new()));
        }
        let turn = v["params"]["turnId"]
            .as_str()
            .or_else(|| v["params"]["turn"]["id"].as_str());
        if turn.is_some() && turn == self.codex.previous_turn.as_deref() {
            return Ok(Some(Vec::new()));
        }
        if let Some(id) = v["id"].as_str() {
            if let Some((wire, kind, request, question)) = self.codex.async_answers.remove(id) {
                if let Some(error) = v.get("error").filter(|e| !e.is_null()) {
                    let message = codex_error(error, "Could not send your answer to Codex");
                    self.questions
                        .insert(question.id.clone(), (wire, kind, request, question.clone()));
                    self.visible_question = Some(question.id.clone());
                    return Ok(Some(vec![
                        Event::Status(message),
                        Event::Question(question),
                    ]));
                }
                return Ok(Some(vec![Event::QuestionResolved(question.id)]));
            }
            if id.starts_with("native-answer-") || id.starts_with("native-interrupt-") {
                return Ok(Some(Vec::new()));
            }
        }
        let method = v["method"].as_str().unwrap_or("");
        if self.codex.previous_turn.is_some()
            && self.codex.active_turn.is_none()
            && method != "turn/started"
            && (method.starts_with("item/") || method.starts_with("turn/") || method == "error")
        {
            return Ok(Some(Vec::new()));
        }
        Ok(None)
    }

    /// Records the thread and turn ids; returns the turn id when it is new.
    pub(super) fn codex_started_turn(&mut self, v: &Value) -> Option<String> {
        let mut started_turn = None;
        if v["id"] == 2 {
            if let Some(id) = v["result"]["thread"]["id"].as_str() {
                self.request.provider_id = Some(id.into());
            }
        }
        if v["method"] == "turn/started" || v["id"] == 3 {
            let turn = if v["id"] == 3 {
                &v["result"]["turn"]
            } else {
                &v["params"]["turn"]
            };
            if let Some(id) = turn["id"].as_str() {
                if self.codex.active_turn.as_deref() != Some(id) {
                    started_turn = Some(id.to_owned());
                }
                self.codex.active_turn = Some(id.into());
            }
        }
        started_turn
    }

    pub(super) fn codex_frame(
        &mut self,
        v: Value,
        mut events: Vec<Event>,
        stdin: &mut impl Write,
    ) -> Result<Vec<Event>, String> {
        self.codex_async_questions(&v, &mut events, stdin)?;
        if let Some(error) = v.get("error").filter(|e| !e.is_null()) {
            let message = codex_error(error, "RPC request failed");
            if v["id"] == 2
                && self.request.provider_id.is_some()
                && lifecycle::recoverable_codex_resume(&message)
            {
                if self.request.settings.mono.is_some() {
                    return Err("The saved Mono Codex context could not be resumed. Retry to keep its saved context.".into());
                }
                self.request.provider_id = None;
                return self.frame(json!({"id":1,"result":{}}), stdin);
            }
            return Err(message);
        }
        match v["id"].as_u64() {
            Some(1) if v.get("result").is_some() => {
                if !self.initialized {
                    write_json(stdin, codex::initialized())?;
                    self.initialized = true;
                }
                let (policy, sandbox, sandbox_policy, reviewer) = self.codex_access(false);
                let mut params = json!({"cwd":self.request.cwd,"approvalPolicy":policy,"sandbox":sandbox,"sandboxPolicy":sandbox_policy,"approvalsReviewer":reviewer,
                    "developerInstructions":format!("You are the coding agent in Monocode. Use the available tools to inspect and work in the supplied cwd. Do not ask the user to paste files or git output you can inspect yourself. Respect the selected access policy and request approval when required. {}", if self.request.settings.plan { "This is a planning turn: inspect and propose a plan without changing files." } else { "" })});
                if let Some(instructions) =
                    crate::visual_bridge::instructions(&self.request.settings.environment, false)
                {
                    params["developerInstructions"] = format!(
                        "{}\n\n{instructions}",
                        params["developerInstructions"].as_str().unwrap_or_default()
                    )
                    .into();
                }
                if let Some(mono) = self
                    .request
                    .settings
                    .mono
                    .as_ref()
                    .filter(|_| !self.request.settings.text_only)
                {
                    params["developerInstructions"] = format!(
                        "{}\n\n{}",
                        params["developerInstructions"].as_str().unwrap_or_default(),
                        crate::mono::instructions(&mono.mono, &mono.executable)
                    )
                    .into();
                }
                if self.request.settings.text_only {
                    params["ephemeral"] = true.into();
                    params["developerInstructions"] = "Answer the supplied text request directly. Do not call tools or inspect the workspace.".into();
                }
                if let Some(model) = &self.request.model {
                    params["model"] = model.clone().into();
                }
                if let Some(tier) = self.codex_service_tier() {
                    params["serviceTier"] = tier.into();
                }
                let method = if let Some(id) = &self.request.provider_id {
                    params["threadId"] = id.clone().into();
                    // The app already owns its transcript. Resume the
                    // provider context without serializing its history.
                    params["excludeTurns"] = true.into();
                    "thread/resume"
                } else {
                    "thread/start"
                };
                write_json(stdin, json!({"id":2,"method":method,"params":params}))?;
            }
            Some(2) if v.get("result").is_some() => {
                let id = v["result"]["thread"]["id"]
                    .as_str()
                    .ok_or("Codex returned no thread id")?;
                events.push(Event::SessionId(id.into()));
                if let Some(model) = v["result"]["model"].as_str() {
                    events.push(Event::Model(model.into()));
                }
                if self.operation == Operation::Compact {
                    write_json(
                        stdin,
                        json!({"id":3,"method":"thread/compact/start","params":{"threadId":id}}),
                    )?;
                    return Ok(events);
                }
                let (policy, _, sandbox, reviewer) = self.codex_access(self.request.settings.plan);
                let mut params = json!({"threadId":id,"input":self.request.codex_input(),
                    "approvalPolicy":policy,"sandboxPolicy":sandbox,"approvalsReviewer":reviewer});
                if let Some(effort) = &self.request.settings.effort {
                    params["effort"] = effort.clone().into();
                }
                if let Some(tier) =
                    self.codex_service_tier()
                        .or(self.request.settings.fast.then_some("fast"))
                {
                    params["serviceTier"] = tier.into();
                }
                if let Some(model) = self
                    .request
                    .model
                    .as_deref()
                    .or_else(|| v["result"]["model"].as_str())
                {
                    params["collaborationMode"] = json!({"mode": if self.request.settings.plan { "plan" } else { "default" }, "settings":{"model":model,"reasoning_effort":self.request.settings.effort,"developer_instructions":null}});
                }
                if let Some(model) = &self.request.model {
                    params["model"] = model.clone().into();
                }
                write_json(stdin, json!({"id":3,"method":"turn/start","params":params}))?;
            }
            _ => {}
        }
        let p = &v["params"];
        match v["method"].as_str().unwrap_or("") {
            "thread/tokenUsage/updated" => {
                let usage = &p["tokenUsage"];
                events.push(Event::Context {
                    used: usage["last"]["totalTokens"].as_u64(),
                    window: usage["modelContextWindow"].as_u64().filter(|w| *w > 0),
                });
                let total = usage["total"]["totalTokens"].as_u64().unwrap_or(0);
                if usage["last"].is_object() && (total == 0 || total != self.codex.usage_total) {
                    self.codex.usage_total = total;
                    let last = &usage["last"];
                    self.metrics.input_tokens += last["inputTokens"].as_u64().unwrap_or(0);
                    self.metrics.output_tokens += last["outputTokens"].as_u64().unwrap_or(0);
                    self.metrics.cache_read_tokens +=
                        last["cachedInputTokens"].as_u64().unwrap_or(0);
                    self.metrics.cache_write_tokens +=
                        last["cacheWriteInputTokens"].as_u64().unwrap_or(0);
                    if (last.get("cachedInputTokens").is_some()
                        || last.get("cacheWriteInputTokens").is_some())
                        && self.metrics.input_tokens > 0
                    {
                        self.metrics.cache_hit_percent = Some(
                            self.metrics.cache_read_tokens as f64
                                / (self.metrics.input_tokens + self.metrics.cache_write_tokens)
                                    as f64
                                * 100.,
                        );
                    }
                    if self.metrics.reported() {
                        events.push(Event::Metrics(self.metrics));
                    }
                }
            }
            "item/agentMessage/delta" => {
                self.text(
                    p["itemId"].as_str().unwrap_or("assistant"),
                    p["delta"].as_str().unwrap_or(""),
                    false,
                    &mut events,
                );
            }
            "item/completed" if p["item"]["type"] == "agentMessage" => {
                self.text(
                    p["item"]["id"].as_str().unwrap_or("assistant"),
                    p["item"]["text"].as_str().unwrap_or(""),
                    true,
                    &mut events,
                );
            }
            "item/started" if p["item"]["type"] == "agentMessage" => {}
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                events.push(Event::Reasoning(p["delta"].as_str().unwrap_or("").into()));
                events.push(Event::Status("Thinking…".into()));
            }
            "item/started" | "item/completed" => {
                self.codex_tool(&p["item"], v["method"] == "item/completed", &mut events)
            }
            "thread/compacted" if self.active_compaction.is_some() => {
                self.compaction(None, ToolState::Completed, &mut events);
            }
            "item/commandExecution/outputDelta" => {
                let id = p["itemId"].as_str().unwrap_or("");
                let tool = self
                    .tools
                    .entry(id.into())
                    .or_insert_with(|| ToolCall::new(id, "commandExecution"));
                tool.append_output(p["delta"].as_str().unwrap_or(""));
                events.push(Event::Tool(tool.clone()));
            }
            "turn/completed" | "turn/aborted" => {
                let status = p["turn"]["status"].as_str().unwrap_or("completed");
                if status == "failed" {
                    return Err(codex_error(&p["turn"]["error"], "Codex turn failed"));
                }
                let interrupted = matches!(status, "interrupted" | "cancelled" | "canceled")
                    || v["method"] == "turn/aborted";
                for item in p["turn"]["items"].as_array().into_iter().flatten() {
                    if interrupted && item["type"] == "contextCompaction" {
                        // An aborted turn can include its unfinished
                        // compaction item in the final snapshot.
                        continue;
                    }
                    self.codex_tool(item, true, &mut events);
                }
                if interrupted {
                    for tool in self
                        .tools
                        .values_mut()
                        .filter(|tool| tool.state == ToolState::Running)
                    {
                        tool.state = ToolState::Cancelled;
                        events.push(Event::Tool(tool.clone()));
                    }
                }
                events.push(Event::Done);
                self.done = true;
            }
            "error" if p["willRetry"] != true => {
                return Err(codex_error(&p["error"], "Codex stream error"));
            }
            "error" => {
                events.push(Event::Status(codex_error(
                    &p["error"],
                    "Codex is reconnecting…",
                )));
            }
            "mcpServer/elicitation/request" => {
                self.codex_elicitation(v["id"].clone(), p.clone(), &mut events, stdin)?
            }
            "item/tool/requestUserInput" => self.question(
                v["id"].clone(),
                QuestionReply::Codex,
                p.clone(),
                &mut events,
                stdin,
            )?,
            method
                if v.get("id").is_some()
                    && (method.ends_with("/requestApproval")
                        || matches!(method, "execCommandApproval" | "applyPatchApproval")) =>
            {
                let detail = p["command"]
                    .as_str()
                    .or(p["reason"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_default();
                self.approval(
                    v["id"].clone(),
                    ApprovalReply::Codex(CodexApproval::from_method(method)),
                    p.clone(),
                    detail,
                    stdin,
                    &mut events,
                )?;
            }
            method if v.get("id").is_some() && !method.is_empty() => {
                // No approval UX in this gate: resolve every server request promptly.
                write_json(
                    stdin,
                    json!({"id":v["id"],"error":{"code":-32601,"message":format!("Unsupported method: {method}")}}),
                )?;
                events.push(Event::Status(format!(
                    "Unsupported Codex request: {method}"
                )));
            }
            _ => {}
        }
        Ok(events)
    }

    pub(super) fn codex_tool(&mut self, item: &Value, completed: bool, events: &mut Vec<Event>) {
        let name = item["type"].as_str().unwrap_or("");
        if name == "contextCompaction" {
            self.compaction(
                item["id"].as_str(),
                if completed {
                    ToolState::Completed
                } else {
                    ToolState::Running
                },
                events,
            );
            return;
        }
        if !matches!(
            name,
            "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch" | "dynamicToolCall"
        ) {
            return;
        }
        let id = item["id"].as_str().unwrap_or("");
        let tool = self
            .tools
            .entry(id.into())
            .or_insert_with(|| ToolCall::new(id, name));
        tool.name = item["tool"].as_str().unwrap_or(name).to_owned();
        if name == "mcpToolCall" {
            tool.name = format!("{}:{}", item["server"].as_str().unwrap_or("mcp"), tool.name);
        }
        let previous_input = tool.input.clone();
        tool.input = item["command"]
            .as_str()
            .or_else(|| item["query"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                serde_json::to_string_pretty(
                    item.get("arguments")
                        .or_else(|| item.get("changes"))
                        .unwrap_or(&Value::Null),
                )
                .unwrap_or_default()
            });
        if name == "commandExecution" {
            // Keep argv and parsed provider metadata intact. Presentation unwraps
            // recognized launchers without changing the recorded execution.
            let previous = serde_json::from_str::<Value>(&previous_input).ok();
            let mut input = previous
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            for field in [
                "command",
                "commandActions",
                "parsed_cmd",
                "parsedCmd",
                "cwd",
                "exitCode",
                "durationMs",
            ] {
                if let Some(value) = item.get(field) {
                    input[field] = value.clone();
                }
            }
            tool.input = input.to_string();
        }
        if let Some(changes) = item["changes"].as_array().filter(|_| name == "fileChange") {
            tool.input = json!({
                "path": changes.first().and_then(|c| c["path"].as_str()).unwrap_or("Files"),
                "paths": changes.iter().filter_map(|c| c["path"].as_str()).collect::<Vec<_>>(),
            })
            .to_string();
            tool.output = changes
                .iter()
                .map(|c| {
                    format!(
                        "{}\n{}",
                        c["path"].as_str().unwrap_or(""),
                        c["diff"].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
                .into();
        }
        if let Some(output) = item["aggregatedOutput"]
            .as_str()
            .or_else(|| item["output"].as_str())
        {
            tool.output = output.into();
        } else if let Some(result) = item.get("result") {
            tool.output = serde_json::to_string_pretty(result)
                .unwrap_or_default()
                .into();
        }
        let status =
            item["status"]
                .as_str()
                .unwrap_or(if completed { "completed" } else { "inProgress" });
        tool.state = ToolState::from_status(status).unwrap_or(ToolState::Running);
        if item["exitCode"].as_i64().is_some_and(|code| code != 0) {
            tool.state = ToolState::Failed;
        }
        events.push(Event::Tool(tool.clone()));
    }
}
