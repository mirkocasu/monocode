//! Network parsing and secret-file formats are the desktop app's.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use super::adapter::{shared_agent, Adapter, ConfigFile, Credentials, ListRequest, Listing};
use super::{Comment, Details, Item, Label, OptionRow, Person, Provider, Status, Thread};
use crate::util::json::trimmed_field;
use serde_json::{json, Value};

const LINEAR_API: &str = "https://api.linear.app/graphql";

const TOKEN_FILE: &str = "linear-token";
static AGENT: OnceLock<ureq::Agent> = OnceLock::new();

pub(super) struct Linear<'a> {
    pub data_dir: &'a Path,
}

impl Linear<'_> {
    fn token_file(&self) -> ConfigFile {
        ConfigFile::new(self.data_dir, TOKEN_FILE)
    }
    fn token(&self) -> Result<String, String> {
        read_token(self.data_dir)?.ok_or_else(|| "Connect Linear in Settings".to_string())
    }
}

impl Adapter for Linear<'_> {
    fn status(&self) -> Result<Status, String> {
        Ok(Status {
            connected: read_token(self.data_dir)?.is_some(),
            ..Default::default()
        })
    }

    fn connect(&self, credentials: Credentials) -> Result<Status, String> {
        let token = credentials.token.trim();
        if token.is_empty() {
            return Err("Enter an API token".into());
        }
        graphql_with_token(token, VIEWER_QUERY, json!({}))?;
        self.token_file().write_text(token)?;
        self.status()
    }

    fn disconnect(&self, _url: &str) -> Result<Status, String> {
        self.token_file().delete()?;
        self.status()
    }

    fn list(&self, request: &ListRequest) -> Result<Listing, String> {
        let token = self.token()?;
        let state = request.state;
        let teams = fetch_linear_teams(|after| {
            graphql_with_token(&token, TEAMS_QUERY, json!({ "after": after }))
        })?;
        let visible = teams
            .iter()
            .filter(|team| !state.hidden_linear_teams.contains(&team.id))
            .map(|team| team.id.clone())
            .collect::<Vec<_>>();
        let options = teams;
        if !state.hidden_linear_teams.is_empty() && visible.is_empty() {
            return Ok(Listing {
                items: vec![],
                options,
                partial: vec![],
                capped: false,
            });
        }
        let filter = issue_filter(
            state.filters.assigned_to_me,
            state.filters.fetch_state(),
            if state.hidden_linear_teams.is_empty() {
                &[]
            } else {
                &visible
            },
        );
        let limit = request.limit.clamp(1, super::MAX_FETCH_LIMIT) as usize;
        let items = fetch_linear_issues(limit, |first, after| {
            graphql_with_token(
                &token,
                ISSUES_QUERY,
                json!({
                    "first": first,
                    "after": after,
                    "filter": filter,
                }),
            )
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
        let token = self.token()?;
        let id = item.id.trim();
        if id.is_empty() {
            return Err("Missing Linear issue".into());
        }
        let data = graphql_with_token(&token, ISSUE_QUERY, json!({ "id": id }))?;
        parse_linear_issue_details(&data)
    }

    fn thread(&self, item: &Item) -> Result<Thread, String> {
        let token = self.token()?;
        let id = item.id.trim();
        if !valid_linear_id(id) {
            return Err("Missing Linear issue".into());
        }
        let data = graphql_with_token(&token, ISSUE_COMMENTS_QUERY, json!({ "id": id }))?;
        parse_linear_issue_thread(&data)
    }

    fn comment(&self, item: &Item, body: &str, reply_to: &str) -> Result<String, String> {
        let token = self.token()?;
        let id = item.id.trim();
        if !valid_linear_id(id) {
            return Err("Missing Linear issue".into());
        }
        let body = body.trim();
        if body.is_empty() {
            return Err("Comment cannot be empty".into());
        }
        let parent = reply_to.trim();
        if !parent.is_empty() && !valid_linear_id(parent) {
            return Err("Invalid Linear comment".into());
        }
        let mut input = serde_json::Map::new();
        input.insert("issueId".into(), json!(id));
        input.insert("body".into(), json!(body));
        if !parent.is_empty() {
            input.insert("parentId".into(), json!(parent));
        }
        let data = graphql_with_token(
            &token,
            COMMENT_CREATE_MUTATION,
            json!({ "input": Value::Object(input) }),
        )?;
        parse_linear_comment_create(&data)
    }
}

/// One issue as an inbox row, looked up by id or identifier such as `ENG-42`.
pub(super) fn linear_issue_lookup(data_dir: &Path, id: &str) -> Result<Item, String> {
    let token = Linear { data_dir }.token()?;
    let id = id.trim();
    if !valid_linear_id(id) {
        return Err("Invalid Linear issue".into());
    }
    let data = graphql_with_token(&token, ISSUE_LOOKUP_QUERY, json!({ "id": id }))?;
    data.get("issue")
        .and_then(parse_linear_issue)
        .ok_or_else(|| "Linear did not return that issue".to_string())
}

/// Every team, a page at a time: with any team hidden, the visible ones become
/// the issue filter, so a team missing here would lose its issues.
fn fetch_linear_teams(
    mut fetch: impl FnMut(Option<&str>) -> Result<Value, String>,
) -> Result<Vec<OptionRow>, String> {
    let mut teams = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let data = fetch(after.as_deref())?;
        teams.extend(parse_linear_teams(&data)?);
        let next = data
            .pointer("/teams/pageInfo")
            .filter(|page| page["hasNextPage"] == true)
            .and_then(|page| page["endCursor"].as_str())
            .map(str::to_owned);
        match next {
            Some(cursor) if after.as_deref() != Some(cursor.as_str()) => after = Some(cursor),
            Some(_) => return Err("Linear team pagination did not advance".into()),
            None => break,
        }
    }
    let mut seen = std::collections::HashSet::new();
    teams.retain(|team| seen.insert(team.id.clone()));
    Ok(teams)
}

fn fetch_linear_issues(
    limit: usize,
    mut fetch: impl FnMut(usize, Option<&str>) -> Result<Value, String>,
) -> Result<Vec<Item>, String> {
    let mut issues = Vec::new();
    let mut after: Option<String> = None;
    let mut seen_cursors = std::collections::HashSet::new();
    loop {
        let remaining = limit.saturating_sub(issues.len());
        if remaining == 0 {
            break;
        }
        let data = fetch(remaining.min(super::PAGE_SIZE as usize), after.as_deref())?;
        issues.extend(parse_linear_issues(&data)?);
        match next_cursor(&data) {
            Some(cursor) if issues.len() < limit => {
                if !seen_cursors.insert(cursor.clone()) {
                    return Err("Linear issue pagination did not advance".into());
                }
                after = Some(cursor);
            }
            _ => break,
        }
    }
    issues.truncate(limit);
    Ok(issues)
}

/// The cursor for the next page of `issues`, when there is one.
fn next_cursor(data: &Value) -> Option<String> {
    let page = data.pointer("/issues/pageInfo")?;
    if !page.get("hasNextPage").and_then(Value::as_bool)? {
        return None;
    }
    page.get("endCursor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_owned)
}

const VIEWER_QUERY: &str = "query { viewer { id } }";
const TEAMS_QUERY: &str = r#"
query InboxTeams($after: String) {
  teams(first: 50, after: $after) {
    nodes { id key name }
    pageInfo { hasNextPage endCursor }
  }
}
"#;
const ISSUES_QUERY: &str = r#"
query InboxIssues($first: Int!, $after: String, $filter: IssueFilter) {
  issues(first: $first, after: $after, filter: $filter, orderBy: updatedAt) {
    pageInfo { hasNextPage endCursor }
    nodes {
      id
      identifier
      number
      title
      url
      updatedAt
      state { name type }
      team { id key name }
      project { id name }
      labels { nodes { name color } }
      assignee { name displayName avatarUrl }
    }
  }
}
"#;
const ISSUE_LOOKUP_QUERY: &str = r#"
query InboxIssueLookup($id: String!) {
  issue(id: $id) {
    id
    identifier
    number
    title
    url
    updatedAt
    state { name type }
    team { id key name }
    project { id name }
    labels { nodes { name color } }
    assignee { name displayName avatarUrl }
  }
}
"#;
const ISSUE_QUERY: &str = r#"
query InboxIssue($id: String!) {
  issue(id: $id) {
    description
    creator { name displayName avatarUrl }
    assignee { name displayName avatarUrl }
  }
}
"#;
const ISSUE_COMMENTS_QUERY: &str = r#"
query InboxIssueComments($id: String!) {
  issue(id: $id) {
    comments(first: 50) {
      pageInfo { hasNextPage }
      nodes {
        id
        body
        createdAt
        url
        user { name displayName avatarUrl }
        parent { id }
      }
    }
  }
}
"#;
const COMMENT_CREATE_MUTATION: &str = r#"
mutation InboxCommentCreate($input: CommentCreateInput!) {
  commentCreate(input: $input) {
    success
    comment { id url }
  }
}
"#;

fn issue_filter(assigned_to_me: bool, state: &str, team_ids: &[String]) -> Value {
    let mut filter = serde_json::Map::new();
    if assigned_to_me {
        filter.insert("assignee".into(), json!({ "isMe": { "eq": true } }));
    }
    let ids: Vec<String> = team_ids
        .iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    if !ids.is_empty() {
        filter.insert("team".into(), json!({ "id": { "in": ids } }));
    }
    if !state.trim().eq_ignore_ascii_case("all") {
        filter.insert(
            "state".into(),
            json!({ "type": { "nin": ["completed", "canceled"] } }),
        );
    }
    Value::Object(filter)
}

/// The Authorization header for the stored key, if there is one.
pub(super) fn authorization(app: &Path) -> Option<String> {
    read_token(app)
        .ok()
        .flatten()
        .map(|token| linear_authorization(&token))
}

fn linear_authorization(token: &str) -> String {
    let trimmed = token.trim();
    trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

fn graphql_with_token(token: &str, query: &str, variables: Value) -> Result<Value, String> {
    let authorization = linear_authorization(token);
    let agent = shared_agent(&AGENT, true);
    let payload = serde_json::to_string(&json!({ "query": query, "variables": variables }))
        .map_err(|error| error.to_string())?;
    let result = agent
        .post(LINEAR_API)
        .set("Authorization", &authorization)
        .set("Content-Type", "application/json")
        .send_string(&payload);
    let response = match result {
        Ok(response) => response,
        Err(ureq::Error::Status(401, _)) | Err(ureq::Error::Status(403, _)) => {
            return Err("Linear API key is invalid".into());
        }
        Err(ureq::Error::Status(status, response)) => {
            let body = response.into_string().unwrap_or_default();
            return Err(linear_http_error(status, &body));
        }
        Err(_) => return Err("Could not reach Linear".into()),
    };
    let status = response.status();
    let body = response
        .into_string()
        .map_err(|_| "Linear returned an unreadable response".to_string())?;
    if status == 401 || status == 403 {
        return Err("Linear API key is invalid".into());
    }
    if !(200..300).contains(&status) {
        return Err(linear_http_error(status, &body));
    }
    parse_graphql_data(&body)
}

fn linear_http_error(status: u16, body: &str) -> String {
    graphql_error_message(body).unwrap_or_else(|| format!("Linear request failed ({status})"))
}

fn parse_graphql_data(body: &str) -> Result<Value, String> {
    let parsed: Value =
        serde_json::from_str(body).map_err(|_| "Linear returned invalid JSON".to_string())?;
    if let Some(message) = graphql_error_message_from_value(&parsed) {
        if message.to_ascii_lowercase().contains("auth")
            || message.to_ascii_lowercase().contains("unauthor")
        {
            return Err("Linear API key is invalid".into());
        }
        return Err(message);
    }
    parsed
        .get("data")
        .cloned()
        .ok_or_else(|| "Linear returned no data".to_string())
}

fn graphql_error_message(body: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    graphql_error_message_from_value(&parsed)
}

fn graphql_error_message_from_value(parsed: &Value) -> Option<String> {
    parsed
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(|message| message.trim().to_string())
        .filter(|message| !message.is_empty())
}

fn parse_linear_teams(data: &Value) -> Result<Vec<OptionRow>, String> {
    let nodes = data
        .pointer("/teams/nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "Linear did not return teams".to_string())?;
    Ok(nodes
        .iter()
        .filter_map(|node| {
            let id = trimmed_field(node, "id")?;
            let key = trimmed_field(node, "key").unwrap_or_default();
            let name = trimmed_field(node, "name").unwrap_or_else(|| key.clone());
            if id.is_empty() {
                return None;
            }
            Some(OptionRow { id, key, name })
        })
        .collect())
}

fn parse_linear_issues(data: &Value) -> Result<Vec<Item>, String> {
    let nodes = data
        .pointer("/issues/nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "Linear did not return issues".to_string())?;
    Ok(nodes.iter().filter_map(parse_linear_issue).collect())
}

fn parse_linear_issue(node: &Value) -> Option<Item> {
    let id = trimmed_field(node, "id")?;
    if id.is_empty() {
        return None;
    }
    let identifier = trimmed_field(node, "identifier").unwrap_or_default();
    let number = node.get("number").and_then(Value::as_i64).unwrap_or(0);
    let team = node.get("team");
    let team_id = team
        .and_then(|value| trimmed_field(value, "id"))
        .unwrap_or_default();
    let team_key = team
        .and_then(|value| trimmed_field(value, "key"))
        .unwrap_or_default();
    let team_name = team
        .and_then(|value| trimmed_field(value, "name"))
        .unwrap_or_else(|| team_key.clone());
    let project = node.get("project");
    let project_id = project
        .and_then(|value| trimmed_field(value, "id"))
        .unwrap_or_default();
    let project_name = project
        .and_then(|value| trimmed_field(value, "name"))
        .unwrap_or_default();
    let state = node.get("state");
    Some(Item {
        provider: Provider::Linear,
        kind: "linear".into(),
        id,
        identifier,
        number,
        title: trimmed_field(node, "title").unwrap_or_default(),
        url: trimmed_field(node, "url").unwrap_or_default(),
        state: state
            .and_then(|value| trimmed_field(value, "name"))
            .unwrap_or_else(|| "Open".into()),
        state_type: state
            .and_then(|value| trimmed_field(value, "type"))
            .unwrap_or_default(),
        updated_at: trimmed_field(node, "updatedAt").unwrap_or_default(),
        labels: parse_labels(node),
        assignees: parse_assignees(node),
        draft: false,
        repo: team_key,
        team_id,
        team_name,
        project_id,
        project_name,
        ..Item::default()
    })
}

fn parse_linear_issue_details(data: &Value) -> Result<Details, String> {
    let issue = data
        .get("issue")
        .ok_or_else(|| "Linear did not return that issue".to_string())?;
    let creator = person_fields(issue.get("creator"));
    let assignee = person_fields(issue.get("assignee"));
    let (author, author_avatar_url) = if creator.0.is_some() {
        creator
    } else {
        assignee
    };
    Ok(Details {
        body: trimmed_field(issue, "description").unwrap_or_default(),
        author: author.unwrap_or_default(),
        author_avatar_url,
        ..Details::default()
    })
}

fn parse_linear_issue_thread(data: &Value) -> Result<Thread, String> {
    let issue = data
        .get("issue")
        .ok_or_else(|| "Linear did not return that issue".to_string())?;
    let comments_field = issue
        .get("comments")
        .ok_or_else(|| "Linear did not return comments".to_string())?;
    let truncated = comments_field
        .pointer("/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let nodes = comments_field
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "Linear did not return comments".to_string())?;
    let rows: Vec<ParsedLinearComment> = nodes.iter().filter_map(parse_linear_comment).collect();
    Ok(Thread {
        comments: nest_linear_comments(rows),
        truncated,
        ..Thread::default()
    })
}

struct ParsedLinearComment {
    id: String,
    parent_id: String,
    comment: Comment,
}

fn parse_linear_comment(node: &Value) -> Option<ParsedLinearComment> {
    let id = trimmed_field(node, "id").filter(|value| !value.is_empty())?;
    let (author, author_avatar_url) = person_fields(node.get("user"));
    let parent_id = node
        .get("parent")
        .and_then(|parent| trimmed_field(parent, "id"))
        .unwrap_or_default();
    Some(ParsedLinearComment {
        id: id.clone(),
        parent_id,
        comment: Comment {
            id,
            kind: "comment".into(),
            author: author.unwrap_or_default(),
            author_avatar_url,
            body: trimmed_field(node, "body").unwrap_or_default(),
            created_at: trimmed_field(node, "createdAt").unwrap_or_default(),
            url: trimmed_field(node, "url").unwrap_or_default(),
            ..Comment::default()
        },
    })
}

fn nest_linear_comments(mut rows: Vec<ParsedLinearComment>) -> Vec<Comment> {
    rows.sort_by(|left, right| left.comment.created_at.cmp(&right.comment.created_at));
    let ids: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
    let mut parent_of = HashMap::new();
    for row in &rows {
        if !row.parent_id.is_empty() && ids.contains(&row.parent_id) {
            parent_of.insert(row.id.clone(), row.parent_id.clone());
        }
    }
    let mut top = Vec::new();
    let mut replies: HashMap<String, Vec<Comment>> = HashMap::new();
    for row in rows {
        let root = linear_comment_root(&row.id, &parent_of);
        if root == row.id {
            top.push(row.comment);
        } else {
            replies.entry(root).or_default().push(row.comment);
        }
    }
    for comment in &mut top {
        if let Some(children) = replies.remove(&comment.id) {
            comment.replies = children;
        }
    }
    top
}

fn linear_comment_root(id: &str, parent_of: &HashMap<String, String>) -> String {
    let mut current = id.to_string();
    let mut seen = HashSet::new();
    while let Some(parent) = parent_of.get(&current) {
        if !seen.insert(current.clone()) {
            break;
        }
        current = parent.clone();
    }
    current
}

fn parse_linear_comment_create(data: &Value) -> Result<String, String> {
    let payload = data
        .get("commentCreate")
        .ok_or_else(|| "Linear did not return a comment".to_string())?;
    let success = payload
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !success {
        return Err("Could not post Linear comment".into());
    }
    Ok(payload
        .get("comment")
        .and_then(|comment| trimmed_field(comment, "url"))
        .unwrap_or_default())
}

fn valid_linear_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty()
        && id.len() < 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn parse_labels(node: &Value) -> Vec<Label> {
    node.pointer("/labels/nodes")
        .and_then(Value::as_array)
        .map(|nodes| {
            nodes
                .iter()
                .filter_map(|label| {
                    let name = trimmed_field(label, "name")?;
                    let color = trimmed_field(label, "color")
                        .unwrap_or_default()
                        .trim_start_matches('#')
                        .to_string();
                    Some(Label { name, color })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_assignees(node: &Value) -> Vec<Person> {
    let (name, avatar_url) = person_fields(node.get("assignee"));
    name.map(|login| vec![Person { login, avatar_url }])
        .unwrap_or_default()
}

fn person_fields(node: Option<&Value>) -> (Option<String>, String) {
    let Some(node) = node else {
        return (None, String::new());
    };
    (
        display_name(Some(node)),
        trimmed_field(node, "avatarUrl").unwrap_or_default(),
    )
}

fn display_name(node: Option<&Value>) -> Option<String> {
    let node = node?;
    trimmed_field(node, "displayName")
        .filter(|value| !value.is_empty())
        .or_else(|| trimmed_field(node, "name"))
        .filter(|value| !value.is_empty())
}

fn read_token(data_dir: &Path) -> Result<Option<String>, String> {
    Ok(ConfigFile::new(data_dir, TOKEN_FILE)
        .read_text()?
        .map(|raw| raw.trim().to_string())
        .filter(|token| !token.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teams_are_read_past_the_first_page() {
        let page = |from: usize, to: usize, next: Option<&str>| {
            let nodes: Vec<_> = (from..to)
                .map(|n| json!({"id": format!("t{n}"), "key": format!("T{n}"), "name": "Team"}))
                .collect();
            json!({"teams": {"nodes": nodes,
                "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next}}})
        };
        let mut cursors = Vec::new();
        let teams = fetch_linear_teams(|after| {
            cursors.push(after.map(str::to_owned));
            Ok(match after {
                None => page(0, 50, Some("c50")),
                Some(_) => page(50, 60, None),
            })
        })
        .unwrap();
        assert_eq!(teams.len(), 60);
        assert_eq!(teams[59].id, "t59");
        assert_eq!(cursors, [None, Some("c50".into())]);
        assert!(fetch_linear_teams(|_| Ok(page(0, 1, Some("same")))).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn reconnecting_makes_an_old_readable_token_file_private() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let app = tempfile::tempdir().unwrap();
        let path = app.path().join(TOKEN_FILE);
        fs::write(&path, "old-token").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        ConfigFile::new(app.path(), TOKEN_FILE)
            .write_text("new-token")
            .unwrap();
        assert_eq!(
            read_token(app.path()).unwrap().as_deref(),
            Some("new-token")
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_recorded_issue_list_fills_the_shared_item() {
        let data = json!({"issues":{"nodes":[{"id":"uuid-1","identifier":"MON-7","number":7,
            "title":"Fix sync","url":"https://linear.app/acme/issue/MON-7","updatedAt":"2026-10-02T09:30:00.000Z",
            "state":{"name":"In Progress","type":"started"},"team":{"id":"t1","key":"MON","name":"Monocode"},
            "project":{"id":"p1","name":"Native"},"labels":{"nodes":[{"name":"bug","color":"#ff0000"}]},
            "assignee":{"name":"ada","displayName":"Ada","avatarUrl":"https://x/a.png"}}]}});
        let items = parse_linear_issues(&data).unwrap();
        assert_eq!(
            items,
            [Item {
                provider: Provider::Linear,
                kind: "linear".into(),
                id: "uuid-1".into(),
                identifier: "MON-7".into(),
                number: 7,
                title: "Fix sync".into(),
                url: "https://linear.app/acme/issue/MON-7".into(),
                state: "In Progress".into(),
                state_type: "started".into(),
                updated_at: "2026-10-02T09:30:00.000Z".into(),
                labels: vec![Label {
                    name: "bug".into(),
                    color: "ff0000".into()
                }],
                assignees: vec![Person {
                    login: "Ada".into(),
                    avatar_url: "https://x/a.png".into()
                }],
                repo: "MON".into(),
                team_id: "t1".into(),
                team_name: "Monocode".into(),
                project_id: "p1".into(),
                project_name: "Native".into(),
                ..Item::default()
            }]
        );
    }

    #[test]
    fn recorded_details_and_comments_fill_the_shared_types() {
        let details = parse_linear_issue_details(&json!({"issue":{"description":"Body",
            "creator":{"displayName":"Bob","avatarUrl":"https://x/b.png"}}}))
        .unwrap();
        assert_eq!(details.body, "Body");
        assert_eq!(details.author, "Bob");
        assert_eq!(details.author_avatar_url, "https://x/b.png");

        let thread = parse_linear_issue_thread(&json!({"issue":{"comments":{
            "pageInfo":{"hasNextPage":false},"nodes":[
            {"id":"c1","body":"First","createdAt":"2026-10-02T10:00:00Z","url":"https://l/c1",
             "user":{"displayName":"Bob","avatarUrl":"https://x/b.png"},"parent":null},
            {"id":"c2","body":"Reply","createdAt":"2026-10-02T11:00:00Z","url":"https://l/c2",
             "user":{"name":"ada"},"parent":{"id":"c1"}}]}}}))
        .unwrap();
        assert_eq!(thread.comments.len(), 1);
        let first = &thread.comments[0];
        assert_eq!(
            (
                first.id.as_str(),
                first.author.as_str(),
                first.kind.as_str()
            ),
            ("c1", "Bob", "comment")
        );
        assert_eq!(first.replies.len(), 1);
        assert_eq!(first.replies[0].author, "ada");
    }

    #[test]
    fn the_next_page_is_followed_only_while_linear_reports_one_and_advances() {
        let more = json!({ "issues": { "pageInfo": { "hasNextPage": true, "endCursor": "abc" } } });
        assert_eq!(next_cursor(&more).as_deref(), Some("abc"));
        let last =
            json!({ "issues": { "pageInfo": { "hasNextPage": false, "endCursor": "abc" } } });
        assert_eq!(next_cursor(&last), None);
        assert_eq!(next_cursor(&json!({ "issues": { "nodes": [] } })), None);
        let empty = json!({ "issues": { "pageInfo": { "hasNextPage": true, "endCursor": "" } } });
        assert_eq!(next_cursor(&empty), None, "a missing cursor must not loop");

        let node = |id: &str, num: i64| {
            json!({
                "id": id,
                "identifier": format!("MON-{num}"),
                "number": num,
                "title": id,
                "url": format!("https://linear.app/x/issue/MON-{num}"),
                "updatedAt": "2026-10-01T10:00:00Z",
                "state": { "name": "Todo", "type": "unstarted" },
                "team": { "id": "t1", "key": "MON", "name": "Monocode" }
            })
        };
        let mut cursors = Vec::new();
        let items = fetch_linear_issues(5, |_, after| {
            cursors.push(after.map(str::to_string));
            match after {
                None => Ok(json!({
                    "issues": {
                        "pageInfo": { "hasNextPage": true, "endCursor": "c1" },
                        "nodes": [node("i1", 1)]
                    }
                })),
                Some("c1") => Ok(json!({
                    "issues": {
                        "pageInfo": { "hasNextPage": false, "endCursor": "c2" },
                        "nodes": [node("i2", 2)]
                    }
                })),
                other => panic!("unexpected cursor {other:?}"),
            }
        })
        .unwrap();
        assert_eq!(cursors, vec![None, Some("c1".to_string())]);
        assert_eq!(items.len(), 2);

        let err = fetch_linear_issues(5, |_, _| {
            Ok(json!({
                "issues": {
                    "pageInfo": { "hasNextPage": true, "endCursor": "stuck" },
                    "nodes": [node("i1", 1)]
                }
            }))
        })
        .unwrap_err();
        assert!(err.contains("did not advance"), "{err}");
    }
}
