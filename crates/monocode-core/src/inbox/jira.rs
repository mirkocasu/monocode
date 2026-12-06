//! Network parsing and secret-file formats are the desktop app's.
use std::path::Path;
use std::sync::OnceLock;

use super::adapter::{shared_agent, Adapter, ConfigFile, Credentials, ListRequest, Listing};
use super::{Comment, Details, Item, Label, OptionRow, Person, Provider, Status, Thread};
use crate::util::json::trimmed_field;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const CONFIG_FILE: &str = "jira-config.json";
const COMMENT_LIMIT: u32 = 50;
const ISSUE_FIELDS: [&str; 6] = [
    "summary", "status", "updated", "labels", "assignee", "project",
];
static AGENT: OnceLock<ureq::Agent> = OnceLock::new();

#[derive(Serialize, Deserialize, Clone)]
struct JiraConfig {
    site: String,
    email: String,
    token: String,
}

pub(super) struct Jira<'a> {
    pub data_dir: &'a Path,
}

impl Jira<'_> {
    fn config_file(&self) -> ConfigFile {
        ConfigFile::new(self.data_dir, CONFIG_FILE)
    }
    fn config(&self) -> Result<Option<JiraConfig>, String> {
        read_config(&self.config_file())
    }
    fn require_config(&self) -> Result<JiraConfig, String> {
        self.config()?
            .ok_or_else(|| "Connect Jira in Settings".to_string())
    }
}

impl Adapter for Jira<'_> {
    fn status(&self) -> Result<Status, String> {
        Ok(status_for(self.config()?.as_ref()))
    }

    fn connect(&self, credentials: Credentials) -> Result<Status, String> {
        let token = credentials.token.trim().to_string();
        if token.is_empty() {
            return Err("Enter an API token".into());
        }
        let email = credentials.email.trim().to_string();
        if email.is_empty() || !email.contains('@') {
            return Err("Enter the email address of your Atlassian account".into());
        }
        let config = JiraConfig {
            site: normalize_jira_site(&credentials.url)?,
            email,
            token,
        };
        let myself = jira_get(&config, "/rest/api/3/myself")?;
        if trimmed_field(&myself, "accountId")
            .unwrap_or_default()
            .is_empty()
        {
            return Err("Jira did not return the current user".into());
        }
        self.config_file().write(&config)?;
        Ok(status_for(Some(&config)))
    }

    fn disconnect(&self, _url: &str) -> Result<Status, String> {
        self.config_file().delete()?;
        Ok(status_for(None))
    }

    fn list(&self, request: &ListRequest) -> Result<Listing, String> {
        let config = self.require_config()?;
        let state = request.state;
        let projects = fetch_jira_projects(|start| {
            jira_get(
                &config,
                &format!("/rest/api/3/project/search?maxResults=100&orderBy=name&startAt={start}"),
            )
        })?;
        let visible = projects
            .iter()
            .filter(|project| !state.hidden_jira_projects.contains(&project.id))
            .map(|project| project.id.clone())
            .collect::<Vec<_>>();
        let options = projects;
        if !state.hidden_jira_projects.is_empty() && visible.is_empty() {
            return Ok(Listing {
                items: vec![],
                options,
                partial: vec![],
                capped: false,
            });
        }
        let jql = issue_jql(
            state.filters.assigned_to_me,
            state.filters.fetch_state(),
            if state.hidden_jira_projects.is_empty() {
                &[]
            } else {
                &visible
            },
        );
        let limit = request.limit.clamp(1, super::MAX_FETCH_LIMIT) as usize;
        let items = fetch_jira_issues(&config.site, &jql, limit, |body| {
            jira_post(&config, "/rest/api/3/search/jql", body)
        })?;
        let capped = items.len() >= limit;
        Ok(Listing {
            items,
            options,
            partial: vec![],
            capped,
        })
    }

    fn details(&self, item: &Item) -> Result<Details, String> {
        let config = self.require_config()?;
        let key = require_issue_key(&item.identifier)?;
        let data = jira_get(
            &config,
            &format!("/rest/api/3/issue/{key}?fields=description,reporter,creator,assignee"),
        )?;
        parse_jira_issue_details(&data)
    }

    fn thread(&self, item: &Item) -> Result<Thread, String> {
        let config = self.require_config()?;
        let key = require_issue_key(&item.identifier)?;
        // Newest first so a long thread keeps its latest comments; re-sorted below.
        let data = jira_get(
            &config,
            &format!("/rest/api/3/issue/{key}/comment?maxResults={COMMENT_LIMIT}&orderBy=-created"),
        )?;
        parse_jira_issue_thread(&data, &config.site, key)
    }

    fn comment(&self, item: &Item, body: &str, _reply_to: &str) -> Result<String, String> {
        let config = self.require_config()?;
        let key = require_issue_key(&item.identifier)?;
        let body = body.trim();
        if body.is_empty() {
            return Err("Comment cannot be empty".into());
        }
        let data = jira_post(
            &config,
            &format!("/rest/api/3/issue/{key}/comment"),
            &json!({ "body": text_to_adf(body) }),
        )?;
        let id = trimmed_field(&data, "id").unwrap_or_default();
        if id.is_empty() {
            return Err("Could not post Jira comment".into());
        }
        Ok(comment_url(&config.site, key, &id))
    }
}

fn fetch_jira_issues(
    site: &str,
    jql: &str,
    limit: usize,
    mut fetch: impl FnMut(&Value) -> Result<Value, String>,
) -> Result<Vec<Item>, String> {
    let mut issues = Vec::new();
    let mut token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    loop {
        let remaining = limit.saturating_sub(issues.len());
        if remaining == 0 {
            break;
        }
        let mut body = json!({
            "jql": jql,
            "maxResults": remaining.min(super::PAGE_SIZE as usize),
            "fields": ISSUE_FIELDS,
        });
        if let Some(token) = &token {
            body["nextPageToken"] = json!(token);
        }
        let data = fetch(&body)?;
        issues.extend(parse_jira_issues(&data, site)?);
        let next = trimmed_field(&data, "nextPageToken").filter(|token| !token.is_empty());
        match next {
            Some(next) if issues.len() < limit => {
                if !seen_tokens.insert(next.clone()) {
                    return Err("Jira issue pagination did not advance".into());
                }
                token = Some(next);
            }
            _ => break,
        }
    }
    issues.truncate(limit);
    Ok(issues)
}

fn status_for(config: Option<&JiraConfig>) -> Status {
    Status {
        connected: config.is_some(),
        site: config.map(|config| config.site.clone()).unwrap_or_default(),
        email: config
            .map(|config| config.email.clone())
            .unwrap_or_default(),
        ..Default::default()
    }
}

fn issue_jql(assigned_to_me: bool, state: &str, project_ids: &[String]) -> String {
    let mut clauses = Vec::new();
    if assigned_to_me {
        clauses.push("assignee = currentUser()".to_string());
    }
    let ids: Vec<&str> = project_ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit()))
        .collect();
    if !ids.is_empty() {
        clauses.push(format!("project in ({})", ids.join(", ")));
    }
    if !state.trim().eq_ignore_ascii_case("all") {
        clauses.push("statusCategory != Done".to_string());
    }
    // The search endpoint rejects unbounded JQL, so an unfiltered query is
    // limited to the last year of activity.
    if clauses.is_empty() {
        clauses.push("updated >= -365d".to_string());
    }
    format!("{} ORDER BY updated DESC", clauses.join(" AND "))
}

fn jira_authorization(config: &JiraConfig) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!(
        "{}:{}",
        config.email.trim(),
        config.token.trim()
    ));
    format!("Basic {encoded}")
}

fn jira_get(config: &JiraConfig, path: &str) -> Result<Value, String> {
    let agent = shared_agent(&AGENT, true);
    let result = agent
        .get(&format!("{}{path}", config.site))
        .set("Authorization", &jira_authorization(config))
        .set("Accept", "application/json")
        .call();
    read_jira_response(result)
}

fn jira_post(config: &JiraConfig, path: &str, body: &Value) -> Result<Value, String> {
    let agent = shared_agent(&AGENT, true);
    let payload = serde_json::to_string(body).map_err(|error| error.to_string())?;
    let result = agent
        .post(&format!("{}{path}", config.site))
        .set("Authorization", &jira_authorization(config))
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .send_string(&payload);
    read_jira_response(result)
}

fn read_jira_response(result: Result<ureq::Response, ureq::Error>) -> Result<Value, String> {
    let response = match result {
        Ok(response) => response,
        Err(ureq::Error::Status(401, _)) => {
            return Err("Jira email or API token is invalid".into());
        }
        Err(ureq::Error::Status(status, response)) => {
            let body = response.into_string().unwrap_or_default();
            return Err(jira_http_error(status, &body));
        }
        Err(_) => return Err("Could not reach Jira".into()),
    };
    let status = response.status();
    let body = response
        .into_string()
        .map_err(|_| "Jira returned an unreadable response".to_string())?;
    if !(200..300).contains(&status) {
        return Err(jira_http_error(status, &body));
    }
    serde_json::from_str(&body).map_err(|_| "Jira returned invalid JSON".to_string())
}

fn jira_http_error(status: u16, body: &str) -> String {
    if let Some(message) = jira_error_message(body) {
        return message;
    }
    match status {
        403 => "Jira denied access. Check the API token's permissions".into(),
        404 => "Jira could not find that issue".into(),
        _ => format!("Jira request failed ({status})"),
    }
}

fn jira_error_message(body: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let from_list = parsed
        .get("errorMessages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.iter().filter_map(Value::as_str).next())
        .map(str::to_string);
    let from_map = || {
        parsed
            .get("errors")
            .and_then(Value::as_object)
            .and_then(|errors| errors.values().filter_map(Value::as_str).next())
            .map(str::to_string)
    };
    from_list
        .or_else(from_map)
        .map(|message| message.trim().to_string())
        .filter(|message| !message.is_empty())
}

fn parse_jira_projects(data: &Value) -> Result<Vec<OptionRow>, String> {
    let values = data
        .get("values")
        .and_then(Value::as_array)
        .ok_or_else(|| "Jira did not return projects".to_string())?;
    Ok(values
        .iter()
        .filter_map(|value| {
            let id = trimmed_field(value, "id").filter(|id| !id.is_empty())?;
            let key = trimmed_field(value, "key").unwrap_or_default();
            let name = trimmed_field(value, "name")
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| key.clone());
            Some(OptionRow { id, key, name })
        })
        .collect())
}

// Follow every page: a partial project list would silently exclude visible
// projects when converting hidden projects into the JQL allowlist.
fn fetch_jira_projects(
    mut fetch: impl FnMut(u64) -> Result<Value, String>,
) -> Result<Vec<OptionRow>, String> {
    let mut start = 0;
    let mut projects = Vec::new();
    loop {
        let data = fetch(start)?;
        let page = parse_jira_projects(&data)?;
        let count = data["values"].as_array().map_or(0, Vec::len) as u64;
        projects.extend(page);
        if data["isLast"].as_bool() == Some(true) {
            break;
        }
        let next = data["startAt"].as_u64().unwrap_or(start) + count;
        if data["total"].as_u64().is_some_and(|total| next >= total) {
            break;
        }
        if count == 0 || next <= start {
            if data["isLast"].as_bool() == Some(false) {
                return Err("Jira project pagination did not advance".into());
            }
            break;
        }
        start = next;
    }
    let mut seen = std::collections::HashSet::new();
    projects.retain(|project| seen.insert(project.id.clone()));
    Ok(projects)
}

fn parse_jira_issues(data: &Value, site: &str) -> Result<Vec<Item>, String> {
    let issues = data
        .get("issues")
        .and_then(Value::as_array)
        .ok_or_else(|| "Jira did not return issues".to_string())?;
    Ok(issues
        .iter()
        .filter_map(|issue| parse_jira_issue(issue, site))
        .collect())
}

fn parse_jira_issue(node: &Value, site: &str) -> Option<Item> {
    let id = trimmed_field(node, "id").filter(|id| !id.is_empty())?;
    let key = trimmed_field(node, "key").filter(|key| !key.is_empty())?;
    let fields = node.get("fields").cloned().unwrap_or(Value::Null);
    let project = fields.get("project");
    let status = fields.get("status");
    let labels = fields
        .get("labels")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(Value::as_str)
                .map(|name| Label {
                    name: name.to_string(),
                    color: String::new(),
                })
                .collect()
        })
        .unwrap_or_default();
    let (assignee, avatar_url) = person_fields(fields.get("assignee"));
    Some(Item {
        provider: Provider::Jira,
        kind: "jira".into(),
        number: issue_number(&key),
        url: format!("{site}/browse/{key}"),
        title: trimmed_field(&fields, "summary").unwrap_or_default(),
        state: status
            .and_then(|value| trimmed_field(value, "name"))
            .unwrap_or_else(|| "Open".into()),
        state_type: status
            .and_then(|value| value.pointer("/statusCategory/key"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        updated_at: normalize_jira_time(&trimmed_field(&fields, "updated").unwrap_or_default()),
        labels,
        assignees: assignee
            .map(|login| vec![Person { login, avatar_url }])
            .unwrap_or_default(),
        draft: false,
        repo: project
            .and_then(|value| trimmed_field(value, "key"))
            .unwrap_or_default(),
        team_id: project
            .and_then(|value| trimmed_field(value, "id"))
            .unwrap_or_default(),
        team_name: project
            .and_then(|value| trimmed_field(value, "name"))
            .unwrap_or_default(),
        id,
        identifier: key,
        ..Item::default()
    })
}

fn parse_jira_issue_details(data: &Value) -> Result<Details, String> {
    let fields = data
        .get("fields")
        .ok_or_else(|| "Jira did not return that issue".to_string())?;
    let (author, author_avatar_url) = [fields.get("reporter"), fields.get("creator")]
        .into_iter()
        .map(person_fields)
        .find(|(name, _)| name.is_some())
        .unwrap_or_else(|| person_fields(fields.get("assignee")));
    Ok(Details {
        body: rich_text(fields.get("description")),
        author: author.unwrap_or_default(),
        author_avatar_url,
        ..Details::default()
    })
}

fn parse_jira_issue_thread(data: &Value, site: &str, key: &str) -> Result<Thread, String> {
    let comments = data
        .get("comments")
        .and_then(Value::as_array)
        .ok_or_else(|| "Jira did not return comments".to_string())?;
    let total = data
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(comments.len() as u64);
    let mut parsed: Vec<Comment> = comments
        .iter()
        .filter_map(|comment| parse_jira_comment(comment, site, key))
        .collect();
    parsed.sort_by(|left, right| left.created_at.cmp(&right.created_at));
    Ok(Thread {
        truncated: total > comments.len() as u64,
        comments: parsed,
        ..Thread::default()
    })
}

fn parse_jira_comment(node: &Value, site: &str, key: &str) -> Option<Comment> {
    let id = trimmed_field(node, "id").filter(|id| !id.is_empty())?;
    let (author, author_avatar_url) = person_fields(node.get("author"));
    Some(Comment {
        url: comment_url(site, key, &id),
        kind: "comment".into(),
        author: author.unwrap_or_default(),
        author_avatar_url,
        body: rich_text(node.get("body")),
        created_at: normalize_jira_time(&trimmed_field(node, "created").unwrap_or_default()),
        id,
        ..Comment::default()
    })
}

fn comment_url(site: &str, key: &str, id: &str) -> String {
    format!("{site}/browse/{key}?focusedCommentId={id}")
}

fn issue_number(key: &str) -> i64 {
    key.rsplit('-')
        .next()
        .and_then(|number| number.parse().ok())
        .unwrap_or(0)
}

/// Jira sends `+0000` offsets, which WebKit's `Date.parse` rejects.
fn normalize_jira_time(value: &str) -> String {
    let bytes = value.as_bytes();
    let len = bytes.len();
    if len > 5
        && matches!(bytes[len - 5], b'+' | b'-')
        && bytes[len - 4..].iter().all(u8::is_ascii_digit)
    {
        return format!("{}:{}", &value[..len - 2], &value[len - 2..]);
    }
    value.to_string()
}

fn require_issue_key(key: &str) -> Result<&str, String> {
    let key = key.trim();
    let valid = !key.is_empty()
        && key.len() < 64
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'));
    if valid {
        Ok(key)
    } else {
        Err("Missing Jira issue".into())
    }
}

fn person_fields(node: Option<&Value>) -> (Option<String>, String) {
    let Some(node) = node.filter(|node| node.is_object()) else {
        return (None, String::new());
    };
    (
        trimmed_field(node, "displayName").filter(|name| !name.is_empty()),
        node.pointer("/avatarUrls/48x48")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    )
}

// ---- Atlassian Document Format ----

/// Descriptions and comments arrive as ADF (v3) or plain text; the Inbox renders markdown.
fn rich_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(doc @ Value::Object(_)) => adf_to_markdown(doc),
        _ => String::new(),
    }
}

fn adf_to_markdown(doc: &Value) -> String {
    let mut blocks = Vec::new();
    for node in children(doc) {
        let block = adf_block(node, "");
        if !block.trim().is_empty() {
            blocks.push(block);
        }
    }
    blocks.join("\n\n").trim().to_string()
}

fn children(node: &Value) -> &[Value] {
    node.get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn node_type(node: &Value) -> &str {
    node.get("type").and_then(Value::as_str).unwrap_or_default()
}

fn attr<'a>(node: &'a Value, name: &str) -> Option<&'a Value> {
    node.pointer(&format!("/attrs/{name}"))
}

fn attr_str<'a>(node: &'a Value, name: &str) -> &'a str {
    attr(node, name).and_then(Value::as_str).unwrap_or_default()
}

fn adf_block(node: &Value, indent: &str) -> String {
    match node_type(node) {
        "paragraph" => adf_inline(children(node)),
        "heading" => {
            let level = attr(node, "level")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 6) as usize;
            format!("{} {}", "#".repeat(level), adf_inline(children(node)))
        }
        "bulletList" => adf_list(node, indent, None),
        "orderedList" => {
            let start = attr(node, "order").and_then(Value::as_u64).unwrap_or(1);
            adf_list(node, indent, Some(start))
        }
        "codeBlock" => {
            let code: String = children(node)
                .iter()
                .filter_map(|child| child.get("text").and_then(Value::as_str))
                .collect();
            format!("```{}\n{}\n```", attr_str(node, "language"), code)
        }
        "blockquote" | "panel" => adf_blocks(children(node), indent)
            .lines()
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
        "rule" => "---".into(),
        "table" => adf_table(node),
        "mediaSingle" | "mediaGroup" | "media" => String::new(),
        _ => {
            if children(node).is_empty() {
                adf_inline(std::slice::from_ref(node))
            } else {
                adf_blocks(children(node), indent)
            }
        }
    }
}

fn adf_blocks(nodes: &[Value], indent: &str) -> String {
    nodes
        .iter()
        .map(|node| adf_block(node, indent))
        .filter(|block| !block.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn adf_list(node: &Value, indent: &str, start: Option<u64>) -> String {
    let mut lines = Vec::new();
    for (index, item) in children(node).iter().enumerate() {
        let marker = match start {
            Some(start) => format!("{}. ", start + index as u64),
            None => "- ".into(),
        };
        let nested = format!("{indent}{}", " ".repeat(marker.len()));
        let mut first = true;
        for child in children(item) {
            let text = adf_block(child, &nested);
            if text.trim().is_empty() {
                continue;
            }
            if matches!(node_type(child), "bulletList" | "orderedList") {
                lines.push(text);
            } else if first {
                lines.push(format!(
                    "{indent}{marker}{}",
                    text.replace('\n', &format!("\n{nested}"))
                ));
                first = false;
            } else {
                lines.push(format!(
                    "{nested}{}",
                    text.replace('\n', &format!("\n{nested}"))
                ));
            }
        }
    }
    lines.join("\n")
}

fn adf_table(node: &Value) -> String {
    let rows: Vec<Vec<String>> = children(node)
        .iter()
        .map(|row| {
            children(row)
                .iter()
                .map(|cell| {
                    adf_blocks(children(cell), "")
                        .replace('\n', " ")
                        .replace('|', "\\|")
                })
                .collect()
        })
        .filter(|row: &Vec<String>| !row.is_empty())
        .collect();
    let Some(width) = rows.iter().map(Vec::len).max() else {
        return String::new();
    };
    let line = |cells: &[String]| {
        let mut padded = cells.to_vec();
        padded.resize(width, String::new());
        format!("| {} |", padded.join(" | "))
    };
    let mut lines = vec![line(&rows[0]), format!("|{}", " --- |".repeat(width))];
    lines.extend(rows[1..].iter().map(|row| line(row)));
    lines.join("\n")
}

fn adf_inline(nodes: &[Value]) -> String {
    let mut out = String::new();
    for node in nodes {
        match node_type(node) {
            "text" => out.push_str(&adf_marked_text(node)),
            "hardBreak" => out.push('\n'),
            "mention" => {
                let text = attr_str(node, "text");
                if text.starts_with('@') {
                    out.push_str(text);
                } else if !text.is_empty() {
                    out.push('@');
                    out.push_str(text);
                }
            }
            "emoji" => {
                let text = attr_str(node, "text");
                out.push_str(if text.is_empty() {
                    attr_str(node, "shortName")
                } else {
                    text
                });
            }
            "inlineCard" | "blockCard" | "embedCard" => {
                let url = attr_str(node, "url");
                if !url.is_empty() {
                    out.push_str(&format!("<{url}>"));
                }
            }
            "status" => out.push_str(&format!("`{}`", attr_str(node, "text"))),
            "date" => {}
            _ => out.push_str(&adf_inline(children(node))),
        }
    }
    out
}

fn adf_marked_text(node: &Value) -> String {
    let mut text = node
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if text.is_empty() {
        return text;
    }
    let marks = node
        .get("marks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if marks.iter().any(|mark| node_type(mark) == "code") {
        return format!("`{text}`");
    }
    for mark in marks {
        text = match node_type(mark) {
            "strong" => format!("**{text}**"),
            "em" => format!("_{text}_"),
            "strike" => format!("~~{text}~~"),
            "link" => {
                let href = attr_str(mark, "href");
                if href.is_empty() {
                    text
                } else {
                    format!("[{text}]({href})")
                }
            }
            _ => text,
        };
    }
    text
}

/// Posts plain text as ADF: blank lines split paragraphs, single newlines become hard breaks.
fn text_to_adf(text: &str) -> Value {
    let paragraphs: Vec<Value> = text
        .replace("\r\n", "\n")
        .split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty())
        .map(|paragraph| {
            let mut content = Vec::new();
            for (index, line) in paragraph.lines().enumerate() {
                if index > 0 {
                    content.push(json!({ "type": "hardBreak" }));
                }
                if !line.is_empty() {
                    content.push(json!({ "type": "text", "text": line }));
                }
            }
            json!({ "type": "paragraph", "content": content })
        })
        .collect();
    json!({ "type": "doc", "version": 1, "content": paragraphs })
}

// ---- Config storage ----

fn normalize_jira_site(raw: &str) -> Result<String, String> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err("Enter your Jira site (e.g. yourteam.atlassian.net)".into());
    }
    // Bare `yourteam` becomes the Atlassian Cloud site.
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else if raw.contains('.') {
        format!("https://{raw}")
    } else {
        format!("https://{raw}.atlassian.net")
    };
    let url = url::Url::parse(&with_scheme).map_err(|_| "Jira site is invalid".to_string())?;
    // The API token travels on every request as Basic auth.
    if url.scheme() != "https" {
        return Err("Jira site must use HTTPS".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Jira site is invalid".into());
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "Jira site is invalid".to_string())?;
    Ok(match url.port() {
        Some(port) => format!("https://{}:{port}", host.to_ascii_lowercase()),
        None => format!("https://{}", host.to_ascii_lowercase()),
    })
}

fn read_config(file: &ConfigFile) -> Result<Option<JiraConfig>, String> {
    let Some(mut config) = file.read::<JiraConfig>("Jira settings are invalid")? else {
        return Ok(None);
    };
    config.site = normalize_jira_site(&config.site)?;
    config.email = config.email.trim().to_string();
    config.token = config.token.trim().to_string();
    Ok((!config.token.is_empty() && !config.email.is_empty()).then_some(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_search_fills_the_shared_item() {
        let data = json!({"issues":[{"id":"10042","key":"OPS-12","fields":{
            "summary":"Disk is full","status":{"name":"In Progress","statusCategory":{"key":"indeterminate"}},
            "updated":"2026-10-02T09:30:00.000+0000","labels":["infra"],
            "assignee":{"displayName":"Ada","avatarUrls":{"48x48":"https://x/a.png"}},
            "project":{"id":"10001","key":"OPS","name":"Operations"}}}]});
        let items = parse_jira_issues(&data, "https://acme.atlassian.net").unwrap();
        assert_eq!(
            items,
            [Item {
                provider: Provider::Jira,
                kind: "jira".into(),
                id: "10042".into(),
                identifier: "OPS-12".into(),
                number: 12,
                title: "Disk is full".into(),
                url: "https://acme.atlassian.net/browse/OPS-12".into(),
                state: "In Progress".into(),
                state_type: "indeterminate".into(),
                updated_at: "2026-10-02T09:30:00.000+00:00".into(),
                labels: vec![Label {
                    name: "infra".into(),
                    color: String::new()
                }],
                assignees: vec![Person {
                    login: "Ada".into(),
                    avatar_url: "https://x/a.png".into()
                }],
                repo: "OPS".into(),
                team_id: "10001".into(),
                team_name: "Operations".into(),
                ..Item::default()
            }]
        );
    }

    #[test]
    fn recorded_details_and_comments_fill_the_shared_types() {
        let details = parse_jira_issue_details(&json!({"fields":{
            "description":{"type":"doc","version":1,"content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]},
            "reporter":{"displayName":"Bob","avatarUrls":{"48x48":"https://x/b.png"}}}}))
        .unwrap();
        assert_eq!(details.body, "Hello");
        assert_eq!(details.author, "Bob");
        assert_eq!(details.author_avatar_url, "https://x/b.png");

        let thread = parse_jira_issue_thread(
            &json!({"total":3,"comments":[{"id":"900","created":"2026-10-02T10:00:00.000+0000",
                "author":{"displayName":"Bob","avatarUrls":{"48x48":"https://x/b.png"}},
                "body":{"type":"doc","version":1,"content":[{"type":"paragraph","content":[{"type":"text","text":"Seen"}]}]}}]}),
            "https://acme.atlassian.net",
            "OPS-12",
        )
        .unwrap();
        assert!(thread.truncated);
        assert_eq!(
            thread.comments,
            [Comment {
                id: "900".into(),
                kind: "comment".into(),
                author: "Bob".into(),
                author_avatar_url: "https://x/b.png".into(),
                body: "Seen".into(),
                created_at: "2026-10-02T10:00:00.000+00:00".into(),
                url: "https://acme.atlassian.net/browse/OPS-12?focusedCommentId=900".into(),
                ..Comment::default()
            }]
        );
    }

    #[test]
    fn projects_become_the_options_to_hide() {
        let projects = parse_jira_projects(&json!({"values":[
            {"id":"10001","key":"OPS","name":"Operations"},{"id":"10002","key":"WEB"}]}))
        .unwrap();
        assert_eq!(
            projects,
            [
                OptionRow {
                    id: "10001".into(),
                    key: "OPS".into(),
                    name: "Operations".into()
                },
                OptionRow {
                    id: "10002".into(),
                    key: "WEB".into(),
                    name: "WEB".into()
                }
            ]
        );
    }

    #[test]
    fn a_site_is_a_credential_free_https_origin() {
        for (typed, site) in [
            ("team", "https://team.atlassian.net"),
            (" Team.Example.COM/ ", "https://team.example.com"),
            (
                "https://jira.example.com:8443/",
                "https://jira.example.com:8443",
            ),
        ] {
            assert_eq!(normalize_jira_site(typed).unwrap(), site, "{typed}");
        }
        for refused in [
            "",
            "http://team.atlassian.net",
            "https://me:secret@team.atlassian.net",
            "ftp://team.atlassian.net",
        ] {
            assert!(normalize_jira_site(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn rich_text_becomes_markdown_with_its_structure() {
        let doc = json!({"type":"doc","content":[
            {"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Plan"}]},
            {"type":"paragraph","content":[
                {"type":"text","text":"Run "},
                {"type":"text","text":"make","marks":[{"type":"code"}]},
                {"type":"text","text":" then "},
                {"type":"text","text":"docs","marks":[{"type":"link","attrs":{"href":"https://x.example"}},{"type":"strong"}]}
            ]},
            {"type":"orderedList","attrs":{"order":3},"content":[
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"one"}]},
                    {"type":"bulletList","content":[{"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"inner"}]}]}]}]},
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"two"}]}]}
            ]},
            {"type":"codeBlock","attrs":{"language":"rust"},"content":[{"type":"text","text":"let a = 1;"}]},
            {"type":"mediaSingle","content":[{"type":"media"}]},
            {"type":"table","content":[
                {"type":"tableRow","content":[
                    {"type":"tableHeader","content":[{"type":"paragraph","content":[{"type":"text","text":"a|b"}]}]},
                    {"type":"tableHeader","content":[{"type":"paragraph","content":[{"type":"text","text":"c"}]}]}]},
                {"type":"tableRow","content":[
                    {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"1"}]}]}]}
            ]}
        ]});
        assert_eq!(
            adf_to_markdown(&doc),
            "## Plan\n\nRun `make` then **[docs](https://x.example)**\n\n3. one\n   - inner\n4. two\n\n```rust\nlet a = 1;\n```\n\n| a\\|b | c |\n| --- | --- |\n| 1 |  |"
        );
        assert_eq!(rich_text(Some(&json!("  plain  "))), "plain");
        assert_eq!(rich_text(None), "");
    }

    #[test]
    fn issues_page_until_done_and_stop_on_a_repeated_token() {
        let issue = |key: &str| {
            json!({
                "id": key,
                "key": key,
                "fields": {
                    "summary": key,
                    "updated": "2026-10-01T10:00:00.000+0000",
                    "status": { "name": "Open", "statusCategory": { "key": "new" } },
                    "project": { "id": "1", "key": "ENG", "name": "Eng" }
                }
            })
        };
        let mut seen = Vec::new();
        let items = fetch_jira_issues(
            "https://team.atlassian.net",
            "ORDER BY updated DESC",
            5,
            |body| {
                let token = body
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                seen.push(token.clone());
                match token.as_deref() {
                    None => Ok(json!({ "issues": [issue("ENG-1")], "nextPageToken": "tok-2" })),
                    Some("tok-2") => Ok(json!({ "issues": [issue("ENG-2")] })),
                    other => panic!("unexpected token {other:?}"),
                }
            },
        )
        .unwrap();
        assert_eq!(seen, vec![None, Some("tok-2".to_string())]);
        assert_eq!(
            items
                .iter()
                .map(|i| i.identifier.as_str())
                .collect::<Vec<_>>(),
            vec!["ENG-1", "ENG-2"]
        );

        let err = fetch_jira_issues(
            "https://team.atlassian.net",
            "ORDER BY updated DESC",
            5,
            |_| Ok(json!({ "issues": [issue("ENG-1")], "nextPageToken": "stuck" })),
        )
        .unwrap_err();
        assert!(err.contains("did not advance"), "{err}");
    }
}
