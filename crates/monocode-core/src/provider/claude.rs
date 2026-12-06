//! Claude Code `stream-json` with its control protocol.
use super::*;

#[derive(Default)]
pub(super) struct State {
    pub prompt_sent: bool,
    pub result_seen: bool,
    pub context_compacted: bool,
    pub assistant_context_seen: bool,
    pub main_model: Option<String>,
    /// Newly generated `--session-id` held until Claude initializes so a failed
    /// startup never persists a poisoned session id.
    pub pending_session_id: Option<String>,
    /// Mid-turn steered user messages sent before the current query emitted its
    /// `result`; each arms the follow-up window when the earlier result arrives.
    pub pending_steers: usize,
    /// A backgrounded task sent its `task_notification` before the parent turn
    /// emitted `result`; arm the self-wake window when that `result` arrives.
    pub background_notified: bool,
    pub usage_limit: Option<crate::usage::Limit>,
    pub resume_at: Option<Instant>,
    pub message: usize,
    /// Streaming tool id and its partial input JSON, by content block index.
    pub tools: HashMap<u64, (String, PartialObject)>,
    pub blocks: super::shown::Blocks,
    /// A `system/api_retry` status is currently showing for the active request.
    pub api_retrying: bool,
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
        if v["type"] == "control_response" {
            if v["response"]["request_id"] == "native-init" && v["response"]["subtype"] == "error" {
                let message = v["response"]["error"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Claude Code failed to initialize");
                return Err(message.to_owned());
            }
            self.initialized = true;
            self.claude_prompt(stdin)?;
        } else if v["type"] == "system"
            && matches!(v["subtype"].as_str(), Some("init" | "initialized"))
        {
            self.initialized = true;
            self.claude_prompt(stdin)?;
        }
        let starts_message = v["parent_tool_use_id"].is_null()
            && (v["type"] == "assistant"
                || (v["type"] == "stream_event" && v["event"]["type"] == "message_start")
                || (v["type"] == "system" && v["subtype"] == "init"));
        if starts_message && self.claude.result_seen {
            self.claude.result_seen = false;
            self.claude.resume_at = None;
            self.claude.background_notified = false;
            self.end_answer();
        }
        Ok(None)
    }

    pub(super) fn claude_system(&mut self, v: &Value, events: &mut Vec<Event>) {
        if v["type"] != "system" {
            return;
        }
        if let Some(status) = api_retry_status_text(v) {
            self.claude.api_retrying = true;
            events.push(Event::Status(status));
            return;
        }
        if v["subtype"] == "init" {
            self.follow_up_ready = true;
            if v["parent_tool_use_id"].is_null() {
                if let Some(model) = v["model"].as_str().filter(|m| !m.trim().is_empty()) {
                    self.claude.main_model = Some(model.into());
                }
            }
        }
        if v["status"] == "compacting" {
            self.compaction(None, ToolState::Running, events);
        } else if v["subtype"]
            .as_str()
            .is_some_and(|subtype| subtype.starts_with("compact"))
        {
            self.compaction(None, ToolState::Completed, events);
            if v["parent_tool_use_id"].is_null() {
                if v["subtype"] == "compact_boundary" {
                    self.claude.context_compacted = true;
                }
                if let Some(used) = crate::context::claude_compacted(v) {
                    events.push(Event::Context {
                        used: Some(used),
                        window: None,
                    });
                }
            }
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
        if let Some(id) = v["session_id"].as_str().filter(|id| !id.is_empty()) {
            self.initialized = true;
            self.claude.pending_session_id = None;
            events.push(Event::SessionId(id.into()));
        } else if self.initialized {
            if let Some(id) = self.claude.pending_session_id.take() {
                events.push(Event::SessionId(id));
            }
        }
        if let Some(model) = v["model"].as_str().filter(|_| v["type"] == "system") {
            events.push(Event::Model(model.into()));
        }
        let frame_type = v["type"].as_str().unwrap_or("");
        // Any output or terminal frame means the retried request moved on.
        if self.claude.api_retrying
            && !matches!(
                frame_type,
                "system" | "rate_limit_event" | "control_response"
            )
        {
            self.claude.api_retrying = false;
            if frame_type != "result" {
                events.push(Event::Status("Working…".into()));
            }
        }
        match frame_type {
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
                self.initialized = true;
                if let Some(id) = self.claude.pending_session_id.take() {
                    events.push(Event::SessionId(id));
                }
                if v["parent_tool_use_id"].is_null() {
                    if let Some(model) = v["message"]["model"]
                        .as_str()
                        .filter(|model| !model.trim().is_empty())
                    {
                        self.claude.main_model = Some(model.into());
                    }
                    let usage = &v["message"]["usage"];
                    let level = usage["iterations"]
                        .as_array()
                        .and_then(|iterations| iterations.last())
                        .unwrap_or(usage);
                    if let Some(used) = crate::context::claude_used(level) {
                        self.claude.context_compacted = false;
                        self.claude.assistant_context_seen = true;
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
                        if let Some(tool_use_id) = block["tool_use_id"].as_str() {
                            self.clear_claude_tool_tasks(tool_use_id, block["is_error"] == true);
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
                let api_duration_ms = v["duration_api_ms"].as_u64().filter(|&ms| ms > 0);
                let metrics = TurnMetrics {
                    input_tokens: input,
                    output_tokens: output,
                    cache_read_tokens: read,
                    cache_write_tokens: write,
                    cache_hit_percent: ((usage.get("cache_read_input_tokens").is_some()
                        || usage.get("cache_creation_input_tokens").is_some())
                        && input + read + write > 0)
                        .then(|| read as f64 / (input + read + write) as f64 * 100.),
                    api_duration_ms,
                };
                if metrics.reported() {
                    events.push(Event::Metrics(metrics));
                }
                // `usage` sums every request of the turn, so only the last
                // iteration is a level. Without one, a turn that ran several
                // requests would report its total and pin the meter near 100%
                // for the rest of the session.
                //
                // A boundary without a newer assistant reading makes result
                // usage the summarizer's pre-compaction request.
                let iterations = v["usage"]["iterations"].as_array();
                let empty_iterations = iterations.is_some_and(Vec::is_empty);
                let level = iterations
                    .and_then(|iterations| iterations.last())
                    .or_else(|| {
                        let requests = v["num_turns"].as_u64();
                        let multi_request = requests.is_some_and(|count| count > 1)
                            || (empty_iterations
                                && requests.is_none()
                                && self.claude.assistant_context_seen);
                        (!multi_request).then_some(&v["usage"])
                    });
                let used = level
                    .filter(|_| {
                        self.operation != Operation::Compact && !self.claude.context_compacted
                    })
                    .and_then(crate::context::claude_used);
                self.claude.context_compacted = false;
                self.claude.assistant_context_seen = false;
                let main_model = self
                    .claude
                    .main_model
                    .as_deref()
                    .or(self.request.model.as_deref());
                let window = window_from_model_usage(&v["modelUsage"], main_model);
                if used.is_some() || window.is_some() {
                    events.push(Event::Context { used, window });
                }
                if v["is_error"] == true {
                    let error = v["result"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            v["errors"]
                                .as_array()
                                .map(|errors| {
                                    errors
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .collect::<Vec<_>>()
                                        .join("; ")
                                })
                                .filter(|s| !s.trim().is_empty())
                        })
                        .or_else(|| {
                            v["terminal_reason"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| "Claude Code returned an error".into());
                    return Err(self.claude_error(&error, &v));
                }
                self.initialized = true;
                if let Some(id) = self.claude.pending_session_id.take() {
                    events.push(Event::SessionId(id));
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
                if self.claude.pending_steers > 0 {
                    self.claude.pending_steers -= 1;
                    self.claude.resume_at = Some(Instant::now() + deadlines::CLAUDE_SELF_WAKE);
                } else if std::mem::take(&mut self.claude.background_notified) {
                    self.claude.resume_at = Some(Instant::now() + deadlines::CLAUDE_SELF_WAKE);
                }
                if self.activities.claude_background.is_empty()
                    && self.activities.claude_pending.is_empty()
                    && self.claude.resume_at.is_none()
                {
                    events.push(Event::Done);
                    self.done = true;
                } else if !self.activities.claude_background.is_empty()
                    || !self.activities.claude_pending.is_empty()
                {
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

/// Claude Code retries a failed API request itself (dropped connection, rate
/// limit, overload) and reports each attempt as `system/api_retry`. Without a
/// live status for it, minutes of backoff read as a hung turn.
fn api_retry_status_text(v: &Value) -> Option<String> {
    if v["type"] != "system" || v["subtype"] != "api_retry" {
        return None;
    }
    let attempt = v["attempt"].as_u64()?;
    let max = v["max_retries"].as_u64()?;
    let reason = api_retry_reason(v);
    let delay = v["retry_delay_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .map(crate::time::elapsed);
    Some(match delay {
        Some(delay) => format!("{reason} · retrying ({attempt}/{max}) in {delay}…"),
        None => format!("{reason} · retrying ({attempt}/{max})…"),
    })
}

fn api_retry_reason(v: &Value) -> String {
    let status = v["error_status"].as_u64();
    if v["no_response"].as_bool() == Some(true) {
        return "No response from the API".into();
    }
    if v["error"] == "overloaded" || status == Some(529) {
        return "API overloaded".into();
    }
    if v["error"] == "rate_limit" || status == Some(429) {
        return "Rate limited".into();
    }
    match status {
        None => "Connection error".into(),
        Some(code) => format!("API error {code}"),
    }
}

/// Window of the model serving the main loop.
///
/// `modelUsage` spans main loop, subagents, sidechains, and internal calls, so
/// taking `max()` lets a 1M subagent underreport a 200K parent session. Match
/// the main-loop model first, and only accept an unmatched ledger when it has a
/// single entry.
fn window_from_model_usage(model_usage: &Value, main_model: Option<&str>) -> Option<u64> {
    let windows: Vec<(&str, u64)> = model_usage
        .as_object()?
        .iter()
        .filter_map(|(key, value)| {
            let window = value["contextWindow"].as_u64().filter(|w| *w > 0)?;
            Some((key.as_str(), window))
        })
        .collect();
    if let Some(model) = main_model {
        if let Some((_, window)) = windows
            .iter()
            .find(|(key, _)| same_claude_model(key, model))
        {
            return Some(*window);
        }
    }
    (windows.len() == 1).then(|| windows[0].1)
}

/// Requests for a 1M context window carry a `[1m]` suffix that `modelUsage`
/// ledger keys omit.
fn same_claude_model(left: &str, right: &str) -> bool {
    fn bare(model: &str) -> &str {
        let trimmed = model.trim();
        trimmed
            .strip_suffix("[1m]")
            .or_else(|| trimmed.strip_suffix("[1M]"))
            .unwrap_or(trimmed)
    }
    bare(left).eq_ignore_ascii_case(bare(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_protocol() -> Protocol {
        Protocol::new(Request {
            owner: None,
            kind: Kind::Claude,
            binary: "unused".into(),
            cwd: "/tmp".into(),
            prompt: "Hello".into(),
            provider_id: None,
            model: None,
            settings: Default::default(),
            turn: Default::default(),
        })
    }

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

    #[test]
    fn multi_request_result_total_is_not_read_as_context_level() {
        let mut claude = claude_protocol();
        // Three requests summed without iterations (or with empty iterations on
        // routed models): keep only the window, never the cumulative sum.
        for usage in [
            json!({"input_tokens": 683_114}),
            json!({"input_tokens": 683_114, "iterations": []}),
        ] {
            let events = claude
                .frame(
                    json!({
                        "type": "result",
                        "num_turns": 3,
                        "usage": usage,
                        "modelUsage": {"model": {"contextWindow": 1_000_000}}
                    }),
                    &mut Vec::new(),
                )
                .unwrap();
            assert!(!events.contains(&Event::Context {
                used: Some(683_114),
                window: Some(1_000_000)
            }));
            assert!(events.contains(&Event::Context {
                used: None,
                window: Some(1_000_000)
            }));
        }

        // Even when num_turns is omitted, an empty iterations array does not
        // overwrite an accurate per-call assistant reading from the same turn.
        let mut routed = claude_protocol();
        let assistant_events = routed
            .frame(
                json!({
                    "type": "assistant",
                    "message": {
                        "model": "deepseek-v4",
                        "content": [],
                        "usage": {"input_tokens": 450_429}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let result_events = routed
            .frame(
                json!({
                    "type": "result",
                    "usage": {"input_tokens": 6_082_787, "iterations": []},
                    "modelUsage": {"deepseek-v4": {"contextWindow": 1_048_576}}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let mut merged = crate::context::Usage::default();
        for event in assistant_events.into_iter().chain(result_events) {
            if let Event::Context { used, window } = event {
                merged.merge(used, window);
            }
        }
        assert_eq!(merged.used, 450_429);
        assert_eq!(merged.window, Some(1_048_576));

        // A single request is the level itself.
        let mut one = claude_protocol();
        let events = one
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {"input_tokens": 12_000, "output_tokens": 400}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(12_400),
            window: None
        }));
    }

    #[test]
    fn compact_boundary_reports_rebuilt_size_and_result_does_not_overwrite_it() {
        for operation in [Operation::Turn, Operation::Compact] {
            for usage in [
                json!({"input_tokens": 140_000}),
                json!({"input_tokens": 140_000, "iterations": [{"input_tokens": 140_000}]}),
            ] {
                let mut claude = claude_protocol();
                claude.operation = operation;
                let mut events = claude
                    .frame(
                        json!({
                            "type": "system",
                            "subtype": "compact_boundary",
                            "compact_metadata": {
                                "trigger": "manual",
                                "pre_tokens": 149_697,
                                "post_tokens": 6_316
                            }
                        }),
                        &mut Vec::new(),
                    )
                    .unwrap();
                assert!(events.contains(&Event::Context {
                    used: Some(6_316),
                    window: None
                }));
                events.extend(
                    claude
                        .frame(
                            json!({
                                "type": "result",
                                "subtype": "success",
                                "num_turns": 1,
                                "usage": usage,
                                "modelUsage": {"model": {"contextWindow": 1_000_000}}
                            }),
                            &mut Vec::new(),
                        )
                        .unwrap(),
                );
                let mut context = crate::context::Usage::default();
                for event in events {
                    if let Event::Context { used, window } = event {
                        context.merge(used, window);
                    }
                }
                assert_eq!(context.used, 6_316);
                assert_eq!(context.window, Some(1_000_000));
            }
        }
    }

    #[test]
    fn fresh_assistant_usage_after_auto_compaction_replaces_boundary_reading() {
        let mut claude = claude_protocol();
        claude
            .frame(
                json!({
                    "type": "system",
                    "subtype": "compact_boundary",
                    "compact_metadata": {"trigger": "auto", "post_tokens": 6_316}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let assistant = claude
            .frame(
                json!({
                    "type": "assistant",
                    "message": {
                        "content": [],
                        "usage": {"input_tokens": 9_000, "output_tokens": 100}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(assistant.contains(&Event::Context {
            used: Some(9_100),
            window: None
        }));
        let result = claude
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 2,
                    "usage": {
                        "input_tokens": 149_000,
                        "iterations": [{"input_tokens": 9_000, "output_tokens": 200}]
                    },
                    "modelUsage": {"model": {"contextWindow": 1_000_000}}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(result.contains(&Event::Context {
            used: Some(9_200),
            window: Some(1_000_000)
        }));
    }

    #[test]
    fn model_usage_window_matches_main_loop_model_instead_of_subagent_max() {
        let mut claude = claude_protocol();
        claude
            .frame(
                json!({
                    "type": "assistant",
                    "message": {
                        "model": "claude-sonnet-4-6",
                        "content": [],
                        "usage": {"input_tokens": 100_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        // Subagent runs on a 1M model — must never overwrite main_model or inflate window.
        claude
            .frame(
                json!({
                    "type": "assistant",
                    "parent_tool_use_id": "agent-1",
                    "message": {
                        "model": "claude-opus-4-6",
                        "content": [],
                        "usage": {"input_tokens": 50_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let events = claude
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {"input_tokens": 100_000},
                    "modelUsage": {
                        "claude-sonnet-4-6": {"contextWindow": 200_000},
                        "claude-opus-4-6": {"contextWindow": 1_000_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(100_000),
            window: Some(200_000)
        }));

        // `[1m]` suffix on requested model still matches bare key in modelUsage.
        let mut long = claude_protocol();
        long.request.model = Some("claude-opus-4-6[1m]".into());
        let events = long
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {"input_tokens": 50_000},
                    "modelUsage": {
                        "claude-opus-4-6": {"contextWindow": 1_000_000},
                        "claude-haiku-4-5": {"contextWindow": 200_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(50_000),
            window: Some(1_000_000)
        }));

        // Ambiguous multi-model ledger with no known main model does not guess max().
        let mut unknown = claude_protocol();
        let events = unknown
            .frame(
                json!({
                    "type": "result",
                    "num_turns": 1,
                    "usage": {"input_tokens": 50_000},
                    "modelUsage": {
                        "claude-sonnet-4-6": {"contextWindow": 200_000},
                        "claude-opus-4-6": {"contextWindow": 1_000_000}
                    }
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(events.contains(&Event::Context {
            used: Some(50_000),
            window: None
        }));
    }

    #[test]
    fn error_result_with_success_subtype_and_terminal_reason_fails_turn() {
        let mut claude = claude_protocol();
        let err = claude
            .frame(
                json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": true,
                    "terminal_reason": "api_error",
                    "result": ""
                }),
                &mut Vec::new(),
            )
            .unwrap_err();
        assert_eq!(err, "api_error");
        assert!(!claude.done);
    }

    #[test]
    fn result_records_positive_duration_api_ms_on_turn_metrics() {
        let mut claude = claude_protocol();
        let events = claude
            .frame(
                json!({
                    "type": "result",
                    "duration_ms": 20_000,
                    "duration_api_ms": 2_500,
                    "usage": {"input_tokens": 500, "output_tokens": 250}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let metrics = events.iter().find_map(|event| match event {
            Event::Metrics(metrics) => Some(*metrics),
            _ => None,
        });
        assert_eq!(
            metrics,
            Some(TurnMetrics {
                input_tokens: 500,
                output_tokens: 250,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_hit_percent: None,
                api_duration_ms: Some(2_500),
            })
        );

        let mut zero = claude_protocol();
        let events = zero
            .frame(
                json!({
                    "type": "result",
                    "duration_ms": 20_000,
                    "duration_api_ms": 0,
                    "usage": {"input_tokens": 500, "output_tokens": 250}
                }),
                &mut Vec::new(),
            )
            .unwrap();
        let metrics = events.iter().find_map(|event| match event {
            Event::Metrics(metrics) => Some(*metrics),
            _ => None,
        });
        assert_eq!(metrics.unwrap().api_duration_ms, None);
    }

    #[test]
    fn api_retry_status_text_names_reason_attempt_and_optional_delay() {
        let retry = |extra: Value| {
            let mut frame = json!({
                "type": "system",
                "subtype": "api_retry",
                "attempt": 7,
                "max_retries": 10
            });
            if let Some(map) = extra.as_object() {
                for (k, v) in map {
                    frame[k] = v.clone();
                }
            }
            api_retry_status_text(&frame)
        };
        assert_eq!(
            retry(json!({"error_status": null})).as_deref(),
            Some("Connection error · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"error": "overloaded", "error_status": 529})).as_deref(),
            Some("API overloaded · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"error_status": 429})).as_deref(),
            Some("Rate limited · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"no_response": true})).as_deref(),
            Some("No response from the API · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"error_status": 500})).as_deref(),
            Some("API error 500 · retrying (7/10)…")
        );
        assert_eq!(
            retry(json!({"error_status": 529, "retry_delay_ms": 4_000})).as_deref(),
            Some("API overloaded · retrying (7/10) in 4s…")
        );
        assert_eq!(
            api_retry_status_text(&json!({"type": "system", "subtype": "status", "attempt": 1})),
            None
        );
        assert_eq!(
            api_retry_status_text(&json!({"type": "system", "subtype": "api_retry", "attempt": 1})),
            None
        );
    }

    #[test]
    fn api_retry_emits_live_status_and_clears_once_output_resumes() {
        let mut claude = claude_protocol();
        let mut collected = Vec::new();
        for attempt in [1, 2] {
            collected.extend(
                claude
                    .frame(
                        json!({
                            "type": "system",
                            "subtype": "api_retry",
                            "session_id": "sess_1",
                            "attempt": attempt,
                            "max_retries": 10,
                            "error_status": null
                        }),
                        &mut Vec::new(),
                    )
                    .unwrap(),
            );
        }
        // Rate limit telemetry while retrying must not clear the retry status.
        collected.extend(
            claude
                .frame(
                    json!({
                        "type": "rate_limit_event",
                        "rate_limit_info": {"status": "allowed"}
                    }),
                    &mut Vec::new(),
                )
                .unwrap(),
        );
        assert!(claude.claude.api_retrying);
        // First assistant output clears the retry status exactly once.
        collected.extend(
            claude
                .frame(
                    json!({
                        "type": "assistant",
                        "session_id": "sess_1",
                        "message": {"content": [{"type": "text", "text": "Back online."}]}
                    }),
                    &mut Vec::new(),
                )
                .unwrap(),
        );
        assert!(!claude.claude.api_retrying);
        // Subsequent output does not emit another clear status.
        collected.extend(
            claude
                .frame(
                    json!({
                        "type": "assistant",
                        "session_id": "sess_1",
                        "message": {"content": [{"type": "text", "text": " Still going."}]}
                    }),
                    &mut Vec::new(),
                )
                .unwrap(),
        );
        let statuses: Vec<&str> = collected
            .iter()
            .filter_map(|event| match event {
                Event::Status(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            statuses,
            vec![
                "Connection error · retrying (1/10)…",
                "Connection error · retrying (2/10)…",
                "Working…",
            ]
        );

        // Ending a turn directly from retrying clears api_retrying cleanly.
        claude
            .frame(
                json!({
                    "type": "system",
                    "subtype": "api_retry",
                    "attempt": 1,
                    "max_retries": 3,
                    "error_status": 529
                }),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(claude.claude.api_retrying);
        claude
            .frame(
                json!({"type": "result", "subtype": "success", "result": "Done"}),
                &mut Vec::new(),
            )
            .unwrap();
        assert!(!claude.claude.api_retrying);
    }
}
