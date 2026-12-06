//! Claude Code `stream-json` with its control protocol.
use super::*;

#[derive(Default)]
pub(super) struct State {
    pub prompt_sent: bool,
    pub result_seen: bool,
    pub usage_limit: Option<crate::usage::Limit>,
    pub resume_at: Option<Instant>,
    pub message: usize,
    /// Streaming tool id and its partial input JSON, by content block index.
    pub tools: HashMap<u64, (String, PartialObject)>,
    pub blocks: super::shown::Blocks,
}

/// A JSON object that arrives in pieces. It notices where the object closes
/// from the pieces alone, so a large input is parsed once, not once per piece.
#[derive(Default)]
pub(super) struct PartialObject {
    text: String,
    depth: usize,
    in_string: bool,
    escaped: bool,
}

impl PartialObject {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// True when `piece` leaves the object closed.
    fn push(&mut self, piece: &str) -> bool {
        for byte in piece.bytes() {
            if self.in_string {
                match (self.escaped, byte) {
                    (true, _) => self.escaped = false,
                    (false, b'\\') => self.escaped = true,
                    (false, b'"') => self.in_string = false,
                    _ => {}
                }
            } else {
                match byte {
                    b'"' => self.in_string = true,
                    b'{' | b'[' => self.depth += 1,
                    b'}' | b']' => self.depth = self.depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
        self.text.push_str(piece);
        self.depth == 0 && !self.in_string && self.text.trim_start().starts_with('{')
    }
}

/// The `--effort` level the CLI accepts for `model`: the listed models take
/// `max` in place of `xhigh`, and Sonnet 4.6 takes `high` in place of `max`.
pub(super) fn effort<'a>(model: Option<&str>, effort: &'a str) -> &'a str {
    const MAX_IS_TOP: [&str; 8] = [
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "claude-opus-4-5",
        "claude-haiku-4-5",
        "claude-opus-4-1",
        "claude-opus-4-0",
        "claude-sonnet-4-0",
        "claude-sonnet-4-5",
    ];
    match effort {
        "ultracode" => "xhigh",
        "xhigh" if model.is_some_and(|model| MAX_IS_TOP.contains(&model)) => "max",
        "max" if model == Some("claude-sonnet-4-6") => "high",
        effort => effort,
    }
}

/// The `--model` argument; the 1M context window is a suffix on the id.
pub(super) fn model(model: &str, settings: &Settings) -> String {
    let long = settings
        .model_settings
        .get("context")
        .is_some_and(|value| value == "1m");
    if long && !model.ends_with("[1m]") {
        format!("{model}[1m]")
    } else {
        model.to_owned()
    }
}

impl Protocol {
    /// Control frames answered before the turn sees them, and the start of a
    /// new message after a result.
    pub(super) fn claude_intercept(
        &mut self,
        v: &Value,
        stdin: &mut impl Write,
    ) -> Result<Option<Vec<Event>>, String> {
        if v["type"] == "control_cancel_request" {
            let id = v["request_id"].to_string();
            let mut events = Vec::new();
            if self.approvals.remove(&id).is_some() {
                events.push(Event::ApprovalResolved(id.clone()));
            }
            if self.questions.remove(&id).is_some() {
                if self.visible_question.as_deref() == Some(id.as_str()) {
                    self.visible_question = None;
                }
                events.push(Event::QuestionResolved(id));
                events.extend(self.show_next_question());
            }
            return Ok(Some(events));
        }
        if v["type"] == "control_response"
            || (v["type"] == "system"
                && matches!(v["subtype"].as_str(), Some("init" | "initialized")))
        {
            self.claude_prompt(stdin)?;
        }
        let starts_message = v["parent_tool_use_id"].is_null()
            && (v["type"] == "assistant"
                || (v["type"] == "stream_event" && v["event"]["type"] == "message_start")
                || (v["type"] == "system" && v["subtype"] == "init"));
        if starts_message && self.claude.result_seen {
            self.claude.result_seen = false;
            self.claude.resume_at = None;
            self.end_answer();
        }
        Ok(None)
    }

    pub(super) fn claude_system(&mut self, v: &Value, events: &mut Vec<Event>) {
        if v["type"] != "system" {
            return;
        }
        if v["subtype"] == "init" {
            self.follow_up_ready = true;
        }
        if v["status"] == "compacting" {
            self.compaction(None, ToolState::Running, events);
        } else if v["subtype"]
            .as_str()
            .is_some_and(|subtype| subtype.starts_with("compact"))
        {
            self.compaction(None, ToolState::Completed, events);
        }
    }

    pub(super) fn claude_frame(
        &mut self,
        v: Value,
        mut events: Vec<Event>,
        stdin: &mut impl Write,
    ) -> Result<Vec<Event>, String> {
        if self.operation == Operation::Compact
            && v["type"] == "system"
            && v["subtype"]
                .as_str()
                .is_some_and(|s| s.starts_with("compact"))
        {
            self.compact_confirmed = true;
        }
        if let Some(id) = v["session_id"].as_str() {
            events.push(Event::SessionId(id.into()));
        }
        if let Some(model) = v["model"].as_str().filter(|_| v["type"] == "system") {
            events.push(Event::Model(model.into()));
        }
        match v["type"].as_str().unwrap_or("") {
            "rate_limit_event" if v["parent_tool_use_id"].is_null() => {
                self.claude.usage_limit =
                    crate::usage::Limit::from_claude_info(&v["rate_limit_info"]);
            }
            "stream_event" => {
                let e = &v["event"];
                if e["type"] == "message_start" {
                    self.claude.message += 1;
                    self.claude.tools.clear();
                    self.claude.blocks.clear();
                }
                if e["type"] == "content_block_start" && e["content_block"]["type"] == "tool_use" {
                    let block = &e["content_block"];
                    let id = block["id"].as_str().unwrap_or("");
                    let tool = ToolCall::new(id, block["name"].as_str().unwrap_or("Tool"));
                    self.claude.tools.insert(
                        e["index"].as_u64().unwrap_or(0),
                        (id.into(), PartialObject::new()),
                    );
                    self.tools.insert(id.into(), tool.clone());
                    events.push(Event::Tool(tool));
                }
                if e["type"] == "content_block_delta" && e["delta"]["type"] == "input_json_delta" {
                    // Keep the last input that parses; a half-streamed object
                    // is not shown.
                    if let Some((id, partial)) =
                        self.claude.tools.get_mut(&e["index"].as_u64().unwrap_or(0))
                    {
                        let closed =
                            partial.push(e["delta"]["partial_json"].as_str().unwrap_or(""));
                        let parsed = closed
                            && serde_json::from_str::<Value>(&partial.text)
                                .is_ok_and(|value| value.is_object());
                        if let Some(tool) = self.tools.get_mut(id.as_str()).filter(|_| parsed) {
                            tool.input = partial.text.clone();
                            events.push(Event::Tool(tool.clone()));
                        }
                    }
                }
                if e["type"] == "content_block_delta" && e["delta"]["type"] == "thinking_delta" {
                    events.push(Event::Reasoning(
                        e["delta"]["thinking"].as_str().unwrap_or("").into(),
                    ));
                }
                if e["type"] == "content_block_delta" && e["delta"]["type"] == "text_delta" {
                    let text = e["delta"]["text"].as_str().unwrap_or("");
                    self.claude
                        .blocks
                        .stream(e["index"].as_u64().unwrap_or(0), text);
                    self.text(&self.claude.message.to_string(), text, false, &mut events);
                }
            }
            "assistant" => {
                if let Some(error) = v["error"].as_str() {
                    return Err(self.claude_error(error, &v));
                }
                if v["parent_tool_use_id"].is_null() {
                    if let Some(used) = crate::context::claude_used(&v["message"]["usage"]) {
                        events.push(Event::Context {
                            used: Some(used),
                            window: None,
                        });
                    }
                }
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_use" {
                        let id = block["id"].as_str().unwrap_or("");
                        let tool = self.tools.entry(id.into()).or_insert_with(|| {
                            ToolCall::new(id, block["name"].as_str().unwrap_or("Tool"))
                        });
                        tool.input =
                            serde_json::to_string_pretty(&block["input"]).unwrap_or_default();
                        tool.refresh_agent_input();
                        events.push(Event::Tool(tool.clone()));
                    }
                }
                // Claude Code sends one frame per content block, so a frame's
                // text can sit in the middle of what the stream already gave.
                let key = self.claude.message.to_string();
                for text in v["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                {
                    if !text.is_empty() && !self.claude.blocks.contains(text) {
                        self.text(&key, text, true, &mut events);
                        self.claude.blocks.frame(text);
                    }
                }
            }
            "user" => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        // A background Agent's launch receipt is not its final report.
                        if block["is_error"] != true
                            && block["tool_use_id"]
                                .as_str()
                                .is_some_and(|id| self.activities.background_calls.contains(id))
                        {
                            continue;
                        }
                        if let Some(tool) = block["tool_use_id"]
                            .as_str()
                            .and_then(|id| self.tools.get_mut(id))
                        {
                            tool.output = block["content"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    block["content"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(|b| b["text"].as_str())
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                })
                                .into();
                            tool.state = if block["is_error"] == true {
                                ToolState::Failed
                            } else {
                                ToolState::Completed
                            };
                            events.push(Event::Tool(tool.clone()));
                        }
                    }
                }
            }
            "result" if claude_turn_result(&v) => {
                if self.operation == Operation::Compact
                    && !self.compact_confirmed
                    && v["is_error"] != true
                {
                    return Err("Claude Code did not confirm context compaction".into());
                }
                let usage = &v["usage"];
                let input = usage["input_tokens"].as_u64().unwrap_or(0);
                let output = usage["output_tokens"].as_u64().unwrap_or(0);
                let read = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
                let write = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                let metrics = TurnMetrics {
                    input_tokens: input,
                    output_tokens: output,
                    cache_read_tokens: read,
                    cache_write_tokens: write,
                    cache_hit_percent: ((usage.get("cache_read_input_tokens").is_some()
                        || usage.get("cache_creation_input_tokens").is_some())
                        && input + read + write > 0)
                        .then(|| read as f64 / (input + read + write) as f64 * 100.),
                };
                if metrics.reported() {
                    events.push(Event::Metrics(metrics));
                }
                let last = v["usage"]["iterations"]
                    .as_array()
                    .and_then(|iterations| iterations.last())
                    .unwrap_or(&v["usage"]);
                let used = crate::context::claude_used(last);
                let window = v["modelUsage"]
                    .as_object()
                    .into_iter()
                    .flat_map(|models| models.values())
                    .filter_map(|model| model["contextWindow"].as_u64())
                    .filter(|w| *w > 0)
                    .max();
                if used.is_some() || window.is_some() {
                    events.push(Event::Context { used, window });
                }
                if v["is_error"] == true {
                    let error = v["result"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v["errors"].to_string());
                    return Err(self.claude_error(&error, &v));
                }
                // Some versions omit partial/assistant frames in simple turns.
                if !self.begun {
                    self.text(
                        &self.claude.message.to_string(),
                        v["result"].as_str().unwrap_or(""),
                        true,
                        &mut events,
                    );
                }
                self.claude.result_seen = true;
                if self.activities.claude_background.is_empty()
                    && self.activities.claude_pending.is_empty()
                    && self.claude.resume_at.is_none()
                {
                    events.push(Event::Done);
                    self.done = true;
                } else {
                    events.push(Event::Status("Waiting for background tasks…".into()));
                }
            }
            // A limit reported for the replay must not carry over to the real turn.
            "result" => self.claude.usage_limit = None,
            "control_request" => {
                let request = &v["request"];
                if request["subtype"] == "can_use_tool" {
                    if request["tool_name"] == "AskUserQuestion" {
                        self.question(
                            v["request_id"].clone(),
                            QuestionReply::Claude,
                            request.clone(),
                            &mut events,
                            stdin,
                        )?;
                        return Ok(events);
                    }
                    let detail =
                        serde_json::to_string_pretty(&request["input"]).unwrap_or_default();
                    self.approval(
                        v["request_id"].clone(),
                        ApprovalReply::Claude,
                        request.clone(),
                        detail,
                        stdin,
                        &mut events,
                    )?;
                } else {
                    write_json(
                        stdin,
                        json!({"type":"control_response","response":{"subtype":"error","request_id":v["request_id"],"error":"Unsupported host request"}}),
                    )?;
                }
            }
            _ => {}
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_is_reported_closed_only_by_the_piece_that_ends_it() {
        let pieces = [
            r#"{"content": "a } "#,
            r#"and a \" quote"#,
            r#"", "nested": {"list": [1, 2"#,
            "]}",
            "}",
        ];
        let mut input = PartialObject::new();
        let closed: Vec<bool> = pieces.iter().map(|piece| input.push(piece)).collect();
        assert_eq!(closed, [false, false, false, false, true]);
        assert!(serde_json::from_str::<Value>(&input.text).is_ok());
    }
}
