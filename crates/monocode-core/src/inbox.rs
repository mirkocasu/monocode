//! Native Inbox services. Provider adapters keep the requests, validation,
//! response parsers and credential file formats the desktop app uses.
mod adapter;
mod avatar;
mod azure_devops;
mod github;
mod gitlab;
mod jira;
mod linear;
mod media;
mod provider;
pub use adapter::Credentials;
pub use avatar::png as avatar_png;
pub use media::thumbnail as media_thumbnail;
pub use provider::Provider;

use crate::{
    desktop_preferences::{keys, DesktopPreferences},
    session_groups::WorkItem,
    store::Store,
};
use adapter::{Adapter, ListRequest};
use chrono::{Datelike, Local, TimeZone};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

/// A link the inbox can open on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    GitHub(WorkItem),
    /// A Linear issue such as `ENG-42` in the workspace whose URL slug is
    /// `workspace`. Identifiers repeat across workspaces, so both are needed.
    Linear {
        workspace: String,
        identifier: String,
    },
}

/// What `url` points at when it is a GitHub issue or pull request page or a
/// Linear issue page. Anything else is left to the browser.
pub fn link_target(url: &str) -> Option<LinkTarget> {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))?;
    if rest.starts_with("github.com/") {
        return crate::session_groups::parse_github_work_item(url).map(LinkTarget::GitHub);
    }
    let path = rest.strip_prefix("linear.app/")?;
    let mut parts = path.split(['/', '?', '#']);
    let (workspace, kind, identifier) = (parts.next()?, parts.next()?, parts.next()?);
    let (team, number) = identifier.split_once('-')?;
    (kind == "issue"
        && !workspace.is_empty()
        && !team.is_empty()
        && team.chars().all(|c| c.is_ascii_alphanumeric())
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit()))
    .then(|| LinkTarget::Linear {
        workspace: workspace.into(),
        identifier: identifier.to_ascii_uppercase(),
    })
}

/// The Linear workspace an issue URL belongs to.
fn linear_workspace(url: &str) -> Option<String> {
    match link_target(url)? {
        LinkTarget::Linear { workspace, .. } => Some(workspace),
        LinkTarget::GitHub(_) => None,
    }
}

/// Rejects a looked-up Linear issue whose URL is in another workspace than the
/// link, so another workspace's `ENG-42` never opens the connected one's.
pub fn check_linear_workspace(item: Item, workspace: &str) -> Result<Item, String> {
    if linear_workspace(&item.url).is_some_and(|found| found.eq_ignore_ascii_case(workspace)) {
        Ok(item)
    } else {
        Err(format!(
            "{} is in a Linear workspace other than {workspace}",
            item.identifier
        ))
    }
}

/// The listed item a link points at, whatever the provider.
pub fn find_linked<'a>(items: &'a [Item], url: &str) -> Option<&'a Item> {
    let normal = |url: &str| {
        url.trim()
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_ascii_lowercase()
    };
    match link_target(url) {
        Some(LinkTarget::GitHub(work)) => items.iter().find(|item| {
            item.provider == Provider::GitHub
                && item.kind == work.kind
                && item.number == work.number as i64
                && item.repo.eq_ignore_ascii_case(&work.repo)
        }),
        Some(LinkTarget::Linear {
            workspace,
            identifier,
        }) => items.iter().find(|item| {
            item.provider == Provider::Linear
                && item.identifier.eq_ignore_ascii_case(&identifier)
                && linear_workspace(&item.url).is_some_and(|w| w.eq_ignore_ascii_case(&workspace))
        }),
        None => {
            let wanted = normal(url);
            items
                .iter()
                .find(|item| !item.url.is_empty() && normal(&item.url) == wanted)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Label {
    pub name: String,
    pub color: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Person {
    pub login: String,
    pub avatar_url: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Item {
    pub provider: Provider,
    pub kind: String,
    pub id: String,
    pub identifier: String,
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub state_type: String,
    pub state_reason: String,
    pub created_at: String,
    pub updated_at: String,
    pub labels: Vec<Label>,
    pub assignees: Vec<Person>,
    pub author: Person,
    pub draft: bool,
    pub repo: String,
    pub team_id: String,
    pub team_name: String,
    pub project_id: String,
    pub project_name: String,
    pub project_path: String,
    pub attention_reason: String,
}
/// Where an item stands, across providers' own state names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemStatus {
    Open,
    Draft,
    Closed,
    Merged,
}
impl ItemStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Draft => "Draft",
            Self::Closed => "Closed",
            Self::Merged => "Merged",
        }
    }
    /// Done with: nothing more will happen to it.
    pub fn is_done(self) -> bool {
        matches!(self, Self::Closed | Self::Merged)
    }
}
impl Item {
    /// The identity the read marks and the notification tracker go by.
    pub fn key(&self) -> String {
        let identity = match self.provider {
            Provider::Linear => {
                let id = if self.identifier.trim().is_empty() {
                    self.id.trim()
                } else {
                    self.identifier.trim()
                };
                if id.is_empty() {
                    format!("linear:{}", self.number)
                } else {
                    id.to_lowercase()
                }
            }
            Provider::Jira => {
                let id = if self.id.trim().is_empty() {
                    self.identifier.trim()
                } else {
                    self.id.trim()
                };
                if id.is_empty() {
                    format!("jira:{}", self.number)
                } else {
                    id.to_lowercase()
                }
            }
            _ if !self.repo.trim().is_empty() => format!(
                "{}:{}:{}",
                self.repo.trim().to_lowercase(),
                self.kind,
                self.number
            ),
            _ if !self.url.trim().is_empty() => self.url.trim().to_lowercase(),
            _ => format!("{}:{}", self.kind, self.number),
        };
        format!("{}:{identity}", self.provider.id())
    }
    /// The key an automation event claims an item under. Claims outlive the
    /// run that made them, so this form must not change.
    pub fn event_key(&self) -> String {
        let identity = if self.provider.is_tracker() {
            let id = if !self.id.is_empty() {
                self.id.clone()
            } else if !self.identifier.is_empty() {
                self.identifier.clone()
            } else {
                self.number.to_string()
            };
            format!("{}:issue:{id}", self.provider.id())
        } else {
            format!(
                "{}:{}:{}:{}",
                self.provider.id(),
                self.kind,
                self.repo,
                self.number
            )
        };
        identity
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-' | '.' | '/') {
                    c
                } else {
                    '_'
                }
            })
            .take(400)
            .collect()
    }
    pub fn reference(&self) -> String {
        if self.identifier.is_empty() {
            format!("#{}", self.number)
        } else {
            self.identifier.clone()
        }
    }
    pub fn updated_ms(&self) -> i64 {
        timestamp_ms(&self.updated_at)
    }
    pub fn status(&self) -> ItemStatus {
        if self.state.eq_ignore_ascii_case("merged") {
            ItemStatus::Merged
        } else if ["closed", "done", "resolved", "removed", "completed"]
            .iter()
            .any(|done| self.state.eq_ignore_ascii_case(done))
            || matches!(self.state_type.as_str(), "completed" | "canceled" | "done")
        {
            ItemStatus::Closed
        } else if self.draft {
            ItemStatus::Draft
        } else {
            ItemStatus::Open
        }
    }
    pub fn work_item(&self) -> WorkItem {
        WorkItem {
            kind: self.kind.clone(),
            repo: self.repo.clone(),
            number: self.number.max(0) as u64,
            url: self.url.clone(),
        }
    }
    pub fn prompt(&self, body: &str, ask: bool) -> String {
        format!(
            "{}\n\n{} {}: {}\n{}\n\n{}",
            if ask {
                "Help me understand and discuss this work item."
            } else {
                "Work on this item. Read its description and discussion, inspect the project, and implement the required changes."
            },
            self.provider.label(),
            self.reference(),
            self.title,
            self.url,
            body
        )
    }
}
pub fn timestamp_ms(value: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|at| at.timestamp_millis())
        .unwrap_or(0)
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Details {
    pub body: String,
    pub author: String,
    pub author_avatar_url: String,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub review_decision: String,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Comment {
    pub id: String,
    pub kind: String,
    pub author: String,
    pub author_avatar_url: String,
    pub body: String,
    pub created_at: String,
    pub url: String,
    pub state: String,
    pub path: String,
    pub line: Option<i64>,
    pub resolved: bool,
    pub thread_id: String,
    pub replies: Vec<Comment>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Commit {
    pub oid: String,
    pub message_headline: String,
    pub author: String,
    pub committed_date: String,
    pub url: String,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Thread {
    pub comments: Vec<Comment>,
    pub commits: Vec<Commit>,
    pub truncated: bool,
    pub review_decision: String,
    pub base_ref_name: String,
    pub head_ref_name: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DiffFile {
    pub path: String,
    pub additions: i64,
    pub deletions: i64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Diff {
    pub additions: i64,
    pub deletions: i64,
    pub files: Vec<DiffFile>,
    pub patch: String,
    pub truncated: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Check {
    pub name: String,
    pub workflow: String,
    pub state: String,
    pub url: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Checks {
    pub head_oid: String,
    pub checks: Vec<Check>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Status {
    pub connected: bool,
    pub installed: bool,
    pub authenticated: bool,
    pub url: String,
    pub site: String,
    pub email: String,
    pub organization: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionRow {
    pub id: String,
    pub name: String,
    pub key: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StatusFilter {
    pub open: bool,
    pub draft: bool,
    pub closed: bool,
    pub merged: bool,
}
/// The author filter's stand-in for the signed-in user, as in `gh --author @me`.
pub const ME: &str = "@me";
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Filters {
    pub assigned_to_me: bool,
    /// Author logins, or `ME`; empty shows everyone's items.
    pub authors: Vec<String>,
    /// The other open projects, which [`ViewState::scope_to`] sets on every
    /// open: it is never stored.
    #[serde(skip)]
    pub hidden_projects: Vec<String>,
    pub hidden_linear_projects: Vec<String>,
    pub hidden_kinds: Vec<String>,
    pub time: String,
    pub status: StatusFilter,
}
impl Default for Filters {
    fn default() -> Self {
        Self {
            assigned_to_me: false,
            authors: vec![],
            hidden_projects: vec![],
            hidden_linear_projects: vec![],
            hidden_kinds: vec![],
            time: "all".into(),
            status: StatusFilter::default(),
        }
    }
}
impl Filters {
    pub fn fetch_state(&self) -> &str {
        if self.status.closed || self.status.merged || !(self.status.open || self.status.draft) {
            "all"
        } else {
            "open"
        }
    }
    /// A single author is fetched with `--author` so a busy repository's
    /// fetch limit doesn't hide their older items; several are filtered here.
    pub fn fetch_author(&self) -> Option<&str> {
        match self.authors.as_slice() {
            [author] => Some(author),
            _ => None,
        }
    }
}

/// What the list shows: the filters of one provider, the teams and projects
/// hidden from it and a search, with the work that is the same for every item
/// done once.
pub struct Matcher<'a> {
    state: &'a ViewState,
    viewer: &'a str,
    since: i64,
    words: Vec<String>,
}
impl Matcher<'_> {
    pub fn matches(&self, item: &Item) -> bool {
        let state = self.state;
        let filters = &state.filters;
        let source = state.source;
        if item.provider != source {
            return false;
        }
        if source.has_authors()
            && !filters.authors.is_empty()
            && !filters.authors.iter().any(|author| {
                if author == ME {
                    self.viewer.is_empty() || item.author.login.eq_ignore_ascii_case(self.viewer)
                } else {
                    item.author.login.eq_ignore_ascii_case(author)
                }
            })
        {
            return false;
        }
        let tracker = source.is_tracker();
        if !tracker
            && !(source.lists_todos() && filters.assigned_to_me)
            && filters.hidden_projects.contains(&item.project_path)
        {
            return false;
        }
        if !tracker && filters.hidden_kinds.contains(&item.kind) {
            return false;
        }
        match source {
            Provider::Linear => {
                if state.hidden_linear_teams.contains(&item.team_id) {
                    return false;
                }
                let project = if item.project_id.is_empty() {
                    "~none"
                } else {
                    &item.project_id
                };
                if filters
                    .hidden_linear_projects
                    .iter()
                    .any(|id| id == project)
                {
                    return false;
                }
            }
            Provider::Jira if state.hidden_jira_projects.contains(&item.team_id) => return false,
            _ => {}
        }
        let s = &filters.status;
        if (s.open || s.closed || (!tracker && (s.draft || s.merged)))
            && !match item.status() {
                ItemStatus::Open => s.open,
                ItemStatus::Draft => s.draft && !tracker,
                ItemStatus::Closed => s.closed,
                ItemStatus::Merged => s.merged && !tracker,
            }
        {
            return false;
        }
        if self.since > 0 && item.updated_ms() < self.since {
            return false;
        }
        if self.words.is_empty() {
            return true;
        }
        let text = format!(
            "{} {} {} {} {} {} {}",
            item.title,
            item.reference(),
            item.number,
            item.repo,
            item.team_name,
            item.author.login,
            item.labels
                .iter()
                .map(|l| l.name.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        )
        .to_lowercase();
        self.words.iter().all(|word| text.contains(word))
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Seen {
    pub seeded: bool,
    pub items: BTreeMap<String, i64>,
    /// The newest read mark [`Seen::prune`] dropped. An item no newer than
    /// this and without a mark may be one of them, listed again because the
    /// filters or the projects changed, so it stays read.
    pub pruned_through: i64,
}
/// A read mark for an item nobody has touched for this long, and that no list
/// shows, is dropped: the map would otherwise grow with every item ever seen.
const SEEN_RETENTION_MS: i64 = 180 * 86_400_000;

impl Seen {
    pub fn unseen(&self, item: &Item) -> bool {
        self.seeded
            && match self.items.get(&item.key()) {
                Some(at) => item.updated_ms() > *at,
                None => self.pruned_through == 0 || item.updated_ms() > self.pruned_through,
            }
    }
    pub fn unread_count(&self, items: &[Item]) -> usize {
        items.iter().filter(|item| self.unseen(item)).count()
    }
    pub fn mark(&mut self, item: &Item) {
        let old = self.items.entry(item.key()).or_default();
        *old = (*old).max(item.updated_ms());
    }
    pub fn seed(&mut self, items: &[Item]) {
        if !self.seeded && !items.is_empty() {
            for item in items {
                self.mark(item);
            }
            self.seeded = true;
        }
    }
    /// Takes over the marks `other` holds that this one lacks or has older.
    /// A mark at or below `pruned_through` that this one no longer has was
    /// pruned here on purpose and stays gone.
    fn absorb(&mut self, other: Seen) {
        let pruned = self.pruned_through;
        self.seeded |= other.seeded;
        self.pruned_through = pruned.max(other.pruned_through);
        for (key, at) in other.items {
            match self.items.get_mut(&key) {
                Some(mine) => *mine = (*mine).max(at),
                None if at > pruned => {
                    self.items.insert(key, at);
                }
                None => {}
            }
        }
    }
    /// Whether anything was dropped. Only the providers that answered `fetched`
    /// lose marks: one that failed or is signed out listed nothing, and its
    /// old items come back read once it answers again.
    pub fn prune(&mut self, fetched: &Snapshot, now_ms: i64) -> bool {
        let before = self.items.len();
        let listed: HashSet<String> = fetched.items.iter().map(Item::key).collect();
        let answered = Provider::ALL
            .into_iter()
            .filter(|provider| fetched.answered(*provider))
            .map(Provider::id)
            .collect::<Vec<_>>();
        let mut pruned_through = self.pruned_through;
        self.items.retain(|key, at| {
            let keep = *at >= now_ms - SEEN_RETENTION_MS
                || listed.contains(key)
                || !key
                    .split_once(':')
                    .is_some_and(|(provider, _)| answered.contains(&provider));
            if !keep {
                pruned_through = pruned_through.max(*at);
            }
            keep
        });
        self.pruned_through = pruned_through;
        self.items.len() != before
    }
}
/// Items a provider returns per request before the inbox pages for more.
pub const PAGE_SIZE: u32 = 100;
/// Newest items fetched per repository and kind until the user asks for more.
pub const DEFAULT_FETCH_LIMIT: u32 = 200;
/// The most the "Load more" action will ask a provider for per request.
pub const MAX_FETCH_LIMIT: u32 = 1000;

fn default_fetch_limit() -> u32 {
    DEFAULT_FETCH_LIMIT
}

/// A repository (or project) whose rows could not be fetched while the rest of
/// its provider could.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartialFailure {
    pub repo: String,
    pub kind: String,
    pub error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewState {
    pub source: Provider,
    pub filters: Filters,
    pub seen: Seen,
    pub hidden_linear_teams: Vec<String>,
    pub hidden_jira_projects: Vec<String>,
    pub list_width: f32,
    /// How many of the newest items each repository and kind is asked for.
    /// "Load more" raises it for the session; it is not saved.
    #[serde(skip, default = "default_fetch_limit")]
    pub fetch_limit: u32,
}
impl Default for ViewState {
    fn default() -> Self {
        Self {
            source: Provider::GitHub,
            filters: Filters::default(),
            seen: Seen::default(),
            hidden_linear_teams: vec![],
            hidden_jira_projects: vec![],
            list_width: 280.,
            fetch_limit: DEFAULT_FETCH_LIMIT,
        }
    }
}
impl ViewState {
    /// `viewer` is the signed-in login; while it is unknown `ME` matches
    /// everything rather than hiding the list.
    pub fn matcher<'a>(&'a self, search: &str, viewer: &'a str) -> Matcher<'a> {
        let now = Local::now();
        let since = match self.filters.time.as_str() {
            "today" => Local
                .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
                .single()
                .map(|d| d.timestamp_millis())
                .unwrap_or(0),
            "7d" => now.timestamp_millis() - 7 * 86400000,
            "30d" => now.timestamp_millis() - 30 * 86400000,
            _ => 0,
        };
        Matcher {
            state: self,
            viewer,
            since,
            words: search.split_whitespace().map(str::to_lowercase).collect(),
        }
    }
    /// The Inbox opens scoped to the project it was opened from.
    pub fn scope_to(&mut self, projects: &[PathBuf], cwd: &Path) {
        self.filters.hidden_projects = projects
            .iter()
            .filter(|project| project.as_path() != cwd)
            .map(|project| project.to_string_lossy().into_owned())
            .collect();
    }
    pub fn fetch_scope(&self, projects: &[PathBuf]) -> String {
        let mut paths = projects
            .iter()
            .map(|p| crate::util::paths::path_key(&p.to_string_lossy()))
            .collect::<Vec<_>>();
        paths.sort();
        paths.dedup();
        let mut hidden_projects = self
            .filters
            .hidden_projects
            .iter()
            .map(|p| crate::util::paths::path_key(p))
            .collect::<Vec<_>>();
        hidden_projects.sort();
        hidden_projects.dedup();
        let mut teams = self.hidden_linear_teams.clone();
        teams.sort();
        let mut jira = self.hidden_jira_projects.clone();
        jira.sort();
        format!(
            "{}:{}:{}:{}:{}:{}:{}:{}",
            self.filters.assigned_to_me,
            self.filters.fetch_author().unwrap_or_default(),
            self.filters.fetch_state(),
            paths.join("|"),
            hidden_projects.join("|"),
            teams.join(","),
            jira.join(","),
            self.fetch_limit
        )
    }
    /// A saved state that cannot be read is replaced, like a missing one, by
    /// the desktop app's preferences: it holds only view choices.
    pub fn load(store: &Store) -> Self {
        if let Some(state) = store
            .setting("native-inbox-state")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
        {
            return state;
        }
        let desktop = store
            .data_dir()
            .map(DesktopPreferences::load)
            .unwrap_or_default();
        let mut state = Self::default();
        if let Some(source) = desktop.get(keys::INBOX_SOURCE).and_then(Provider::parse) {
            state.source = source;
        }
        if let Some(filters) = desktop
            .json(keys::INBOX_FILTERS)
            .and_then(|v| Deserialize::deserialize(v).ok())
        {
            state.filters = filters;
        }
        if let Some(seen) = desktop.json(keys::INBOX_SEEN) {
            state.seen = Deserialize::deserialize(seen).unwrap_or_else(|_| Seen {
                seeded: true,
                items: Deserialize::deserialize(seen).unwrap_or_default(),
                ..Seen::default()
            });
        }
        state.hidden_linear_teams = desktop
            .json(keys::LINEAR_HIDDEN_TEAMS)
            .and_then(|v| Deserialize::deserialize(v).ok())
            .unwrap_or_default();
        state.hidden_jira_projects = desktop
            .json(keys::JIRA_HIDDEN_PROJECTS)
            .and_then(|v| Deserialize::deserialize(v).ok())
            .unwrap_or_default();
        state
    }
    /// Another native window may have marked items read since this one
    /// loaded, so their marks are kept: the saved state is not replaced by
    /// this one's copy of them.
    pub fn save(&self, store: &Store) -> Result<(), String> {
        store.update_setting("native-inbox-state", |stored| {
            let mut state = self.clone();
            if let Some(other) = stored.and_then(|s| serde_json::from_str::<ViewState>(&s).ok()) {
                state.seen.absorb(other.seen);
            }
            serde_json::to_string(&state).map_err(|e| e.to_string())
        })
    }
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub items: Vec<Item>,
    pub errors: BTreeMap<Provider, String>,
    /// Providers that loaded, but not from every repository.
    pub partial: BTreeMap<Provider, Vec<PartialFailure>>,
    /// Providers where at least one request filled the fetch limit, so older
    /// items may exist that were not fetched.
    pub capped: BTreeSet<Provider>,
    pub connections: BTreeMap<Provider, Status>,
    pub linear_teams: Vec<OptionRow>,
    pub jira_projects: Vec<OptionRow>,
    /// The signed-in login per provider, where it is known.
    pub viewers: BTreeMap<Provider, String>,
}
/// The order every list of items shows: newest first, equal times by title.
pub fn sort_newest_first(items: &mut [Item]) {
    items.sort_by_cached_key(|item| (std::cmp::Reverse(item.updated_ms()), item.title.clone()));
}

impl Snapshot {
    /// Whether `provider` was connected and answered without an error.
    pub fn answered(&self, provider: Provider) -> bool {
        !self.errors.contains_key(&provider)
            && self
                .connections
                .get(&provider)
                .is_some_and(|status| status.connected)
    }
}

/// Provider baselines and revisions are kept apart from the user's read state.
/// Startup and query changes never trigger automations for an existing backlog.
#[derive(Default)]
pub struct NotificationTracker {
    revisions: HashMap<String, i64>,
    primed: HashSet<Provider>,
    scope: Option<String>,
}
impl NotificationTracker {
    /// A provider is baselined by the first snapshot that fetched it: it was
    /// connected and answered. One that is signed out or failing has no rows
    /// to baseline, and the backlog it shows once it answers is not news.
    pub fn observe(&mut self, snapshot: &Snapshot, scope: String) -> Vec<Item> {
        if self.scope.as_ref() != Some(&scope) {
            self.primed.clear();
        }
        self.scope = Some(scope);
        let mut appeared = vec![];
        for item in &snapshot.items {
            if !snapshot.answered(item.provider) {
                continue;
            }
            let at = item.updated_ms();
            if at == 0 {
                continue;
            }
            let key = item.key();
            let previous = self.revisions.get(&key).copied();
            if self.primed.contains(&item.provider) && previous.is_none() {
                appeared.push(item.clone());
            }
            self.revisions.insert(key, previous.unwrap_or(0).max(at));
        }
        for provider in Provider::ALL {
            if snapshot.answered(provider) {
                self.primed.insert(provider);
            } else if !snapshot.errors.contains_key(&provider) {
                self.primed.remove(&provider);
            }
        }
        appeared
    }
}

#[derive(Clone)]
pub struct Service {
    pub data_dir: PathBuf,
    pub cwd: PathBuf,
}
impl Service {
    fn adapter(&self, provider: Provider) -> Box<dyn Adapter + '_> {
        match provider {
            Provider::GitHub => Box::new(github::Github { cwd: &self.cwd }),
            Provider::Linear => Box::new(linear::Linear {
                data_dir: &self.data_dir,
            }),
            Provider::Jira => Box::new(jira::Jira {
                data_dir: &self.data_dir,
            }),
            Provider::GitLab => Box::new(gitlab::Gitlab {
                data_dir: &self.data_dir,
            }),
            Provider::AzureDevOps => Box::new(azure_devops::AzureDevOps {
                data_dir: &self.data_dir,
            }),
        }
    }
    pub fn status(&self, provider: Provider) -> Result<Status, String> {
        self.adapter(provider).status()
    }
    /// Verifies and stores the credentials. GitHub has none to store: it only
    /// asks `gh` again.
    pub fn connect(&self, provider: Provider, credentials: Credentials) -> Result<Status, String> {
        adapter::forget_repos();
        self.adapter(provider).connect(credentials)
    }
    /// Deletes the credentials; `url` is what the dialog showed.
    pub fn disconnect(&self, provider: Provider, url: &str) -> Result<Status, String> {
        adapter::forget_repos();
        self.adapter(provider).disconnect(url)
    }
    pub fn list(&self, projects: &[PathBuf], state: &ViewState) -> Snapshot {
        self.list_providers(&Provider::ALL, projects, state)
    }

    pub fn list_providers(
        &self,
        providers: &[Provider],
        projects: &[PathBuf],
        state: &ViewState,
    ) -> Snapshot {
        let mut snapshot = Snapshot::default();
        let request = ListRequest {
            projects,
            cwd: &self.cwd,
            state,
            limit: state.fetch_limit.clamp(1, MAX_FETCH_LIMIT),
        };
        for &provider in providers {
            let adapter = self.adapter(provider);
            let status = match adapter.status() {
                Ok(status) => status,
                Err(error) => {
                    snapshot.errors.insert(provider, error);
                    continue;
                }
            };
            let connected = status.connected;
            snapshot.connections.insert(provider, status);
            if !connected {
                continue;
            }
            if provider == Provider::GitHub {
                if let Some(login) = github::viewer(&self.cwd) {
                    snapshot.viewers.insert(provider, login);
                }
            }
            match adapter.list(&request) {
                Ok(listing) => {
                    snapshot.items.extend(listing.items);
                    if listing.capped {
                        snapshot.capped.insert(provider);
                    }
                    if !listing.partial.is_empty() {
                        snapshot.partial.insert(provider, listing.partial);
                    }
                    match provider {
                        Provider::Linear => snapshot.linear_teams = listing.options,
                        Provider::Jira => snapshot.jira_projects = listing.options,
                        _ => {}
                    }
                }
                Err(error) => {
                    snapshot.errors.insert(provider, error);
                }
            }
        }
        sort_newest_first(&mut snapshot.items);
        let mut seen = HashSet::new();
        snapshot.items.retain(|item| seen.insert(item.key()));
        snapshot
    }
    pub fn details(&self, item: &Item) -> Result<Details, String> {
        self.adapter(item.provider).details(item)
    }
    pub fn thread(&self, item: &Item) -> Result<Thread, String> {
        self.adapter(item.provider).thread(item)
    }
    pub fn comment(&self, item: &Item, body: String, reply_to: String) -> Result<String, String> {
        self.adapter(item.provider).comment(item, &body, &reply_to)
    }
    pub fn diff(&self, item: &Item) -> Result<Diff, String> {
        self.adapter(item.provider).diff(item)
    }
    pub fn checks(&self, item: &Item) -> Result<Checks, String> {
        self.adapter(item.provider).checks(item)
    }
    /// The item a link names when the list does not hold it.
    pub fn linked_item(&self, target: &LinkTarget, projects: &[PathBuf]) -> Result<Item, String> {
        match target {
            LinkTarget::GitHub(work) => self.linked_github_item(work, projects),
            LinkTarget::Linear {
                workspace,
                identifier,
            } => check_linear_workspace(
                linear::linear_issue_lookup(&self.data_dir, identifier)?,
                workspace,
            ),
        }
    }
    /// One GitHub issue or pull request named by a link, which the inbox list
    /// may not hold. It is tied to the first project checked out from that
    /// repository so later `gh` calls run in a matching working directory.
    pub fn linked_github_item(
        &self,
        work: &WorkItem,
        projects: &[PathBuf],
    ) -> Result<Item, String> {
        let project = projects.iter().find(|project| {
            github::git_github_repositories_for(project).is_ok_and(|repos| {
                repos
                    .iter()
                    .any(|repo| repo.eq_ignore_ascii_case(&work.repo))
            })
        });
        let root = project.map_or(self.cwd.as_path(), PathBuf::as_path);
        let mut item = github::git_github_work_item_for(
            root,
            &work.repo,
            &work.kind,
            i64::try_from(work.number).map_err(|e| e.to_string())?,
        )?;
        item.provider = Provider::GitHub;
        item.project_path = project.map_or_else(String::new, |p| p.to_string_lossy().into_owned());
        Ok(item)
    }
    pub fn action(&self, item: &Item, action: &str) -> Result<Item, String> {
        self.adapter(item.provider).action(item, action)
    }
}
/// One GitHub issue or pull request a message links to,
/// looked up with `gh` from `cwd` (any folder, when the session's is gone).
pub fn github_work_item(cwd: &Path, repo: &str, kind: &str, number: i64) -> Result<Item, String> {
    github::git_github_work_item_for(&gh_root(cwd), repo, kind, number)
}
/// The details of [`github_work_item`]'s item.
pub fn github_work_item_details(
    cwd: &Path,
    repo: &str,
    kind: &str,
    number: i64,
) -> Result<Details, String> {
    github::git_github_work_item_details_for(&gh_root(cwd), repo, kind, number)
}
fn gh_root(cwd: &Path) -> PathBuf {
    let cwd = crate::util::env::expand_home(cwd);
    if cwd.is_dir() {
        cwd
    } else {
        crate::util::env::home().unwrap_or_else(std::env::temp_dir)
    }
}
/// Inbox reads must fail, not hang the list (and the Mono habits that fetch
/// it), when git stalls.
pub(super) const GIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

pub(super) fn run_gh(root: &Path, args: &[&str], allow_empty: bool) -> Result<String, String> {
    let output = crate::util::gh::gh(root)
        .map_err(|missing| format!("{missing} Install gh and check again."))?
        .args(args)
        .run()?;
    if output.is_empty() && !allow_empty {
        Err("gh returned no output".into())
    } else {
        Ok(output)
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    fn item(number: i64, provider: Provider) -> Item {
        Item {
            provider,
            kind: "issue".into(),
            repo: "acme/app".into(),
            number,
            id: number.to_string(),
            updated_at: "2026-10-21T10:00:00Z".into(),
            ..Item::default()
        }
    }
    fn connected() -> Status {
        Status {
            connected: true,
            ..Status::default()
        }
    }
    /// Every provider connected and answering, as a healthy refresh reports it.
    fn snapshot(items: Vec<Item>) -> Snapshot {
        Snapshot {
            items,
            connections: Provider::ALL
                .into_iter()
                .map(|p| (p, connected()))
                .collect(),
            ..Snapshot::default()
        }
    }
    const GITHUB: Provider = Provider::GitHub;
    const LINEAR: Provider = Provider::Linear;

    #[test]
    fn first_baseline_and_existing_revisions_never_appear() {
        let mut tracker = NotificationTracker::default();
        assert!(tracker
            .observe(&snapshot(vec![item(1, GITHUB)]), "scope".into())
            .is_empty());
        let mut updated = item(1, GITHUB);
        updated.updated_at = "2026-10-21T11:00:00Z".into();
        let appeared = tracker.observe(&snapshot(vec![updated, item(2, GITHUB)]), "scope".into());
        assert_eq!(
            appeared.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![2]
        );
        assert!(tracker
            .observe(&snapshot(vec![item(2, GITHUB)]), "scope".into())
            .is_empty());
    }

    #[test]
    fn failed_provider_has_its_own_successful_baseline() {
        let mut tracker = NotificationTracker::default();
        let mut failed = snapshot(vec![item(1, LINEAR)]);
        failed.errors.insert(LINEAR, "offline".into());
        assert!(tracker.observe(&failed, "scope".into()).is_empty());
        assert!(tracker
            .observe(&snapshot(vec![item(2, LINEAR)]), "scope".into())
            .is_empty());
        let appeared = tracker.observe(
            &snapshot(vec![item(2, LINEAR), item(3, LINEAR)]),
            "scope".into(),
        );
        assert_eq!(appeared.len(), 1);
        assert_eq!(appeared[0].number, 3);
    }

    #[test]
    fn a_provider_connected_after_startup_does_not_report_its_backlog() {
        let mut tracker = NotificationTracker::default();
        let mut signed_out = snapshot(vec![item(1, GITHUB)]);
        signed_out.connections.insert(LINEAR, Status::default());
        assert!(tracker.observe(&signed_out, "scope".into()).is_empty());

        let backlog = snapshot(vec![item(1, GITHUB), item(7, LINEAR), item(8, LINEAR)]);
        assert!(
            tracker.observe(&backlog, "scope".into()).is_empty(),
            "the first snapshot with Linear connected is its baseline"
        );
        let next = snapshot(vec![
            item(1, GITHUB),
            item(7, LINEAR),
            item(8, LINEAR),
            item(9, LINEAR),
        ]);
        let appeared = tracker.observe(&next, "scope".into());
        assert_eq!(appeared.iter().map(|i| i.number).collect::<Vec<_>>(), [9]);
    }

    #[test]
    fn a_provider_that_recovers_after_a_disconnect_is_baselined_again() {
        let mut tracker = NotificationTracker::default();
        tracker.observe(&snapshot(vec![item(1, LINEAR)]), "scope".into());
        let mut signed_out = snapshot(vec![]);
        signed_out.connections.insert(LINEAR, Status::default());
        tracker.observe(&signed_out, "scope".into());
        // Another workspace answers under the same provider.
        let other = snapshot(vec![item(50, LINEAR), item(51, LINEAR)]);
        assert!(tracker.observe(&other, "scope".into()).is_empty());
    }

    #[test]
    fn an_outage_does_not_make_the_next_answer_a_backlog() {
        let mut tracker = NotificationTracker::default();
        tracker.observe(&snapshot(vec![item(1, LINEAR)]), "scope".into());
        let mut outage = snapshot(vec![]);
        outage.errors.insert(LINEAR, "offline".into());
        tracker.observe(&outage, "scope".into());
        let appeared = tracker.observe(
            &snapshot(vec![item(1, LINEAR), item(2, LINEAR)]),
            "scope".into(),
        );
        assert_eq!(appeared.iter().map(|i| i.number).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn changing_query_baselines_new_scope_without_forgetting_known_items() {
        let mut tracker = NotificationTracker::default();
        assert!(tracker
            .observe(&snapshot(vec![item(1, GITHUB)]), "one".into())
            .is_empty());
        assert!(tracker
            .observe(&snapshot(vec![item(2, GITHUB)]), "two".into())
            .is_empty());
        assert!(tracker
            .observe(
                &snapshot(vec![item(1, GITHUB), item(2, GITHUB)]),
                "two".into()
            )
            .is_empty());
        assert_eq!(
            tracker
                .observe(&snapshot(vec![item(3, GITHUB)]), "two".into())
                .len(),
            1
        );
    }

    #[test]
    fn seen_keys_match_desktop_identity_rules() {
        let mut github = item(12, GITHUB);
        github.url = "https://GitHub.com/Acme/App/pull/12/".into();
        assert_eq!(github.key(), "github:acme/app:issue:12");
        let mut linear = item(7, LINEAR);
        linear.id = "stable-id".into();
        linear.identifier = "MON-7".into();
        assert_eq!(linear.key(), "linear:mon-7");
        let mut jira = item(3, Provider::Jira);
        jira.id = "10042".into();
        jira.identifier = "OPS-3".into();
        assert_eq!(jira.key(), "jira:10042");
        jira.id = " ".into();
        assert_eq!(jira.key(), "jira:ops-3");
        jira.identifier = String::new();
        assert_eq!(jira.key(), "jira:jira:3");
        let mut no_repo = item(5, Provider::GitLab);
        no_repo.repo = String::new();
        no_repo.url = "https://GitLab.example/g/p/-/issues/5".into();
        assert_eq!(
            no_repo.key(),
            "gitlab:https://gitlab.example/g/p/-/issues/5"
        );
        no_repo.url = String::new();
        assert_eq!(no_repo.key(), "gitlab:issue:5");
    }

    #[test]
    fn automation_claims_keep_their_stored_form() {
        let github = item(12, GITHUB);
        assert_eq!(github.event_key(), "github:issue:acme/app:12");
        let mut linear = item(7, LINEAR);
        linear.id = "Stable Id".into();
        linear.identifier = "MON-7".into();
        assert_eq!(linear.event_key(), "linear:issue:stable_id");
        let mut jira = item(3, Provider::Jira);
        jira.id = String::new();
        jira.identifier = "OPS-3".into();
        assert_eq!(jira.event_key(), "jira:issue:ops-3");
    }

    #[test]
    fn read_marks_that_nothing_lists_any_more_are_forgotten() {
        let day = 86_400_000;
        let now = timestamp_ms("2026-10-21T10:00:00Z");
        let at = |days: i64| {
            let mut stale = item(days, GITHUB);
            stale.updated_at = chrono::DateTime::from_timestamp_millis(now - days * day)
                .unwrap()
                .to_rfc3339();
            stale
        };
        let (old_gone, old_listed, recent_gone) = (at(400), at(401), at(30));
        let mut seen = Seen::default();
        for each in [&old_gone, &old_listed, &recent_gone] {
            seen.mark(each);
        }
        seen.seeded = true;
        assert!(seen.prune(&snapshot(vec![old_listed.clone()]), now));
        assert!(!seen.items.contains_key(&old_gone.key()));
        assert!(seen.items.contains_key(&old_listed.key()), "still listed");
        assert!(seen.items.contains_key(&recent_gone.key()), "recent");
        assert!(
            !seen.prune(&snapshot(vec![old_listed]), now),
            "nothing more to drop"
        );
    }

    #[test]
    fn an_old_read_item_listed_again_after_a_filter_change_stays_read() {
        let now = timestamp_ms("2026-10-21T10:00:00Z");
        let mut stale = item(1, GITHUB);
        stale.updated_at = "2025-01-01T00:00:00Z".into();
        let mut seen = Seen::default();
        seen.seed(std::slice::from_ref(&stale));
        // "Assigned to me" lists only the user's items.
        assert!(seen.prune(&snapshot(vec![item(2, GITHUB)]), now));
        assert!(!seen.unseen(&stale), "read before the filter changed");
        let mut never_seen = item(3, GITHUB);
        never_seen.updated_at = "2026-10-20T00:00:00Z".into();
        assert!(seen.unseen(&never_seen));
    }

    #[test]
    fn a_provider_that_did_not_answer_keeps_its_read_marks() {
        let now = timestamp_ms("2026-10-21T10:00:00Z");
        let mut old = item(1, LINEAR);
        old.updated_at = "2025-01-01T00:00:00Z".into();
        let mut seen = Seen {
            seeded: true,
            ..Seen::default()
        };
        seen.mark(&old);

        let mut offline = snapshot(vec![]);
        offline.errors.insert(LINEAR, "offline".into());
        assert!(!seen.prune(&offline, now));
        let mut signed_out = snapshot(vec![]);
        signed_out.connections.insert(LINEAR, Status::default());
        assert!(!seen.prune(&signed_out, now));
        assert!(!seen.unseen(&old), "it is read when Linear lists it again");

        assert!(seen.prune(&snapshot(vec![]), now), "Linear answered");
    }

    #[test]
    fn the_unread_count_is_the_items_nobody_has_seen() {
        let mut seen = Seen::default();
        let items = [item(1, GITHUB), item(2, GITHUB)];
        seen.seed(&items[..1]);
        assert_eq!(seen.unread_count(&items), 1);
        seen.mark(&items[1]);
        assert_eq!(seen.unread_count(&items), 0);
    }

    #[test]
    fn one_matcher_applies_every_hiding_rule() {
        let mut state = ViewState {
            source: LINEAR,
            ..ViewState::default()
        };
        let mut hidden_team = item(1, LINEAR);
        hidden_team.team_id = "t1".into();
        let mut hidden_project = item(2, LINEAR);
        hidden_project.project_id = "p1".into();
        let shown = item(3, LINEAR);
        state.hidden_linear_teams = vec!["t1".into()];
        state.filters.hidden_linear_projects = vec!["p1".into()];
        let matcher = state.matcher("", "");
        assert!(!matcher.matches(&hidden_team));
        assert!(!matcher.matches(&hidden_project));
        assert!(matcher.matches(&shown));
        assert!(!matcher.matches(&item(4, GITHUB)), "another provider");

        state.source = Provider::Jira;
        state.hidden_jira_projects = vec!["10001".into()];
        let mut hidden = item(5, Provider::Jira);
        hidden.team_id = "10001".into();
        assert!(!state.matcher("", "").matches(&hidden));
        let mut other = item(6, Provider::Jira);
        other.team_id = "10002".into();
        other.title = "Fix the Login page".into();
        assert!(state.matcher("login FIX", "").matches(&other));
        assert!(!state.matcher("logout", "").matches(&other));
    }

    #[test]
    fn the_inbox_is_scoped_to_the_open_project_and_that_is_not_stored() {
        let mut state = ViewState::default();
        let app = PathBuf::from("/work/app");
        let site = PathBuf::from("/work/site");
        state.scope_to(&[app.clone(), site.clone()], &app);
        assert_eq!(state.filters.hidden_projects, ["/work/site"]);
        let stored = serde_json::to_string(&state).unwrap();
        assert!(!stored.contains("hiddenProjects"), "{stored}");
    }

    fn service(dir: &Path) -> Service {
        Service {
            data_dir: dir.to_path_buf(),
            cwd: dir.to_path_buf(),
        }
    }

    #[test]
    fn connecting_without_a_token_is_refused_and_only_disconnect_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        std::fs::write(dir.path().join("linear-token"), "key").unwrap();
        std::fs::write(
            dir.path().join("gitlab-config.json"),
            r#"{"url":"https://gitlab.com","token":"t"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("jira-config.json"),
            r#"{"site":"https://acme.atlassian.net","email":"ada@example.com","token":"t"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("azure-devops-config.json"),
            r#"{"url":"https://dev.azure.com/acme","token":"t"}"#,
        )
        .unwrap();
        for provider in [
            Provider::Linear,
            Provider::Jira,
            Provider::GitLab,
            Provider::AzureDevOps,
        ] {
            let result = service.connect(
                provider,
                Credentials {
                    url: "https://dev.azure.com/acme".into(),
                    email: "ada@example.com".into(),
                    token: "  ".into(),
                },
            );
            assert_eq!(result.unwrap_err(), "Enter an API token", "{provider:?}");
        }
        assert!(service.status(Provider::Linear).unwrap().connected);
        assert!(service.status(Provider::Jira).unwrap().connected);
        assert!(service.status(Provider::GitLab).unwrap().connected);
        assert!(service.status(Provider::AzureDevOps).unwrap().connected);

        assert!(!service.disconnect(Provider::Linear, "").unwrap().connected);
        assert!(!service.disconnect(Provider::Jira, "").unwrap().connected);
        let gitlab = service
            .disconnect(Provider::GitLab, "https://gitlab.com")
            .unwrap();
        assert!(!gitlab.connected);
        assert_eq!(gitlab.url, "https://gitlab.com");
        assert!(
            !service
                .disconnect(Provider::AzureDevOps, "not a url")
                .unwrap()
                .connected,
            "a mistyped URL must not block deleting credentials"
        );
        for provider in [
            Provider::Linear,
            Provider::Jira,
            Provider::GitLab,
            Provider::AzureDevOps,
        ] {
            assert!(!service.status(provider).unwrap().connected, "{provider:?}");
        }
    }

    #[test]
    fn only_github_pull_requests_have_checks_and_actions() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        let gitlab = item(1, Provider::GitLab);
        assert!(service.checks(&gitlab).is_err());
        assert!(service.action(&gitlab, "merge").is_err());
        assert!(service.diff(&item(1, LINEAR)).is_err());
    }

    #[test]
    fn saving_the_view_state_keeps_the_marks_another_window_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        let one = Store::open(&path).unwrap();
        let two = Store::open(&path).unwrap();
        let mut first = ViewState::default();
        first.seen.seeded = true;
        first.seen.mark(&item(1, GITHUB));
        first.save(&one).unwrap();
        let mut second = ViewState::default();
        second.seen.mark(&item(2, GITHUB));
        second.save(&two).unwrap();

        let saved = ViewState::load(&one);
        assert!(saved.seen.seeded);
        assert_eq!(
            saved.seen.items.keys().cloned().collect::<Vec<_>>(),
            [item(1, GITHUB).key(), item(2, GITHUB).key()]
        );
    }

    #[test]
    fn a_mark_pruned_here_is_not_brought_back_by_the_saved_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("monocode.db")).unwrap();
        let mut old = ViewState::default();
        old.seen.items.insert("github:1".into(), 100);
        old.seen.items.insert("github:2".into(), 900);
        old.save(&store).unwrap();

        let mut pruned = ViewState::default();
        pruned.seen.pruned_through = 100;
        pruned.save(&store).unwrap();
        let saved = ViewState::load(&store);
        assert_eq!(saved.seen.items.keys().collect::<Vec<_>>(), ["github:2"]);
    }

    #[test]
    fn items_sort_newest_first_with_equal_times_by_title() {
        let mut items = vec![item(1, GITHUB), item(2, GITHUB), item(3, GITHUB)];
        items[0].updated_at = "2026-10-21T09:00:00Z".into();
        items[1].title = "b".into();
        items[2].title = "a".into();
        sort_newest_first(&mut items);
        assert_eq!(
            items.iter().map(|i| i.number).collect::<Vec<_>>(),
            [3, 2, 1]
        );
    }

    #[test]
    fn load_more_changes_the_fetch_scope_but_is_not_saved() {
        let mut state = ViewState::default();
        let before = state.fetch_scope(&[]);
        assert_eq!(state.fetch_limit, DEFAULT_FETCH_LIMIT);
        state.fetch_limit += DEFAULT_FETCH_LIMIT;
        assert_ne!(
            before,
            state.fetch_scope(&[]),
            "a bigger fetch is a new one"
        );
        let saved = serde_json::to_string(&state).unwrap();
        assert!(!saved.contains("fetchLimit") && !saved.contains("fetch_limit"));
        let restored: ViewState = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.fetch_limit, DEFAULT_FETCH_LIMIT);
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;

    #[test]
    fn links_to_github_and_linear_issues_are_recognised() {
        assert!(matches!(
            link_target("https://github.com/acme/app/pull/12/files"),
            Some(LinkTarget::GitHub(work)) if work.number == 12 && work.kind == "pr"
        ));
        assert_eq!(
            link_target("https://linear.app/acme/issue/eng-42/fix-the-thing"),
            Some(LinkTarget::Linear {
                workspace: "acme".into(),
                identifier: "ENG-42".into()
            })
        );
        assert_eq!(
            link_target("HTTPS://linear.app/acme/issue/ENG-7?x=1#c"),
            Some(LinkTarget::Linear {
                workspace: "acme".into(),
                identifier: "ENG-7".into()
            })
        );
        for other in [
            "https://linear.app/acme/project/roadmap",
            "https://linear.app/acme/issue/not-a-number",
            "https://linear.app/acme/issue/ENG",
            "https://example.com/?u=https://linear.app/acme/issue/ENG-1",
            "https://github.com/acme/app",
            "ENG-42",
        ] {
            assert_eq!(link_target(other), None, "{other}");
        }
    }

    #[test]
    fn a_link_finds_its_listed_item_for_every_provider() {
        let item =
            |provider: Provider, kind: &str, repo: &str, identifier: &str, number, url: &str| {
                Item {
                    provider,
                    kind: kind.into(),
                    repo: repo.into(),
                    identifier: identifier.into(),
                    number,
                    url: url.into(),
                    ..Default::default()
                }
            };
        let items = vec![
            item(
                Provider::GitHub,
                "pr",
                "acme/app",
                "",
                12,
                "https://github.com/acme/app/pull/12",
            ),
            item(
                Provider::Linear,
                "linear",
                "ENG",
                "ENG-42",
                42,
                "https://linear.app/acme/issue/ENG-42/x",
            ),
            item(
                Provider::Jira,
                "issue",
                "",
                "KEY-5",
                5,
                "https://acme.atlassian.net/browse/KEY-5",
            ),
        ];
        let found = |url| find_linked(&items, url).map(|item| item.provider);
        assert_eq!(
            found("https://github.com/Acme/App/pull/12/files"),
            Some(Provider::GitHub)
        );
        assert_eq!(found("https://github.com/acme/app/issues/12"), None);
        assert_eq!(
            found("https://linear.app/acme/issue/eng-42"),
            Some(Provider::Linear)
        );
        assert_eq!(
            found("https://acme.atlassian.net/browse/KEY-5/"),
            Some(Provider::Jira)
        );
        assert_eq!(found("https://acme.atlassian.net/browse/KEY-6"), None);
    }

    #[test]
    fn a_link_to_another_linear_workspace_does_not_match_the_same_identifier() {
        let issue = Item {
            provider: Provider::Linear,
            identifier: "ENG-42".into(),
            url: "https://linear.app/acme/issue/ENG-42/fix".into(),
            ..Default::default()
        };
        let items = [issue.clone()];
        assert!(find_linked(&items, "https://linear.app/acme/issue/ENG-42").is_some());
        assert!(find_linked(&items, "https://linear.app/other/issue/ENG-42").is_none());
        assert_eq!(
            check_linear_workspace(issue.clone(), "ACME"),
            Ok(issue.clone())
        );
        assert!(check_linear_workspace(issue.clone(), "other").is_err());
        let unknown = Item {
            url: String::new(),
            ..issue
        };
        assert!(check_linear_workspace(unknown, "acme").is_err());
    }
}

#[cfg(test)]
mod author_tests {
    use super::*;

    fn by(login: &str, provider: Provider) -> Item {
        Item {
            provider,
            kind: "pr".into(),
            repo: "acme/app".into(),
            author: Person {
                login: login.into(),
                ..Person::default()
            },
            ..Item::default()
        }
    }
    fn state_with(source: Provider, authors: &[&str]) -> ViewState {
        ViewState {
            source,
            filters: Filters {
                authors: authors.iter().map(|a| a.to_string()).collect(),
                ..Filters::default()
            },
            ..ViewState::default()
        }
    }

    #[test]
    fn author_filter_keeps_the_chosen_authors() {
        let item = by("Octocat", Provider::GitHub);
        assert!(state_with(Provider::GitHub, &[])
            .matcher("", "me")
            .matches(&item));
        assert!(state_with(Provider::GitHub, &["octocat"])
            .matcher("", "me")
            .matches(&item));
        assert!(state_with(Provider::GitHub, &["hubot", "octocat"])
            .matcher("", "me")
            .matches(&item));
        assert!(!state_with(Provider::GitHub, &["hubot"])
            .matcher("", "me")
            .matches(&item));
    }

    #[test]
    fn me_matches_the_viewer_and_everything_while_it_is_unknown() {
        let item = by("octocat", Provider::GitHub);
        assert!(state_with(Provider::GitHub, &[ME])
            .matcher("", "OctoCat")
            .matches(&item));
        assert!(!state_with(Provider::GitHub, &[ME])
            .matcher("", "hubot")
            .matches(&item));
        assert!(state_with(Provider::GitHub, &[ME])
            .matcher("", "")
            .matches(&item));
        assert!(state_with(Provider::GitHub, &[ME, "octocat"])
            .matcher("", "hubot")
            .matches(&item));
    }

    #[test]
    fn author_filter_combines_with_other_filters_and_search() {
        let mut state = state_with(Provider::GitHub, &["octocat"]);
        state.filters.hidden_kinds = vec!["pr".into()];
        assert!(!state
            .matcher("", "")
            .matches(&by("octocat", Provider::GitHub)));
        assert!(state_with(Provider::GitHub, &[])
            .matcher("octo", "")
            .matches(&by("octocat", Provider::GitHub)));
    }

    #[test]
    fn sources_without_authors_ignore_the_filter() {
        assert!(state_with(Provider::GitLab, &["octocat"])
            .matcher("", "")
            .matches(&by("", Provider::GitLab)));
        assert!(state_with(Provider::Linear, &[ME])
            .matcher("", "octocat")
            .matches(&by("", Provider::Linear)));
    }

    #[test]
    fn only_a_single_author_changes_the_fetch() {
        let scope = |authors: &[&str]| state_with(Provider::GitHub, authors).fetch_scope(&[]);
        assert_eq!(
            state_with(Provider::GitHub, &[ME]).filters.fetch_author(),
            Some(ME)
        );
        assert_eq!(
            state_with(Provider::GitHub, &[ME, "octocat"])
                .filters
                .fetch_author(),
            None
        );
        assert_ne!(scope(&[ME]), scope(&[]));
        assert_eq!(scope(&[ME, "octocat"]), scope(&[]));
    }
}
