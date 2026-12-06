//! Read-only GitHub polling for linked session notifications. No GitHub calls
//! occur until the shell invokes poll; acknowledgment persistence stays in shell.
use gpui::{Context, EventEmitter};
use monocode_core::{
    session_groups::WorkItem,
    store::{Session, Store},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, path::Path, time::Duration};
const SEEN_KEY: &str = "linked-work-item-seen";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkItemKind {
    Pr,
    Issue,
}

impl WorkItemKind {
    pub(crate) fn from_str(kind: &str) -> Self {
        if kind == "pr" { Self::Pr } else { Self::Issue }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Pr => "Pull request",
            Self::Issue => "Issue",
        }
    }

    pub(crate) fn noun(self) -> &'static str {
        match self {
            Self::Pr => "pull request",
            Self::Issue => "issue",
        }
    }

    pub(crate) fn open_label(self) -> &'static str {
        match self {
            Self::Pr => "Open PR",
            Self::Issue => "Open issue",
        }
    }

    pub(crate) fn category(self) -> &'static str {
        match self {
            Self::Pr => "pullRequests",
            Self::Issue => "issues",
        }
    }

    pub(crate) fn icon(self) -> &'static str {
        match self {
            Self::Pr => "git-pull-request",
            Self::Issue => "circle-dashed",
        }
    }

    pub(crate) fn api_segment(self) -> &'static str {
        match self {
            Self::Pr => "pulls",
            Self::Issue => "issues",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EntryKind {
    Comment,
    Review,
    ReviewComment,
    Commit,
}

impl EntryKind {
    pub(crate) fn is_discussion(self) -> bool {
        matches!(self, Self::Comment | Self::Review | Self::ReviewComment)
    }

    pub(crate) fn is_commit(self) -> bool {
        self == Self::Commit
    }

    pub(crate) fn label(self, id: &str) -> String {
        match self {
            Self::Commit => format!("Commit {}", id.chars().take(7).collect::<String>()),
            Self::Review => "Review".into(),
            Self::ReviewComment => "Review comment".into(),
            Self::Comment => "Comment".into(),
        }
    }

    pub(crate) fn prompt_name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Review => "review",
            Self::ReviewComment => "review comment",
            Self::Comment => "comment",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub id: String,
    pub kind: EntryKind,
    pub author: String,
    pub text: String,
    pub created_at: String,
    pub url: String,
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Card {
    pub session: i64,
    pub item: WorkItem,
    pub title: String,
    pub state: String,
    pub updated_at: i64,
    pub entries: Vec<Entry>,
    pub details_error: bool,
    pub truncated: bool,
}
impl Card {
    pub(crate) fn item_kind(&self) -> WorkItemKind {
        WorkItemKind::from_str(&self.item.kind)
    }

    pub(crate) fn notification_project(&self) -> String {
        format!(
            "repository:github.com/{}",
            self.item.repo.trim().to_lowercase()
        )
    }

    pub(crate) fn summary(&self) -> String {
        let commits = self
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::Commit)
            .count();
        let reviews = self
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::Review)
            .count();
        let comments = self
            .entries
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Comment | EntryKind::ReviewComment))
            .count();
        let parts = [
            (commits, "commit"),
            (reviews, "review"),
            (comments, "comment"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, k)| format!("{n} new {k}{}", if n == 1 { "" } else { "s" }))
        .collect::<Vec<_>>();
        if !parts.is_empty() {
            parts.join(" · ")
        } else if self.details_error {
            "Updated on GitHub · details unavailable".into()
        } else {
            "Metadata or status changed".into()
        }
    }
    pub(crate) fn terminal_label(&self) -> Option<&'static str> {
        match (self.item_kind(), self.state.to_ascii_lowercase().as_str()) {
            (WorkItemKind::Pr, "merged") => Some("Pull request merged"),
            (WorkItemKind::Pr, "closed") => Some("Pull request closed"),
            (WorkItemKind::Issue, "closed") => Some("Issue closed"),
            _ => None,
        }
    }
    pub(crate) fn prompt(&self) -> String {
        let first = self.entries.first();
        let instruction = match first.map(|e| e.kind) {
            Some(EntryKind::Commit) => "Review the new commit and continue the work where needed.",
            Some(_) => "Address the new feedback and continue the work where needed.",
            None => "Review the latest update and continue the work where needed.",
        };
        let details = if self.entries.is_empty() {
            vec![format!(
                "- {}; current state: {}",
                self.summary(),
                self.state
            )]
        } else {
            self.entries
                .iter()
                .take(12)
                .map(|e| {
                    format!(
                        "- {}{}: {}",
                        e.kind.prompt_name(),
                        if e.author.is_empty() {
                            String::new()
                        } else {
                            format!(" by @{}", e.author)
                        },
                        if e.text.is_empty() {
                            "No message"
                        } else {
                            &e.text
                        }
                    )
                })
                .collect()
        };
        format!(
            "{instruction}\n\nThe linked GitHub {} has new activity:\n\n#{} {}\n{}\n\n{}",
            self.item_kind().noun(),
            self.item.number,
            self.title,
            self.item.url,
            details.join("\n")
        )
    }
}
pub(crate) fn load_seen(store: &Store) -> Result<HashMap<i64, i64>, String> {
    Ok(store
        .setting(SEEN_KEY)?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}
/// Merge the desktop's acknowledged UUID snapshots with the native cache.
/// Resolve source IDs through Store rather than treating UUIDs as native IDs.
pub(crate) fn load_seen_with_desktop(store: &Store) -> Result<HashMap<i64, i64>, String> {
    let mut seen = load_seen(store)?;
    for (source_id, at) in store.desktop_preferences().linked_session_seen() {
        if let Some(id) = store.resolve_existing_session_id(&source_id) {
            let current = seen.entry(id).or_default();
            *current = (*current).max(at);
        }
    }
    Ok(seen)
}
pub(crate) fn save_seen(store: &Store, seen: &HashMap<i64, i64>) -> Result<(), String> {
    store.save_setting(
        SEEN_KEY,
        &serde_json::to_string(seen).map_err(|e| e.to_string())?,
    )
}
pub(crate) enum GithubActivityEvent {
    Changed,
    Acknowledged(HashMap<i64, i64>),
}
pub(crate) struct GithubActivity {
    cards: HashMap<i64, Card>,
    seen: HashMap<i64, i64>,
    checking: bool,
    /// A poll has answered. The first answer is announced even when it finds
    /// nothing: the shell takes it as the baseline later activity is new to.
    answered: bool,
    /// Detail feeds by URL with the item `updated_at` they were fetched for:
    /// an unchanged item reuses them instead of calling gh every poll.
    details: Details,
}
type Details = HashMap<String, (i64, Value)>;
impl EventEmitter<GithubActivityEvent> for GithubActivity {}
impl GithubActivity {
    pub(crate) fn new(seen: HashMap<i64, i64>) -> Self {
        Self {
            cards: HashMap::new(),
            seen,
            checking: false,
            answered: false,
            details: HashMap::new(),
        }
    }
    pub(crate) fn cards(&self) -> &HashMap<i64, Card> {
        &self.cards
    }
    pub(crate) fn card(&self, session: i64) -> Option<&Card> {
        self.cards.get(&session)
    }
    #[cfg(test)]
    pub(crate) fn insert_card_for_test(&mut self, card: Card, cx: &mut Context<Self>) {
        self.cards.insert(card.session, card);
        cx.emit(GithubActivityEvent::Changed);
        cx.notify();
    }
    #[cfg(test)]
    pub(crate) fn is_checking(&self) -> bool {
        self.checking
    }
    pub(crate) fn restore_seen(&mut self, seen: HashMap<i64, i64>, cx: &mut Context<Self>) {
        for (id, at) in seen {
            let current = self.seen.entry(id).or_default();
            *current = (*current).max(at);
        }
        let before = self.cards.len();
        self.cards
            .retain(|id, card| card.updated_at > *self.seen.get(id).unwrap_or(&0));
        if self.cards.len() != before {
            cx.emit(GithubActivityEvent::Changed);
            cx.notify();
        }
    }
    pub(crate) fn remove_session(&mut self, session: i64, cx: &mut Context<Self>) {
        if self.cards.remove(&session).is_some() {
            cx.emit(GithubActivityEvent::Changed);
            cx.notify();
        }
    }
    pub(crate) fn acknowledge(&mut self, session: i64, cx: &mut Context<Self>) {
        if let Some(card) = self.cards.remove(&session) {
            let seen = self.seen.entry(session).or_default();
            *seen = (*seen).max(card.updated_at);
            if self.seen.len() > 500 {
                let mut entries: Vec<_> = self.seen.iter().map(|(id, at)| (*id, *at)).collect();
                entries.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
                self.seen = entries.into_iter().take(500).collect();
            }
            cx.emit(GithubActivityEvent::Acknowledged(self.seen.clone()));
            cx.emit(GithubActivityEvent::Changed);
            cx.notify();
        }
    }
    pub(crate) fn poll(&mut self, sessions: Vec<Session>, cx: &mut Context<Self>) {
        if self.checking || (!sessions.is_empty() && !crate::outside::live(cx)) {
            return;
        }
        self.checking = true;
        let seen = self.seen.clone();
        let details = std::mem::take(&mut self.details);
        let work = cx
            .background_executor()
            .spawn(async move { fetch(sessions, &seen, details) });
        cx.spawn(async move |this, cx| {
            let (cards, details) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.checking = false;
                this.details = details;
                // An acknowledgment made while polling must not reappear.
                let cards: HashMap<_, _> = cards
                    .into_iter()
                    .filter(|(id, c)| c.updated_at > *this.seen.get(id).unwrap_or(&0))
                    .collect();
                let first = !std::mem::replace(&mut this.answered, true);
                if first || this.cards != cards {
                    this.cards = cards;
                    cx.emit(GithubActivityEvent::Changed);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

pub(crate) fn has_linked_item(session: &Session) -> bool {
    !session.archived && session.work_item.as_ref().is_some_and(canonical)
}
fn timestamp(value: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}
fn api(endpoint: &str) -> Result<Value, String> {
    let binary =
        monocode_core::util::env::resolve_gui_binary("gh").ok_or("GitHub CLI not found")?;
    let text = monocode_core::cli::output_blocking(
        &binary,
        &[
            "api".into(),
            "--method".into(),
            "GET".into(),
            endpoint.into(),
            "--jq".into(),
            r#"if type == "array" then map({id,sha,user:{login:.user.login},author:{login:.author.login},body:((.body // "")[0:256]),state,submitted_at,created_at,html_url,commit:{message:((.commit.message // "")[0:256]),committer:{date:.commit.committer.date}}}) else {title,state,merged,updated_at} end"#.into(),
        ],
        Path::new("/"),
        Duration::from_secs(20),
    )?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}
/// Only canonical GitHub repository slugs enter a gh API endpoint or query.
fn canonical(item: &WorkItem) -> bool {
    let parts = item.repo.split('/').collect::<Vec<_>>();
    item.number != 0
        && parts.len() == 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        })
}
/// Every linked item's summary in one GraphQL request, shaped like the REST
/// `api` summary. None if the request fails, so callers fall back to REST.
fn summaries(items: &[(String, u64)]) -> Option<HashMap<(String, u64), Value>> {
    let mut out = HashMap::new();
    for chunk in items.chunks(50) {
        let mut query = String::from("query{");
        for (ix, (repo, number)) in chunk.iter().enumerate() {
            let (owner, name) = repo.split_once('/')?;
            query.push_str(&format!(
                "i{ix}:repository(owner:\"{owner}\",name:\"{name}\"){{issueOrPullRequest(number:{number}){{...on PullRequest{{title state merged updatedAt}}...on Issue{{title state updatedAt}}}}}}"
            ));
        }
        query.push('}');
        let binary = monocode_core::util::env::resolve_gui_binary("gh")?;
        let text = monocode_core::cli::output_blocking(
            &binary,
            &[
                "api".into(),
                "graphql".into(),
                "-f".into(),
                format!("query={query}"),
            ],
            Path::new("/"),
            Duration::from_secs(20),
        )
        .ok()?;
        let body: Value = serde_json::from_str(&text).ok()?;
        let data = body.get("data")?;
        for (ix, item) in chunk.iter().enumerate() {
            let node = &data[format!("i{ix}")]["issueOrPullRequest"];
            if node.is_null() {
                continue;
            }
            // REST reports a merged pull request as closed plus `merged`.
            let state = match node["state"].as_str().unwrap_or("") {
                "MERGED" => "closed".to_owned(),
                state => state.to_ascii_lowercase(),
            };
            out.insert(
                item.clone(),
                serde_json::json!({
                    "title": node["title"],
                    "state": state,
                    "merged": node["merged"].as_bool().unwrap_or(false),
                    "updated_at": node["updatedAt"],
                }),
            );
        }
    }
    Some(out)
}
fn fetch(
    sessions: Vec<Session>,
    seen: &HashMap<i64, i64>,
    previous: Details,
) -> (HashMap<i64, Card>, Details) {
    let mut cards = HashMap::new();
    let mut details = Details::new();
    let sessions: Vec<_> = sessions.into_iter().filter(has_linked_item).collect();
    let mut items: Vec<(String, u64)> = sessions
        .iter()
        .filter_map(|s| s.work_item.as_ref())
        .map(|item| (item.repo.clone(), item.number))
        .collect();
    items.sort();
    items.dedup();
    let batched = summaries(&items);
    let mut cache: HashMap<String, Option<Value>> = HashMap::new();
    for session in sessions {
        let item = session.work_item.clone().unwrap();
        let item_kind = WorkItemKind::from_str(&item.kind);
        let base = format!(
            "repos/{}/{}/{}",
            item.repo,
            item_kind.api_segment(),
            item.number
        );
        let summary = match &batched {
            Some(batched) => batched.get(&(item.repo.clone(), item.number)).cloned(),
            None => cache
                .entry(base.clone())
                .or_insert_with(|| api(&base).ok())
                .clone(),
        };
        let Some(body) = summary else {
            continue;
        };
        let updated_at = timestamp(body["updated_at"].as_str().unwrap_or(""));
        let since = (session.updated_at.min(i64::MAX as u64) as i64)
            .max(*seen.get(&session.id).unwrap_or(&0));
        if updated_at <= since {
            continue;
        }
        let mut card = Card {
            session: session.id,
            title: body["title"].as_str().unwrap_or("").into(),
            state: if body["merged"].as_bool() == Some(true) {
                "merged".into()
            } else {
                body["state"].as_str().unwrap_or("").into()
            },
            updated_at,
            item,
            entries: Vec::new(),
            details_error: false,
            truncated: false,
        };
        let issue_base = format!("repos/{}/issues/{}", card.item.repo, card.item.number);
        let mut feeds = vec![(
            format!("{issue_base}/comments?per_page=100"),
            EntryKind::Comment,
        )];
        if card.item_kind() == WorkItemKind::Pr {
            feeds.extend([
                (format!("{base}/reviews?per_page=100"), EntryKind::Review),
                (
                    format!("{base}/comments?per_page=100"),
                    EntryKind::ReviewComment,
                ),
                (format!("{base}/commits?per_page=100"), EntryKind::Commit),
            ]);
        }
        for (url, kind) in feeds {
            let body = match previous.get(&url).or_else(|| details.get(&url)) {
                Some((at, body)) if *at == updated_at => body.clone(),
                _ => match api(&url) {
                    Ok(body) => body,
                    Err(_) => {
                        card.details_error = true;
                        continue;
                    }
                },
            };
            details.insert(url, (updated_at, body.clone()));
            let Some(entries) = body.as_array() else {
                card.details_error = true;
                continue;
            };
            card.truncated |= entries.len() == 100;
            for entry in entries {
                let commit = kind.is_commit();
                let at = if commit {
                    entry["commit"]["committer"]["date"].as_str()
                } else if kind == EntryKind::Review {
                    entry["submitted_at"].as_str()
                } else {
                    entry["created_at"].as_str()
                }
                .unwrap_or("");
                if timestamp(at) <= since {
                    continue;
                }
                let text = if commit {
                    entry["commit"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("")
                        .into()
                } else {
                    let body = entry["body"].as_str().unwrap_or("");
                    if kind == EntryKind::Review {
                        format!(
                            "{}: {body}",
                            entry["state"].as_str().unwrap_or("").replace('_', " ")
                        )
                    } else {
                        body.to_owned()
                    }
                };
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let text = if text.chars().count() > 140 {
                    format!("{}…", text.chars().take(139).collect::<String>())
                } else {
                    text
                };
                card.entries.push(Entry {
                    id: if commit {
                        entry["sha"].as_str().unwrap_or("").into()
                    } else {
                        entry["id"].to_string()
                    },
                    kind,
                    author: entry["user"]["login"]
                        .as_str()
                        .or_else(|| entry["author"]["login"].as_str())
                        .unwrap_or("")
                        .into(),
                    text,
                    created_at: at.into(),
                    url: entry["html_url"].as_str().unwrap_or("").into(),
                });
            }
        }
        card.entries
            .sort_by_key(|e| std::cmp::Reverse(timestamp(&e.created_at)));
        cards.insert(card.session, card);
    }
    (cards, details)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_with(archived: bool, repo: &str, kind: &str, number: u64) -> Session {
        Session {
            id: 1,
            provider: "claude".into(),
            title: "Chat".into(),
            cwd: "/work/repo".into(),
            updated_at: 0,
            pinned: false,
            archived,
            has_messages: false,
            provider_id: None,
            work_item: Some(WorkItem {
                kind: kind.into(),
                repo: repo.into(),
                number,
                url: format!("https://github.com/{repo}/pull/{number}"),
            }),
        }
    }

    #[test]
    fn work_item_and_entry_kinds_format_uniformly() {
        let card = Card {
            session: 7,
            item: WorkItem {
                kind: "pr".into(),
                repo: "Org/Repo".into(),
                number: 12,
                url: "https://github.com/Org/Repo/pull/12".into(),
            },
            title: "Fix bug".into(),
            state: "MERGED".into(),
            updated_at: 100,
            entries: vec![Entry {
                id: "abcdef12345".into(),
                kind: EntryKind::Commit,
                author: "alice".into(),
                text: "Apply fix".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                url: "https://github.com/Org/Repo/commit/abcdef12345".into(),
            }],
            details_error: false,
            truncated: false,
        };
        assert_eq!(card.item_kind(), WorkItemKind::Pr);
        assert_eq!(card.item_kind().category(), "pullRequests");
        assert_eq!(
            card.notification_project(),
            "repository:github.com/org/repo"
        );
        assert_eq!(card.terminal_label(), Some("Pull request merged"));
        assert_eq!(card.summary(), "1 new commit");
        assert!(card.prompt().contains("Review the new commit"));
        assert!(card.prompt().contains("- commit by @alice: Apply fix"));
    }

    #[test]
    fn has_linked_item_filters_archived_and_non_canonical_sessions() {
        assert!(has_linked_item(&session_with(false, "org/repo", "pr", 5)));
        assert!(!has_linked_item(&session_with(true, "org/repo", "pr", 5)));
        assert!(!has_linked_item(&session_with(false, "invalid", "pr", 5)));
        assert!(!has_linked_item(&session_with(false, "org/repo", "pr", 0)));
    }

    #[gpui::test]
    fn only_the_first_poll_that_finds_nothing_new_is_announced(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        let feed = cx.new(|_| GithubActivity::new(HashMap::new()));
        let changes = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = changes.clone();
        let _events = cx.update(|cx| {
            cx.subscribe(&feed, move |_, event: &GithubActivityEvent, _| {
                if matches!(event, GithubActivityEvent::Changed) {
                    count.set(count.get() + 1);
                }
            })
        });
        for _ in 0..3 {
            feed.update(cx, |feed, cx| feed.poll(Vec::new(), cx));
            cx.run_until_parked();
        }
        assert_eq!(changes.get(), 1, "the first answer is the baseline");
    }

    #[gpui::test]
    fn poll_skips_external_fetch_without_live_outside(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        let feed = cx.new(|_| GithubActivity::new(HashMap::new()));
        let changes = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = changes.clone();
        let _events = cx.update(|cx| {
            cx.subscribe(&feed, move |_, event: &GithubActivityEvent, _| {
                if matches!(event, GithubActivityEvent::Changed) {
                    count.set(count.get() + 1);
                }
            })
        });
        feed.update(cx, |feed, cx| {
            feed.poll(vec![session_with(false, "org/repo", "pr", 5)], cx);
            assert!(
                !feed.checking,
                "linked GitHub fetch must not start outside live mode"
            );
        });
        cx.run_until_parked();
        feed.read_with(cx, |feed, _| {
            assert!(!feed.checking);
            assert!(!feed.answered);
        });
        assert_eq!(changes.get(), 0);
    }
}
