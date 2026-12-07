use super::{
    Event, Inbox, avatar,
    detail::{Linked, Tab, attention_label, status_color, status_icon},
    ui::{
        action, caption, menu_row, message, notice, partial_summary, provider_mark, sentence,
        sentence_plural,
    },
};
use crate::{
    input::Input,
    popover::{Align, Anchor, popover},
    theme::*,
    ui::{AnchorSlot, icon, icon_button},
};
use gpui::{
    AnyElement, App, Context, CursorStyle, Entity, FontWeight, MouseButton, Role, SharedString,
    Window, div, prelude::*, px,
};
use monocode_core::inbox::{self as model, Item, Provider, Snapshot, ViewState};
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};

/// Rows fetched this recently are as good as new ones when the Inbox is
/// opened.
const OPEN_FRESH: Duration = Duration::from_secs(20);
/// A Mono heartbeat reads rows at most this old instead of fetching its own:
/// the poll period of an Inbox nobody is looking at.
const HEARTBEAT_FRESH: Duration = Duration::from_secs(300);

/// Progress of a link that points at an item the list does not hold.
pub(super) enum LinkNotice {
    Loading(String),
    Failed { url: String, message: String },
}

/// Links followed from item to item stop growing after this many steps.
const BACK_LIMIT: usize = 20;

pub(super) struct State {
    pub(super) state: ViewState,
    pub(super) snapshot: Snapshot,
    /// Authors offered by the filter menu, most active first. Kept from the
    /// last fetch that wasn't narrowed to one author.
    pub(super) authors: Vec<model::Person>,
    pub(super) unread: usize,
    pub(super) item_index: HashMap<String, usize>,
    /// What each row shows that is derived from its item, one per item of the
    /// snapshot, in the same order.
    pub(super) rows: Vec<RowData>,
    pub(super) linked: Vec<Linked>,
    pub(super) search: Entity<Input>,
    pub(super) selected: Option<String>,
    /// The item opened from a link when the list does not contain it.
    pub(super) pinned: Option<Item>,
    /// The current row was picked by the inbox, not the reader, so following a
    /// link from it leaves nothing to go back to.
    pub(super) auto_selected: bool,
    pub(super) back: Vec<Item>,
    pub(super) link_notice: Option<LinkNotice>,
    pub(super) link_request: u64,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) filters_open: bool,
    pub(super) filter_anchor: AnchorSlot,
    pub(super) resize_start: Option<(f32, f32)>,
    pub(super) refresh_queued: bool,
    pub(super) last_refresh: Instant,
    /// The fetch scope of the rows and when, on the wall clock, their fetch
    /// began.
    pub(super) fetched: Option<(String, u64)>,
}

#[cfg(test)]
thread_local! {
    pub(super) static DERIVATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) struct RowData {
    pub(super) key: String,
    pub(super) sessions: usize,
}

pub(super) fn open_refresh_due(loading: bool, answered: bool, since_refresh: Duration) -> bool {
    !loading && (!answered || since_refresh >= OPEN_FRESH)
}

/// What a poll of the Inbox fetches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct PollDue {
    /// The list of items (and the open item's details when Inbox is active).
    pub(super) list: bool,
    /// Live CI checks while viewing the Checks tab.
    pub(super) checks: bool,
}

/// None while the app is hidden: event automations poll on their own.
pub(super) fn poll_due(
    visibility: crate::schedule::Visibility,
    active: bool,
    since_refresh: Duration,
) -> Option<PollDue> {
    if !visibility.is_visible() {
        return None;
    }
    Some(PollDue {
        list: since_refresh >= Duration::from_secs(if active { 120 } else { 300 }),
        checks: active,
    })
}

/// The list after a refresh: the last rows of every provider that failed to
/// answer stay, so a temporary outage never empties it.
pub(super) fn merge(previous: &Snapshot, mut fresh: Snapshot) -> Snapshot {
    // `gh auth status` fails offline as well, so a GitHub that was connected
    // a moment ago, with gh still installed, is in an outage rather than
    // signed out, and stays connected until it answers again. Signing out
    // from the connection dialog updates the connection first.
    if let Some(status) = previous
        .connections
        .get(&Provider::GitHub)
        .filter(|s| s.connected)
        && fresh
            .connections
            .get(&Provider::GitHub)
            .is_some_and(|s| !s.connected && s.installed)
    {
        fresh.connections.insert(Provider::GitHub, status.clone());
        fresh
            .errors
            .entry(Provider::GitHub)
            .or_insert_with(|| "GitHub could not be reached. Showing the last items.".into());
    }
    // The teams and projects to hide come with the issues, so a failed fetch
    // would otherwise leave the filter menu without the ones already hidden.
    if fresh.errors.contains_key(&Provider::Linear) && fresh.linear_teams.is_empty() {
        fresh.linear_teams = previous.linear_teams.clone();
    }
    if fresh.errors.contains_key(&Provider::Jira) && fresh.jira_projects.is_empty() {
        fresh.jira_projects = previous.jira_projects.clone();
    }
    let mut kept = false;
    for provider in fresh.errors.keys() {
        let before = fresh.items.len();
        fresh.items.extend(
            previous
                .items
                .iter()
                .filter(|item| &item.provider == provider)
                .cloned(),
        );
        kept |= fresh.items.len() > before;
    }
    // Retain previously loaded rows for repositories that failed while sibling
    // repositories of the same provider loaded.
    let stale: Vec<Item> = fresh
        .partial
        .iter()
        .flat_map(|(&provider, failures)| {
            previous.items.iter().filter(move |item| {
                failures
                    .iter()
                    .any(|failure| matches_partial_failure(provider, item, failure))
            })
        })
        .cloned()
        .collect();
    if !stale.is_empty() {
        let mut seen: std::collections::HashSet<String> =
            fresh.items.iter().map(Item::key).collect();
        for item in stale {
            if seen.insert(item.key()) {
                fresh.items.push(item);
                kept = true;
            }
        }
    }
    if kept {
        model::sort_newest_first(&mut fresh.items);
    }
    for (&provider, login) in &previous.viewers {
        fresh
            .viewers
            .entry(provider)
            .or_insert_with(|| login.clone());
    }
    fresh
}

/// Every author in `items`, most items first, then by login.
fn authors(items: &[Item]) -> Vec<model::Person> {
    let mut counts = HashMap::<String, (usize, model::Person)>::new();
    for item in items
        .iter()
        .filter(|item| item.provider.has_authors() && !item.author.login.is_empty())
    {
        counts
            .entry(item.author.login.to_lowercase())
            .or_insert_with(|| (0, item.author.clone()))
            .0 += 1;
    }
    let mut authors = counts.into_values().collect::<Vec<_>>();
    authors.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.login.cmp(&y.login)));
    authors.into_iter().map(|(_, person)| person).collect()
}

fn matches_partial_failure(
    provider: Provider,
    item: &Item,
    failure: &model::PartialFailure,
) -> bool {
    if item.provider != provider || item.kind != failure.kind {
        return false;
    }
    if failure.repo.eq_ignore_ascii_case(&item.repo) {
        return true;
    }
    // Azure Boards issues record only the project name in `item.repo`, while
    // repository checkouts record `project/repo`.
    provider == Provider::AzureDevOps
        && item.kind == "issue"
        && !item.repo.contains('/')
        && failure
            .repo
            .split_once('/')
            .is_some_and(|(project, _)| project.eq_ignore_ascii_case(&item.repo))
}

/// Another connected provider to show when the current one is gone for good.
/// One that merely failed to answer stays.
pub(super) fn fallback_source(snapshot: &Snapshot, source: Provider) -> Option<Provider> {
    if snapshot.errors.contains_key(&source)
        || snapshot
            .connections
            .get(&source)
            .is_some_and(|s| s.connected)
    {
        return None;
    }
    Provider::ALL.into_iter().find(|provider| {
        snapshot
            .connections
            .get(provider)
            .is_some_and(|s| s.connected)
    })
}

pub(super) fn toggle(list: &mut Vec<String>, key: String) {
    if list.contains(&key) {
        list.retain(|value| value != &key);
    } else {
        list.push(key);
    }
}

impl Inbox {
    pub(crate) fn unread_count(&self) -> usize {
        self.list.unread
    }

    #[cfg(test)]
    pub(crate) fn is_loading(&self) -> bool {
        self.list.loading
    }

    pub(super) fn recount_unread(&mut self, cx: &mut Context<Self>) {
        let unread = self.list.state.seen.unread_count(&self.list.snapshot.items);
        if self.list.unread != unread {
            self.list.unread = unread;
            cx.emit(Event::UnreadChanged);
        }
    }

    pub(super) fn mark_seen(&mut self, item: &Item, cx: &mut Context<Self>) {
        self.list.state.seen.mark(item);
        self.recount_unread(cx);
        self.save(cx);
    }

    /// Opening the Inbox wants fresh rows, but a fetch already under way
    /// (just started by a new context, or by the poll), or one that answered a
    /// moment ago, is as good.
    pub(crate) fn refresh_on_open(&mut self, cx: &mut Context<Self>) {
        let answered = self.list.snapshot.errors.is_empty()
            && !self.list.snapshot.connections.is_empty()
            && self
                .list
                .fetched
                .as_ref()
                .is_none_or(|(scope, _)| *scope == self.fetch_scope());
        if open_refresh_due(
            self.list.loading,
            answered,
            self.list.last_refresh.elapsed(),
        ) {
            self.refresh(cx);
        }
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.list.loading || !self.save.loaded {
            self.list.refresh_queued = true;
            return;
        }
        let Some(outside) = crate::outside::get(cx) else {
            return;
        };
        self.list.loading = true;
        self.list.last_refresh = Instant::now();
        let started = monocode_core::time::now_ms();
        let service = self.service.clone();
        let state = self.list.state.clone();
        let projects = self.projects.clone();
        let scope = self.fetch_scope();
        let store = self.store.clone();
        let task = cx.background_executor().spawn(async move {
            let snapshot = outside.inbox_list(&service, &projects, &state);
            let linked = store.read(|db| db.linked_sessions()).map(|sessions| {
                sessions
                    .into_iter()
                    .map(|(id, title, work)| Linked { id, title, work })
                    .collect::<Vec<_>>()
            });
            (snapshot, linked)
        });
        cx.spawn(async move |this, cx| {
            let (snapshot, linked) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_refresh(scope, started, snapshot, linked, cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn finish_refresh(
        &mut self,
        scope: String,
        started: u64,
        snapshot: Snapshot,
        linked: Result<Vec<Linked>, String>,
        cx: &mut Context<Self>,
    ) {
        self.list.loading = false;
        if !self.save.loaded {
            self.list.refresh_queued = true;
            cx.notify();
            return;
        }
        if scope != self.fetch_scope() {
            self.list.refresh_queued = false;
            self.refresh(cx);
            return;
        }
        let snapshot = merge(&self.list.snapshot, snapshot);
        if self.list.state.filters.fetch_author().is_none() || self.list.authors.is_empty() {
            self.list.authors = authors(&snapshot.items);
        }
        self.list.state.seen.seed(&snapshot.items);
        self.set_snapshot(snapshot, cx);
        cx.set_global(crate::inbox::Catalog {
            items: self.list.snapshot.items.clone().into(),
            at: Instant::now(),
        });
        if self
            .list
            .pinned
            .as_ref()
            .is_some_and(|p| self.list.item_index.contains_key(&p.key()))
        {
            self.list.pinned = None;
        }
        self.list.fetched = Some((scope, started));
        self.connections_service.update(cx, |connections, cx| {
            connections.record(&self.list.snapshot, cx)
        });
        // After a GitHub outage the list repeats its last items.
        if !self.list.snapshot.errors.contains_key(&Provider::GitHub) {
            crate::transcript::WorkItems::refresh_from_inbox(&self.list.snapshot.items, cx);
        }
        match linked {
            Ok(linked) => {
                self.set_linked(linked);
                self.sessions_error = None;
            }
            Err(error) => {
                self.sessions_error = Some(format!("Related threads could not be read: {error}"));
            }
        }
        if self.active
            && let Some(item) = self.item()
        {
            self.list.state.seen.mark(&item);
        }
        self.list
            .state
            .seen
            .prune(&self.list.snapshot, monocode_core::time::now_ms() as i64);
        self.recount_unread(cx);
        if let Some(source) = fallback_source(&self.list.snapshot, self.list.state.source) {
            self.list.state.source = source;
        }
        self.save(cx);
        if self.list.selected.is_some()
            && self
                .item()
                .is_none_or(|item| item.provider != self.list.state.source)
        {
            self.deselect(cx);
        }
        if self.active
            && self.list.selected.is_none()
            && let Some(key) = self.first_visible_key(cx)
        {
            self.auto_select(key, cx);
        }
        if std::mem::take(&mut self.list.refresh_queued) {
            self.refresh(cx);
        }
        cx.notify();
    }

    pub(super) fn set_snapshot(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        self.list.snapshot = snapshot;
        self.derive_rows();
        self.recount_unread(cx);
    }

    pub(super) fn set_linked(&mut self, linked: Vec<Linked>) {
        self.list.linked = linked;
        self.derive_rows();
    }

    fn derive_rows(&mut self) {
        #[cfg(test)]
        DERIVATIONS.with(|count| count.set(count.get() + 1));
        let rows = self
            .list
            .snapshot
            .items
            .iter()
            .map(|item| RowData {
                key: item.key(),
                sessions: self.related_sessions(item).len(),
            })
            .collect::<Vec<_>>();
        self.list.item_index = rows
            .iter()
            .enumerate()
            .map(|(ix, row)| (row.key.clone(), ix))
            .collect();
        self.list.rows = rows;
    }

    /// The rows a Mono heartbeat for `projects` would fetch itself, with the
    /// wall-clock time the fetch that found them began. None unless the last
    /// fetch asked the same question: every open item, not only the user's,
    /// from providers that all answered, at most [`HEARTBEAT_FRESH`] ago and
    /// after `since`. A repository checked out twice gives its rows to the
    /// first checkout in fetch order, so the Mono's projects must come first.
    pub(crate) fn heartbeat_items(
        &self,
        projects: &[String],
        since: u64,
    ) -> Option<(Vec<Item>, u64)> {
        let (scope, fetched) = self.list.fetched.as_ref()?;
        let filters = &self.list.state.filters;
        let age = monocode_core::time::now_ms().saturating_sub(*fetched);
        if *scope != self.fetch_scope()
            || filters.assigned_to_me
            || filters.fetch_author().is_some()
            || filters.fetch_state() != "open"
            || *fetched <= since
            || age > HEARTBEAT_FRESH.as_millis() as u64
            || self.list.snapshot.errors.keys().any(|p| !p.is_tracker())
        {
            return None;
        }
        let key = |path: &str| monocode_core::files::path_key(path);
        let wanted: std::collections::HashSet<String> = projects.iter().map(|p| key(p)).collect();
        if filters
            .hidden_projects
            .iter()
            .any(|hidden| wanted.contains(&key(hidden)))
        {
            return None;
        }
        let mut ordered: Vec<&PathBuf> = self.projects.iter().collect();
        ordered.sort_by_key(|project| **project != self.service.cwd);
        let mut first = Vec::new();
        for project in ordered {
            let project = key(&project.to_string_lossy());
            if !first.contains(&project) {
                first.push(project);
            }
        }
        if first.len() < wanted.len() || !first[..wanted.len()].iter().all(|p| wanted.contains(p)) {
            return None;
        }
        let items = self
            .list
            .snapshot
            .items
            .iter()
            .filter(|item| !item.provider.is_tracker() && wanted.contains(&key(&item.project_path)))
            .cloned()
            .collect();
        Some((items, *fetched))
    }

    /// Rows are assigned to the active checkout, so a fetch made for another
    /// one is stale even when the project list is the same.
    pub(super) fn fetch_scope(&self) -> String {
        format!(
            "{}:{}",
            self.list.state.fetch_scope(&self.projects),
            monocode_core::files::path_key(&self.service.cwd.to_string_lossy())
        )
    }

    fn viewer(&self) -> &str {
        self.list
            .snapshot
            .viewers
            .get(&self.list.state.source)
            .map_or("", String::as_str)
    }

    /// Positions in `snapshot.items` of the items the filters and search let through.
    pub(super) fn visible_indices(&self, cx: &App) -> Vec<usize> {
        let matcher = self
            .list
            .state
            .matcher(self.list.search.read(cx).text().as_ref(), self.viewer());
        self.list
            .snapshot
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| matcher.matches(item))
            .map(|(ix, _)| ix)
            .collect()
    }
    pub(super) fn first_visible_key(&self, cx: &App) -> Option<String> {
        let ix = *self.visible_indices(cx).first()?;
        Some(self.list.rows[ix].key.clone())
    }
    pub(super) fn item(&self) -> Option<Item> {
        let key = self.list.selected.as_ref()?;
        let items = &self.list.snapshot.items;
        self.list
            .item_index
            .get(key)
            .and_then(|&ix| items.get(ix))
            .filter(|item| &item.key() == key)
            .or_else(|| items.iter().find(|item| &item.key() == key))
            .or(self.list.pinned.as_ref().filter(|item| &item.key() == key))
            .cloned()
    }
    /// A row the reader picks replaces any link still loading.
    pub(super) fn select(&mut self, key: String, cx: &mut Context<Self>) {
        self.cancel_link();
        self.pick(key, cx);
    }
    /// The inbox picks a row itself, such as the first one once the list
    /// loads. A link still loading replaces it when it arrives.
    pub(super) fn auto_select(&mut self, key: String, cx: &mut Context<Self>) {
        self.pick(key, cx);
        self.list.auto_selected = true;
    }
    /// A row picked from the rail starts a fresh trail of linked items.
    fn pick(&mut self, key: String, cx: &mut Context<Self>) {
        if self.list.selected.as_ref() == Some(&key) {
            return;
        }
        self.list.back.clear();
        self.list.auto_selected = false;
        if self
            .list
            .pinned
            .as_ref()
            .is_some_and(|item| item.key() != key)
        {
            self.list.pinned = None;
        }
        self.show(key, cx);
    }
    /// Whether `open_url` would show `url` here rather than leave it to the
    /// browser.
    pub(crate) fn can_open(&self, url: &str) -> bool {
        model::link_target(url).is_some()
            || model::find_linked(&self.list.snapshot.items, url).is_some()
            || self
                .list
                .pinned
                .as_ref()
                .is_some_and(|item| model::find_linked(std::slice::from_ref(item), url).is_some())
    }
    /// Follow a link to a work item. Items the list holds open directly;
    /// GitHub and Linear items it does not hold are fetched and shown without
    /// joining the list. Returns false for links that belong to the browser.
    pub(crate) fn open_url(&mut self, url: &str, cx: &mut Context<Self>) -> bool {
        self.cancel_link();
        let target = model::link_target(url);
        let tab = match &target {
            Some(model::LinkTarget::GitHub(work)) if work.kind == "pr" => {
                let lower = url.to_ascii_lowercase();
                if lower.contains("/files") {
                    Tab::Code
                } else if lower.contains("/checks") {
                    Tab::Checks
                } else {
                    Tab::Summary
                }
            }
            _ => Tab::Summary,
        };
        let known = model::find_linked(&self.list.snapshot.items, url)
            .or(self
                .list
                .pinned
                .as_ref()
                .filter(|item| model::find_linked(std::slice::from_ref(*item), url).is_some()))
            .cloned();
        if let Some(item) = known {
            self.go_to(item, tab, cx);
            return true;
        }
        let Some(target) = target else {
            return false;
        };
        let label = match &target {
            model::LinkTarget::GitHub(work) => format!("{}#{}", work.repo, work.number),
            model::LinkTarget::Linear { identifier, .. } => identifier.clone(),
        };
        let service = self.service.clone();
        let projects = self.projects.clone();
        let task = cx
            .background_executor()
            .spawn(async move { service.linked_item(&target, &projects) });
        self.await_link(url.to_owned(), label, tab, task, cx);
        true
    }
    /// Show the item `task` looks up once it arrives, unless the reader has
    /// moved on by then.
    pub(super) fn await_link(
        &mut self,
        url: String,
        label: String,
        tab: Tab,
        task: gpui::Task<Result<Item, String>>,
        cx: &mut Context<Self>,
    ) {
        let request = self.list.link_request;
        self.list.link_notice = Some(LinkNotice::Loading(label));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.list.link_request != request {
                    return;
                }
                match result {
                    Ok(item) => {
                        this.list.link_notice = None;
                        this.go_to(item, tab, cx);
                    }
                    Err(message) => {
                        this.list.link_notice = Some(LinkNotice::Failed { url, message })
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    /// Forget any lookup still in flight, so it cannot replace a selection
    /// made after it started.
    pub(super) fn cancel_link(&mut self) {
        self.list.link_request += 1;
        self.list.link_notice = None;
    }
    pub(super) fn go_to(&mut self, item: Item, tab: Tab, cx: &mut Context<Self>) {
        if self.list.selected.as_ref() == Some(&item.key()) {
            self.set_tab(tab, cx);
            return;
        }
        let automatic = std::mem::take(&mut self.list.auto_selected);
        if let Some(current) = self.item().filter(|_| !automatic) {
            self.list.back.push(current);
            if self.list.back.len() > BACK_LIMIT {
                self.list.back.remove(0);
            }
        }
        self.follow(item, tab, cx);
    }
    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        self.cancel_link();
        if let Some(item) = self.list.back.pop() {
            self.follow(item, Tab::Summary, cx);
        }
    }
    fn follow(&mut self, item: Item, tab: Tab, cx: &mut Context<Self>) {
        let key = item.key();
        self.list.pinned =
            (!self.list.snapshot.items.iter().any(|i| i.key() == key)).then_some(item.clone());
        if item.provider != self.list.state.source {
            self.list.state.source = item.provider;
            if !self.save.loaded {
                self.save.edited.source = true;
            }
            self.save(cx);
        }
        self.show(key, cx);
        if tab != Tab::Summary {
            self.set_tab(tab, cx);
        }
    }
    fn show(&mut self, key: String, cx: &mut Context<Self>) {
        if self.list.selected.as_ref() == Some(&key) {
            return;
        }
        self.list.selected = Some(key);
        self.reset_detail(cx);
        if let Some(item) = self.item() {
            if self.active {
                self.mark_seen(&item, cx);
            }
            if !item.project_path.is_empty() {
                self.actions.start_project = PathBuf::from(&item.project_path);
            }
        }
        self.load_detail(true, cx);
        cx.notify();
    }
    /// Puts an item an action returned in place of the one it was run on,
    /// whether that sits in the list or is pinned from outside it.
    pub(super) fn replace_item(&mut self, key: &str, item: Item) {
        if let Some(pinned) = self.list.pinned.as_mut().filter(|i| i.key() == key) {
            *pinned = item.clone();
        }
        if let Some(old) = self.list.snapshot.items.iter_mut().find(|i| i.key() == key) {
            *old = item;
        }
    }
    pub(super) fn deselect(&mut self, cx: &mut Context<Self>) {
        self.list.selected = None;
        self.list.pinned = None;
        self.list.back.clear();
        self.reset_detail(cx);
        cx.notify();
    }

    pub(super) fn change_source(&mut self, source: Provider, cx: &mut Context<Self>) {
        self.cancel_link();
        self.list.state.source = source;
        if !self.save.loaded {
            self.save.edited.source = true;
        }
        self.list.selected = None;
        self.list.pinned = None;
        self.list.back.clear();
        self.reset_detail(cx);
        self.list
            .search
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if let Some(key) = self.first_visible_key(cx) {
            self.auto_select(key, cx);
        }
        self.save(cx);
        cx.notify();
    }

    pub(super) fn list_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let connected = Provider::ALL
            .into_iter()
            .filter(|provider| {
                self.list
                    .snapshot
                    .connections
                    .get(provider)
                    .is_some_and(|s| s.connected)
            })
            .collect::<Vec<_>>();
        let visible = self.visible_indices(cx);
        // An item opened from a link leads the rail until another row is picked.
        let show_pinned = self.list.pinned.as_ref().is_some_and(|pinned| {
            pinned.provider == self.list.state.source
                && visible
                    .iter()
                    .all(|&ix| self.list.rows[ix].key != pinned.key())
        });
        let rail_count = visible.len() + usize::from(show_pinned);
        let sources = div()
            .h(px(PANE_HEADER_HEIGHT))
            .px(px(8.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(1.))
            .border_b_1()
            .border_color(content(0.07))
            .children(connected.iter().map(|&provider| {
                div()
                    .id(SharedString::from(format!(
                        "inbox-source-{}",
                        provider.id()
                    )))
                    .role(Role::Tab)
                    .aria_label(provider.label())
                    .flex_1()
                    .min_w_0()
                    .h(px(24.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .rounded(px(6.))
                    .text_size(px(12.))
                    .text_color(content(if self.list.state.source == provider {
                        1.
                    } else {
                        0.5
                    }))
                    .when(self.list.state.source == provider, |d| d.bg(content(0.1)))
                    .hover(|s| s.bg(content(0.05)))
                    .child(provider_mark(provider))
                    .child(div().min_w_0().truncate().child(provider.label()))
                    .on_click(cx.listener(move |this, _, _, cx| this.change_source(provider, cx)))
            }))
            .child(
                div()
                    .id("inbox-add-connection")
                    .role(Role::Button)
                    .aria_label("Add connection")
                    .relative()
                    .h(px(24.))
                    .flex_1()
                    .min_w_0()
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .rounded(px(6.))
                    .text_size(px(12.))
                    .text_color(content(0.4))
                    .hover(|s| s.bg(content(0.05)))
                    .child(self.connections.anchor.probe())
                    .child(icon("plus", 14.))
                    .when(connected.len() < 2, |d| {
                        d.child(div().truncate().child("Add connection"))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.connections.menu_open = !this.connections.menu_open;
                        this.list.filters_open = false;
                        cx.notify();
                    })),
            );
        let tools = div()
            .h(px(PANE_HEADER_HEIGHT))
            .px(px(8.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(1.))
            .border_b_1()
            .border_color(content(0.07))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(28.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(icon("search", 12.))
                    .child(self.list.search.clone()),
            )
            .child(
                icon_button("inbox-filter", "Filter inbox", "filter")
                    .relative()
                    .child(self.list.filter_anchor.probe())
                    .when(self.list.filters_open || self.filters_active(), |d| {
                        d.bg(content(0.1))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.list.filters_open = !this.list.filters_open;
                        this.connections.menu_open = false;
                        cx.notify();
                    })),
            )
            .child(
                icon_button("inbox-read-all", "Mark all as read", "check-2").on_click(cx.listener(
                    |this, _, _, cx| {
                        for item in &this.list.snapshot.items {
                            if item.provider == this.list.state.source {
                                this.list.state.seen.mark(item);
                            }
                        }
                        this.recount_unread(cx);
                        this.save(cx);
                        cx.notify();
                    },
                )),
            )
            .child(
                icon_button(
                    "inbox-refresh",
                    "Refresh",
                    if self.list.loading {
                        "loader"
                    } else {
                        "refresh-cw"
                    },
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.refresh(cx);
                    this.load_detail(false, cx);
                })),
            );
        let empty = if connected.is_empty() && !self.list.loading {
            "Add a connection to start using the Inbox.".into()
        } else if self.list.loading && self.list.snapshot.items.is_empty() {
            "Loading inbox…".into()
        } else if let Some(error) = self.list.snapshot.errors.get(&self.list.state.source) {
            error.clone()
        } else if self.projects.is_empty() && !self.list.state.source.is_tracker() {
            "Open a project to fill the inbox".into()
        } else if self.filters_active() || !self.list.search.read(cx).text().is_empty() {
            "No items match these filters".into()
        } else if self.list.state.source.is_tracker() {
            format!("No {} issues", self.list.state.source.label())
        } else {
            "No matching issues or pull requests".into()
        };
        let source = self.list.state.source;
        let label = source.label();
        let mut notices = Vec::new();
        if !visible.is_empty()
            && let Some(error) = self.list.snapshot.errors.get(&source)
        {
            // The empty list already shows the error; with rows it would be
            // hidden behind a list that looks current.
            notices.push(
                notice(format!(
                    "Couldn't refresh {label}: {error}. Showing the last items that loaded."
                ))
                .into_any_element(),
            );
        }
        if let Some(failures) = self.list.snapshot.partial.get(&source) {
            notices.push(notice(partial_summary(label, failures)).into_any_element());
        }
        let footer = self.list.snapshot.capped.contains(&source).then(|| {
            let limit = self.list.state.fetch_limit;
            let scope = if source.is_tracker() {
                ""
            } else {
                " per repository"
            };
            if limit < model::MAX_FETCH_LIMIT {
                div()
                    .flex_shrink_0()
                    .pb(px(6.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(message(format!("Showing the newest {limit}{scope}.")))
                    .child(action("inbox-load-more", "Load more").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.list.state.fetch_limit = (this.list.state.fetch_limit
                                + model::DEFAULT_FETCH_LIMIT)
                                .min(model::MAX_FETCH_LIMIT);
                            this.refresh(cx);
                        },
                    )))
                    .into_any_element()
            } else {
                div()
                    .flex_shrink_0()
                    .child(message(format!(
                        "Showing the newest {limit}{scope}. Older items aren't loaded."
                    )))
                    .into_any_element()
            }
        });
        div()
            .relative()
            .w(px(self.list.state.list_width.clamp(240., 420.)))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(content(0.07))
            .flex()
            .flex_col()
            .child(sources)
            .when(!connected.is_empty(), |d| d.child(tools))
            .children(notices)
            .child(if rail_count == 0 {
                div()
                    .id("inbox-list-scroll")
                    .role(Role::ListBox)
                    .aria_label("Inbox items")
                    .min_h_0()
                    .flex_1()
                    .overflow_y_scroll()
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .child(message(empty))
                    .into_any_element()
            } else {
                div()
                    .id("inbox-list")
                    .role(Role::ListBox)
                    .aria_label("Inbox items")
                    .min_h_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(
                        gpui::uniform_list(
                            "inbox-list-scroll",
                            rail_count,
                            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                                let offset = usize::from(show_pinned);
                                range
                                    .filter_map(|pos| {
                                        if show_pinned && pos == 0 {
                                            let pinned = this.list.pinned.as_ref()?;
                                            let key = pinned.key();
                                            let sessions = this.related_sessions(pinned).len();
                                            Some(div().w_full().pb(px(2.)).child(
                                                this.list_row_data(key, sessions, pinned, cx),
                                            ))
                                        } else {
                                            let ix = *visible.get(pos.checked_sub(offset)?)?;
                                            let item = this.list.snapshot.items.get(ix)?;
                                            // The gap between rows, under each row: rows keep one height.
                                            Some(
                                                div()
                                                    .w_full()
                                                    .pb(px(2.))
                                                    .child(this.list_row(ix, item, cx)),
                                            )
                                        }
                                    })
                                    .collect()
                            }),
                        )
                        .min_h_0()
                        .flex_1()
                        .px(px(6.))
                        .pt(px(6.))
                        .pb(px(4.)),
                    )
                    .children(footer)
                    .into_any_element()
            })
            .child(
                div()
                    .id("inbox-list-resize")
                    .role(Role::Splitter)
                    .aria_label("Resize inbox list")
                    .absolute()
                    .right(px(-3.))
                    .top_0()
                    .bottom_0()
                    .w(px(6.))
                    .cursor(CursorStyle::ResizeLeftRight)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                            this.list.resize_start =
                                Some((f32::from(event.position.x), this.list.state.list_width));
                            cx.stop_propagation();
                        }),
                    ),
            )
            .into_any_element()
    }

    fn list_row(&self, ix: usize, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let RowData { key, sessions } = &self.list.rows[ix];
        self.list_row_data(key.clone(), *sessions, item, cx)
    }

    fn list_row_data(
        &self,
        key: String,
        sessions: usize,
        item: &Item,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.list.selected.as_ref() == Some(&key);
        let unread = self.list.state.seen.unseen(item);
        let tracker = item.provider.is_tracker();
        let kind = if item.kind == "pr" {
            sentence(item.provider.change_request())
        } else {
            "Issue".into()
        };
        let source = if tracker && !item.team_name.is_empty() {
            item.team_name.clone()
        } else if !item.repo.is_empty() {
            item.repo.clone()
        } else {
            self.project_label(&item.project_path, cx)
        };
        let attention = attention_label(&item.attention_reason);
        div()
            .id(SharedString::from(format!("inbox-item-{key}")))
            .debug_selector(|| format!("inbox-item-{key}"))
            .role(Role::Button)
            .aria_label(item.title.clone())
            .px(px(10.))
            .py(px(8.))
            .rounded(px(6.))
            .border_1()
            .border_color(content(0.))
            .cursor_pointer()
            .when(active, |d| d.bg(content(0.1)))
            .when(!active, |d| d.hover(|s| s.bg(content(0.05))))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(11.))
                    .text_color(content(0.5))
                    .child(provider_mark(item.provider))
                    .child(icon(status_icon(item), 12.).text_color(status_color(item)))
                    .child(div().min_w_0().flex_1().truncate().child(format!(
                        "{kind} · {}{}",
                        item.reference(),
                        if attention.is_empty() {
                            String::new()
                        } else {
                            format!(" · {attention}")
                        }
                    )))
                    .when(sessions > 0, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(2.))
                                .text_color(accent_color())
                                .child(icon("message-multiple", 12.).text_color(accent_color()))
                                .child(sessions.to_string()),
                        )
                    })
                    .child(
                        div()
                            .text_color(content(0.45))
                            .child(super::ui::relative_time(&item.updated_at)),
                    )
                    .when(unread, |d| {
                        d.child(div().size(px(6.)).rounded_full().bg(accent_color()))
                    }),
            )
            .child(
                div()
                    .mt(px(4.))
                    .truncate()
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(content(1.))
                    .child(item.title.clone()),
            )
            .child(
                div()
                    .mt(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(11.))
                            .text_color(content(0.45))
                            .when(!tracker && !item.project_path.is_empty(), |d| {
                                d.child(self.project_mark(&item.project_path, 12., cx))
                            })
                            .child(div().min_w_0().truncate().child(source)),
                    )
                    .children(
                        item.labels
                            .iter()
                            .take(2)
                            .map(|label| super::detail::label_badge(label, true)),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.select(key.clone(), cx)))
            .into_any_element()
    }

    fn filters_active(&self) -> bool {
        let f = &self.list.state.filters;
        f.assigned_to_me
            || (self.list.state.source.has_authors() && !f.authors.is_empty())
            || !f.hidden_projects.is_empty()
            || !f.hidden_linear_projects.is_empty()
            || !f.hidden_kinds.is_empty()
            || f.time != "all"
            || f.status.open
            || f.status.draft
            || f.status.closed
            || f.status.merged
            || (self.list.state.source == Provider::Linear
                && !self.list.state.hidden_linear_teams.is_empty())
            || (self.list.state.source == Provider::Jira
                && !self.list.state.hidden_jira_projects.is_empty())
    }
    pub(super) fn filters_changed(&mut self, refetch: bool, cx: &mut Context<Self>) {
        if !self.save.loaded {
            self.save.edited.filters = true;
        }
        self.save(cx);
        if let Some(key) = self.first_visible_key(cx) {
            self.select(key, cx);
        } else {
            self.deselect(cx);
        }
        if refetch {
            self.refresh(cx);
        }
        cx.notify();
    }
    /// Only a change to the single fetched author needs a new fetch.
    fn set_authors(&mut self, change: impl FnOnce(&mut Vec<String>), cx: &mut Context<Self>) {
        let before = self.list.state.filters.fetch_author().map(str::to_owned);
        change(&mut self.list.state.filters.authors);
        let refetch = before.as_deref() != self.list.state.filters.fetch_author();
        self.filters_changed(refetch, cx);
    }
    fn author_rows(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let source = self.list.state.source;
        let f = &self.list.state.filters;
        let viewer = self.viewer().to_owned();
        let mut rows = vec![
            caption("AUTHOR").into_any_element(),
            menu_row("inbox-author-any", "Anyone", f.authors.is_empty())
                .on_click(cx.listener(|this, _, _, cx| this.set_authors(Vec::clear, cx)))
                .into_any_element(),
            menu_row(
                "inbox-author-me",
                "Created by me",
                f.authors.iter().any(|a| a == model::ME),
            )
            .when(!viewer.is_empty(), |row| {
                row.child(avatar::image(source, &viewer, "", 14., window, cx))
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.set_authors(|authors| toggle(authors, model::ME.into()), cx)
            }))
            .into_any_element(),
        ];
        let mut people = self
            .list
            .authors
            .iter()
            .filter(|p| !p.login.eq_ignore_ascii_case(&viewer))
            .take(10)
            .cloned()
            .collect::<Vec<_>>();
        for login in &f.authors {
            if login != model::ME && !people.iter().any(|p| p.login.eq_ignore_ascii_case(login)) {
                people.push(model::Person {
                    login: login.clone(),
                    avatar_url: String::new(),
                });
            }
        }
        for (ix, person) in people.into_iter().enumerate() {
            let login = person.login.clone();
            rows.push(
                menu_row(
                    format!("inbox-author-{ix}"),
                    person.login.clone(),
                    f.authors.iter().any(|a| a.eq_ignore_ascii_case(&login)),
                )
                .child(avatar::image(
                    source,
                    &person.login,
                    &person.avatar_url,
                    14.,
                    window,
                    cx,
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let login = login.clone();
                    this.set_authors(
                        |authors| match authors.iter().position(|a| a.eq_ignore_ascii_case(&login))
                        {
                            Some(ix) => {
                                authors.remove(ix);
                            }
                            None => authors.push(login),
                        },
                        cx,
                    )
                }))
                .into_any_element(),
            );
        }
        rows
    }
    pub(super) fn filters_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let f = &self.list.state.filters;
        let tracker = self.list.state.source.is_tracker();
        let mut rows = vec![
            caption("FILTER INBOX").into_any_element(),
            menu_row(
                "inbox-assigned",
                if self.list.state.source.lists_todos() {
                    "Needs my attention"
                } else {
                    "Assigned to me"
                },
                f.assigned_to_me,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.list.state.filters.assigned_to_me = !this.list.state.filters.assigned_to_me;
                this.filters_changed(true, cx);
            }))
            .into_any_element(),
        ];
        if self.list.state.source.has_authors() {
            rows.extend(self.author_rows(window, cx));
        }
        rows.push(caption("UPDATED").into_any_element());
        for (time, label) in [
            ("all", "Any time"),
            ("today", "Today"),
            ("7d", "Last 7 days"),
            ("30d", "Last 30 days"),
        ] {
            rows.push(
                menu_row(format!("inbox-time-{time}"), label, f.time == time)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.list.state.filters.time = time.into();
                        this.filters_changed(false, cx);
                    }))
                    .into_any_element(),
            );
        }
        rows.push(caption("STATUS").into_any_element());
        for status in ["Open", "Draft", "Closed", "Merged"]
            .into_iter()
            .filter(|s| !tracker || matches!(*s, "Open" | "Closed"))
        {
            let checked = match status {
                "Open" => f.status.open,
                "Draft" => f.status.draft,
                "Closed" => f.status.closed,
                _ => f.status.merged,
            };
            rows.push(
                menu_row(format!("inbox-status-{status}"), status, checked)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let s = &mut this.list.state.filters.status;
                        match status {
                            "Open" => s.open = !s.open,
                            "Draft" => s.draft = !s.draft,
                            "Closed" => s.closed = !s.closed,
                            _ => s.merged = !s.merged,
                        }
                        this.filters_changed(true, cx);
                    }))
                    .into_any_element(),
            );
        }
        if !tracker {
            rows.push(caption("TYPE").into_any_element());
            for (kind, label) in [
                ("issue", SharedString::from("Issues")),
                (
                    "pr",
                    sentence_plural(self.list.state.source.change_request()),
                ),
            ] {
                rows.push(
                    menu_row(
                        format!("inbox-kind-{kind}"),
                        label,
                        !f.hidden_kinds.iter().any(|k| k == kind),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        toggle(&mut this.list.state.filters.hidden_kinds, kind.into());
                        this.filters_changed(false, cx);
                    }))
                    .into_any_element(),
                );
            }
            rows.push(caption("PROJECTS").into_any_element());
            for (ix, project) in self.projects.iter().enumerate() {
                let key = project.to_string_lossy().into_owned();
                rows.push(
                    menu_row(
                        format!("inbox-project-filter-{ix}"),
                        self.project_label(&key, cx),
                        !f.hidden_projects.contains(&key),
                    )
                    .child(self.project_mark(&key, 12., cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        toggle(&mut this.list.state.filters.hidden_projects, key.clone());
                        this.filters_changed(true, cx);
                    }))
                    .into_any_element(),
                );
            }
        }
        let provider_options = if self.list.state.source == Provider::Linear {
            &self.list.snapshot.linear_teams
        } else {
            &self.list.snapshot.jira_projects
        };
        if tracker && !provider_options.is_empty() {
            rows.push(
                caption(if self.list.state.source == Provider::Linear {
                    "TEAMS"
                } else {
                    "PROJECTS"
                })
                .into_any_element(),
            );
            for (ix, option) in provider_options.iter().enumerate() {
                let id = option.id.clone();
                let hidden = if self.list.state.source == Provider::Linear {
                    &self.list.state.hidden_linear_teams
                } else {
                    &self.list.state.hidden_jira_projects
                };
                rows.push(
                    menu_row(
                        format!("inbox-tracker-filter-{ix}"),
                        option.name.clone(),
                        !hidden.contains(&id),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.list.state.source == Provider::Linear {
                            toggle(&mut this.list.state.hidden_linear_teams, id.clone());
                        } else {
                            toggle(&mut this.list.state.hidden_jira_projects, id.clone());
                        }
                        this.filters_changed(true, cx);
                    }))
                    .into_any_element(),
                );
            }
        }
        if self.list.state.source == Provider::Linear {
            let mut projects = std::collections::BTreeMap::new();
            for item in self
                .list
                .snapshot
                .items
                .iter()
                .filter(|i| i.provider == Provider::Linear)
            {
                projects
                    .entry(if item.project_id.is_empty() {
                        "~none".into()
                    } else {
                        item.project_id.clone()
                    })
                    .or_insert_with(|| {
                        if item.project_name.is_empty() {
                            "No project".into()
                        } else {
                            item.project_name.clone()
                        }
                    });
            }
            rows.push(caption("LINEAR PROJECTS").into_any_element());
            for (ix, (id, name)) in projects.into_iter().enumerate() {
                rows.push(
                    menu_row(
                        format!("inbox-linear-project-{ix}"),
                        name,
                        !f.hidden_linear_projects.contains(&id),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        toggle(
                            &mut this.list.state.filters.hidden_linear_projects,
                            id.clone(),
                        );
                        this.filters_changed(false, cx);
                    }))
                    .into_any_element(),
                );
            }
        }
        rows.push(
            action("inbox-clear-filters", "Clear filters")
                .w_full()
                .justify_start()
                .mt(px(8.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.list.state.filters = model::Filters::default();
                    this.list.state.hidden_linear_teams.clear();
                    this.list.state.hidden_jira_projects.clear();
                    this.filters_changed(true, cx);
                }))
                .into_any_element(),
        );
        popover(
            "inbox-filter-menu",
            Anchor::Slot(self.list.filter_anchor.clone()),
        )
        .align(Align::End)
        .width(252.)
        .max_height(620.)
        .padding(4.)
        .on_dismiss(move |_, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.list.filters_open = false;
                cx.notify();
            });
        })
        .child(
            div()
                .id("inbox-filter-scroll")
                .overflow_y_scroll()
                .children(rows),
        )
        .into_any_element()
    }
}
