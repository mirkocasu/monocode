//! Inbox: the original provider rail and work-item detail surface, backed by
//! the native adapters and the desktop app's existing credential files.
mod avatar;
mod diff;
mod document;
mod ui;
pub(crate) use avatar::image as avatar_image;
pub(crate) use ui::provider_icon;

use crate::inbox_service::InboxService;
use crate::ui::{AnchorSlot, Feedback};
use crate::{
    diff_view::{DiffEvent, DiffView},
    input::{self, Input},
    runtime::{Database, locked},
    schedule::{self, Next, Rule, Visibility},
    theme::*,
};
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, ListAlignment,
    ListState, Pixels, Subscription, Window, px,
};
use monocode_core::{
    inbox::{
        self as model, Checks, Credentials, Details, Item, Provider, Service, Snapshot, Thread,
        ViewState,
    },
    session_groups::WorkItem,
};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    path::PathBuf,
    time::{Duration, Instant},
};

/// How long a change to the view state waits, so a run of them is one write.
const SAVE_DELAY: Duration = Duration::from_millis(400);

/// Rows fetched this recently are as good as new ones when the Inbox is
/// opened.
const OPEN_FRESH: Duration = Duration::from_secs(20);

fn open_refresh_due(loading: bool, answered: bool, since_refresh: Duration) -> bool {
    !loading && (!answered || since_refresh >= OPEN_FRESH)
}

/// What a poll of the Inbox fetches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PollDue {
    /// The list of items.
    list: bool,
    /// The open item's details.
    detail: bool,
}

/// None while the app is hidden, which polls only for the event automations
/// that need the Inbox's items.
fn poll_due(
    visibility: Visibility,
    background: bool,
    active: bool,
    since_refresh: Duration,
) -> Option<PollDue> {
    if !visibility.is_visible() && !background {
        return None;
    }
    Some(PollDue {
        list: since_refresh >= Duration::from_secs(if active { 120 } else { 300 }),
        detail: active && visibility.is_visible(),
    })
}

/// Whether the Inbox has ever been fed by a provider, so it is worth polling
/// before anyone opens it.
pub(crate) fn used_before(store: &Database) -> bool {
    locked(store).is_ok_and(|db| ViewState::load(&db).seen.seeded)
}

pub(crate) enum Event {
    Close,
    OpenSession(i64),
    StartSession { item: Box<Item>, prompt: String },
    ItemsChanged(Vec<Item>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Summary,
    Code,
    Checks,
}

/// A conversation linked to a work item: all the Inbox keeps of the store's
/// sessions.
struct Linked {
    id: i64,
    title: String,
    work: WorkItem,
}

/// The documents of one thread, parsed away from the UI thread.
#[derive(Default)]
struct ParsedThread {
    body: Option<document::Parsed>,
    comments: HashMap<String, (u64, document::Parsed)>,
}

fn body_key(body: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

pub(crate) struct Inbox {
    store: Database,
    service: Service,
    connections: Entity<InboxService>,
    projects: Vec<PathBuf>,
    appearances:
        std::collections::HashMap<String, monocode_core::project_appearance::ProjectAppearance>,
    state: ViewState,
    snapshot: Snapshot,
    unread: usize,
    item_index: HashMap<String, usize>,
    linked: Vec<Linked>,
    sessions_error: Option<String>,
    focus: FocusHandle,
    search: Entity<Input>,
    comment: Entity<Input>,
    summary_scroll: ListState,
    summary_width: std::rc::Rc<std::cell::Cell<Pixels>>,
    activity: Vec<ui::Activity>,
    activity_revision: u64,
    summary_rows: std::cell::RefCell<ui::SummaryRows>,
    selected: Option<String>,
    /// The address whose copy button shows its tick.
    copied_link: Feedback<String>,
    details: Option<Details>,
    thread: Option<Thread>,
    document: Option<Entity<document::InboxDocument>>,
    documents: HashMap<String, (u64, Entity<document::InboxDocument>)>,
    /// Set once the Code tab has loaded: whether the provider cut the patch.
    diff_truncated: Option<bool>,
    diff_view: Entity<DiffView>,
    checks: Option<Checks>,
    tab: Tab,
    loading: bool,
    detail_loading: bool,
    /// Event automations need the Inbox's items even while the app is hidden.
    background: bool,
    /// What the last detail load showed changed, or failed.
    detail_stale: bool,
    extra_loading: bool,
    posting: bool,
    acting: bool,
    error: Option<String>,
    detail_error: Option<String>,
    extra_error: Option<String>,
    post_error: Option<String>,
    thread_error: Option<String>,
    expanded_comments: std::collections::HashSet<String>,
    merge_action: String,
    reply: Option<(String, String)>,
    detail_generation: u64,
    extra_request: u64,
    filters_open: bool,
    connections_open: bool,
    filter_anchor: AnchorSlot,
    connection_anchor: AnchorSlot,
    connect_provider: Option<Provider>,
    connect_url: Entity<Input>,
    connect_email: Entity<Input>,
    connect_token: Entity<Input>,
    connecting: bool,
    connect_error: Option<String>,
    start_project: PathBuf,
    project_picker: bool,
    project_anchor: AnchorSlot,
    action_menu: bool,
    action_anchor: AnchorSlot,
    pr_action_anchors: [AnchorSlot; 4],
    action_error: Option<String>,
    action_notice: Option<String>,
    confirm_action: Option<String>,
    resize_start: Option<(f32, f32)>,
    active: bool,
    refresh_queued: bool,
    notifications: model::NotificationTracker,
    last_refresh: Instant,
    /// Whether a view-state change still needs to be written.
    save_dirty: bool,
    /// The write of the view state that is waiting out its delay.
    save_timer: Option<gpui::Task<()>>,
    /// Signals when the active background write has finished.
    save_in_flight: Option<async_channel::Receiver<()>>,
    _subscriptions: Vec<Subscription>,
}

/// The list after a refresh: the last rows of every provider that failed to
/// answer stay, so a temporary outage never empties it.
fn merge(previous: &Snapshot, mut fresh: Snapshot) -> Snapshot {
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
    if kept {
        fresh
            .items
            .sort_by_cached_key(|item| std::cmp::Reverse(item.updated_ms()));
    }
    fresh
}

/// Another connected provider to show when the current one is gone for good.
/// One that merely failed to answer stays.
fn fallback_source(snapshot: &Snapshot, source: Provider) -> Option<Provider> {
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

impl EventEmitter<Event> for Inbox {}
impl Focusable for Inbox {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Inbox {
    fn copy_link(&mut self, url: String, cx: &mut Context<Self>) {
        if url.is_empty() {
            return;
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
        self.copied_link.flash(
            url,
            Duration::from_secs(2),
            |this| &mut this.copied_link,
            cx,
        );
    }
    pub(crate) fn new(
        store: Database,
        connections: Entity<InboxService>,
        projects: Vec<PathBuf>,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(store, connections, projects, cwd, true, window, cx)
    }

    fn new_inner(
        store: Database,
        connections: Entity<InboxService>,
        mut projects: Vec<PathBuf>,
        cwd: PathBuf,
        poll: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if !projects.contains(&cwd) {
            projects.push(cwd.clone());
        }
        let (mut state, data_dir) = locked(&store)
            .map(|db| {
                (
                    ViewState::load(&db),
                    db.data_dir()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| cwd.clone()),
                )
            })
            .unwrap_or_else(|_| (ViewState::default(), cwd.clone()));
        state.scope_to(&projects, &cwd);
        let search = cx.new(|cx| Input::field("Filter inbox", "Filter inbox", content(0.4), cx));
        let comment = cx.new(|cx| {
            Input::textarea(cx)
                .label("Comment")
                .placeholder(if cfg!(target_os = "macos") {
                    "Leave a comment (⌘↩)"
                } else {
                    "Leave a comment (Ctrl+Enter)"
                })
                .rows(40., 144.)
        });
        let connect_url = cx.new(|cx| Input::field("Instance URL", "https://", content(0.4), cx));
        let connect_email = cx.new(|cx| Input::field("Email", "you@example.com", content(0.4), cx));
        let connect_token =
            cx.new(|cx| Input::field("API token", "Personal access token", content(0.4), cx));
        let diff_view = cx.new(DiffView::new);
        let subscriptions = vec![
            // Wait for any active background write, then flush dirty state so
            // quitting never drops read marks or reorders writes.
            cx.on_app_quit(|this, cx| {
                this.save_timer.take();
                let in_flight = this.save_in_flight.take();
                let pending = this.save_dirty.then(|| {
                    this.save_dirty = false;
                    (this.state.clone(), this.store.clone())
                });
                let bg = cx.background_executor().clone();
                async move {
                    if let Some(in_flight) = in_flight {
                        let _ = in_flight.recv().await;
                    }
                    if let Some((state, store)) = pending {
                        bg.spawn(async move {
                            let _ = locked(&store).and_then(|db| state.save(&db));
                        })
                        .await;
                    }
                }
            }),
            cx.subscribe(&search, |_, _, _: &input::Changed, cx| cx.notify()),
            cx.subscribe(&comment, |this, _, _: &input::Changed, cx| {
                let count = this.summary_scroll.item_count();
                this.summary_scroll
                    .remeasure_items(count.saturating_sub(1)..count);
                cx.notify();
            }),
            cx.subscribe(&comment, |this, _, _: &input::Submitted, cx| {
                this.post_comment(cx)
            }),
            cx.subscribe_in(
                &diff_view,
                window,
                |this, _, event: &DiffEvent, window, cx| {
                    if let DiffEvent::Comment(text) = event {
                        this.comment
                            .update(cx, |input, cx| input.set_text(text.clone(), cx));
                        this.tab = Tab::Summary;
                        this.summary_scroll.scroll_to_end();
                        window.focus(&this.comment.focus_handle(cx), cx);
                        cx.notify();
                    }
                },
            ),
        ];
        if poll {
            cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |this, cx| this.refresh_on_open(cx));
            })
            .detach();
            schedule::every(
                cx,
                Duration::from_secs(30),
                Rule::Always,
                |this: &mut Self, tick, cx| {
                    let Some(due) = poll_due(
                        tick.visibility,
                        this.background,
                        this.active,
                        this.last_refresh.elapsed(),
                    ) else {
                        return Next::Idle;
                    };
                    if due.list {
                        this.refresh(cx);
                    }
                    if due.detail
                        && this.selected.is_some()
                        && !this.detail_loading
                        && !this.posting
                        && !this.acting
                    {
                        this.load_detail(false, cx);
                        if this.tab == Tab::Checks && !this.extra_loading {
                            this.refresh_checks(cx);
                        }
                    }
                    Next::Every
                },
            );
        }
        Self {
            service: Service {
                data_dir,
                cwd: cwd.clone(),
            },
            connections,
            store,
            projects,
            appearances: Default::default(),
            state,
            snapshot: Snapshot::default(),
            unread: 0,
            item_index: HashMap::new(),
            linked: vec![],
            sessions_error: None,
            focus: cx.focus_handle(),
            search,
            comment,
            summary_scroll: ListState::new(0, ListAlignment::Top, px(200.)),
            summary_width: Default::default(),
            activity: vec![],
            activity_revision: 0,
            summary_rows: Default::default(),
            selected: None,
            copied_link: Feedback::single(),
            details: None,
            thread: None,
            document: None,
            documents: HashMap::new(),
            diff_truncated: None,
            diff_view,
            checks: None,
            tab: Tab::Summary,
            loading: false,
            detail_loading: false,
            background: false,
            detail_stale: true,
            extra_loading: false,
            posting: false,
            acting: false,
            error: None,
            detail_error: None,
            extra_error: None,
            post_error: None,
            thread_error: None,
            expanded_comments: Default::default(),
            merge_action: "merge".into(),
            reply: None,
            detail_generation: 0,
            extra_request: 0,
            filters_open: false,
            connections_open: false,
            filter_anchor: AnchorSlot::default(),
            connection_anchor: AnchorSlot::default(),
            connect_provider: None,
            connect_url,
            connect_email,
            connect_token,
            connecting: false,
            connect_error: None,
            start_project: cwd,
            project_picker: false,
            project_anchor: AnchorSlot::default(),
            action_menu: false,
            action_anchor: AnchorSlot::default(),
            pr_action_anchors: std::array::from_fn(|_| AnchorSlot::default()),
            action_error: None,
            action_notice: None,
            confirm_action: None,
            resize_start: None,
            active: false,
            refresh_queued: false,
            notifications: model::NotificationTracker::default(),
            last_refresh: Instant::now(),
            save_dirty: false,
            save_timer: None,
            save_in_flight: None,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn set_context(
        &mut self,
        mut projects: Vec<PathBuf>,
        cwd: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if !projects.contains(&cwd) {
            projects.push(cwd.clone());
        }
        if self.projects != projects || self.service.cwd != cwd {
            let switched = self.service.cwd != cwd;
            if switched {
                self.state.scope_to(&projects, &cwd);
                self.save(cx);
            }
            self.projects = projects;
            self.service.cwd = cwd.clone();
            self.start_project = cwd;
            if switched {
                let visible = self.visible_items(cx);
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|key| !visible.iter().any(|item| &item.key() == key))
                {
                    self.deselect(cx);
                    if self.active
                        && let Some(item) = visible.first()
                    {
                        self.select(item.key(), cx);
                    }
                }
            }
            self.refresh(cx);
        }
    }

    pub(crate) fn set_appearances(
        &mut self,
        appearances: std::collections::HashMap<
            String,
            monocode_core::project_appearance::ProjectAppearance,
        >,
        cx: &mut Context<Self>,
    ) {
        if self.appearances != appearances {
            self.appearances = appearances;
            cx.notify();
        }
    }

    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            if let Some(item) = self.item() {
                self.mark_seen(&item, cx);
            } else if let Some(item) = self.visible_items(cx).first() {
                self.select(item.key(), cx);
            }
        }
        cx.notify();
    }

    /// Whether the app polls the Inbox while hidden.
    pub(crate) fn set_background(&mut self, background: bool) {
        self.background = background;
    }

    pub(crate) fn unread_count(&self) -> usize {
        self.unread
    }

    fn recount_unread(&mut self) {
        self.unread = self.state.seen.unread_count(&self.snapshot.items);
    }

    fn mark_seen(&mut self, item: &Item, cx: &mut Context<Self>) {
        self.state.seen.mark(item);
        self.recount_unread();
        self.save(cx);
    }

    /// Opening the Inbox wants fresh rows, but a fetch already under way
    /// (just started by a new context, or by the poll), or one that answered a
    /// moment ago, is as good.
    pub(crate) fn refresh_on_open(&mut self, cx: &mut Context<Self>) {
        let answered = self.snapshot.errors.is_empty() && !self.snapshot.connections.is_empty();
        if open_refresh_due(self.loading, answered, self.last_refresh.elapsed()) {
            self.refresh(cx);
        }
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            self.refresh_queued = true;
            return;
        }
        self.loading = true;
        self.last_refresh = Instant::now();
        let service = self.service.clone();
        let state = self.state.clone();
        let projects = self.projects.clone();
        let scope = self.fetch_scope();
        let store = self.store.clone();
        let task = cx.background_executor().spawn(async move {
            let snapshot = service.list(&projects, &state);
            let linked = locked(&store).and_then(|db| db.sessions()).map(|sessions| {
                sessions
                    .into_iter()
                    .filter_map(|session| {
                        Some(Linked {
                            id: session.id,
                            title: session.title,
                            work: session.work_item?,
                        })
                    })
                    .collect::<Vec<_>>()
            });
            (snapshot, linked)
        });
        cx.spawn(async move |this, cx| {
            let (snapshot, linked) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                if scope != this.fetch_scope() {
                    this.refresh_queued = false;
                    this.refresh(cx);
                    return;
                }
                let snapshot = merge(&this.snapshot, snapshot);
                let appeared = this.notifications.observe(&snapshot, scope);
                this.state.seen.seed(&snapshot.items);
                this.set_snapshot(snapshot);
                this.connections
                    .update(cx, |connections, cx| connections.record(&this.snapshot, cx));
                // After a GitHub outage the list repeats its last items.
                if !this.snapshot.errors.contains_key(&Provider::GitHub) {
                    crate::transcript::WorkItems::refresh_from_inbox(&this.snapshot.items, cx);
                }
                match linked {
                    Ok(linked) => {
                        this.linked = linked;
                        this.sessions_error = None;
                    }
                    Err(error) => {
                        this.sessions_error =
                            Some(format!("Related threads could not be read: {error}"));
                    }
                }
                if this.active
                    && let Some(item) = this.item()
                {
                    this.state.seen.mark(&item);
                }
                this.state
                    .seen
                    .prune(&this.snapshot, monocode_core::time::now_ms() as i64);
                this.recount_unread();
                if let Some(source) = fallback_source(&this.snapshot, this.state.source) {
                    this.state.source = source;
                }
                this.save(cx);
                cx.emit(Event::ItemsChanged(appeared));
                if this.selected.is_some()
                    && this
                        .item()
                        .is_none_or(|item| item.provider != this.state.source)
                {
                    this.deselect(cx);
                }
                if this.active
                    && this.selected.is_none()
                    && let Some(item) = this.visible_items(cx).first()
                {
                    this.select(item.key(), cx);
                }
                if std::mem::take(&mut this.refresh_queued) {
                    this.refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn set_snapshot(&mut self, snapshot: Snapshot) {
        self.item_index = snapshot
            .items
            .iter()
            .enumerate()
            .map(|(ix, item)| (item.key(), ix))
            .collect();
        self.snapshot = snapshot;
        self.recount_unread();
    }

    /// Rows are assigned to the active checkout, so a fetch made for another
    /// one is stale even when the project list is the same.
    fn fetch_scope(&self) -> String {
        format!(
            "{}:{}",
            self.state.fetch_scope(&self.projects),
            monocode_core::files::path_key(&self.service.cwd.to_string_lossy())
        )
    }
    /// Writes the view state a moment later, off the UI thread: it changes on
    /// every selection, and a write waits for the store, which workers share.
    fn save(&mut self, cx: &mut Context<Self>) {
        self.save_dirty = true;
        if self.save_timer.is_some() || self.save_in_flight.is_some() {
            return;
        }
        self.save_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.save_timer = None;
                if this.save_dirty && this.save_in_flight.is_none() {
                    this.flush_save(cx);
                }
            });
        }));
    }

    fn flush_save(&mut self, cx: &mut Context<Self>) {
        self.save_dirty = false;
        let state = self.state.clone();
        let store = self.store.clone();
        let (tx, rx) = async_channel::bounded(1);
        let (done_tx, done_rx) = async_channel::bounded(1);
        self.save_in_flight = Some(done_rx);
        cx.background_executor()
            .spawn(async move {
                let result = locked(&store).and_then(|db| state.save(&db));
                let _ = tx.send(result).await;
                drop(done_tx);
            })
            .detach();
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.save_in_flight = None;
                if let Err(error) = result {
                    this.error = Some(error);
                    cx.notify();
                }
                if this.save_dirty {
                    this.save(cx);
                }
            });
        })
        .detach();
    }
    fn visible_items(&self, cx: &App) -> Vec<Item> {
        self.visible_indices(cx)
            .into_iter()
            .map(|ix| self.snapshot.items[ix].clone())
            .collect()
    }
    /// Positions in `snapshot.items` of the items the filters and search let through.
    fn visible_indices(&self, cx: &App) -> Vec<usize> {
        let matcher = self.state.matcher(self.search.read(cx).text().as_ref());
        self.snapshot
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| matcher.matches(item))
            .map(|(ix, _)| ix)
            .collect()
    }
    fn item(&self) -> Option<Item> {
        let key = self.selected.as_ref()?;
        let items = &self.snapshot.items;
        self.item_index
            .get(key)
            .and_then(|&ix| items.get(ix))
            .filter(|item| &item.key() == key)
            .or_else(|| items.iter().find(|item| &item.key() == key))
            .cloned()
    }
    fn select(&mut self, key: String, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&key) {
            return;
        }
        self.selected = Some(key);
        self.reset_detail(cx);
        if let Some(item) = self.item() {
            if self.active {
                self.mark_seen(&item, cx);
            }
            if !item.project_path.is_empty() {
                self.start_project = PathBuf::from(&item.project_path);
            }
        }
        self.load_detail(true, cx);
        cx.notify();
    }
    fn deselect(&mut self, cx: &mut Context<Self>) {
        self.selected = None;
        self.reset_detail(cx);
        cx.notify();
    }
    /// Drops the detail pane's state and invalidates its in-flight requests.
    fn reset_detail(&mut self, cx: &mut Context<Self>) {
        self.detail_generation += 1;
        self.detail_loading = false;
        self.detail_error = None;
        self.summary_scroll = ListState::new(0, ListAlignment::Top, px(200.));
        self.activity.clear();
        self.activity_revision += 1;
        self.summary_rows = Default::default();
        self.tab = Tab::Summary;
        self.diff_truncated = None;
        self.extra_request += 1;
        self.diff_view
            .update(cx, |view, cx| view.set_files(vec![], cx));
        self.checks = None;
        self.extra_loading = false;
        self.extra_error = None;
        self.details = None;
        self.thread = None;
        self.document = None;
        self.documents.clear();
        self.reply = None;
        self.post_error = None;
        self.thread_error = None;
        self.expanded_comments.clear();
        self.merge_action = "merge".into();
        self.confirm_action = None;
        self.action_error = None;
        self.action_notice = None;
        self.action_menu = false;
        self.comment
            .update(cx, |input, cx| input.set_text(String::new(), cx));
    }
    fn change_source(&mut self, source: Provider, cx: &mut Context<Self>) {
        self.state.source = source;
        self.selected = None;
        self.reset_detail(cx);
        self.search
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if let Some(item) = self.visible_items(cx).first() {
            self.select(item.key(), cx);
        }
        self.save(cx);
        cx.notify();
    }
    fn load_detail(&mut self, clear: bool, cx: &mut Context<Self>) {
        let Some(item) = self.item() else {
            return;
        };
        self.detail_generation += 1;
        let generation = self.detail_generation;
        self.detail_loading = true;
        self.detail_stale |= clear || self.detail_error.is_some() || self.thread_error.is_some();
        self.detail_error = None;
        self.thread_error = None;
        if clear {
            self.document = None;
            self.documents.clear();
        }
        let service = self.service.clone();
        let cwd = self.document_cwd();
        let known_body = self
            .details
            .as_ref()
            .filter(|_| self.document.is_some())
            .map(|old| body_key(&old.body));
        let known_comments: HashMap<String, u64> = self
            .documents
            .iter()
            .map(|(id, (key, _))| (id.clone(), *key))
            .collect();
        let task = cx.background_executor().spawn(async move {
            let details = service.details(&item);
            let thread = service.thread(&item);
            let mut parsed = ParsedThread::default();
            if let Ok(details) = &details
                && known_body != Some(body_key(&details.body))
            {
                parsed.body = Some(document::Parsed::new(&details.body, &cwd));
            }
            if let Ok(thread) = &thread {
                for comment in thread
                    .comments
                    .iter()
                    .flat_map(|comment| std::iter::once(comment).chain(&comment.replies))
                {
                    let key = body_key(&comment.body);
                    if known_comments.get(&comment.id) != Some(&key) {
                        parsed.comments.insert(
                            comment.id.clone(),
                            (key, document::Parsed::new(&comment.body, &cwd)),
                        );
                    }
                }
            }
            (details, thread, parsed)
        });
        cx.spawn(async move |this, cx| {
            let (details, thread, parsed) = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.detail_generation == generation {
                    this.detail_loaded(details, thread, parsed, cx);
                }
            });
        })
        .detach();
    }

    fn detail_loaded(
        &mut self,
        details: Result<Details, String>,
        thread: Result<Thread, String>,
        mut parsed: ParsedThread,
        cx: &mut Context<Self>,
    ) {
        self.detail_loading = false;
        if !std::mem::take(&mut self.detail_stale)
            && matches!((&details, &self.details), (Ok(new), Some(old)) if new == old)
            && matches!((&thread, &self.thread), (Ok(new), Some(old)) if new == old)
        {
            return;
        }
        let data_dir = self.service.data_dir.clone();
        match details {
            Ok(details) => {
                if let Some(rows) = parsed.body.take() {
                    self.document = Some(cx.new(|cx| {
                        document::InboxDocument::from_parsed(rows, data_dir.clone(), cx)
                    }));
                }
                self.details = Some(details);
            }
            Err(error) => self.detail_error = Some(error),
        }
        match thread {
            Ok(thread) => {
                let mut documents = HashMap::new();
                for comment in thread
                    .comments
                    .iter()
                    .flat_map(|comment| std::iter::once(comment).chain(&comment.replies))
                {
                    let entry = match parsed.comments.remove(&comment.id) {
                        Some((key, rows)) => (
                            key,
                            cx.new(|cx| {
                                document::InboxDocument::from_parsed(rows, data_dir.clone(), cx)
                            }),
                        ),
                        None => match self.documents.remove(&comment.id) {
                            Some(kept) => kept,
                            None => continue,
                        },
                    };
                    documents.insert(comment.id.clone(), entry);
                }
                self.documents = documents;
                self.thread = Some(thread);
                self.rebuild_activity();
            }
            Err(error) => self.thread_error = Some(error),
        }
        self.summary_scroll.remeasure();
        cx.notify();
    }
    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.extra_error = None;
        let Some(item) = self.item() else {
            return;
        };
        if tab == Tab::Summary
            || (tab == Tab::Code && self.diff_truncated.is_some())
            || (tab == Tab::Checks && self.checks.is_some())
        {
            self.extra_loading = false;
            cx.notify();
            return;
        }
        self.extra_loading = true;
        self.extra_request += 1;
        let request = self.extra_request;
        let key = item.key();
        let service = self.service.clone();
        let task = cx.background_executor().spawn(async move {
            if tab == Tab::Code {
                service.diff(&item).map(|diff| {
                    let files = diff::models(&diff);
                    (Some((diff, files)), None)
                })
            } else {
                service.checks(&item).map(|checks| (None, Some(checks)))
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.selected.as_ref() != Some(&key)
                    || this.tab != tab
                    || request != this.extra_request
                {
                    return;
                }
                this.extra_loading = false;
                match result {
                    Ok((diff, checks)) => {
                        if let Some((diff, files)) = diff {
                            this.diff_view.update(cx, |view, cx| {
                                view.file_count = Some(diff.files.len());
                                view.totals = Some((
                                    diff.additions.max(0).min(u32::MAX as i64) as u32,
                                    diff.deletions.max(0).min(u32::MAX as i64) as u32,
                                ));
                                view.set_files(files, cx);
                            });
                            this.diff_truncated = Some(diff.truncated);
                        }
                        if let Some(checks) = checks {
                            this.checks = Some(checks);
                        }
                    }
                    Err(error) => this.extra_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    /// Fetches the checks again behind the rows already shown, which stay
    /// (and keep their scroll position) until the new ones arrive.
    fn refresh_checks(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.item() else {
            return;
        };
        self.extra_request += 1;
        let request = self.extra_request;
        let key = item.key();
        let service = self.service.clone();
        let task = cx
            .background_executor()
            .spawn(async move { service.checks(&item) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.checks_refreshed(&key, request, result, cx)
            });
        })
        .detach();
    }
    fn checks_refreshed(
        &mut self,
        key: &str,
        request: u64,
        result: Result<Checks, String>,
        cx: &mut Context<Self>,
    ) {
        if self.selected.as_deref() == Some(key)
            && self.tab == Tab::Checks
            && request == self.extra_request
            && let Ok(checks) = result
        {
            self.checks = Some(checks);
            cx.notify();
        }
    }
    fn post_comment(&mut self, cx: &mut Context<Self>) {
        if self.posting {
            return;
        }
        let Some(item) = self.item() else {
            return;
        };
        let body = self.comment.read(cx).text().trim().to_string();
        if body.is_empty() {
            return;
        }
        self.posting = true;
        self.post_error = None;
        let key = item.key();
        let service = self.service.clone();
        let reply = self.reply.as_ref().map(|r| r.0.clone()).unwrap_or_default();
        let task = cx
            .background_executor()
            .spawn(async move { service.comment(&item, body, reply) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.posting = false;
                if this.selected.as_ref() != Some(&key) {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(_) => {
                        this.comment
                            .update(cx, |input, cx| input.set_text(String::new(), cx));
                        this.reply = None;
                        this.load_detail(false, cx);
                        this.refresh(cx);
                    }
                    Err(error) => this.post_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn document_cwd(&self) -> PathBuf {
        self.item()
            .filter(|item| !item.project_path.is_empty())
            .map(|item| PathBuf::from(item.project_path))
            .unwrap_or_else(|| self.start_project.clone())
    }
    fn start(&mut self, cx: &mut Context<Self>) {
        if let Some(mut item) = self.item() {
            if item.project_path.is_empty() {
                item.project_path = self.start_project.to_string_lossy().into_owned();
            }
            let body = self.details.as_ref().map(|d| d.body.as_str()).unwrap_or("");
            let discussion = self
                .thread
                .iter()
                .flat_map(|thread| &thread.comments)
                .flat_map(|comment| std::iter::once(comment).chain(&comment.replies))
                .map(|comment| format!("{}: {}", comment.author, comment.body))
                .collect::<Vec<_>>()
                .join("\n\n");
            let prompt = item.prompt(&format!("{body}\n\n{discussion}"), false);
            cx.emit(Event::StartSession {
                item: Box::new(item),
                prompt,
            });
        }
    }
    pub(crate) fn open_connection(&mut self, provider: Provider, cx: &mut Context<Self>) {
        self.connections_open = false;
        self.connect_error = None;
        let status = self
            .snapshot
            .connections
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        let url = if !status.site.is_empty() {
            status.site
        } else if !status.url.is_empty() {
            status.url
        } else if !status.organization.is_empty() {
            status.organization
        } else if provider == Provider::GitLab {
            "https://gitlab.com".into()
        } else {
            String::new()
        };
        self.connect_url
            .update(cx, |input, cx| input.set_text(url, cx));
        self.connect_email
            .update(cx, |input, cx| input.set_text(status.email, cx));
        self.connect_token
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.connect_provider = Some(provider);
        cx.notify();
    }
    fn connect(&mut self, disconnect: bool, cx: &mut Context<Self>) {
        if self.connecting {
            return;
        }
        let Some(provider) = self.connect_provider else {
            return;
        };
        let credentials = Credentials {
            url: self.connect_url.read(cx).text().to_string(),
            email: self.connect_email.read(cx).text().to_string(),
            token: self.connect_token.read(cx).text().to_string(),
        };
        if provider != Provider::GitHub && !disconnect && credentials.token.trim().is_empty() {
            self.connect_error = Some("Enter an API token".into());
            cx.notify();
            return;
        }
        self.connecting = true;
        self.connect_error = None;
        let service = self.service.clone();
        let task = cx.background_executor().spawn(async move {
            if disconnect {
                service.disconnect(provider, &credentials.url)
            } else {
                service.connect(provider, credentials)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.connecting = false;
                match result {
                    Ok(status) => {
                        let connected = status.connected;
                        this.connections
                            .update(cx, |connections, cx| connections.set(provider, &status, cx));
                        this.snapshot.connections.insert(provider, status);
                        this.connect_token.update(cx, |input, cx| input.set_text(String::new(), cx));
                        if connected || disconnect {
                            this.connect_provider = None;
                            if connected { this.change_source(provider, cx); }
                            this.refresh(cx);
                        } else { this.connect_error = Some("GitHub is not connected. Run gh auth login in a terminal, then check again.".into()); }
                    }
                    Err(error) => this.connect_error = Some(error),
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }
    fn run_action(&mut self, cx: &mut Context<Self>) {
        if self.acting {
            return;
        }
        let (Some(item), Some(action)) = (self.item(), self.confirm_action.clone()) else {
            return;
        };
        self.acting = true;
        self.action_error = None;
        let service = self.service.clone();
        let key = item.key();
        let merging = matches!(action.as_str(), "merge" | "squash" | "rebase");
        let task = cx
            .background_executor()
            .spawn(async move { service.action(&item, &action) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.acting = false;
                match result {
                    Ok(item) => {
                        this.action_notice = (merging
                            && !item.state.eq_ignore_ascii_case("merged"))
                        .then(|| "Merge queued or auto-merge enabled.".into());
                        if let Some(old) = this.snapshot.items.iter_mut().find(|i| i.key() == key) {
                            *old = item;
                        }
                        this.recount_unread();
                        this.confirm_action = None;
                        this.load_detail(false, cx);
                        this.refresh(cx);
                    }
                    Err(error) => this.action_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_hidden_app_polls_the_inbox_only_for_event_automations() {
        let waited = Duration::from_secs(400);
        assert_eq!(poll_due(Visibility::Hidden, false, true, waited), None);
        assert_eq!(
            poll_due(Visibility::Hidden, true, true, waited),
            Some(PollDue {
                list: true,
                detail: false
            }),
            "the list for automations, never the open item's details"
        );
        assert_eq!(
            poll_due(Visibility::Inactive, false, true, Duration::from_secs(60)),
            Some(PollDue {
                list: false,
                detail: true
            })
        );
        let closed = poll_due(Visibility::Active, false, false, Duration::from_secs(200));
        assert_eq!(
            closed,
            Some(PollDue {
                list: false,
                detail: false
            }),
            "a closed Inbox refreshes every five minutes"
        );
    }

    #[test]
    fn an_inbox_nobody_fed_is_not_polled_before_it_is_opened() {
        let store = std::sync::Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        ));
        assert!(!used_before(&store));
        let mut state = ViewState::default();
        state
            .seen
            .seed(&[item("github", 1, "2026-01-01T00:00:00Z")]);
        state.save(&store.lock().unwrap()).unwrap();
        assert!(used_before(&store));
    }

    use super::*;
    use gpui::{TestAppContext, WindowHandle};
    use monocode_core::inbox::{Check, Status};
    use std::{
        path::Path,
        sync::{Arc, Mutex},
    };

    fn item(provider: &str, number: i64, updated: &str) -> Item {
        Item {
            provider: Provider::parse(provider).unwrap(),
            kind: "pr".into(),
            number,
            repo: "acme/app".into(),
            updated_at: updated.into(),
            ..Default::default()
        }
    }
    fn connected(providers: &[&str]) -> Snapshot {
        Snapshot {
            connections: providers
                .iter()
                .map(|p| {
                    (
                        Provider::parse(p).unwrap(),
                        Status {
                            connected: true,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn an_offline_github_keeps_its_rows_and_the_source() {
        let offline = || {
            let mut fresh = connected(&["linear"]);
            fresh.connections.insert(
                Provider::GitHub,
                Status {
                    installed: true,
                    ..Default::default()
                },
            );
            fresh.items = vec![item("linear", 2, "2026-01-03T00:00:00Z")];
            fresh
        };
        let mut merged = connected(&["github", "linear"]);
        merged.items = vec![item("github", 1, "2026-01-02T00:00:00Z")];
        // The outage outlasts several polls.
        for _ in 0..3 {
            merged = merge(&merged, offline());
            assert!(merged.errors.contains_key(&Provider::GitHub));
            assert!(
                merged.connections[&Provider::GitHub].connected,
                "it stays in the source bar"
            );
            assert_eq!(
                merged.items.iter().map(|i| i.number).collect::<Vec<_>>(),
                [2, 1],
                "the last GitHub rows stay, newest first"
            );
            assert_eq!(fallback_source(&merged, Provider::GitHub), None);
        }
    }

    #[test]
    fn a_github_that_was_never_connected_or_signed_out_is_dropped() {
        let mut fresh = connected(&["linear"]);
        fresh
            .connections
            .insert(Provider::GitHub, Status::default());
        let merged = merge(&connected(&["linear"]), fresh);
        assert!(merged.errors.is_empty());
        assert_eq!(
            fallback_source(&merged, Provider::GitHub),
            Some(Provider::Linear)
        );

        let mut fresh = connected(&["linear"]);
        fresh
            .connections
            .insert(Provider::GitHub, Status::default());
        let mut previous = connected(&["github", "linear"]);
        previous.items = vec![item("github", 1, "2026-01-02T00:00:00Z")];
        let merged = merge(&previous, fresh);
        assert!(
            merged.errors.is_empty() && merged.items.is_empty(),
            "without gh installed it is gone, not offline"
        );
    }

    #[test]
    fn a_refresh_keeps_the_order_core_gave_it_unless_old_rows_came_back() {
        let mut fresh = connected(&["github"]);
        fresh.items = vec![
            item("github", 1, "2026-01-01T00:00:00Z"),
            item("github", 2, "2026-03-01T00:00:00Z"),
        ];
        let merged = merge(&Snapshot::default(), fresh);
        assert_eq!(
            merged.items.iter().map(|i| i.number).collect::<Vec<_>>(),
            [1, 2]
        );
    }

    fn open(cx: &mut TestAppContext) -> WindowHandle<Inbox> {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store: crate::runtime::Database = Arc::new(Mutex::new(store));
        cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new_inner(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-p21"),
                        false,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        })
    }

    #[gpui::test]
    fn a_run_of_view_changes_is_written_once_after_the_delay(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store: crate::runtime::Database = Arc::new(Mutex::new(store));
        let shared = store.clone();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new_inner(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-p48"),
                        false,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        let saved = || {
            shared
                .lock()
                .unwrap()
                .setting("native-inbox-state")
                .unwrap()
        };
        window
            .update(cx, |inbox, _, cx| {
                for number in 1..=3 {
                    inbox.mark_seen(&item("github", number, "2026-01-01T00:00:00Z"), cx);
                }
            })
            .unwrap();
        cx.run_until_parked();
        assert!(saved().is_none(), "nothing is written while changes arrive");
        cx.executor().advance_clock(SAVE_DELAY);
        cx.run_until_parked();
        let state: ViewState =
            serde_json::from_str(&saved().expect("written after the delay")).unwrap();
        assert_eq!(state.seen.items.len(), 3, "the run went out in one write");
    }

    #[gpui::test]
    fn quitting_writes_the_view_state_that_was_waiting(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store: crate::runtime::Database = Arc::new(Mutex::new(store));
        let shared = store.clone();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new_inner(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-p48-quit"),
                        false,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        window
            .update(cx, |inbox, _, cx| {
                inbox.mark_seen(&item("github", 1, "2026-01-01T00:00:00Z"), cx);
            })
            .unwrap();
        cx.update(|cx| cx.shutdown());
        let saved = shared
            .lock()
            .unwrap()
            .setting("native-inbox-state")
            .unwrap()
            .expect("written on quit");
        let state: ViewState = serde_json::from_str(&saved).unwrap();
        assert_eq!(state.seen.items.len(), 1);
    }

    #[gpui::test]
    fn a_change_while_saving_flushes_in_order_on_quit(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store: crate::runtime::Database = Arc::new(Mutex::new(store));
        let shared = store.clone();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new_inner(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-p48-inflight"),
                        false,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        let (gate_tx, gate_rx) = async_channel::bounded::<()>(1);
        let (done_tx, done_rx) = async_channel::bounded::<()>(1);
        let stale_store = shared.clone();
        cx.background_executor
            .spawn(async move {
                let _ = gate_rx.recv().await;
                let mut stale = ViewState::default();
                stale.seen.mark(&item("github", 1, "2026-01-01T00:00:00Z"));
                let _ = locked(&stale_store).and_then(|db| stale.save(&db));
                drop(done_tx);
            })
            .detach();
        window
            .update(cx, |inbox, _, cx| {
                inbox.save_in_flight = Some(done_rx);
                inbox.mark_seen(&item("github", 1, "2026-01-01T00:00:00Z"), cx);
                inbox.mark_seen(&item("github", 2, "2026-01-01T00:00:00Z"), cx);
                assert!(inbox.save_timer.is_none(), "waits for the active write");
                assert!(inbox.save_dirty);
            })
            .unwrap();
        // Unblocks the in-flight write once shutdown polls background work.
        cx.background_executor
            .spawn(async move {
                let _ = gate_tx.send(()).await;
            })
            .detach();
        cx.update(|cx| cx.shutdown());
        let saved = shared
            .lock()
            .unwrap()
            .setting("native-inbox-state")
            .unwrap()
            .expect("latest state written after in-flight save");
        let state: ViewState = serde_json::from_str(&saved).unwrap();
        assert_eq!(state.seen.items.len(), 2);
    }

    #[gpui::test]
    fn the_unread_count_follows_the_snapshot_and_the_marks(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                let first = item("github", 1, "2026-01-02T00:00:00Z");
                let second = item("github", 2, "2026-01-02T00:00:00Z");
                inbox.state.seen.seeded = true;
                inbox.set_snapshot(Snapshot {
                    items: vec![first.clone(), second],
                    ..Default::default()
                });
                assert_eq!(inbox.unread_count(), 2);
                inbox.mark_seen(&first, cx);
                assert_eq!(inbox.unread_count(), 1);
                inbox.state.seen.items.clear();
                assert_eq!(
                    inbox.unread_count(),
                    1,
                    "the count is cached, so it moves only when the Inbox recounts"
                );
                inbox.recount_unread();
                assert_eq!(inbox.unread_count(), 2);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_diff_comment_moves_focus_to_the_composer_without_a_frame(cx: &mut TestAppContext) {
        cx.skip_drawing();
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                inbox
                    .diff_view
                    .update(cx, |_, cx| cx.emit(DiffEvent::Comment("Check this".into())));
            })
            .unwrap();
        window
            .update(cx, |inbox, window, cx| {
                assert_eq!(inbox.comment.read(cx).text(), "Check this");
                assert!(inbox.comment.focus_handle(cx).is_focused(window));
            })
            .unwrap();
    }

    #[gpui::test]
    fn checks_refresh_behind_the_rows_already_shown(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                let pr = item("github", 7, "");
                inbox.set_snapshot(Snapshot {
                    items: vec![pr.clone()],
                    ..Default::default()
                });
                inbox.selected = Some(pr.key());
                inbox.tab = Tab::Checks;
                let check = |name: &str| Check {
                    name: name.into(),
                    state: "failure".into(),
                    ..Default::default()
                };
                inbox.checks = Some(Checks {
                    checks: vec![check("build")],
                    ..Default::default()
                });
                let request = inbox.extra_request;

                inbox.checks_refreshed(&pr.key(), request, Err("offline".into()), cx);
                assert_eq!(inbox.checks.as_ref().unwrap().checks.len(), 1);
                inbox.checks_refreshed(&pr.key(), request + 1, Ok(Checks::default()), cx);
                assert_eq!(
                    inbox.checks.as_ref().unwrap().checks.len(),
                    1,
                    "an answer to an older request is dropped"
                );
                inbox.checks_refreshed(
                    &pr.key(),
                    request,
                    Ok(Checks {
                        checks: vec![check("build"), check("lint")],
                        ..Default::default()
                    }),
                    cx,
                );
                assert_eq!(inbox.checks.as_ref().unwrap().checks.len(), 2);
            })
            .unwrap();
    }

    #[gpui::test]
    fn clearing_the_selection_drops_the_detail_and_its_in_flight_request(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                let pr = item("github", 7, "");
                inbox.set_snapshot(Snapshot {
                    items: vec![pr.clone()],
                    ..Default::default()
                });
                inbox.state.source = Provider::Linear;
                inbox.selected = Some(pr.key());
                inbox.details = Some(Details::default());
                inbox.detail_loading = true;
                let request = inbox.detail_generation;

                inbox.filters_changed(false, cx);

                assert_eq!(inbox.selected, None);
                assert!(inbox.details.is_none() && !inbox.detail_loading);
                assert_ne!(inbox.detail_generation, request);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_background_refetch_does_not_block_opening_a_session(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, _| {
                assert!(!inbox.can_start());
                inbox.details = Some(Details::default());
                inbox.detail_loading = true;
                assert!(inbox.can_start());
            })
            .unwrap();
    }

    #[gpui::test]
    fn opening_while_a_fetch_runs_does_not_queue_another(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                inbox.loading = true;
                inbox.refresh_on_open(cx);
                assert!(!inbox.refresh_queued);
                inbox.refresh(cx);
                assert!(inbox.refresh_queued, "a refresh after a change still waits");
            })
            .unwrap();
    }

    #[gpui::test]
    fn opening_with_fresh_answered_rows_starts_no_fetch(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                inbox.snapshot = connected(&["github"]);
                inbox.last_refresh = Instant::now();
                inbox.refresh_on_open(cx);
                assert!(!inbox.loading, "fresh answered rows need no refetch");
            })
            .unwrap();
    }

    #[test]
    fn opening_fetches_only_when_the_rows_are_old_or_never_came() {
        let moment = Duration::from_secs(3);
        let old = Duration::from_secs(60);
        assert!(!open_refresh_due(true, true, old), "one is under way");
        assert!(!open_refresh_due(false, true, moment), "it just answered");
        assert!(open_refresh_due(false, true, old));
        assert!(
            open_refresh_due(false, false, moment),
            "a fetch that failed is not a fresh answer"
        );
    }

    #[gpui::test]
    fn the_selected_item_comes_from_the_index(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, _| {
                let items = (0..500).map(|n| item("github", n, "")).collect::<Vec<_>>();
                let wanted = items[321].clone();
                inbox.set_snapshot(Snapshot {
                    items,
                    ..Default::default()
                });
                assert_eq!(inbox.item_index.len(), 500);
                inbox.selected = Some(wanted.key());
                assert_eq!(inbox.item().map(|i| i.number), Some(321));
                inbox.snapshot.items.rotate_left(10);
                assert_eq!(
                    inbox.item().map(|i| i.number),
                    Some(321),
                    "a stale index falls back to a scan"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn documents_arrive_parsed_and_the_ui_thread_only_wraps_them(cx: &mut TestAppContext) {
        let window = open(cx);
        let parsed = std::thread::spawn(|| {
            let mut parsed = ParsedThread {
                body: Some(document::Parsed::new("Body **text**", Path::new("/repo"))),
                ..Default::default()
            };
            parsed.comments.insert(
                "c1".into(),
                (
                    body_key("first"),
                    document::Parsed::new("first", Path::new("/repo")),
                ),
            );
            parsed
        })
        .join()
        .unwrap();
        let thread = Thread {
            comments: vec![model::Comment {
                id: "c1".into(),
                body: "first".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let before = document::PARSES.with(|parses| parses.get());
        window
            .update(cx, |inbox, _, cx| {
                inbox.detail_loaded(Ok(Details::default()), Ok(thread), parsed, cx);
                assert!(inbox.document.is_some());
                assert!(inbox.documents.contains_key("c1"));
            })
            .unwrap();
        assert_eq!(
            document::PARSES.with(|parses| parses.get()),
            before,
            "nothing was parsed on this thread"
        );
    }

    #[gpui::test]
    fn related_threads_come_from_the_linked_sessions_only(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, _| {
                let link = |id, number| Linked {
                    id,
                    title: format!("Session {id}"),
                    work: WorkItem {
                        kind: "pr".into(),
                        repo: "ACME/app".into(),
                        number,
                        url: String::new(),
                    },
                };
                inbox.linked = vec![link(1, 7), link(2, 8)];
                let related = inbox.related_sessions(&item("github", 7, ""));
                assert_eq!(related.iter().map(|l| l.id).collect::<Vec<_>>(), [1]);
            })
            .unwrap();
    }
}
