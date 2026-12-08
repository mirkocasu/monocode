//! An Antigravity subagent's own work. `invoke_subagent` completes at once and
//! the child's tools never cross the ACP wire, so the parent row would show
//! only a name. Antigravity records each child under its home: the parent's
//! `subagents/` index names the child conversation, the child's first message
//! names the parent tool call that spawned it, and the child's transcript
//! lists its steps, ending with the `send_message` that reports to the parent.
//! Everything here only reads those files.
use crate::tool::{tasks::AgentStep, ToolCall, ToolState};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Antigravity's data directory, `~/.gemini/antigravity-cli`.
pub(super) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".gemini/antigravity-cli"))
}

fn generated(root: &Path, conversation: &str) -> PathBuf {
    root.join("brain")
        .join(conversation)
        .join(".system_generated")
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The child conversation that the parent's tool call `call_id` spawned:
/// the one whose opening message names that call. A child with no such
/// message yet stays unresolved rather than being guessed.
pub(super) fn child_of(root: &Path, parent: &str, call_id: &str) -> Option<String> {
    let index = generated(root, parent).join("subagents");
    let mut children: Vec<String> = std::fs::read_dir(index)
        .ok()?
        .flatten()
        .filter_map(|entry| read_json(&entry.path()))
        .filter_map(|child| child["conversationId"].as_str().map(str::to_owned))
        .collect();
    children.sort();
    children.into_iter().find(|child| {
        std::fs::read_dir(generated(root, child).join("messages"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| read_json(&entry.path()))
            .any(|message| {
                message["sender"].as_str() == Some(parent)
                    && message["sourceMetadata"]["tool"]["toolCall"]["id"].as_str() == Some(call_id)
            })
    })
}

/// The child's transcript, for a cheap change check before parsing it.
pub(super) fn transcript(root: &Path, child: &str) -> PathBuf {
    generated(root, child).join("logs/transcript.jsonl")
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Trail {
    pub steps: Vec<AgentStep>,
    /// What the child sent to `parent`, once it reported.
    pub report: Option<String>,
}

/// Transcript arguments are JSON texts: `"\"ls -la\""` for a string.
fn argument(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| value.clone())
}

/// A tool result step opens with its own timing lines; the output follows.
fn result_text(content: &str) -> String {
    content
        .lines()
        .skip_while(|line| line.starts_with("Created At:") || line.starts_with("Completed At:"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The same title, kind and file locations a parent call of `name` carries,
/// so a child step reads like the parent's own tools.
fn presentation(name: &str, args: &Value, cwd: &str) -> Value {
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| args[*key].as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let path = text(&[
        "Path",
        "AbsolutePath",
        "TargetFile",
        "File",
        "SearchPath",
        "DirectoryPath",
    ]);
    let (kind, title) = match name {
        "run_command" => ("execute", text(&["CommandLine"]).map(str::to_owned)),
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "list_dir" => {
            ("read", path.map(|path| format!("File {path}")))
        }
        "write_to_file" | "replace_file_content" | "multi_replace_file_content" | "edit_file" => {
            ("edit", path.map(|path| format!("Edit {path}")))
        }
        "grep_search" | "find_by_name" | "codebase_search" => (
            "search",
            text(&["Query", "Pattern", "SearchQuery"]).map(str::to_owned),
        ),
        "read_url_content" | "search_web" => ("fetch", text(&["Url", "Query"]).map(str::to_owned)),
        _ => ("other", text(&["toolSummary"]).map(str::to_owned)),
    };
    let mut display = json!({
        "title": title.unwrap_or_else(|| name.to_owned()),
        "kind": kind,
        "cwd": cwd,
    });
    if let Some(path) = path {
        display["locations"] = json!([{ "path": path }]);
    }
    display
}

/// Parse the child transcript: thoughts and prose become steps in order, each
/// tool call a step completed by the result that follows it, and a
/// `send_message` to `parent` the report instead of a step.
pub(super) fn parse(text: &str, child: &str, parent: &str, cwd: &str) -> Trail {
    let mut trail = Trail::default();
    // Tool steps still waiting for their result, oldest first.
    let mut pending: std::collections::VecDeque<ToolCall> = Default::default();
    for line in text.lines() {
        let Ok(step) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if step["source"] != "MODEL" {
            continue;
        }
        let index = step["step_index"].as_u64().unwrap_or(0);
        match step["type"].as_str().unwrap_or("") {
            "PLANNER_RESPONSE" => {
                for (kind, field) in [("reasoning", "thinking"), ("message", "content")] {
                    let narration = step[field].as_str().map(str::trim).unwrap_or("");
                    if !narration.is_empty() {
                        trail.steps.push(AgentStep {
                            id: format!("{child}:{index}:{field}"),
                            kind: kind.into(),
                            text: narration.into(),
                            ..AgentStep::default()
                        });
                    }
                }
                for (n, tool) in step["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let name = tool["name"].as_str().unwrap_or("tool");
                    let args: serde_json::Map<String, Value> = tool["args"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(key, value)| (key.clone(), argument(value)))
                        .collect();
                    let args = Value::Object(args);
                    if name == "send_message" && args["Recipient"].as_str() == Some(parent) {
                        trail.report = args["Message"]
                            .as_str()
                            .map(str::trim)
                            .filter(|message| !message.is_empty())
                            .map(str::to_owned);
                        continue;
                    }
                    let display = presentation(name, &args, cwd);
                    let mut call = ToolCall::new(
                        &format!("{child}:{index}:{n}"),
                        display["title"].as_str().unwrap_or(name),
                    );
                    call.input = serde_json::to_string_pretty(&args).unwrap_or_default();
                    call.display = Some(display);
                    call.state = ToolState::Running;
                    pending.push_back(call);
                }
            }
            "GENERIC" => {
                // `send_message`'s own result is skipped with its call.
                if let Some(mut call) = pending.pop_front() {
                    call.output = result_text(step["content"].as_str().unwrap_or("")).into();
                    call.state = if step["status"] == "DONE" {
                        ToolState::Completed
                    } else {
                        ToolState::Running
                    };
                    trail.steps.push(AgentStep::from_tool_call(&call));
                }
            }
            _ => {}
        }
    }
    for call in pending {
        trail.steps.push(AgentStep::from_tool_call(&call));
    }
    trail
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARENT: &str = "parent-1";
    const CHILD: &str = "child-1";

    fn write(path: PathBuf, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// The transcript Antigravity 1.5.26 wrote for a child that listed the
    /// directory, read a file and reported.
    fn transcript_lines() -> String {
        [
            json!({"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"brief"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","thinking":"List first.","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"ls -la\"","WaitMsBeforeAsync":"5000"}}]}),
            json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: y\nCommand exited with code 0.\ncalc.py"}),
            json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"read_file","args":{"Path":"\"/p/calc.py\""}}]}),
            json!({"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: y\n1: def add(a, b):"}),
            json!({"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Message":"\"2 functions\"","Recipient":"\"parent-1\""}}]}),
            json!({"step_index":6,"source":"MODEL","type":"GENERIC","status":"DONE","content":"Message sent."}),
            json!({"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Reported the count."}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
    }

    #[test]
    fn a_child_is_found_by_the_parent_call_that_spawned_it() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for (child, call) in [("child-0", "call-other"), (CHILD, "call-1")] {
            write(
                generated(root, PARENT).join(format!("subagents/{child}.json")),
                &json!({"conversationId": child}).to_string(),
            );
            write(
                generated(root, child).join("messages/m.json"),
                &json!({"sender": PARENT, "sourceMetadata":{"tool":{"toolCall":{"id": call}}}})
                    .to_string(),
            );
        }
        assert_eq!(child_of(root, PARENT, "call-1").as_deref(), Some(CHILD));
        assert_eq!(child_of(root, PARENT, "call-unknown"), None);
        assert_eq!(child_of(root, "no-parent", "call-1"), None);
    }

    #[test]
    fn the_transcript_becomes_steps_and_the_report() {
        let trail = parse(&transcript_lines(), CHILD, PARENT, "/p");
        assert_eq!(trail.report.as_deref(), Some("2 functions"));
        let kinds: Vec<_> = trail.steps.iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(kinds, ["reasoning", "tool", "tool", "message"]);
        let ls = &trail.steps[1];
        assert_eq!(ls.tool_kind.as_deref(), Some("execute"));
        assert_eq!(ls.state, Some(ToolState::Completed));
        assert_eq!(ls.detail, "Command exited with code 0.\ncalc.py");
        let read = trail.steps[2].to_tool_call();
        assert_eq!(
            read.display.as_ref().unwrap()["locations"][0]["path"],
            "/p/calc.py"
        );
        assert_eq!(trail.steps[3].text, "Reported the count.");
    }

    #[test]
    fn a_tool_without_its_result_is_still_running() {
        let lines: Vec<_> = transcript_lines()
            .lines()
            .take(4)
            .map(str::to_owned)
            .collect();
        let trail = parse(&lines.join("\n"), CHILD, PARENT, "/p");
        assert_eq!(trail.report, None);
        assert_eq!(trail.steps.last().unwrap().state, Some(ToolState::Running));
    }
}
