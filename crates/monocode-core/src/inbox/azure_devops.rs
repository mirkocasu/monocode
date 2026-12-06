//! Network parsing and secret-file formats are the desktop app's.
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::adapter::{
    cached_repos, encode_path_component as encode_segment, list_by_repo, repo_from_remotes,
    shared_agent, validate_item, validate_kind, Adapter, ConfigFile, Credentials, ListRequest,
    Listing,
};
use super::{Comment, Details, Diff, DiffFile, Item, Label, Person, Provider, Status, Thread};
use crate::util::json::trimmed_field;

const CONFIG_FILE: &str = "azure-devops-config.json";
const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
/// Per-file content cap for hunk generation; larger files stay listed.
const MAX_DIFF_FILE_BYTES: usize = 512 * 1024;
/// Hunks render for the first N files; the rest stay listed without hunks.
const MAX_DIFF_HUNK_FILES: usize = 40;
const USER_AGENT: &str = "MonoCode";
const API_VERSION: &str = "7.1";
const CONNECTION_DATA_API_VERSION: &str = "7.1-preview.1";
const WIT_COMMENTS_API_VERSION: &str = "7.1-preview.4";
static AGENT: OnceLock<ureq::Agent> = OnceLock::new();

#[derive(Serialize, Deserialize, Clone)]
struct AzureDevOpsConfig {
    url: String,
    token: String,
}

pub(super) struct AzureDevOps<'a> {
    pub data_dir: &'a Path,
}

impl AzureDevOps<'_> {
    fn config_file(&self) -> ConfigFile {
        ConfigFile::new(self.data_dir, CONFIG_FILE)
    }
    fn config(&self) -> Result<Option<AzureDevOpsConfig>, String> {
        read_config(&self.config_file())
    }
    fn require_config(&self) -> Result<AzureDevOpsConfig, String> {
        self.config()?
            .ok_or_else(|| "Connect Azure DevOps in Settings".to_string())
    }
}

impl Adapter for AzureDevOps<'_> {
    fn status(&self) -> Result<Status, String> {
        Ok(match self.config()? {
            Some(config) => Status {
                connected: true,
                organization: organization_from_url(&config.url),
                url: config.url,
                ..Default::default()
            },
            None => Status::default(),
        })
    }

    fn connect(&self, credentials: Credentials) -> Result<Status, String> {
        let url = normalize_azure_devops_url(&credentials.url)?;
        let token = credentials.token.trim().to_string();
        if token.is_empty() {
            return Err("Enter an API token".into());
        }
        let config = AzureDevOpsConfig { url, token };
        // Validates the PAT and fails fast on 401/203 (non-visualstudio passthrough).
        let user_id = azure_current_user_id(&config)?;
        if user_id.trim().is_empty() {
            return Err("Azure DevOps did not return the current user".into());
        }
        self.config_file().write(&config)?;
        Ok(Status {
            connected: true,
            organization: organization_from_url(&config.url),
            url: config.url,
            ..Default::default()
        })
    }

    fn disconnect(&self, url: &str) -> Result<Status, String> {
        self.config_file().delete()?;
        let url = normalize_azure_devops_url(url).unwrap_or_default();
        Ok(Status {
            connected: false,
            organization: organization_from_url(&url),
            url,
            ..Default::default()
        })
    }

    fn list(&self, request: &ListRequest) -> Result<Listing, String> {
        let config = self.require_config()?;
        let state = request.state.filters.fetch_state();
        list_by_repo(
            Provider::AzureDevOps,
            request,
            |project| {
                cached_repos(
                    Provider::AzureDevOps,
                    Path::new(&config.url),
                    project,
                    || azure_devops_repo_for(project, &config.url).map(|repo| vec![repo]),
                )
                .ok()
            },
            |_, repo, kind| {
                azure_devops_list_work_items_for(&config, repo, kind, state, request.limit)
            },
            |kind| azure_devops_list_todos_for(&config, kind, request.limit),
        )
    }

    fn details(&self, item: &Item) -> Result<Details, String> {
        let config = self.require_config()?;
        // Boards work items carry only the project name in `repo`, so per-kind
        // validation happens inside the helper instead of here.
        azure_devops_work_item_details_for(&config, &item.repo, &item.kind, item.number)
    }

    fn thread(&self, item: &Item) -> Result<Thread, String> {
        let config = self.require_config()?;
        azure_devops_work_item_thread_for(&config, &item.repo, &item.kind, item.number)
    }

    fn comment(&self, item: &Item, body: &str, _reply_to: &str) -> Result<String, String> {
        let config = self.require_config()?;
        azure_devops_work_item_comment_for(&config, &item.repo, &item.kind, item.number, body)
    }

    fn diff(&self, item: &Item) -> Result<Diff, String> {
        let config = self.require_config()?;
        let repo = validate_repo(&item.repo)?;
        azure_devops_mr_diff_for(&config, &repo, item.number)
    }
}

fn azure_devops_list_work_items_for(
    config: &AzureDevOpsConfig,
    repo: &str,
    kind: &str,
    state: &str,
    limit: u32,
) -> Result<Vec<Item>, String> {
    validate_kind(kind, Provider::AzureDevOps)?;
    let (project, repo_name) = split_repo(repo)?;
    let limit = limit.clamp(1, super::MAX_FETCH_LIMIT);
    if kind == "pr" {
        return azure_list_prs_for(config, &project, &repo_name, state, limit);
    }
    azure_list_wit_for(config, Some(&project), false, state, limit)
}

fn azure_devops_list_todos_for(
    config: &AzureDevOpsConfig,
    kind: &str,
    limit: u32,
) -> Result<Vec<Item>, String> {
    validate_kind(kind, Provider::AzureDevOps)?;
    let limit = limit.clamp(1, super::MAX_FETCH_LIMIT);
    if kind == "pr" {
        return azure_list_pr_reviews_for(config, limit);
    }
    let mut items = azure_list_wit_for(config, None, true, "open", limit)?;
    for item in &mut items {
        if item.attention_reason.is_empty() {
            item.attention_reason = "assigned".into();
        }
    }
    Ok(items)
}

fn azure_devops_work_item_details_for(
    config: &AzureDevOpsConfig,
    repo: &str,
    kind: &str,
    number: i64,
) -> Result<Details, String> {
    validate_item(kind, number, Provider::AzureDevOps)?;
    if kind == "pr" {
        let (project, repo_name) = split_repo(repo)?;
        let path = format!(
            "/{}/_apis/git/repositories/{}/pullrequests/{}?api-version={}",
            encode_segment(&project),
            encode_segment(&repo_name),
            number,
            API_VERSION
        );
        let response = azure_get(config, &path)?;
        return parse_pr_details(&response.value);
    }
    let path = format!(
        "/_apis/wit/workitems/{}?$expand=relations&api-version={}",
        number, API_VERSION
    );
    let response = azure_get(config, &path)?;
    parse_wit_details(&response.value)
}

fn azure_devops_work_item_thread_for(
    config: &AzureDevOpsConfig,
    repo: &str,
    kind: &str,
    number: i64,
) -> Result<Thread, String> {
    validate_item(kind, number, Provider::AzureDevOps)?;
    if kind == "pr" {
        let (project, repo_name) = split_repo(repo)?;
        let path = format!(
            "/{}/_apis/git/repositories/{}/pullrequests/{}/threads?api-version={}",
            encode_segment(&project),
            encode_segment(&repo_name),
            number,
            API_VERSION
        );
        let response = azure_get(config, &path)?;
        let pr_url = pr_web_url(config, &project, &repo_name, number);
        return parse_pr_thread(&response.value, &pr_url, response.truncated);
    }
    let project = wit_project(repo)?;
    let path = format!(
        "/{}/_apis/wit/workitems/{}/comments?api-version={}",
        encode_segment(&project),
        number,
        WIT_COMMENTS_API_VERSION
    );
    let response = azure_get(config, &path)?;
    parse_wit_thread(&response.value, response.truncated)
}

fn azure_devops_work_item_comment_for(
    config: &AzureDevOpsConfig,
    repo: &str,
    kind: &str,
    number: i64,
    body: &str,
) -> Result<String, String> {
    validate_item(kind, number, Provider::AzureDevOps)?;
    let body = body.trim();
    if body.is_empty() {
        return Err("Comment cannot be empty".into());
    }
    if kind == "pr" {
        let (project, repo_name) = split_repo(repo)?;
        let path = format!(
            "/{}/_apis/git/repositories/{}/pullrequests/{}/threads?api-version={}",
            encode_segment(&project),
            encode_segment(&repo_name),
            number,
            API_VERSION
        );
        let payload = json!({
            "comments": [{ "parentCommentId": 0, "content": body, "commentType": 1 }],
            "status": 1,
        });
        azure_post_json(config, &path, payload)?;
        return Ok(pr_web_url(config, &project, &repo_name, number));
    }
    let project = wit_project(repo)?;
    let path = format!(
        "/{}/_apis/wit/workitems/{}/comments?api-version={}",
        encode_segment(&project),
        number,
        WIT_COMMENTS_API_VERSION
    );
    let response = azure_post_json(config, &path, json!({ "text": body }))?;
    Ok(trimmed_field(&response.value, "url").unwrap_or_default())
}

fn azure_devops_mr_diff_for(
    config: &AzureDevOpsConfig,
    repo: &str,
    number: i64,
) -> Result<Diff, String> {
    validate_item("pr", number, Provider::AzureDevOps)?;
    let (project, repo_name) = split_repo(repo)?;
    let iterations_path = format!(
        "/{}/_apis/git/repositories/{}/pullrequests/{}/iterations?api-version={}",
        encode_segment(&project),
        encode_segment(&repo_name),
        number,
        API_VERSION
    );
    let iterations = azure_get(config, &iterations_path)?;
    let Some((iteration_id, source_sha, base_sha)) = latest_iteration_commits(&iterations.value)
    else {
        return Ok(Diff::default());
    };
    let changes_path = format!(
        "/{}/_apis/git/repositories/{}/pullrequests/{}/iterations/{}/changes?$top=100&api-version={}",
        encode_segment(&project),
        encode_segment(&repo_name),
        number,
        iteration_id,
        API_VERSION
    );
    let response = azure_get(config, &changes_path)?;
    let changes = parse_iteration_change_list(&response.value);
    assemble_diff(&changes, response.truncated, |change| {
        diff_iteration_file(config, &project, &repo_name, change, &source_sha, &base_sha)
    })
}

fn assemble_diff(
    changes: &[IterationChange],
    mut truncated: bool,
    mut diff_file: impl FnMut(&IterationChange) -> Result<FileDiff, String>,
) -> Result<Diff, String> {
    let mut files: Vec<DiffFile> = changes
        .iter()
        .map(|change| DiffFile {
            path: change.path.clone(),
            additions: 0,
            deletions: 0,
        })
        .collect();
    let mut patch = String::new();
    let mut additions = 0_i64;
    let mut deletions = 0_i64;
    let mut hunked = 0_usize;
    let mut read_any = false;
    let mut failure = None;
    for (index, change) in changes.iter().enumerate() {
        if hunked >= MAX_DIFF_HUNK_FILES {
            truncated = true;
            break;
        }
        let diff = diff_file(change);
        read_any |= diff.is_ok();
        match diff {
            Ok(FileDiff::Ready {
                additions: file_adds,
                deletions: file_dels,
                block,
            }) => {
                hunked += 1;
                additions += file_adds;
                deletions += file_dels;
                if let Some(file) = files.get_mut(index) {
                    file.additions = file_adds;
                    file.deletions = file_dels;
                }
                if patch.len() + block.len() > MAX_DIFF_BYTES {
                    truncated = true;
                    continue;
                }
                patch.push_str(&block);
            }
            Ok(FileDiff::Unchanged) => {
                hunked += 1;
            }
            Ok(FileDiff::Skipped { too_large }) => {
                truncated = truncated || too_large;
            }
            // A single unreadable file must not fail the whole diff; the file
            // stays listed without hunks and the diff says it is incomplete.
            Err(error) => {
                failure.get_or_insert(error);
                truncated = true;
            }
        }
    }
    if let Some(error) = failure.filter(|_| !read_any) {
        return Err(error);
    }
    Ok(Diff {
        additions,
        deletions,
        files,
        patch,
        truncated,
    })
}

// ---- Pull requests ----

fn azure_list_prs_for(
    config: &AzureDevOpsConfig,
    project: &str,
    repo_name: &str,
    state: &str,
    limit: u32,
) -> Result<Vec<Item>, String> {
    let repo = format!("{project}/{repo_name}");
    if state.trim().eq_ignore_ascii_case("all") {
        let mut active = azure_fetch_prs(config, project, repo_name, &repo, "active", limit)?;
        let mut completed = azure_fetch_prs(config, project, repo_name, &repo, "completed", limit)?;
        // Abandoned PRs surface through the "all" view too, like closed GitHub PRs.
        let mut abandoned = azure_fetch_prs(config, project, repo_name, &repo, "abandoned", limit)?;
        let mut items = Vec::new();
        items.append(&mut active);
        items.append(&mut completed);
        items.append(&mut abandoned);
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        items.truncate(limit as usize);
        return Ok(items);
    }
    azure_fetch_prs(config, project, repo_name, &repo, "active", limit)
}

fn azure_fetch_prs(
    config: &AzureDevOpsConfig,
    project: &str,
    repo_name: &str,
    repo: &str,
    status: &str,
    limit: u32,
) -> Result<Vec<Item>, String> {
    let page = super::PAGE_SIZE as usize;
    let mut items = Vec::new();
    // `$skip` counts the rows the service sent, which parsing may drop.
    let mut sent = 0;
    loop {
        let path = format!(
            "/{}/_apis/git/repositories/{}/pullrequests?searchCriteria.status={}&$top={}&$skip={}&api-version={}",
            encode_segment(project),
            encode_segment(repo_name),
            status,
            page,
            sent,
            API_VERSION
        );
        let response = azure_get(config, &path)?;
        let returned = response
            .value
            .get("value")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        items.extend(parse_pr_list(&response.value, repo, &config.url)?);
        sent += returned;
        if returned == 0 || returned < page || items.len() >= limit as usize {
            break;
        }
    }
    items.truncate(limit as usize);
    Ok(items)
}

fn azure_list_pr_reviews_for(config: &AzureDevOpsConfig, limit: u32) -> Result<Vec<Item>, String> {
    let user_id = azure_current_user_id(config)?;
    let page = super::PAGE_SIZE as usize;
    let mut items = Vec::new();
    // `$skip` counts the rows the service sent, which this loop may drop.
    let mut sent = 0;
    loop {
        let path = format!(
            "/_apis/git/pullrequests?searchCriteria.status=active&searchCriteria.reviewerId={}&$top={}&$skip={}&api-version={}",
            encode_segment(&user_id),
            page,
            sent,
            API_VERSION
        );
        let response = azure_get(config, &path)?;
        let rows = response
            .value
            .get("value")
            .and_then(Value::as_array)
            .ok_or_else(|| "Azure DevOps did not return pull requests".to_string())?;
        for row in rows {
            let (project, repo_name) = pr_repo_parts(row);
            let repo = match (project, repo_name) {
                (Some(project), Some(repo_name)) => format!("{project}/{repo_name}"),
                _ => continue,
            };
            if let Some(mut item) = parse_pr(row, &repo, &config.url) {
                if item.attention_reason.is_empty() {
                    item.attention_reason = "review_requested".into();
                }
                items.push(item);
            }
        }
        sent += rows.len();
        if rows.is_empty() || rows.len() < page || items.len() >= limit as usize {
            break;
        }
    }
    items.truncate(limit as usize);
    Ok(items)
}

// ---- Work items (Boards) ----

fn azure_list_wit_for(
    config: &AzureDevOpsConfig,
    project: Option<&str>,
    assigned_to_me: bool,
    state: &str,
    limit: u32,
) -> Result<Vec<Item>, String> {
    let limit = limit.clamp(1, super::MAX_FETCH_LIMIT);
    let wiql = wit_wiql(project, assigned_to_me, state);
    let ids = azure_query_wit_ids(config, &wiql, limit)?;
    let mut items = Vec::new();
    for chunk in ids.chunks(super::PAGE_SIZE as usize) {
        items.extend(azure_fetch_wit_batch(config, chunk)?);
    }
    items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(items)
}

fn wit_wiql(project: Option<&str>, assigned_to_me: bool, state: &str) -> String {
    let mut query = String::from("SELECT [System.Id] FROM WorkItems WHERE ");
    let mut clauses: Vec<String> = Vec::new();
    if let Some(project) = project.map(str::trim).filter(|p| !p.is_empty()) {
        clauses.push(format!(
            "[System.TeamProject] = '{}'",
            project.replace('\'', "''")
        ));
    }
    if assigned_to_me {
        clauses.push("[System.AssignedTo] = @me".into());
    }
    if !state.trim().eq_ignore_ascii_case("all") {
        clauses.push("[System.State] NOT IN ('Closed', 'Done', 'Removed')".into());
    }
    if clauses.is_empty() {
        clauses.push("[System.Id] > 0".into());
    }
    query.push_str(&clauses.join(" AND "));
    query.push_str(" ORDER BY [System.ChangedDate] DESC");
    query
}

fn azure_query_wit_ids(
    config: &AzureDevOpsConfig,
    wiql: &str,
    limit: u32,
) -> Result<Vec<i64>, String> {
    let path = format!("/_apis/wit/wiql?$top={limit}&api-version={API_VERSION}");
    let response = azure_post_json(config, &path, json!({ "query": wiql }))?;
    let relations = response
        .value
        .get("workItems")
        .and_then(Value::as_array)
        .ok_or_else(|| "Azure DevOps did not return work items".to_string())?;
    Ok(relations
        .iter()
        .filter_map(|row| row.get("id").and_then(Value::as_i64))
        .filter(|id| *id > 0)
        .take(limit as usize)
        .collect())
}

fn azure_fetch_wit_batch(config: &AzureDevOpsConfig, ids: &[i64]) -> Result<Vec<Item>, String> {
    let response = azure_get(config, &wit_batch_path(ids))?;
    let rows = response
        .value
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| "Azure DevOps did not return work items".to_string())?;
    let mut items: Vec<Item> = rows.iter().filter_map(parse_wit).collect();
    for item in items.iter_mut().filter(|item| item.url.is_empty()) {
        item.url = wit_web_url(&config.url, &item.repo, item.number);
    }
    items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(items)
}

fn wit_batch_path(ids: &[i64]) -> String {
    let joined = ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let fields = [
        "System.Id",
        "System.Title",
        "System.State",
        "System.ChangedDate",
        "System.CreatedDate",
        "System.AssignedTo",
        "System.Tags",
        "System.TeamProject",
    ]
    .join(",");
    // Azure DevOps refuses $expand together with fields, and the list reads
    // no relations.
    format!("/_apis/wit/workitems?ids={joined}&fields={fields}&api-version={API_VERSION}")
}

// ---- Parsing ----

fn parse_pr_list(value: &Value, repo: &str, base_url: &str) -> Result<Vec<Item>, String> {
    let rows = value
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| "Azure DevOps did not return pull requests".to_string())?;
    Ok(rows
        .iter()
        .filter_map(|row| parse_pr(row, repo, base_url))
        .collect())
}

fn parse_pr(row: &Value, repo: &str, base_url: &str) -> Option<Item> {
    let number = row.get("pullRequestId").and_then(Value::as_i64)?;
    if number <= 0 {
        return None;
    }
    let status = trimmed_field(row, "status").unwrap_or_default();
    Some(Item {
        provider: Provider::AzureDevOps,
        kind: "pr".into(),
        number,
        title: trimmed_field(row, "title").unwrap_or_default(),
        // List responses often omit `_links.web` and even `remoteUrl`, so the
        // last resort builds the standard web URL from request-side data.
        url: pr_link(row)
            .or_else(|| pr_url_from_repository(row, number))
            .or_else(|| pr_url_from_parts(repo, base_url, number))
            .unwrap_or_default(),
        state: normalize_pr_state(&status),
        updated_at: trimmed_field(row, "closedDate")
            .or_else(|| trimmed_field(row, "creationDate"))
            .unwrap_or_default(),
        labels: parse_pr_labels(row),
        assignees: parse_pr_assignees(row),
        draft: row.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        repo: repo.into(),
        ..Item::default()
    })
}

fn parse_pr_details(value: &Value) -> Result<Details, String> {
    if !value.is_object() {
        return Err("Azure DevOps did not return that pull request".into());
    }
    let creator = value.get("createdBy");
    Ok(Details {
        body: trimmed_field(value, "description").unwrap_or_default(),
        author: creator
            .and_then(|user| trimmed_field(user, "displayName"))
            .unwrap_or_default(),
        author_avatar_url: creator
            .and_then(|user| trimmed_field(user, "imageUrl"))
            .or_else(|| {
                creator.and_then(|user| {
                    user.get("_links")
                        .and_then(|links| links.get("avatar"))
                        .and_then(|avatar| trimmed_field(avatar, "href"))
                })
            })
            .unwrap_or_default(),
        base_ref_name: short_ref(&trimmed_field(value, "targetRefName").unwrap_or_default()),
        head_ref_name: short_ref(&trimmed_field(value, "sourceRefName").unwrap_or_default()),
        ..Details::default()
    })
}

fn parse_pr_thread(value: &Value, pr_url: &str, truncated: bool) -> Result<Thread, String> {
    let rows = value
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| "Azure DevOps did not return comments".to_string())?;
    let mut comments: Vec<Comment> = Vec::new();
    for thread in rows {
        let thread_id = thread
            .get("id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .unwrap_or_default();
        let status = trimmed_field(thread, "status").unwrap_or_default();
        let resolved = matches!(
            status.to_ascii_lowercase().as_str(),
            "fixed" | "closed" | "resolved"
        );
        let Some(thread_comments) = thread.get("comments").and_then(Value::as_array) else {
            continue;
        };
        for comment in thread_comments {
            if comment
                .get("isDeleted")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let body = trimmed_field(comment, "content").unwrap_or_default();
            if body.is_empty() {
                continue;
            }
            let author = comment.get("author");
            let comment_id = comment
                .get("id")
                .and_then(Value::as_i64)
                .map(|id| id.to_string())
                .unwrap_or_default();
            comments.push(Comment {
                id: if thread_id.is_empty() {
                    comment_id.clone()
                } else {
                    format!("{thread_id}-{comment_id}")
                },
                kind: "comment".into(),
                author: author
                    .and_then(|user| trimmed_field(user, "displayName"))
                    .unwrap_or_default(),
                author_avatar_url: author
                    .and_then(|user| trimmed_field(user, "imageUrl"))
                    .unwrap_or_default(),
                body,
                created_at: trimmed_field(comment, "publishedDate")
                    .or_else(|| trimmed_field(comment, "lastUpdatedDate"))
                    .unwrap_or_default(),
                url: pr_url.into(),
                resolved,
                thread_id: thread_id.clone(),
                ..Comment::default()
            });
        }
    }
    comments.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    Ok(Thread {
        comments,
        truncated,
        ..Thread::default()
    })
}

fn parse_wit(row: &Value) -> Option<Item> {
    let number = row.get("id").and_then(Value::as_i64)?;
    if number <= 0 {
        return None;
    }
    let fields = row.get("fields")?;
    let project = trimmed_field(fields, "System.TeamProject").unwrap_or_default();
    Some(Item {
        provider: Provider::AzureDevOps,
        kind: "issue".into(),
        number,
        title: trimmed_field(fields, "System.Title").unwrap_or_default(),
        url: row
            .get("_links")
            .and_then(|links| links.get("html"))
            .and_then(|html| trimmed_field(html, "href"))
            .unwrap_or_default(),
        state: normalize_wit_state(&trimmed_field(fields, "System.State").unwrap_or_default()),
        updated_at: trimmed_field(fields, "System.ChangedDate")
            .or_else(|| trimmed_field(fields, "System.CreatedDate"))
            .unwrap_or_default(),
        labels: parse_wit_labels(fields),
        assignees: parse_wit_assignees(fields),
        draft: false,
        repo: project,
        ..Item::default()
    })
}

fn parse_wit_details(value: &Value) -> Result<Details, String> {
    if !value.is_object() {
        return Err("Azure DevOps did not return that work item".into());
    }
    let fields = value
        .get("fields")
        .ok_or_else(|| "Azure DevOps did not return that work item".to_string())?;
    let creator = fields.get("System.CreatedBy");
    Ok(Details {
        body: trimmed_field(fields, "System.Description").unwrap_or_default(),
        author: creator
            .and_then(|user| trimmed_field(user, "displayName"))
            .unwrap_or_default(),
        author_avatar_url: creator
            .and_then(|user| trimmed_field(user, "imageUrl"))
            .unwrap_or_default(),
        ..Details::default()
    })
}

fn parse_wit_thread(value: &Value, truncated: bool) -> Result<Thread, String> {
    let rows = value
        .get("comments")
        .and_then(Value::as_array)
        .ok_or_else(|| "Azure DevOps did not return comments".to_string())?;
    let mut comments: Vec<Comment> = rows
        .iter()
        .filter_map(|row| {
            let id = row
                .get("commentId")
                .or_else(|| row.get("id"))
                .and_then(Value::as_i64)?;
            let body = trimmed_field(row, "text").unwrap_or_default();
            if body.is_empty() {
                return None;
            }
            let author = row.get("createdBy");
            Some(Comment {
                id: id.to_string(),
                kind: "comment".into(),
                author: author
                    .and_then(|user| trimmed_field(user, "displayName"))
                    .unwrap_or_default(),
                author_avatar_url: author
                    .and_then(|user| trimmed_field(user, "imageUrl"))
                    .unwrap_or_default(),
                body,
                created_at: trimmed_field(row, "createdDate").unwrap_or_default(),
                url: trimmed_field(row, "url").unwrap_or_default(),
                ..Comment::default()
            })
        })
        .collect();
    comments.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    let total = value
        .get("totalCount")
        .and_then(Value::as_i64)
        .unwrap_or(comments.len() as i64);
    Ok(Thread {
        truncated: truncated || total > comments.len() as i64,
        comments,
        ..Thread::default()
    })
}

struct IterationChange {
    path: String,
    change_type: String,
}

fn parse_iteration_change_list(value: &Value) -> Vec<IterationChange> {
    let entries = value
        .get("changeEntries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut changes = Vec::new();
    for entry in &entries {
        let item = entry.get("item");
        let path = item
            .and_then(|item| trimmed_field(item, "path"))
            .unwrap_or_default();
        let is_folder = item
            .and_then(|item| item.get("isFolder"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if path.is_empty() || is_folder || path == "/" {
            continue;
        }
        let clean = path.trim_start_matches('/').to_string();
        if clean.is_empty() {
            continue;
        }
        changes.push(IterationChange {
            path: clean,
            change_type: trimmed_field(entry, "changeType").unwrap_or_default(),
        });
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    changes.dedup_by(|a, b| a.path == b.path);
    changes
}

/// Outcome of rendering one changed file. `Skipped` keeps the file listed
/// without hunks; only `too_large` marks the whole diff truncated.
enum FileDiff {
    Ready {
        additions: i64,
        deletions: i64,
        block: String,
    },
    Unchanged,
    Skipped {
        too_large: bool,
    },
}

fn diff_iteration_file(
    config: &AzureDevOpsConfig,
    project: &str,
    repo_name: &str,
    change: &IterationChange,
    source_sha: &str,
    base_sha: &str,
) -> Result<FileDiff, String> {
    let change_type = change.change_type.to_ascii_lowercase();
    let need_base = change_type != "add";
    let need_target = change_type != "delete";
    if need_base && base_sha.trim().is_empty() {
        return Ok(FileDiff::Skipped { too_large: false });
    }
    if need_target && source_sha.trim().is_empty() {
        return Ok(FileDiff::Skipped { too_large: false });
    }
    let base = if need_base {
        azure_file_content(config, project, repo_name, &change.path, base_sha)?
    } else {
        None
    };
    let target = if need_target {
        azure_file_content(config, project, repo_name, &change.path, source_sha)?
    } else {
        None
    };
    if let (Some(FileContent::TooLarge), _) | (_, Some(FileContent::TooLarge)) = (&base, &target) {
        return Ok(FileDiff::Skipped { too_large: true });
    }
    if let (Some(FileContent::Binary), _) | (_, Some(FileContent::Binary)) = (&base, &target) {
        return Ok(FileDiff::Ready {
            additions: 0,
            deletions: 0,
            block: format!(
                "diff --git a/{0} b/{0}\nBinary files a/{0} and b/{0} differ\n",
                change.path
            ),
        });
    }
    let base_bytes = base.and_then(|content| content.into_text());
    let target_bytes = target.and_then(|content| content.into_text());
    if base_bytes.is_none() && target_bytes.is_none() {
        return Ok(FileDiff::Skipped { too_large: false });
    }
    if base_bytes == target_bytes {
        return Ok(FileDiff::Unchanged);
    }
    // Sides are already capped at MAX_DIFF_FILE_BYTES by azure_file_content.
    let is_add = base_bytes.is_none();
    let is_delete = target_bytes.is_none();
    let Some((additions, deletions, hunks)) =
        git_unified_hunks(base_bytes.as_deref(), target_bytes.as_deref())
    else {
        return Ok(FileDiff::Skipped { too_large: false });
    };
    let mut block = format!("diff --git a/{0} b/{0}\n", change.path);
    if is_add {
        block.push_str("new file mode 100644\n");
    }
    if is_delete {
        block.push_str("deleted file mode 100644\n");
    }
    if is_add {
        block.push_str(&format!("--- /dev/null\n+++ b/{}\n", change.path));
    } else if is_delete {
        block.push_str(&format!("--- a/{}\n+++ /dev/null\n", change.path));
    } else {
        block.push_str(&format!("--- a/{0}\n+++ b/{0}\n", change.path));
    }
    block.push_str(&hunks);
    Ok(FileDiff::Ready {
        additions,
        deletions,
        block,
    })
}

enum FileContent {
    Text(Vec<u8>),
    Binary,
    TooLarge,
}

impl FileContent {
    fn into_text(self) -> Option<Vec<u8>> {
        match self {
            FileContent::Text(bytes) => Some(bytes),
            FileContent::Binary | FileContent::TooLarge => None,
        }
    }
}

fn is_binary_bytes(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|byte| *byte == 0)
}

/// Fetch one file version via the Items API. `Ok(None)` means the path does
/// not exist at that commit (the other side of an add/delete).
fn azure_file_content(
    config: &AzureDevOpsConfig,
    project: &str,
    repo_name: &str,
    path: &str,
    sha: &str,
) -> Result<Option<FileContent>, String> {
    let encoded = path
        .split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    let url_path = format!(
        "/{}/_apis/git/repositories/{}/items?path=/{}&versionDescriptor.version={}&versionDescriptor.versionType=commit&includeContent=true&api-version={}",
        encode_segment(project),
        encode_segment(repo_name),
        encoded,
        encode_segment(sha.trim()),
        API_VERSION
    );
    let Some((bytes, _)) = azure_get_bytes(config, &url_path)? else {
        return Ok(None);
    };
    if bytes.len() > MAX_DIFF_FILE_BYTES {
        // Oversized bodies stay listed without hunks; the caller marks the
        // diff truncated.
        return Ok(Some(FileContent::TooLarge));
    }
    Ok(Some(sniff_content(&bytes)))
}

fn sniff_content(bytes: &[u8]) -> FileContent {
    let trimmed_start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .map(|start| &bytes[start..])
        .unwrap_or(&[]);
    if trimmed_start.starts_with(b"{") {
        if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(bytes) {
            if map
                .get("isTruncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return FileContent::TooLarge;
            }
            if let Some(content) = map.get("content").and_then(Value::as_str) {
                let text = content.as_bytes();
                if is_binary_bytes(text) {
                    return FileContent::Binary;
                }
                return FileContent::Text(text.to_vec());
            }
        }
    }
    if is_binary_bytes(bytes) {
        return FileContent::Binary;
    }
    FileContent::Text(bytes.to_vec())
}

/// Creates a temporary directory with an unpredictable name and, on Unix,
/// owner-only permissions, so other local users on a shared machine cannot
/// guess or read the diff scratch files.
fn create_secure_tmp_dir() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!("monocode-ado-diff-{}", uuid::Uuid::new_v4()));
    if fs::create_dir(&dir).is_err() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).is_err() {
            let _ = fs::remove_dir_all(&dir);
            return None;
        }
    }
    Some(dir)
}

/// Unified hunks between two file versions via the local `git` binary (the
/// provider already requires git for remote detection). Returns `None` when
/// the sides are identical or git is unavailable/fails, so callers degrade to
/// a hunk-less file entry instead of failing the whole diff.
fn git_unified_hunks(old: Option<&[u8]>, new: Option<&[u8]>) -> Option<(i64, i64, String)> {
    let dir = create_secure_tmp_dir()?;
    let cleanup = || {
        let _ = fs::remove_dir_all(&dir);
    };
    let old_path = dir.join("old");
    let new_path = dir.join("new");
    if let Some(bytes) = old {
        if fs::write(&old_path, bytes).is_err() {
            cleanup();
            return None;
        }
    }
    if let Some(bytes) = new {
        if fs::write(&new_path, bytes).is_err() {
            cleanup();
            return None;
        }
    }
    // Isolate the subprocess from user configuration: a global
    // `diff.external`, textconv driver, or attributes file could otherwise
    // replace the unified output this parser expects.
    let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let null_file: &Path = Path::new(null_device);
    let output = crate::util::git::git(&dir)
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.quotepath=false",
        ])
        .arg("-c")
        .arg(format!("core.attributesFile={null_device}"))
        .args([
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=3",
            "--no-color",
            "--",
        ])
        .arg(if old.is_some() {
            old_path.as_path()
        } else {
            null_file
        })
        .arg(if new.is_some() {
            new_path.as_path()
        } else {
            null_file
        })
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device)
        .deadline(super::GIT_DEADLINE)
        .output();
    cleanup();
    let output = output.ok()?;
    // Exit 0 means identical; 1 means differences; anything else is a failure.
    if output
        .status
        .code()
        .is_none_or(|code| code != 0 && code != 1)
    {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (additions, deletions, hunks, binary) = parse_git_diff_hunks(&stdout);
    if binary || !hunks.is_empty() {
        return Some((additions, deletions, hunks));
    }
    // Exit 1 without hunks only happens for mode-only changes; surface the
    // file without hunks rather than dropping it.
    if output.status.code() == Some(1) {
        return Some((0, 0, String::new()));
    }
    None
}

/// Split `git diff` output into counts plus the `@@` hunks (or the binary
/// marker). Header lines are regenerated by the caller with repo paths.
fn parse_git_diff_hunks(output: &str) -> (i64, i64, String, bool) {
    let mut additions = 0_i64;
    let mut deletions = 0_i64;
    let mut hunks = String::new();
    let mut in_hunks = false;
    for line in output.lines() {
        if line.starts_with("Binary files ") {
            return (0, 0, String::new(), true);
        }
        if line.starts_with("@@") {
            in_hunks = true;
        }
        if !in_hunks {
            continue;
        }
        hunks.push_str(line);
        hunks.push('\n');
        if line.starts_with('+') && !line.starts_with("+++") {
            additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            deletions += 1;
        }
    }
    (additions, deletions, hunks, false)
}
fn parse_pr_labels(row: &Value) -> Vec<Label> {
    row.get("labels")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| {
                    let name = trimmed_field(label, "name")?;
                    if name.is_empty() {
                        return None;
                    }
                    Some(Label {
                        name,
                        color: String::new(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_pr_assignees(row: &Value) -> Vec<Person> {
    let mut people: Vec<Person> = row
        .get("reviewers")
        .and_then(Value::as_array)
        .map(|reviewers| {
            reviewers
                .iter()
                .filter_map(|reviewer| {
                    let login = trimmed_field(reviewer, "displayName")?;
                    if login.is_empty() {
                        return None;
                    }
                    Some(Person {
                        login,
                        avatar_url: trimmed_field(reviewer, "imageUrl").unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(creator) = row.get("createdBy") {
        if let Some(login) = trimmed_field(creator, "displayName").filter(|name| !name.is_empty()) {
            if !people.iter().any(|person| person.login == login) {
                people.push(Person {
                    login,
                    avatar_url: trimmed_field(creator, "imageUrl").unwrap_or_default(),
                });
            }
        }
    }
    people
}

fn parse_wit_labels(fields: &Value) -> Vec<Label> {
    trimmed_field(fields, "System.Tags")
        .map(|tags| {
            tags.split(';')
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .map(|tag| Label {
                    name: tag.to_string(),
                    color: String::new(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_wit_assignees(fields: &Value) -> Vec<Person> {
    let assigned = fields.get("System.AssignedTo");
    assigned
        .and_then(|user| {
            let login = trimmed_field(user, "displayName")?;
            if login.is_empty() {
                return None;
            }
            Some(vec![Person {
                login,
                avatar_url: trimmed_field(user, "imageUrl").unwrap_or_default(),
            }])
        })
        .unwrap_or_default()
}

fn normalize_pr_state(state: &str) -> String {
    match state.trim().to_ascii_lowercase().as_str() {
        "active" => "open".into(),
        "completed" => "merged".into(),
        "abandoned" => "closed".into(),
        other => other.into(),
    }
}

fn normalize_wit_state(state: &str) -> String {
    match state.trim().to_ascii_lowercase().as_str() {
        "new" | "active" | "to do" | "doing" | "in progress" | "resolved" | "proposed"
        | "approved" | "committed" => "open".into(),
        "closed" | "done" | "removed" | "abandoned" | "cut" => "closed".into(),
        other => other.into(),
    }
}

fn pr_link(row: &Value) -> Option<String> {
    row.get("_links")
        .and_then(|links| links.get("web"))
        .and_then(|web| trimmed_field(web, "href"))
        .filter(|href| !href.is_empty())
}

fn pr_url_from_repository(row: &Value, number: i64) -> Option<String> {
    let remote = row
        .get("repository")
        .and_then(|repo| trimmed_field(repo, "remoteUrl"))
        .filter(|url| !url.is_empty())?;
    Some(format!(
        "{}/pullrequest/{number}",
        remote.trim_end_matches('/')
    ))
}

fn pr_url_from_parts(repo: &str, base_url: &str, number: i64) -> Option<String> {
    let (project, repo_name) = split_repo(repo).ok()?;
    let base = base_url.trim_end_matches('/').trim();
    if base.is_empty() {
        return None;
    }
    Some(format!(
        "{base}/{}/_git/{}/pullrequest/{number}",
        project.trim(),
        repo_name.trim()
    ))
}

fn pr_repo_parts(row: &Value) -> (Option<String>, Option<String>) {
    let repository = row.get("repository");
    let project = repository
        .and_then(|repo| repo.get("project"))
        .and_then(|project| trimmed_field(project, "name"));
    let repo_name = repository.and_then(|repo| trimmed_field(repo, "name"));
    (project, repo_name)
}

/// A work item's page, for responses without `_links`.
fn wit_web_url(base_url: &str, project: &str, number: i64) -> String {
    format!(
        "{}/{}/_workitems/edit/{number}",
        base_url.trim_end_matches('/'),
        encode_segment(project.trim())
    )
}

fn pr_web_url(config: &AzureDevOpsConfig, project: &str, repo: &str, number: i64) -> String {
    format!(
        "{}/{}/_git/{}/pullrequest/{}",
        config.url.trim_end_matches('/'),
        project.trim(),
        repo.trim(),
        number
    )
}

fn short_ref(value: &str) -> String {
    value
        .trim()
        .strip_prefix("refs/heads/")
        .unwrap_or(value.trim())
        .to_string()
}

fn latest_iteration_commits(value: &Value) -> Option<(i64, String, String)> {
    let rows = value.get("value").and_then(Value::as_array)?;
    let row = rows
        .iter()
        .filter(|row| row.get("id").and_then(Value::as_i64).unwrap_or(0) > 0)
        .max_by_key(|row| row.get("id").and_then(Value::as_i64).unwrap_or(0))?;
    let id = row.get("id").and_then(Value::as_i64)?;
    let commit_id = |key: &str| {
        row.get(key)
            .and_then(|commit| trimmed_field(commit, "commitId"))
            .unwrap_or_default()
    };
    let source = commit_id("sourceRefCommit");
    if source.trim().is_empty() {
        return None;
    }
    let base = commit_id("commonRefCommit");
    let base = if base.trim().is_empty() {
        commit_id("targetRefCommit")
    } else {
        base
    };
    if base.trim().is_empty() {
        return None;
    }
    Some((id, source, base))
}

// ---- Validation ----

/// Boards work items carry only the project name in `repo` (e.g. `"platform"`
/// instead of `"platform/web"`), so comment paths take the leading segment.
fn wit_project(repo: &str) -> Result<String, String> {
    let project = repo.split('/').next().unwrap_or("").trim().to_string();
    if project.is_empty() || project == "." || project == ".." {
        return Err("Invalid Azure DevOps project".into());
    }
    Ok(project)
}

fn split_repo(repo: &str) -> Result<(String, String), String> {
    let repo = validate_repo(repo)?;
    let (project, name) = repo
        .split_once('/')
        .ok_or_else(|| "Invalid Azure DevOps repository".to_string())?;
    Ok((project.to_string(), name.to_string()))
}

fn validate_repo(repo: &str) -> Result<String, String> {
    let repo = repo.trim();
    let parts: Vec<&str> = repo.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|part| {
            part.trim().is_empty()
                || *part == "."
                || *part == ".."
                || part.contains(['?', '#', '\\'])
                || part.chars().any(char::is_control)
        })
    {
        return Err("Invalid Azure DevOps repository".into());
    }
    Ok(repo.to_string())
}

// ---- HTTP ----

struct AzureResponse {
    value: Value,
    truncated: bool,
}

fn basic_auth(token: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!(":{token}"));
    format!("Basic {encoded}")
}

fn azure_get(config: &AzureDevOpsConfig, path: &str) -> Result<AzureResponse, String> {
    let url = format!("{}{}", config.url.trim_end_matches('/'), path);
    let agent = azure_agent();
    read_azure_response(
        agent
            .get(&url)
            .set("Authorization", &basic_auth(&config.token))
            .set("Accept", "application/json")
            .set("User-Agent", USER_AGENT)
            .call(),
    )
}

fn azure_post_json(
    config: &AzureDevOpsConfig,
    path: &str,
    body: Value,
) -> Result<AzureResponse, String> {
    let url = format!("{}{}", config.url.trim_end_matches('/'), path);
    let payload = serde_json::to_string(&body).map_err(|error| error.to_string())?;
    let agent = azure_agent();
    read_azure_response(
        agent
            .post(&url)
            .set("Authorization", &basic_auth(&config.token))
            .set("Accept", "application/json")
            .set("Content-Type", "application/json")
            .set("User-Agent", USER_AGENT)
            .send_string(&payload),
    )
}

fn azure_current_user_id(config: &AzureDevOpsConfig) -> Result<String, String> {
    // connectionData is still under preview and rejects stable api-versions.
    let response = azure_get(
        config,
        &format!("/_apis/connectionData?api-version={CONNECTION_DATA_API_VERSION}"),
    )?;
    let id = response
        .value
        .get("authenticatedUser")
        .and_then(|user| trimmed_field(user, "id"))
        .or_else(|| {
            response
                .value
                .get("authorizedUser")
                .and_then(|user| trimmed_field(user, "id"))
        })
        .unwrap_or_default();
    if id.trim().is_empty() {
        return Err("Azure DevOps did not return the current user".into());
    }
    Ok(id)
}

fn azure_agent() -> ureq::Agent {
    shared_agent(&AGENT, false)
}

fn read_azure_response(
    result: Result<ureq::Response, ureq::Error>,
) -> Result<AzureResponse, String> {
    let (bytes, status, truncated) = read_azure_bytes(result, None)?;
    let body = String::from_utf8(bytes)
        .map_err(|_| "Azure DevOps returned an unreadable response".to_string())?;
    if !(200..300).contains(&status) {
        return Err(azure_http_error(status, &body));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|_| "Azure DevOps returned invalid JSON".to_string())?;
    Ok(AzureResponse { value, truncated })
}

/// Raw-bytes variant for file content, which is not necessarily UTF-8 JSON.
/// None when there is no such item.
fn azure_get_bytes(
    config: &AzureDevOpsConfig,
    path: &str,
) -> Result<Option<(Vec<u8>, bool)>, String> {
    let url = format!("{}{}", config.url.trim_end_matches('/'), path);
    let agent = azure_agent();
    let result = agent
        .get(&url)
        .set("Authorization", &basic_auth(&config.token))
        .set("Accept", "application/json")
        .set("User-Agent", USER_AGENT)
        .call();
    if matches!(result, Err(ureq::Error::Status(404, _))) {
        return Ok(None);
    }
    let (bytes, status, truncated) = read_azure_bytes(
        result,
        // One byte past the cap is enough to flag the content as too large
        // without buffering an unbounded blob.
        Some(MAX_DIFF_FILE_BYTES),
    )?;
    if !(200..300).contains(&status) {
        let body = String::from_utf8_lossy(&bytes);
        return Err(azure_http_error(status, &body));
    }
    Ok(Some((bytes, truncated)))
}

fn read_azure_bytes(
    result: Result<ureq::Response, ureq::Error>,
    max_bytes: Option<usize>,
) -> Result<(Vec<u8>, u16, bool), String> {
    let response = match result {
        Ok(response) => response,
        Err(ureq::Error::Status(401, _) | ureq::Error::Status(403, _)) => {
            return Err("Azure DevOps personal access token is invalid or lacks permission".into());
        }
        Err(ureq::Error::Status(404, _)) => {
            return Err("Azure DevOps did not find that item".into());
        }
        Err(ureq::Error::Status(status, response)) => {
            let body = response.into_string().unwrap_or_default();
            return Err(azure_http_error(status, &body));
        }
        Err(_) => return Err("Could not reach Azure DevOps".into()),
    };
    let status = response.status();
    let truncated = response
        .header("x-ms-continuationtoken")
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let mut bytes = Vec::new();
    let read_result = if let Some(max_bytes) = max_bytes {
        response
            .into_reader()
            .take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
    } else {
        response.into_reader().read_to_end(&mut bytes)
    };
    read_result.map_err(|_| "Azure DevOps returned an unreadable response".to_string())?;
    Ok((bytes, status, truncated))
}

fn azure_http_error(status: u16, body: &str) -> String {
    let message = serde_json::from_str::<Value>(body).ok().and_then(|value| {
        value
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    });
    message.unwrap_or_else(|| format!("Azure DevOps request failed ({status})"))
}

// ---- URLs / remotes ----

fn normalize_azure_devops_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err(
            "Enter your Azure DevOps organization URL (e.g. https://dev.azure.com/myorg)".into(),
        );
    }
    if raw.chars().any(char::is_whitespace) || raw.contains(['?', '#', '\\']) {
        return Err("Azure DevOps URL is invalid".into());
    }
    // Bare `myorg` becomes the hosted organization URL.
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else if raw.contains('.') || raw.contains('/') {
        format!("https://{raw}")
    } else {
        format!("https://dev.azure.com/{raw}")
    };
    // The PAT travels on every request as Basic auth, so cleartext HTTP is
    // never accepted, including for on-premises hosts.
    if !with_scheme.starts_with("https://") {
        return Err("Azure DevOps URL must use HTTPS".into());
    }
    let (_, rest) = with_scheme
        .split_once("://")
        .ok_or_else(|| "Azure DevOps URL is invalid".to_string())?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.contains('@') {
        return Err("Azure DevOps URL is invalid".into());
    }
    // Accept on-premises authorities such as `tfs.contoso.com:8080` or a
    // dotless `tfs` host; the port must be numeric when present.
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    if host.is_empty() || (!port.is_empty() && port.parse::<u16>().is_err()) {
        return Err("Azure DevOps URL is invalid".into());
    }
    let mut segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    // Drop API/git suffixes pasted from the browser address bar.
    if let Some(index) = segments.iter().position(|segment| {
        segment.eq_ignore_ascii_case("_apis") || segment.eq_ignore_ascii_case("_git")
    }) {
        segments.truncate(index);
    }
    let authority_lower = authority.to_ascii_lowercase();
    if authority_lower == "dev.azure.com" || authority_lower == "ssh.dev.azure.com" {
        let org = segments.first().ok_or_else(|| {
            "Azure DevOps URL must include your organization (e.g. https://dev.azure.com/myorg)"
                .to_string()
        })?;
        return Ok(format!("https://dev.azure.com/{}", org.trim()));
    }
    if let Some(org) = authority_lower.strip_suffix(".visualstudio.com") {
        let org = org.trim();
        if org.is_empty() || org.contains('.') {
            return Err("Azure DevOps URL is invalid".into());
        }
        return Ok(format!("https://dev.azure.com/{org}"));
    }
    if segments.is_empty() {
        return Err("Azure DevOps URL must include your organization or collection".into());
    }
    // On-premises (e.g. https://host/tfs/collection): keep host plus the
    // collection path so remotes match the same base.
    let kept = segments
        .iter()
        .take(2)
        .cloned()
        .collect::<Vec<_>>()
        .join("/");
    let scheme = with_scheme
        .split_once("://")
        .map(|(scheme, _)| scheme)
        .unwrap_or("https");
    Ok(format!("{}://{}/{}", scheme, authority, kept))
}

fn organization_from_url(url: &str) -> String {
    canonical_org_key(url).unwrap_or_default()
}

fn canonical_org_key(url: &str) -> Option<String> {
    let normalized = normalize_azure_devops_url(url).ok()?;
    Some(normalized.to_ascii_lowercase())
}

fn azure_devops_repo_for(root: &Path, organization_url: &str) -> Result<String, String> {
    repo_from_remotes(
        root,
        |remote| project_repo_from_remote(remote, organization_url),
        "No Azure DevOps remote matches the configured organization",
    )
}

fn project_repo_from_remote(remote: &str, organization_url: &str) -> Option<String> {
    let expected = canonical_org_key(organization_url)?;
    let (org_key, project, repo) = parse_azure_remote(remote)?;
    if org_key.to_ascii_lowercase() != expected {
        return None;
    }
    if !valid_repo_parts(&project, &repo) {
        return None;
    }
    Some(format!("{project}/{repo}"))
}

fn parse_azure_remote(remote: &str) -> Option<(String, String, String)> {
    let remote = remote.trim();
    if remote.is_empty() {
        return None;
    }
    // SSH: git@ssh.dev.azure.com:v3/{org}/{project}/{repo} (no scheme).
    if !remote.contains("://") && remote.contains('@') {
        if let Some((_, path)) = remote.split_once(':') {
            let path = path.strip_prefix("v3/").unwrap_or(path);
            let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
            if parts.len() >= 3 && remote.contains("dev.azure.com") {
                let org = parts[0].to_string();
                let project = percent_decode(parts[1]);
                let repo = percent_decode(parts[2..].join("/").trim_end_matches(".git"));
                // Repository names never contain `/`; extra segments belong to
                // on-prem collection paths, which HTTPS remotes already cover.
                let repo = repo.split('/').next_back().unwrap_or("").to_string();
                return Some((
                    format!("https://dev.azure.com/{}", org.to_ascii_lowercase()),
                    project,
                    repo,
                ));
            }
        }
    }
    // HTTPS (credentials stripped first).
    let without_scheme = remote.split_once("://")?.1;
    let after_auth = without_scheme.rsplit('@').next().unwrap_or(without_scheme);
    let (authority, path) = after_auth.split_once('/')?;
    let authority_lower = authority.to_ascii_lowercase();
    let segments: Vec<String> = path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(percent_decode)
        .collect();
    if authority_lower == "dev.azure.com" {
        // {org}/{project}/_git/{repo}
        if segments.len() >= 4 && segments[2].eq_ignore_ascii_case("_git") {
            let org_key = format!("https://dev.azure.com/{}", segments[0].to_ascii_lowercase());
            let repo = segments[3..]
                .join("/")
                .trim_end_matches(".git")
                .trim()
                .to_string();
            return Some((org_key, segments[1].clone(), repo));
        }
        return None;
    }
    if let Some(org) = authority_lower.strip_suffix(".visualstudio.com") {
        // {project}/_git/{repo}
        if segments.len() >= 3 && segments[1].eq_ignore_ascii_case("_git") {
            let org_key = format!("https://dev.azure.com/{}", org.to_ascii_lowercase());
            let repo = segments[2..]
                .join("/")
                .trim_end_matches(".git")
                .trim()
                .to_string();
            return Some((org_key, segments[0].clone(), repo));
        }
        return None;
    }
    // On-premises or custom host: {collection...}/{project}/_git/{repo}
    let git_index = segments
        .iter()
        .position(|segment| segment.eq_ignore_ascii_case("_git"))?;
    if git_index < 2 || git_index + 1 >= segments.len() {
        return None;
    }
    let project = segments[git_index - 1].clone();
    let repo = segments[git_index + 1..]
        .join("/")
        .trim_end_matches(".git")
        .trim()
        .to_string();
    let org_path = segments[..git_index - 1].join("/");
    Some((
        format!("https://{authority_lower}/{org_path}").to_ascii_lowercase(),
        project,
        repo,
    ))
}

fn percent_decode(value: &str) -> String {
    let mut out: Vec<u8> = Vec::new();
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out)
        .trim()
        .trim_end_matches(".git")
        .to_string()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn valid_repo_parts(project: &str, repo: &str) -> bool {
    for part in [project, repo] {
        if part.trim().is_empty()
            || part == "."
            || part == ".."
            || part.contains(['?', '#', '\\'])
            || part.chars().any(char::is_control)
        {
            return false;
        }
    }
    !project.contains('/') && !repo.contains('/')
}

// ---- Config storage ----

fn read_config(file: &ConfigFile) -> Result<Option<AzureDevOpsConfig>, String> {
    let Some(mut config) = file.read::<AzureDevOpsConfig>("Azure DevOps settings are invalid")?
    else {
        return Ok(None);
    };
    config.url = normalize_azure_devops_url(&config.url)?;
    config.token = config.token.trim().to_string();
    Ok((!config.token.is_empty()).then_some(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_work_item_list_asks_for_fields_without_expand() {
        let path = wit_batch_path(&[1, 2]);
        assert!(path.contains("ids=1,2&fields=System.Id,"));
        assert!(!path.contains("$expand"), "{path}");
        let item =
            parse_wit(&json!({"id": 7, "fields": {"System.TeamProject": "My Team"}})).unwrap();
        assert!(item.url.is_empty());
        assert_eq!(
            wit_web_url("https://dev.azure.com/acme/", &item.repo, item.number),
            "https://dev.azure.com/acme/My%20Team/_workitems/edit/7"
        );
    }

    #[test]
    fn unreadable_files_mark_the_diff_incomplete_and_fail_it_only_when_none_was_read() {
        let changes: Vec<_> = ["big.bin", "gone.rs"]
            .into_iter()
            .map(|path| IterationChange {
                path: path.into(),
                change_type: "edit".into(),
            })
            .collect();
        let diff = assemble_diff(&changes, false, |change| match change.path.as_str() {
            "big.bin" => Ok(FileDiff::Skipped { too_large: false }),
            _ => Err("Azure DevOps request failed (500)".into()),
        })
        .unwrap();
        assert!(diff.truncated);
        assert_eq!(diff.files.len(), 2);
        let error = assemble_diff(&changes, false, |_| Err("expired token".into())).unwrap_err();
        assert_eq!(error, "expired token");
    }

    #[test]
    fn a_recorded_pull_request_list_fills_the_shared_item() {
        let data = json!({"value":[{"pullRequestId":12,"title":"Add feed","status":"active",
            "creationDate":"2026-10-01T08:00:00Z","isDraft":true,
            "_links":{"web":{"href":"https://dev.azure.com/acme/Platform/_git/web/pullrequest/12"}},
            "labels":[{"name":"ui"}],
            "reviewers":[{"displayName":"Ada","imageUrl":"https://x/a.png"}]}]});
        let items = parse_pr_list(&data, "Platform/web", "https://dev.azure.com/acme").unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.provider, Provider::AzureDevOps);
        assert_eq!((item.kind.as_str(), item.number), ("pr", 12));
        assert_eq!(item.title, "Add feed");
        assert_eq!(
            item.url,
            "https://dev.azure.com/acme/Platform/_git/web/pullrequest/12"
        );
        assert_eq!(item.state, "open");
        assert_eq!(item.updated_at, "2026-10-01T08:00:00Z");
        assert!(item.draft);
        assert_eq!(item.repo, "Platform/web");
    }

    #[test]
    fn a_recorded_work_item_fills_the_shared_item_details_and_thread() {
        let item = parse_wit(&json!({"id":77,"_links":{"html":{"href":"https://dev.azure.com/acme/_workitems/edit/77"}},
            "fields":{"System.TeamProject":"Platform","System.Title":"Crash on start",
                "System.State":"Active","System.ChangedDate":"2026-10-02T09:30:00Z"}}))
        .unwrap();
        assert_eq!(item.provider, Provider::AzureDevOps);
        assert_eq!((item.kind.as_str(), item.number), ("issue", 77));
        assert_eq!(item.title, "Crash on start");
        assert_eq!(item.repo, "Platform");
        assert_eq!(item.updated_at, "2026-10-02T09:30:00Z");

        let details = parse_wit_details(&json!({"fields":{"System.Description":"Steps",
            "System.CreatedBy":{"displayName":"Bob","imageUrl":"https://x/b.png"}}}))
        .unwrap();
        assert_eq!(
            (details.body.as_str(), details.author.as_str()),
            ("Steps", "Bob")
        );
        assert_eq!(details.author_avatar_url, "https://x/b.png");

        let thread = parse_wit_thread(
            &json!({"totalCount":1,"comments":[{"id":3,"text":"Repro","createdDate":"2026-10-02T10:00:00Z",
                "url":"https://dev.azure.com/c/3","createdBy":{"displayName":"Bob","imageUrl":"https://x/b.png"}}]}),
            false,
        )
        .unwrap();
        assert_eq!(
            thread.comments,
            [Comment {
                id: "3".into(),
                kind: "comment".into(),
                author: "Bob".into(),
                author_avatar_url: "https://x/b.png".into(),
                body: "Repro".into(),
                created_at: "2026-10-02T10:00:00Z".into(),
                url: "https://dev.azure.com/c/3".into(),
                ..Comment::default()
            }]
        );
    }

    #[test]
    fn an_organization_url_is_https_only_and_loses_what_was_pasted_after_it() {
        for (typed, url) in [
            ("myorg", "https://dev.azure.com/myorg"),
            (
                "https://dev.azure.com/org/proj/_git/repo",
                "https://dev.azure.com/org",
            ),
            ("https://org.visualstudio.com/", "https://dev.azure.com/org"),
            (
                "https://tfs.contoso.com:8080/tfs/Coll/proj/_apis",
                "https://tfs.contoso.com:8080/tfs/Coll",
            ),
        ] {
            assert_eq!(normalize_azure_devops_url(typed).unwrap(), url, "{typed}");
        }
        for refused in [
            "",
            "http://dev.azure.com/org",
            "https://me@dev.azure.com/org",
            "https://dev.azure.com",
            "https://tfs.contoso.com:http/tfs",
            "https://dev.azure.com/org?x=1",
        ] {
            assert!(normalize_azure_devops_url(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn every_remote_form_names_the_same_organization_project_and_repository() {
        let expected = Some((
            "https://dev.azure.com/org".to_string(),
            "My Project".to_string(),
            "repo".to_string(),
        ));
        for remote in [
            "https://org@dev.azure.com/org/My%20Project/_git/repo",
            "git@ssh.dev.azure.com:v3/org/My%20Project/repo",
            "https://org.visualstudio.com/My%20Project/_git/repo",
        ] {
            assert_eq!(parse_azure_remote(remote), expected, "{remote}");
        }
        assert_eq!(
            parse_azure_remote("https://tfs.example.com/tfs/Coll/proj/_git/app.git"),
            Some((
                "https://tfs.example.com/tfs/coll".to_string(),
                "proj".to_string(),
                "app".to_string()
            ))
        );
        assert_eq!(parse_azure_remote("https://github.com/acme/app.git"), None);
        assert_eq!(parse_azure_remote(""), None);
    }

    #[test]
    fn a_binary_file_has_no_hunks_and_a_text_file_counts_only_its_changed_lines() {
        assert_eq!(
            parse_git_diff_hunks("Binary files a/x and b/x differ\n"),
            (0, 0, String::new(), true)
        );
        let (added, removed, hunks, binary) = parse_git_diff_hunks(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-old\n+new\n keep\n",
        );
        assert_eq!((added, removed, binary), (1, 1, false));
        assert!(hunks.starts_with("@@ -1,2 +1,2 @@\n"));
        assert!(!hunks.contains("+++ b/x"));
    }
}
