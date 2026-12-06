//! Network parsing and secret-file formats are the desktop app's.
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::adapter::{
    cached_repos, encode_path_component, list_by_repo, repo_from_remotes, shared_agent,
    validate_item, validate_kind, Adapter, ConfigFile, Credentials, ListRequest, Listing,
};
use super::{Comment, Details, Diff, DiffFile, Item, Label, Person, Provider, Status, Thread};
use crate::util::json::trimmed_field;

const DEFAULT_GITLAB_URL: &str = "https://gitlab.com";
const CONFIG_FILE: &str = "gitlab-config.json";
const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
const USER_AGENT: &str = "MonoCode";
static AGENT: OnceLock<ureq::Agent> = OnceLock::new();

#[derive(Serialize, Deserialize, Clone)]
struct GitlabConfig {
    url: String,
    token: String,
}

pub(super) struct Gitlab<'a> {
    pub data_dir: &'a Path,
}

impl Gitlab<'_> {
    fn config_file(&self) -> ConfigFile {
        ConfigFile::new(self.data_dir, CONFIG_FILE)
    }
    fn config(&self) -> Result<Option<GitlabConfig>, String> {
        read_config(&self.config_file())
    }
    fn require_config(&self) -> Result<GitlabConfig, String> {
        self.config()?
            .ok_or_else(|| "Connect GitLab in Settings".to_string())
    }
}

impl Adapter for Gitlab<'_> {
    fn status(&self) -> Result<Status, String> {
        let config = self.config()?;
        Ok(Status {
            connected: config.is_some(),
            url: config
                .map(|config| config.url)
                .unwrap_or_else(|| DEFAULT_GITLAB_URL.into()),
            ..Default::default()
        })
    }

    fn connect(&self, credentials: Credentials) -> Result<Status, String> {
        let url = normalize_gitlab_url(&credentials.url)?;
        let token = credentials.token.trim().to_string();
        if token.is_empty() {
            return Err("Enter an API token".into());
        }
        let config = GitlabConfig { url, token };
        let response = gitlab_get(&config, "/user")?;
        if response.value.get("id").and_then(Value::as_i64).is_none() {
            return Err("GitLab did not return the current user".into());
        }
        self.config_file().write(&config)?;
        Ok(Status {
            connected: true,
            url: config.url,
            ..Default::default()
        })
    }

    fn disconnect(&self, url: &str) -> Result<Status, String> {
        self.config_file().delete()?;
        Ok(Status {
            connected: false,
            url: normalize_gitlab_url(url).unwrap_or_else(|_| DEFAULT_GITLAB_URL.into()),
            ..Default::default()
        })
    }

    fn list(&self, request: &ListRequest) -> Result<Listing, String> {
        let config = self.require_config()?;
        let state = request.state.filters.fetch_state();
        list_by_repo(
            Provider::GitLab,
            request,
            |project| {
                cached_repos(Provider::GitLab, Path::new(&config.url), project, || {
                    gitlab_repo_for(project, &config.url).map(|repo| vec![repo])
                })
                .ok()
            },
            |_, repo, kind| gitlab_list_work_items_for(&config, repo, kind, state, request.limit),
            |kind| gitlab_list_todos_for(&config, kind, request.limit),
        )
    }

    fn details(&self, item: &Item) -> Result<Details, String> {
        let config = self.require_config()?;
        let repo = validate_repo(&item.repo)?;
        gitlab_work_item_details_for(&config, &repo, &item.kind, item.number)
    }

    fn thread(&self, item: &Item) -> Result<Thread, String> {
        let config = self.require_config()?;
        let repo = validate_repo(&item.repo)?;
        gitlab_work_item_thread_for(&config, &repo, &item.kind, item.number)
    }

    fn comment(&self, item: &Item, body: &str, _reply_to: &str) -> Result<String, String> {
        let config = self.require_config()?;
        let repo = validate_repo(&item.repo)?;
        gitlab_work_item_comment_for(&config, &repo, &item.kind, item.number, body)
    }

    fn diff(&self, item: &Item) -> Result<Diff, String> {
        let config = self.require_config()?;
        let repo = validate_repo(&item.repo)?;
        gitlab_mr_diff_for(&config, &repo, item.number)
    }
}

fn gitlab_list_work_items_for(
    config: &GitlabConfig,
    repo: &str,
    kind: &str,
    state: &str,
    limit: u32,
) -> Result<Vec<Item>, String> {
    validate_kind(kind, Provider::GitLab)?;
    let resource = resource_for_kind(kind);
    let state = if state.trim().eq_ignore_ascii_case("all") {
        "all"
    } else {
        "opened"
    };
    let limit = limit.clamp(1, super::MAX_FETCH_LIMIT);
    let max_pages = super::MAX_FETCH_LIMIT / super::PAGE_SIZE + 1;
    let mut items = Vec::new();
    let mut page = 1;
    loop {
        // `page` is relative to `per_page`, so it must not change between pages.
        let per_page = super::PAGE_SIZE;
        let path = format!(
            "/projects/{}/{resource}?state={state}&order_by=updated_at&sort=desc&per_page={per_page}&page={page}&with_labels_details=true&scope=all",
            encode_path_component(repo)
        );
        let response = gitlab_get(config, &path)?;
        let batch = parse_work_items(&response.value, kind, repo)?;
        let empty = batch.is_empty();
        items.extend(batch);
        if !response.has_next_page || empty || items.len() >= limit as usize || page >= max_pages {
            break;
        }
        page += 1;
    }
    items.truncate(limit as usize);
    Ok(items)
}

fn gitlab_list_todos_for(
    config: &GitlabConfig,
    kind: &str,
    limit: u32,
) -> Result<Vec<Item>, String> {
    validate_kind(kind, Provider::GitLab)?;
    let target_type = if kind == "pr" {
        "MergeRequest"
    } else {
        "Issue"
    };
    let limit = limit.clamp(1, super::MAX_FETCH_LIMIT);
    let max_pages = super::MAX_FETCH_LIMIT / super::PAGE_SIZE + 1;
    let mut items = Vec::new();
    let mut page = 1;
    loop {
        // `page` is relative to `per_page`, so it must not change between pages.
        let per_page = super::PAGE_SIZE;
        let path =
            format!("/todos?state=pending&type={target_type}&per_page={per_page}&page={page}");
        let response = gitlab_get(config, &path)?;
        let batch = parse_todos(&response.value, kind)?;
        let empty = batch.is_empty();
        items.extend(batch);
        if !response.has_next_page || empty || items.len() >= limit as usize || page >= max_pages {
            break;
        }
        page += 1;
    }
    items.truncate(limit as usize);
    Ok(items)
}

fn gitlab_work_item_details_for(
    config: &GitlabConfig,
    repo: &str,
    kind: &str,
    number: i64,
) -> Result<Details, String> {
    validate_item(kind, number, Provider::GitLab)?;
    let path = item_path(repo, kind, number);
    let response = gitlab_get(config, &path)?;
    parse_work_item_details(&response.value, kind)
}

fn gitlab_work_item_thread_for(
    config: &GitlabConfig,
    repo: &str,
    kind: &str,
    number: i64,
) -> Result<Thread, String> {
    validate_item(kind, number, Provider::GitLab)?;
    let path = format!(
        "{}/notes?order_by=created_at&sort=desc&per_page=100",
        item_path(repo, kind, number)
    );
    let response = gitlab_get(config, &path)?;
    parse_work_item_thread(
        &response.value,
        &config.url,
        repo,
        kind,
        number,
        response.has_next_page,
    )
}

fn gitlab_work_item_comment_for(
    config: &GitlabConfig,
    repo: &str,
    kind: &str,
    number: i64,
    body: &str,
) -> Result<String, String> {
    validate_item(kind, number, Provider::GitLab)?;
    let body = body.trim();
    if body.is_empty() {
        return Err("Comment cannot be empty".into());
    }
    let path = format!("{}/notes", item_path(repo, kind, number));
    let response = gitlab_post_form(config, &path, &[("body", body)])?;
    let id = response
        .value
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "GitLab did not return a comment".to_string())?;
    Ok(note_url(&config.url, repo, kind, number, id))
}

fn gitlab_mr_diff_for(config: &GitlabConfig, repo: &str, number: i64) -> Result<Diff, String> {
    validate_item("pr", number, Provider::GitLab)?;
    let path = format!(
        "/projects/{}/merge_requests/{number}/diffs?per_page=100",
        encode_path_component(repo)
    );
    match gitlab_get_request(config, &path).call() {
        // Older self-hosted GitLab versions expose /changes but not /diffs.
        // Match the HTTP status so permission and transport errors still surface.
        Err(ureq::Error::Status(404, _)) => {
            let path = format!("{}/changes", item_path(repo, "pr", number));
            let response = gitlab_get(config, &path)?;
            let changes = response
                .value
                .get("changes")
                .ok_or_else(|| "GitLab did not return merge request diffs".to_string())?;
            let overflow = response
                .value
                .get("overflow")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            parse_mr_diff(changes, response.has_next_page || overflow)
        }
        result => {
            let response = read_gitlab_response(result)?;
            parse_mr_diff(&response.value, response.has_next_page)
        }
    }
}

fn resource_for_kind(kind: &str) -> &'static str {
    if kind == "pr" {
        "merge_requests"
    } else {
        "issues"
    }
}

fn item_path(repo: &str, kind: &str, number: i64) -> String {
    format!(
        "/projects/{}/{}/{number}",
        encode_path_component(repo),
        resource_for_kind(kind)
    )
}

fn parse_work_items(value: &Value, kind: &str, repo: &str) -> Result<Vec<Item>, String> {
    let rows = value
        .as_array()
        .ok_or_else(|| "GitLab did not return work items".to_string())?;
    Ok(rows
        .iter()
        .filter_map(|row| parse_work_item(row, kind, repo))
        .collect())
}

fn parse_todos(value: &Value, kind: &str) -> Result<Vec<Item>, String> {
    let rows = value
        .as_array()
        .ok_or_else(|| "GitLab did not return to-do items".to_string())?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let repo = row
                .get("project")
                .and_then(|project| trimmed_field(project, "path_with_namespace"))?;
            if !valid_project_path(&repo) {
                return None;
            }
            let target = row.get("target")?;
            let mut item = parse_work_item(target, kind, &repo)?;
            if item.url.is_empty() {
                item.url = trimmed_field(row, "target_url").unwrap_or_default();
            }
            if item.updated_at.is_empty() {
                item.updated_at = trimmed_field(row, "created_at").unwrap_or_default();
            }
            item.attention_reason = trimmed_field(row, "action_name").unwrap_or_default();
            Some(item)
        })
        .collect())
}

fn parse_work_item(row: &Value, kind: &str, repo: &str) -> Option<Item> {
    let number = row.get("iid").and_then(Value::as_i64)?;
    if number <= 0 {
        return None;
    }
    let title = trimmed_field(row, "title").unwrap_or_default();
    let title_lower = title.to_ascii_lowercase();
    let draft = kind == "pr"
        && (row.get("draft").and_then(Value::as_bool).unwrap_or(false)
            || row
                .get("work_in_progress")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || title_lower.starts_with("draft:")
            || title_lower.starts_with("wip:"));
    Some(Item {
        provider: Provider::GitLab,
        kind: kind.into(),
        number,
        title,
        url: trimmed_field(row, "web_url").unwrap_or_default(),
        state: normalize_state(&trimmed_field(row, "state").unwrap_or_default()),
        updated_at: trimmed_field(row, "updated_at").unwrap_or_default(),
        labels: parse_labels(row),
        assignees: parse_assignees(row),
        draft,
        repo: repo.into(),
        ..Item::default()
    })
}

fn validate_repo(repo: &str) -> Result<String, String> {
    let repo = repo.trim();
    if valid_project_path(repo) {
        Ok(repo.to_string())
    } else {
        Err("Invalid GitLab project".into())
    }
}

fn parse_work_item_details(value: &Value, kind: &str) -> Result<Details, String> {
    if !value.is_object() {
        return Err("GitLab did not return that item".into());
    }
    let author = value.get("author");
    Ok(Details {
        body: trimmed_field(value, "description").unwrap_or_default(),
        author: author
            .and_then(|author| trimmed_field(author, "username"))
            .or_else(|| author.and_then(|author| trimmed_field(author, "name")))
            .unwrap_or_default(),
        author_avatar_url: author
            .and_then(|author| trimmed_field(author, "avatar_url"))
            .unwrap_or_default(),
        base_ref_name: if kind == "pr" {
            trimmed_field(value, "target_branch").unwrap_or_default()
        } else {
            String::new()
        },
        head_ref_name: if kind == "pr" {
            trimmed_field(value, "source_branch").unwrap_or_default()
        } else {
            String::new()
        },
        ..Details::default()
    })
}

fn parse_work_item_thread(
    value: &Value,
    base_url: &str,
    repo: &str,
    kind: &str,
    number: i64,
    has_next_page: bool,
) -> Result<Thread, String> {
    let rows = value
        .as_array()
        .ok_or_else(|| "GitLab did not return comments".to_string())?;
    let mut comments: Vec<Comment> = rows
        .iter()
        .filter(|row| !row.get("system").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|row| {
            let id = row.get("id").and_then(Value::as_i64)?;
            let author = row.get("author");
            Some(Comment {
                id: id.to_string(),
                kind: "comment".into(),
                author: author
                    .and_then(|author| trimmed_field(author, "username"))
                    .or_else(|| author.and_then(|author| trimmed_field(author, "name")))
                    .unwrap_or_default(),
                author_avatar_url: author
                    .and_then(|author| trimmed_field(author, "avatar_url"))
                    .unwrap_or_default(),
                body: trimmed_field(row, "body").unwrap_or_default(),
                created_at: trimmed_field(row, "created_at").unwrap_or_default(),
                url: note_url(base_url, repo, kind, number, id),
                resolved: row
                    .get("resolved")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                ..Comment::default()
            })
        })
        .collect();
    comments.reverse();
    Ok(Thread {
        comments,
        truncated: has_next_page,
        ..Thread::default()
    })
}

fn parse_mr_diff(value: &Value, has_next_page: bool) -> Result<Diff, String> {
    let rows = value
        .as_array()
        .ok_or_else(|| "GitLab did not return merge request diffs".to_string())?;
    let mut files = Vec::new();
    let mut patch = String::new();
    let mut total_additions = 0;
    let mut total_deletions = 0;
    let mut truncated = has_next_page;

    for row in rows {
        let old_path = trimmed_field(row, "old_path").unwrap_or_default();
        let new_path = trimmed_field(row, "new_path").unwrap_or_else(|| old_path.clone());
        if new_path.is_empty() && old_path.is_empty() {
            continue;
        }
        let diff = string_field_preserve(row, "diff").unwrap_or_default();
        let (additions, deletions) = diff_counts(&diff);
        total_additions += additions;
        total_deletions += deletions;
        files.push(DiffFile {
            path: if new_path.is_empty() {
                old_path.clone()
            } else {
                new_path.clone()
            },
            additions,
            deletions,
        });
        truncated |= row
            .get("too_large")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || row
                .get("collapsed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if diff.is_empty() || patch.len() >= MAX_DIFF_BYTES {
            continue;
        }
        let block = gitlab_diff_block(row, &old_path, &new_path, &diff);
        if patch.len() + block.len() > MAX_DIFF_BYTES {
            truncated = true;
            continue;
        }
        patch.push_str(&block);
    }

    Ok(Diff {
        additions: total_additions,
        deletions: total_deletions,
        files,
        patch,
        truncated,
    })
}

fn gitlab_diff_block(row: &Value, old_path: &str, new_path: &str, diff: &str) -> String {
    let old = if old_path.is_empty() {
        new_path
    } else {
        old_path
    };
    let new = if new_path.is_empty() {
        old_path
    } else {
        new_path
    };
    let mut block = format!("diff --git a/{old} b/{new}\n");
    if row
        .get("new_file")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        block.push_str("new file mode 100644\n");
    }
    if row
        .get("deleted_file")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        block.push_str("deleted file mode 100644\n");
    }
    if row
        .get("renamed_file")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        block.push_str(&format!("rename from {old}\nrename to {new}\n"));
    }
    let old_header = if row
        .get("new_file")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "/dev/null".to_string()
    } else {
        format!("a/{old}")
    };
    let new_header = if row
        .get("deleted_file")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "/dev/null".to_string()
    } else {
        format!("b/{new}")
    };
    block.push_str(&format!("--- {old_header}\n+++ {new_header}\n"));
    block.push_str(diff);
    if !diff.ends_with('\n') {
        block.push('\n');
    }
    block
}

fn diff_counts(diff: &str) -> (i64, i64) {
    let mut additions = 0;
    let mut deletions = 0;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }
    (additions, deletions)
}

fn parse_labels(row: &Value) -> Vec<Label> {
    row.get("labels")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| {
                    if let Some(name) = label.as_str() {
                        return Some(Label {
                            name: name.trim().to_string(),
                            color: String::new(),
                        });
                    }
                    let name = trimmed_field(label, "name")?;
                    Some(Label {
                        name,
                        color: trimmed_field(label, "color")
                            .unwrap_or_default()
                            .trim_start_matches('#')
                            .to_string(),
                    })
                })
                .filter(|label| !label.name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_assignees(row: &Value) -> Vec<Person> {
    let mut people: Vec<&Value> = row
        .get("assignees")
        .and_then(Value::as_array)
        .map(|people| people.iter().collect())
        .unwrap_or_default();
    if people.is_empty() {
        if let Some(assignee) = row.get("assignee").filter(|value| value.is_object()) {
            people.push(assignee);
        }
    }
    people
        .into_iter()
        .filter_map(|person| {
            let login =
                trimmed_field(person, "username").or_else(|| trimmed_field(person, "name"))?;
            if login.is_empty() {
                return None;
            }
            Some(Person {
                login,
                avatar_url: trimmed_field(person, "avatar_url").unwrap_or_default(),
            })
        })
        .collect()
}

fn normalize_state(state: &str) -> String {
    match state.trim().to_ascii_lowercase().as_str() {
        "opened" | "reopened" => "open".into(),
        other => other.into(),
    }
}

fn note_url(base_url: &str, repo: &str, kind: &str, number: i64, id: i64) -> String {
    let item = if kind == "pr" {
        "merge_requests"
    } else {
        "issues"
    };
    format!(
        "{}/{repo}/-/{item}/{number}#note_{id}",
        base_url.trim_end_matches('/')
    )
}

fn string_field_preserve(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

struct GitlabResponse {
    value: Value,
    has_next_page: bool,
}

fn gitlab_get(config: &GitlabConfig, path: &str) -> Result<GitlabResponse, String> {
    read_gitlab_response(gitlab_get_request(config, path).call())
}

fn gitlab_get_request(config: &GitlabConfig, path: &str) -> ureq::Request {
    let url = format!("{}/api/v4{}", config.url.trim_end_matches('/'), path);
    let agent = gitlab_agent();
    agent
        .get(&url)
        .set("PRIVATE-TOKEN", &config.token)
        .set("Accept", "application/json")
        .set("User-Agent", USER_AGENT)
}

fn gitlab_post_form(
    config: &GitlabConfig,
    path: &str,
    fields: &[(&str, &str)],
) -> Result<GitlabResponse, String> {
    let url = format!("{}/api/v4{}", config.url.trim_end_matches('/'), path);
    let agent = gitlab_agent();
    read_gitlab_response(
        agent
            .post(&url)
            .set("PRIVATE-TOKEN", &config.token)
            .set("Accept", "application/json")
            .set("User-Agent", USER_AGENT)
            .send_form(fields),
    )
}

fn gitlab_agent() -> ureq::Agent {
    shared_agent(&AGENT, false)
}

fn read_gitlab_response(
    result: Result<ureq::Response, ureq::Error>,
) -> Result<GitlabResponse, String> {
    let response = match result {
        Ok(response) => response,
        Err(ureq::Error::Status(401, _)) | Err(ureq::Error::Status(403, _)) => {
            return Err("GitLab access token is invalid or lacks permission".into());
        }
        Err(ureq::Error::Status(status, response)) => {
            let body = response.into_string().unwrap_or_default();
            return Err(gitlab_http_error(status, &body));
        }
        Err(_) => return Err("Could not reach GitLab".into()),
    };
    let status = response.status();
    let has_next_page = response
        .header("X-Next-Page")
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let body = response
        .into_string()
        .map_err(|_| "GitLab returned an unreadable response".to_string())?;
    if !(200..300).contains(&status) {
        return Err(gitlab_http_error(status, &body));
    }
    let value =
        serde_json::from_str(&body).map_err(|_| "GitLab returned invalid JSON".to_string())?;
    Ok(GitlabResponse {
        value,
        has_next_page,
    })
}

fn gitlab_http_error(status: u16, body: &str) -> String {
    let message = serde_json::from_str::<Value>(body).ok().and_then(|value| {
        value
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    });
    message.unwrap_or_else(|| format!("GitLab request failed ({status})"))
}

fn normalize_gitlab_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let raw = if raw.is_empty() {
        DEFAULT_GITLAB_URL
    } else {
        raw
    };
    if raw.contains("://") && !raw.starts_with("https://") && !raw.starts_with("http://") {
        return Err("GitLab URL must use HTTP or HTTPS".into());
    }
    let value = if raw.starts_with("https://") || raw.starts_with("http://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let (_, rest) = value
        .split_once("://")
        .ok_or_else(|| "GitLab URL must use HTTP or HTTPS".to_string())?;
    let path = rest.split_once('/').map(|(_, path)| path).unwrap_or("");
    if rest.is_empty()
        || rest.starts_with('/')
        || rest.contains('@')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('\\')
        || rest.chars().any(char::is_whitespace)
        || path.split('/').any(|segment| {
            matches!(
                segment.to_ascii_lowercase().as_str(),
                "." | ".." | "%2e" | "%2e%2e" | "%2e." | ".%2e"
            )
        })
    {
        return Err("GitLab URL is invalid".into());
    }
    let normalized = value.trim_end_matches('/');
    let normalized = normalized.strip_suffix("/api/v4").unwrap_or(normalized);
    Ok(normalized.trim_end_matches('/').to_string())
}

fn gitlab_repo_for(root: &Path, gitlab_url: &str) -> Result<String, String> {
    repo_from_remotes(
        root,
        |remote| project_from_remote(remote, gitlab_url),
        "No GitLab remote matches the configured host",
    )
}

fn project_from_remote(remote: &str, gitlab_url: &str) -> Option<String> {
    let configured = configured_remote(gitlab_url)?;
    let (authority, mut path) = remote_authority_path(remote)?;
    if host_without_port(&authority) != host_without_port(&configured.authority) {
        return None;
    }
    path = path.trim_matches('/').to_string();
    let prefix = configured.path.trim_matches('/');
    if !prefix.is_empty() {
        path = path.strip_prefix(&format!("{prefix}/"))?.to_string();
    }
    if let Some(stripped) = path.strip_suffix(".git") {
        path = stripped.to_string();
    }
    if !valid_project_path(&path) {
        return None;
    }
    Some(path)
}

struct ConfiguredRemote {
    authority: String,
    path: String,
}

fn configured_remote(url: &str) -> Option<ConfiguredRemote> {
    let normalized = normalize_gitlab_url(url).ok()?;
    let (_, rest) = normalized.split_once("://")?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    Some(ConfiguredRemote {
        authority: authority.to_ascii_lowercase(),
        path: path.to_string(),
    })
}

fn remote_authority_path(remote: &str) -> Option<(String, String)> {
    let remote = remote.trim();
    if let Some((_, rest)) = remote.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        let authority = authority.rsplit('@').next()?.to_ascii_lowercase();
        return Some((authority, path.to_string()));
    }
    let (user_host, path) = remote.split_once(':')?;
    let authority = user_host.rsplit('@').next()?.to_ascii_lowercase();
    Some((authority, path.to_string()))
}

fn host_without_port(authority: &str) -> String {
    let authority = authority.trim().to_ascii_lowercase();
    if authority.starts_with('[') {
        return authority
            .split(']')
            .next()
            .map(|host| format!("{host}]"))
            .unwrap_or(authority);
    }
    authority
        .split(':')
        .next()
        .unwrap_or(&authority)
        .to_string()
}

fn valid_project_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    parts.len() >= 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && !part.chars().any(char::is_whitespace)
                && !part.contains(['?', '#', '\\'])
        })
}

fn read_config(file: &ConfigFile) -> Result<Option<GitlabConfig>, String> {
    let Some(mut config) = file.read::<GitlabConfig>("GitLab settings are invalid")? else {
        return Ok(None);
    };
    config.url = normalize_gitlab_url(&config.url)?;
    config.token = config.token.trim().to_string();
    Ok((!config.token.is_empty()).then_some(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_recorded_merge_request_list_fills_the_shared_item() {
        let rows = json!([{"iid":7,"title":"Draft: Fix login","web_url":"https://gitlab.com/acme/app/-/merge_requests/7",
            "state":"opened","updated_at":"2026-10-02T09:30:00Z",
            "labels":[{"name":"bug","color":"#ff0000"},"plain"],
            "assignees":[{"username":"ada","avatar_url":"https://gitlab.com/a.png"}]}]);
        let items = parse_work_items(&rows, "pr", "acme/app").unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.provider, Provider::GitLab);
        assert_eq!((item.kind.as_str(), item.number), ("pr", 7));
        assert_eq!(item.title, "Draft: Fix login");
        assert_eq!(item.url, "https://gitlab.com/acme/app/-/merge_requests/7");
        assert_eq!(item.updated_at, "2026-10-02T09:30:00Z");
        assert!(item.draft);
        assert_eq!(
            item.labels,
            [
                Label {
                    name: "bug".into(),
                    color: "ff0000".into()
                },
                Label {
                    name: "plain".into(),
                    color: String::new()
                }
            ]
        );
        assert_eq!(
            item.assignees,
            [Person {
                login: "ada".into(),
                avatar_url: "https://gitlab.com/a.png".into()
            }]
        );
        assert_eq!(item.repo, "acme/app");
    }

    #[test]
    fn recorded_details_thread_and_diff_fill_the_shared_types() {
        let details = parse_work_item_details(
            &json!({"description":"Body","author":{"username":"ada","avatar_url":"https://x/a.png"},
                "target_branch":"main","source_branch":"fix"}),
            "pr",
        )
        .unwrap();
        assert_eq!(details.body, "Body");
        assert_eq!(details.author, "ada");
        assert_eq!(details.author_avatar_url, "https://x/a.png");
        assert_eq!(
            (
                details.base_ref_name.as_str(),
                details.head_ref_name.as_str()
            ),
            ("main", "fix")
        );

        let thread = parse_work_item_thread(
            &json!([{"id":5,"system":false,"body":"LGTM","created_at":"2026-10-02T10:00:00Z",
                "author":{"username":"bob","avatar_url":"https://x/b.png"},"resolved":true},
                {"id":6,"system":true,"body":"merged"}]),
            "https://gitlab.com",
            "acme/app",
            "pr",
            7,
            true,
        )
        .unwrap();
        assert!(thread.truncated);
        assert_eq!(
            thread.comments,
            [Comment {
                id: "5".into(),
                kind: "comment".into(),
                author: "bob".into(),
                author_avatar_url: "https://x/b.png".into(),
                body: "LGTM".into(),
                created_at: "2026-10-02T10:00:00Z".into(),
                url: "https://gitlab.com/acme/app/-/merge_requests/7#note_5".into(),
                resolved: true,
                ..Comment::default()
            }]
        );

        let diff = parse_mr_diff(
            &json!([{"old_path":"a.rs","new_path":"a.rs","diff":"@@ -1 +1 @@\n-a\n+b\n+c\n"}]),
            false,
        )
        .unwrap();
        assert_eq!((diff.additions, diff.deletions), (2, 1));
        assert_eq!(
            diff.files,
            [DiffFile {
                path: "a.rs".into(),
                additions: 2,
                deletions: 1
            }]
        );
        assert!(diff.patch.starts_with("diff --git a/a.rs b/a.rs\n"));
    }

    #[test]
    fn a_to_do_names_the_repository_it_belongs_to() {
        let rows = json!([{"action_name":"review_requested","created_at":"2026-10-03T00:00:00Z",
            "project":{"path_with_namespace":"acme/app"},
            "target":{"iid":9,"title":"Fix","web_url":"https://gitlab.com/acme/app/-/merge_requests/9",
                "state":"opened"}}]);
        let items = parse_todos(&rows, "pr").unwrap();
        assert_eq!(items[0].repo, "acme/app");
        assert_eq!(items[0].attention_reason, "review_requested");
        assert_eq!(items[0].updated_at, "2026-10-03T00:00:00Z");
    }

    #[test]
    fn only_remotes_on_the_configured_host_name_a_project() {
        assert_eq!(
            project_from_remote("git@gitlab.com:acme/app.git", "https://gitlab.com").as_deref(),
            Some("acme/app")
        );
        assert_eq!(
            project_from_remote("https://other.example/acme/app.git", "https://gitlab.com"),
            None
        );
    }

    #[test]
    fn an_instance_url_loses_its_api_suffix_and_refuses_credentials_and_climbing_paths() {
        for (typed, url) in [
            ("", "https://gitlab.com"),
            ("git.example.com", "https://git.example.com"),
            ("https://git.example.com/api/v4/", "https://git.example.com"),
            ("https://example.com/gitlab/", "https://example.com/gitlab"),
        ] {
            assert_eq!(normalize_gitlab_url(typed).unwrap(), url, "{typed:?}");
        }
        for refused in [
            "ssh://git.example.com",
            "https://me:secret@git.example.com",
            "https://git.example.com/a/../b",
            "https://git.example.com/%2e%2e/b",
            "https://git.example.com?x=1",
            "https://git.example.com/a b",
        ] {
            assert!(normalize_gitlab_url(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn diff_counts_ignore_the_file_headers() {
        let diff = "--- a/x\n+++ b/x\n@@ -1,2 +1,3 @@\n keep\n-old\n+new\n+more\n";
        assert_eq!(diff_counts(diff), (2, 1));
        assert_eq!(diff_counts(""), (0, 0));
    }
}
