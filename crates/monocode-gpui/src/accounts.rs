//! Shared provider accounts, identities and per-account subscription snapshots.
mod masked;
pub(crate) mod resets;
mod signin;
pub(crate) mod ui;
use crate::{
    input::{self, Input},
    store::{Database, locked},
};
use gpui::{
    App, Context, Entity, EventEmitter, Focusable, Global, Subscription, Window, prelude::*,
};
use monocode_core::{
    accounts::{self, Account, Book, Profile},
    provider::Kind,
    usage::{self, FetchError, Snapshot},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const USAGE_CLOCK_INTERVAL: Duration = Duration::from_secs(30);
const UNWATCHED_TTL: Duration = Duration::from_secs(1800);
/// The first retry after a failed usage fetch; later ones double.
const FAILED_RETRY: Duration = Duration::from_secs(30);
const IDENTITY_RETRY_BACKOFF: Duration = Duration::from_secs(30);
const LOW_HEADROOM_PERCENT: f64 = 20.;

type UsageFetcher =
    Arc<dyn Fn(Kind, &Profile, Option<&str>) -> Result<Snapshot, FetchError> + Send + Sync>;
type IdentityFetcher = Arc<dyn Fn(&Profile, Kind) -> Option<accounts::Identity> + Send + Sync>;

pub(crate) struct Shared {
    pub data: Entity<AccountData>,
    pub ui: Entity<Accounts>,
}
impl Global for Shared {}

pub(crate) fn get(cx: &App) -> Option<Entity<AccountData>> {
    cx.try_global::<Shared>().map(|s| s.data.clone())
}

pub(crate) fn ui(cx: &App) -> Option<Entity<Accounts>> {
    cx.try_global::<Shared>().map(|s| s.ui.clone())
}

/// The accounts whose MCP servers `project` runs with.
pub(crate) fn mcp_accounts(cx: &App, project: &str) -> monocode_core::mcp::Accounts {
    let Some(data) = get(cx) else {
        return Default::default();
    };
    let data = data.read(cx);
    monocode_core::mcp::Accounts {
        claude: data.selected(Kind::Claude, project),
        codex: data.selected(Kind::Codex, project),
    }
}

fn load_from_store(
    store: &Database,
    book_version: Option<&AtomicU64>,
) -> (Option<PathBuf>, Book, Option<String>, u64) {
    match locked(store) {
        Ok(s) => {
            let dir = s.data_dir().map(Path::to_path_buf);
            match s.provider_accounts() {
                Ok(book) => {
                    let version = book_version.map_or(0, |v| v.fetch_add(1, Ordering::SeqCst) + 1);
                    (dir, book, None, version)
                }
                Err(err) => (dir, Book::default(), Some(err), 0),
            }
        }
        Err(err) => (None, Book::default(), Some(err), 0),
    }
}

pub(crate) fn install(store: Database, cx: &mut App) {
    if cx.try_global::<Shared>().is_some() {
        return;
    }
    let (root, book, load_error, _) = load_from_store(&store, None);
    let root = root.or_else(|| {
        load_error
            .is_none()
            .then(|| crate::services::data_dir(cx).join("accounts"))
    });
    let live = crate::outside::live(cx);
    let data = cx.new(|cx| {
        let mut entity = if live {
            AccountData::new(root, book, load_error, store, cx)
        } else {
            AccountData::new_with_fetchers(root, book, load_error, store, None, None, cx)
        };
        entity.error = entity.load_error.clone();
        entity
    });
    let ui = cx.new(|cx| Accounts::from_data(data.clone(), cx));
    cx.set_global(Shared { data, ui });
}

#[derive(Clone, Debug)]
pub(crate) struct Key {
    pub kind: Kind,
    pub profile: Profile,
    billing: Option<&'static str>,
}
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.profile.id == other.profile.id
            && self.billing == other.billing
    }
}
impl Eq for Key {}
impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.kind.hash(state);
        self.profile.id.hash(state);
        self.billing.hash(state);
    }
}
impl Key {
    pub(crate) fn new(kind: Kind, profile: Profile, model: Option<&str>) -> Self {
        Self {
            kind,
            profile,
            billing: usage::scope(kind, model),
        }
    }
    fn model(&self) -> Option<String> {
        self.billing.map(|b| format!("{b}/"))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Cached {
    pub snapshot: Option<Snapshot>,
    pub fetching: bool,
    pub error: Option<FetchError>,
    pub attempted: Option<Instant>,
    pub generation: u64,
    pub queued: bool,
    /// Failed fetches in a row, for the retry backoff.
    pub failures: u32,
}
impl Cached {
    pub(crate) fn complete(&mut self, result: Result<Snapshot, FetchError>) {
        self.fetching = false;
        match result {
            Ok(snapshot) => {
                self.snapshot = Some(snapshot);
                self.error = None;
                self.failures = 0;
            }
            Err(error) => {
                if error.unavailable {
                    self.snapshot = None;
                }
                self.error = Some(error);
                self.failures = self.failures.saturating_add(1);
            }
        }
    }
    /// A fetch that failed for a passing reason (a timeout, a busy CLI), with
    /// nothing earlier to show, is retried on a short backoff rather than
    /// after the full refresh interval: one bad start must not leave the
    /// footer saying "usage unavailable" for a quarter of an hour. Sign-in
    /// and no-subscription answers keep the normal interval.
    fn retry_after(&self) -> Option<Duration> {
        (self.snapshot.is_none() && self.error.as_ref().is_some_and(|e| !e.unavailable)).then(
            || {
                (FAILED_RETRY * 2u32.saturating_pow(self.failures.saturating_sub(1).min(5)))
                    .min(Snapshot::REFRESH_INTERVAL)
            },
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Tone {
    Ready,
    Low,
    Exhausted,
    Checking,
    Unknown,
}
pub(crate) struct Status {
    pub tone: Tone,
    pub label: String,
    pub detail: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct WindowPresentation {
    pub used: f64,
    pub remaining: f64,
    pub shown: f64,
    pub full: bool,
    pub show_remaining: bool,
}

impl WindowPresentation {
    pub(crate) fn new(window: &usage::Window, now: i64, show_remaining: bool) -> Self {
        Self::from_used(window.effective_used_percent(now), show_remaining)
    }

    pub(crate) fn from_used(used: f64, show_remaining: bool) -> Self {
        let used = used.clamp(0., 100.);
        let remaining = 100. - used;
        let shown = if show_remaining { remaining } else { used };
        Self {
            used,
            remaining,
            shown,
            full: used >= 100.,
            show_remaining,
        }
    }

    pub(crate) fn fraction(self) -> f32 {
        (self.shown / 100.) as f32
    }

    pub(crate) fn short_label(self) -> String {
        format!(
            "{:.0}% {}",
            self.shown,
            if self.show_remaining { "left" } else { "used" }
        )
    }

    pub(crate) fn long_label(self) -> String {
        format!(
            "{:.0}% {}",
            self.shown,
            if self.show_remaining {
                "remaining"
            } else {
                "used"
            }
        )
    }
}

pub(crate) fn display_preferences(cx: &App) -> (bool, bool) {
    cx.try_global::<crate::settings::Preferences>()
        .map_or((true, false), |p| (p.mask_emails, p.show_remaining_usage))
}

#[derive(Clone)]
pub(crate) enum AccountEvent {
    Updated,
    Authenticated(Kind, String),
    Removing(Kind, String),
    Select {
        kind: Kind,
        id: String,
        project: String,
        session: Option<i64>,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum AccountUiEvent {
    AuthStarted,
    Manage,
}

/// Emitted on the shared limited-conversation clock only while at least one
/// conversation has an active usage limit.
#[derive(Clone, Copy)]
pub(crate) struct UsageTick;

#[derive(Clone, PartialEq, Eq)]
struct TimeStamp {
    updated_bucket: Option<i64>,
    windows: Vec<Option<(bool, String)>>,
}

fn time_stamp(snapshot: &Snapshot, now_ms: i64) -> TimeStamp {
    let updated_bucket = (snapshot.updated_at > 0).then(|| {
        let mins = (now_ms - snapshot.updated_at).max(0) / 60_000;
        if mins < 60 { mins } else { 60 + mins / 60 }
    });
    let windows = snapshot
        .windows
        .iter()
        .map(|w| {
            w.resets_at
                .map(|at| (at <= now_ms, monocode_core::time::duration(at - now_ms)))
        })
        .collect();
    TimeStamp {
        updated_bucket,
        windows,
    }
}

/// Keeps a usage key active in [`AccountData`] while a UI surface displays it.
pub(crate) struct UsageWatch {
    count: Arc<AtomicUsize>,
}
impl Drop for UsageWatch {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Keeps the shared limited-conversation scheduler informed of a
/// conversation's active usage limit while it is alive.
pub(crate) struct LimitedWatch {
    id: u64,
    limits: Arc<std::sync::Mutex<HashMap<u64, usage::Limit>>>,
}
impl Drop for LimitedWatch {
    fn drop(&mut self) {
        if let Ok(mut limits) = self.limits.lock() {
            limits.remove(&self.id);
        }
    }
}

pub(super) struct SignIn {
    pub(super) kind: Kind,
    pub(super) profile: Profile,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) complete: bool,
    pub(super) error: Option<String>,
    pub(super) adding: Option<Account>,
}

pub(crate) struct AccountData {
    pub(super) book: Book,
    lists: HashMap<Kind, Arc<[Account]>>,
    pub(super) root: Option<PathBuf>,
    pub(super) usage: HashMap<Key, Cached>,
    watches: HashMap<Key, Arc<AtomicUsize>>,
    watched_stamps: HashMap<Key, TimeStamp>,
    visible_job: crate::schedule::JobId,
    visible_job_active: bool,
    limited_limits: Arc<std::sync::Mutex<HashMap<u64, usage::Limit>>>,
    next_limited_watch: u64,
    limited_job: Option<crate::schedule::JobId>,
    pub(super) reset_actions: HashMap<Key, resets::ResetAction>,
    pub(super) identities: HashMap<(Kind, String), accounts::Identity>,
    identity_loading: HashSet<(Kind, String)>,
    identity_retry_after: HashMap<(Kind, String), Instant>,
    identity_generation: HashMap<(Kind, String), u64>,
    store: Database,
    book_version: Arc<AtomicU64>,
    applied_book_version: u64,
    load_error: Option<String>,
    pub(super) error: Option<String>,
    pub(super) working: bool,
    pub(super) signin: Option<SignIn>,
    usage_fetcher: Option<UsageFetcher>,
    identity_fetcher: Option<IdentityFetcher>,
    #[cfg(test)]
    pub(crate) provider_loads: usize,
    #[cfg(test)]
    visible_ticks: usize,
    #[cfg(test)]
    pub(crate) limited_ticks: usize,
}
impl EventEmitter<AccountEvent> for AccountData {}
impl EventEmitter<UsageTick> for AccountData {}

impl AccountData {
    pub(super) fn new(
        root: Option<PathBuf>,
        book: Book,
        load_error: Option<String>,
        store: Database,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_fetchers(
            root,
            book,
            load_error,
            store,
            Some(Arc::new(usage::fetch_for)),
            Some(Arc::new(Profile::identity)),
            cx,
        )
    }

    fn new_with_fetchers(
        root: Option<PathBuf>,
        book: Book,
        load_error: Option<String>,
        store: Database,
        usage_fetcher: Option<UsageFetcher>,
        identity_fetcher: Option<IdentityFetcher>,
        cx: &mut Context<Self>,
    ) -> Self {
        let visible_job = crate::schedule::every(
            cx,
            USAGE_CLOCK_INTERVAL,
            crate::schedule::Rule::Visible,
            |this: &mut Self, _, cx| {
                #[cfg(test)]
                {
                    this.visible_ticks += 1;
                }
                this.visible_job_active = true;
                let next = this.tick_visible(cx);
                this.visible_job_active = next != crate::schedule::Next::Idle;
                next
            },
        );
        let limited_limits = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let mut this = Self {
            book,
            lists: HashMap::new(),
            root,
            usage: HashMap::new(),
            watches: HashMap::new(),
            watched_stamps: HashMap::new(),
            visible_job,
            visible_job_active: true,
            limited_limits,
            next_limited_watch: 0,
            limited_job: None,
            reset_actions: HashMap::new(),
            identities: HashMap::new(),
            identity_loading: HashSet::new(),
            identity_retry_after: HashMap::new(),
            identity_generation: HashMap::new(),
            store,
            book_version: Arc::new(AtomicU64::new(0)),
            applied_book_version: 0,
            load_error,
            error: None,
            working: false,
            signin: None,
            usage_fetcher,
            identity_fetcher,
            #[cfg(test)]
            provider_loads: 0,
            #[cfg(test)]
            visible_ticks: 0,
            #[cfg(test)]
            limited_ticks: 0,
        };
        this.rebuild_lists();
        this
    }

    #[cfg(test)]
    pub(crate) fn set_usage_fetcher(&mut self, fetcher: UsageFetcher) {
        self.usage_fetcher = Some(fetcher);
    }

    #[cfg(test)]
    pub(crate) fn set_identity_fetcher(&mut self, fetcher: IdentityFetcher) {
        self.identity_fetcher = Some(fetcher);
    }

    #[cfg(test)]
    pub(crate) fn set_usage_entry(&mut self, key: Key, snapshot: Snapshot, cx: &mut Context<Self>) {
        self.usage.entry(key).or_default().complete(Ok(snapshot));
        self.refresh_watched_stamps();
        self.wake_visible_job(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_usage_fetching(&mut self, key: Key, fetching: bool, cx: &mut Context<Self>) {
        self.usage.entry(key).or_default().fetching = fetching;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn add_test_account(&mut self, kind: Kind, label: &str) -> Account {
        let account = self.book.add(kind, label).unwrap();
        self.rebuild_lists();
        account
    }

    #[cfg(test)]
    pub(crate) fn book(&self) -> &Book {
        &self.book
    }

    #[cfg(test)]
    pub(crate) fn is_identity_loading(&self, kind: Kind, id: &str) -> bool {
        self.identity_loading.contains(&(kind, id.to_owned()))
    }

    fn rebuild_lists(&mut self) {
        self.lists.clear();
        for kind in accounts::providers() {
            self.lists
                .insert(kind, Arc::from(self.book.list(kind).into_boxed_slice()));
        }
    }

    #[cfg(test)]
    pub(crate) fn replace_book_for_test(&mut self, book: Book, cx: &mut Context<Self>) {
        self.apply_loaded_book(book, None, cx);
    }

    fn apply_versioned_book(
        &mut self,
        book: Book,
        version: u64,
        announced: Option<(Kind, &str)>,
        cx: &mut Context<Self>,
    ) -> bool {
        if version <= self.applied_book_version {
            return false;
        }
        self.applied_book_version = version;
        self.apply_loaded_book(book, announced, cx);
        true
    }

    /// `announced` is an account the caller already emitted `Removing` for.
    fn apply_loaded_book(
        &mut self,
        book: Book,
        announced: Option<(Kind, &str)>,
        cx: &mut Context<Self>,
    ) {
        let mut removed = Vec::new();
        for kind in accounts::providers() {
            for account in self.accounts(kind) {
                if !account.is_default() && !book.exists(kind, &account.id) {
                    removed.push((kind, account.id.clone()));
                }
            }
        }
        self.book = book;
        self.rebuild_lists();
        for (kind, id) in removed {
            self.prune_account(kind, &id);
            if announced != Some((kind, id.as_str())) {
                cx.emit(AccountEvent::Removing(kind, id));
            }
        }
        self.refresh_watched_stamps();
    }

    fn prune_account(&mut self, kind: Kind, id: &str) {
        self.usage
            .retain(|key, _| key.kind != kind || key.profile.id != id);
        self.reset_actions
            .retain(|key, _| key.kind != kind || key.profile.id != id);
        self.watched_stamps
            .retain(|key, _| key.kind != kind || key.profile.id != id);
        let key = (kind, id.to_owned());
        self.identities.remove(&key);
        self.identity_loading.remove(&key);
        self.identity_retry_after.remove(&key);
    }

    fn active_watches(&mut self) -> Vec<Key> {
        self.watches
            .retain(|_, count| count.load(Ordering::Relaxed) > 0);
        self.watches.keys().cloned().collect()
    }

    fn collect_watched_stamps(&mut self, now_ms: i64) -> HashMap<Key, TimeStamp> {
        let mut stamps = HashMap::new();
        for key in self.active_watches() {
            if let Some(snapshot) = self.usage.get(&key).and_then(|s| s.snapshot.as_ref()) {
                stamps.insert(key, time_stamp(snapshot, now_ms));
            }
        }
        stamps
    }

    fn refresh_watched_stamps(&mut self) {
        let now_ms = monocode_core::time::now_ms() as i64;
        self.watched_stamps = self.collect_watched_stamps(now_ms);
    }

    fn has_armed_countdown(&self) -> bool {
        let limits = self
            .limited_limits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        limits
            .values()
            .any(|limit| limit.resume_at_reset && limit.resets_at.is_some())
    }

    fn needs_visible_tick(&self) -> bool {
        self.watches
            .values()
            .any(|count| count.load(Ordering::Relaxed) > 0)
            || !self.usage.is_empty()
            || !self.reset_actions.is_empty()
            || self.has_armed_countdown()
    }

    pub(super) fn wake_visible_job(&mut self, cx: &mut App) {
        if !self.visible_job_active && self.needs_visible_tick() {
            self.visible_job_active = true;
            crate::schedule::wake(self.visible_job, cx);
        }
    }

    fn tick_visible(&mut self, cx: &mut Context<Self>) -> crate::schedule::Next {
        let watched = self.active_watches();
        for key in watched {
            self.refresh(key, false, cx);
        }
        let now_inst = cx.background_executor().now();
        self.usage.retain(|key, state| {
            self.watches
                .get(key)
                .is_some_and(|c| c.load(Ordering::Relaxed) > 0)
                || self.reset_actions.contains_key(key)
                || state.fetching
                || state
                    .attempted
                    .is_some_and(|at| now_inst.saturating_duration_since(at) < UNWATCHED_TTL)
        });
        let now_ms = monocode_core::time::now_ms() as i64;
        let stamps = self.collect_watched_stamps(now_ms);
        if stamps != self.watched_stamps {
            self.watched_stamps = stamps;
            cx.notify();
        }
        if self.has_armed_countdown() {
            cx.emit(UsageTick);
        }
        if self.needs_visible_tick() {
            crate::schedule::Next::Every
        } else {
            crate::schedule::Next::Idle
        }
    }

    fn tick_limited(&mut self, cx: &mut Context<Self>) -> crate::schedule::Next {
        #[cfg(test)]
        {
            self.limited_ticks += 1;
        }
        let now_ms = monocode_core::time::now_ms() as i64;
        let (wait, needs_lookup) = {
            let limits = self
                .limited_limits
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let wait = crate::usage_limit::next_continuation_wait(
                limits.values(),
                now_ms,
                USAGE_CLOCK_INTERVAL,
            );
            let needs_lookup = limits
                .values()
                .any(|limit| limit.resume_at_reset && limit.resets_at.is_none());
            (wait, needs_lookup)
        };
        let Some(wait) = wait else {
            return crate::schedule::Next::Idle;
        };
        if wait.is_zero() || needs_lookup {
            cx.emit(UsageTick);
            let now_ms = monocode_core::time::now_ms() as i64;
            let next_wait = {
                let limits = self
                    .limited_limits
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                crate::usage_limit::next_continuation_wait(
                    limits.values(),
                    now_ms,
                    USAGE_CLOCK_INTERVAL,
                )
            };
            return match next_wait {
                None => crate::schedule::Next::Idle,
                // Back off if a due conversation is still busy or restoring history.
                Some(w) if w.is_zero() => crate::schedule::Next::After(USAGE_CLOCK_INTERVAL),
                Some(w) => crate::schedule::Next::After(w),
            };
        }
        crate::schedule::Next::After(wait)
    }

    pub(crate) fn watch_key(&mut self, key: Key, cx: &mut App) -> UsageWatch {
        let count = self
            .watches
            .entry(key)
            .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
            .clone();
        count.fetch_add(1, Ordering::Relaxed);
        self.refresh_watched_stamps();
        self.visible_job_active = true;
        crate::schedule::wake(self.visible_job, cx);
        UsageWatch { count }
    }

    pub(crate) fn sync_limited_watch(
        &mut self,
        watch: &mut Option<LimitedWatch>,
        limit: Option<&usage::Limit>,
        cx: &mut Context<Self>,
    ) {
        let Some(limit) = limit else {
            if watch.take().is_some()
                && let Some(job) = self.limited_job
            {
                crate::schedule::wake(job, cx);
            }
            return;
        };
        let id = match watch {
            Some(existing) => existing.id,
            None => {
                self.next_limited_watch = self.next_limited_watch.wrapping_add(1);
                let id = self.next_limited_watch;
                *watch = Some(LimitedWatch {
                    id,
                    limits: self.limited_limits.clone(),
                });
                id
            }
        };
        let changed = {
            let mut limits = self
                .limited_limits
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            limits.insert(id, limit.clone()).as_ref() != Some(limit)
        };
        if !changed {
            return;
        }
        if limit.resume_at_reset {
            let job = *self.limited_job.get_or_insert_with(|| {
                crate::schedule::every(
                    cx,
                    USAGE_CLOCK_INTERVAL,
                    crate::schedule::Rule::Always,
                    |this: &mut Self, _, cx| this.tick_limited(cx),
                )
            });
            crate::schedule::wake(job, cx);
            if limit.resets_at.is_some() {
                self.wake_visible_job(cx);
            }
        } else if let Some(job) = self.limited_job {
            crate::schedule::wake(job, cx);
        }
    }

    pub(crate) fn accounts(&self, kind: Kind) -> &[Account] {
        self.lists.get(&kind).map(AsRef::as_ref).unwrap_or(&[])
    }

    pub(crate) fn exists(&self, kind: Kind, id: &str) -> bool {
        self.book.exists(kind, id)
    }

    pub(crate) fn account_label(&self, kind: Kind, id: &str) -> Option<String> {
        self.book.account_label(kind, id)
    }

    pub(crate) fn selected_id(&self, kind: Kind, project: &str) -> String {
        self.book.selected(kind, project)
    }

    pub(crate) fn selected(&self, kind: Kind, project: &str) -> Profile {
        self.profile(&self.book.selected(kind, project))
    }

    pub(crate) fn profile(&self, id: &str) -> Profile {
        Profile::at(id, self.root.as_deref())
    }

    pub(crate) fn attach_root(&self, profile: &mut Profile) {
        profile.attach_root(self.root.as_deref());
    }

    #[cfg(test)]
    pub(crate) fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub(super) fn clear_error(&mut self, cx: &mut Context<Self>) {
        if self.error != self.load_error {
            self.error = self.load_error.clone();
            cx.notify();
        }
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn working(&self) -> bool {
        self.working
    }

    pub(crate) fn cached(&self, key: &Key) -> Option<&Cached> {
        self.usage.get(key)
    }

    pub(crate) fn usage_state(&self, kind: Kind, id: &str, model: Option<&str>) -> Option<&Cached> {
        self.usage.get(&Key::new(kind, self.profile(id), model))
    }

    pub(crate) fn identity_for(&self, kind: Kind, id: &str) -> Option<&accounts::Identity> {
        self.identities.get(&(kind, id.to_owned()))
    }

    pub(crate) fn reset_action(&self, key: &Key) -> Option<&resets::ResetAction> {
        self.reset_actions.get(key)
    }

    pub(crate) fn clear_stale_reset_action(&mut self, key: &Key) {
        if self
            .reset_actions
            .get(key)
            .is_some_and(|a| !a.applying() && a.row.is_none())
        {
            self.reset_actions.remove(key);
        }
    }

    pub(crate) fn suggestion(&self, kind: Kind, selected: &str) -> Option<Account> {
        let now = monocode_core::time::now_ms() as i64;
        let room = |id: &str| {
            self.usage
                .get(&Key::new(kind, self.profile(id), None))?
                .snapshot
                .as_ref()?
                .headroom(now)
        };
        if room(selected)? > LOW_HEADROOM_PERCENT {
            return None;
        }
        self.accounts(kind)
            .iter()
            .filter(|a| a.id != selected)
            .filter_map(|a| {
                let n = room(&a.id)?;
                (n > LOW_HEADROOM_PERCENT).then_some((a.clone(), n))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(a, _)| a)
    }

    pub(crate) fn status(&self, kind: Kind, id: &str) -> Status {
        if id != accounts::DEFAULT && !self.book.exists(kind, id) {
            return Status {
                tone: Tone::Unknown,
                label: "Account removed".into(),
                detail: None,
            };
        }
        let key = Key::new(kind, self.profile(id), None);
        let checking = Status {
            tone: Tone::Checking,
            label: "Checking…".into(),
            detail: None,
        };
        let Some(state) = self.usage.get(&key) else {
            return checking;
        };
        let now = monocode_core::time::now_ms() as i64;
        if let Some(snapshot) = &state.snapshot
            && let Some(headroom) = snapshot.headroom(now)
        {
            if headroom <= 0. {
                return Status {
                    tone: Tone::Exhausted,
                    label: "Exhausted".into(),
                    detail: snapshot
                        .exhausted_reset()
                        .filter(|at| *at > now)
                        .map(|at| format!("back in {}", monocode_core::time::duration(at - now))),
                };
            }
            if headroom <= LOW_HEADROOM_PERCENT {
                return Status {
                    tone: Tone::Low,
                    label: "Running low".into(),
                    detail: Some(format!("{headroom:.0}% left")),
                };
            }
            return Status {
                tone: Tone::Ready,
                label: "Ready".into(),
                detail: None,
            };
        }
        if state.fetching || (state.snapshot.is_none() && state.error.is_none()) {
            return checking;
        }
        Status {
            tone: Tone::Unknown,
            label: state
                .error
                .as_ref()
                .map(|e| e.message.clone())
                .unwrap_or_else(|| "Usage unavailable".into()),
            detail: None,
        }
    }

    pub(crate) fn refresh_account(
        &mut self,
        kind: Kind,
        id: &str,
        model: Option<&str>,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let key = Key::new(kind, self.profile(id), model);
        self.refresh(key, force, cx);
    }

    pub(crate) fn refresh(&mut self, mut key: Key, force: bool, cx: &mut Context<Self>) {
        if key.profile.id != accounts::DEFAULT && !self.book.exists(key.kind, &key.profile.id) {
            self.usage.remove(&key);
            return;
        }
        let Some(fetcher) = self.usage_fetcher.clone() else {
            return;
        };
        key.profile = self.profile(&key.profile.id);
        let now_inst = cx.background_executor().now();
        let now_ms = monocode_core::time::now_ms() as i64;
        let state = self.usage.entry(key.clone()).or_default();
        if state.fetching {
            state.queued |= force;
            return;
        }
        let elapsed = state
            .attempted
            .map(|at| now_inst.saturating_duration_since(at));
        let due = match state.retry_after() {
            Some(retry) => elapsed.is_none_or(|elapsed| elapsed >= retry),
            None => Snapshot::refresh_due(state.snapshot.as_ref(), elapsed, now_ms),
        };
        if !force && !due {
            return;
        }
        state.fetching = true;
        state.attempted = Some(now_inst);
        let generation = state.generation;
        self.wake_visible_job(cx);
        let request = key.clone();
        let work = cx.background_executor().spawn(async move {
            fetcher(request.kind, &request.profile, request.model().as_deref())
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if key.profile.id != accounts::DEFAULT
                    && !this.book.exists(key.kind, &key.profile.id)
                {
                    this.usage.remove(&key);
                    this.refresh_watched_stamps();
                    cx.notify();
                    return;
                }
                let state = this.usage.entry(key.clone()).or_default();
                if state.generation != generation {
                    return;
                }
                let queued = std::mem::take(&mut state.queued);
                let refreshed = result.is_ok();
                if let Err(error) = &result {
                    log::warn!("{:?} usage fetch failed: {}", key.kind, error.message);
                }
                state.complete(result);
                if refreshed
                    && let Some(action) = this.reset_actions.get_mut(&key)
                    && !action.applying()
                {
                    action.row = None;
                }
                if let Some(identity) = state.snapshot.as_ref().and_then(|s| s.identity.clone()) {
                    this.identities
                        .insert((key.kind, key.profile.id.clone()), identity);
                }
                this.refresh_watched_stamps();
                if queued {
                    this.refresh(key, true, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let book_version = self.book_version.clone();
        let work = cx
            .background_executor()
            .spawn(async move { load_from_store(&store, Some(&book_version)) });
        cx.spawn(async move |this, cx| {
            let (dir, book, err, version) = work.await;
            let _ = this.update(cx, |this, cx| {
                if dir.is_some() {
                    this.root = dir;
                }
                match err {
                    Some(err) => {
                        this.load_error = Some(err.clone());
                        this.error = Some(err);
                    }
                    None => {
                        this.load_error = None;
                        this.error = None;
                        this.apply_versioned_book(book, version, None, cx);
                        cx.emit(AccountEvent::Updated);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn load_provider(&mut self, kind: Kind, force: bool, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.provider_loads += 1;
        }
        if force && self.load_error.is_some() {
            self.reload(cx);
        }
        let ids: Vec<String> = self
            .accounts(kind)
            .iter()
            .map(|account| account.id.clone())
            .collect();
        for id in ids {
            self.refresh(Key::new(kind, self.profile(&id), None), force, cx);
            if force {
                let key = (kind, id.clone());
                self.identities.remove(&key);
                self.identity_loading.remove(&key);
                self.identity_retry_after.remove(&key);
                *self.identity_generation.entry(key).or_default() += 1;
            }
            self.identity(kind, &id, cx);
        }
    }

    pub(crate) fn identity(&mut self, kind: Kind, id: &str, cx: &mut Context<Self>) {
        let Some(fetcher) = self.identity_fetcher.clone() else {
            return;
        };
        let key = (kind, id.to_owned());
        let now = cx.background_executor().now();
        if self.identities.contains_key(&key)
            || self
                .identity_retry_after
                .get(&key)
                .is_some_and(|at| now < *at)
            || !self.identity_loading.insert(key.clone())
        {
            return;
        }
        let profile = self.profile(id);
        let generation = *self.identity_generation.entry(key.clone()).or_default();
        let work = cx
            .background_executor()
            .spawn(async move { fetcher(&profile, kind) });
        cx.spawn(async move |this, cx| {
            let identity = work.await;
            let _ = this.update(cx, |this, cx| {
                this.identity_loading.remove(&key);
                if this
                    .identity_generation
                    .get(&key)
                    .copied()
                    .unwrap_or_default()
                    != generation
                    || !this.book.exists(key.0, &key.1)
                {
                    return;
                }
                if let Some(identity) = identity {
                    this.identity_retry_after.remove(&key);
                    this.identities.insert(key, identity);
                    cx.notify();
                } else {
                    this.identity_retry_after
                        .insert(key, cx.background_executor().now() + IDENTITY_RETRY_BACKOFF);
                }
            });
        })
        .detach();
    }

    fn mutate_book(
        &mut self,
        edit: impl FnOnce(&mut Book) -> Result<(), String> + Send + 'static,
        on_saved: Option<AccountEvent>,
        cx: &mut Context<Self>,
    ) {
        if self.load_error.is_some() {
            self.error = self.load_error.clone();
            cx.notify();
            return;
        }
        self.working = true;
        self.error = None;
        let store = self.store.clone();
        let book_version = self.book_version.clone();
        let work = cx.background_executor().spawn(async move {
            let store = locked(&store)?;
            let mut book = store.provider_accounts()?;
            edit(&mut book)?;
            store.save_provider_accounts(&book)?;
            let version = book_version.fetch_add(1, Ordering::SeqCst) + 1;
            Ok::<_, String>((book, version))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.working = false;
                match result {
                    Ok((book, version)) => {
                        if version > this.applied_book_version {
                            let added: Vec<_> = book
                                .accounts
                                .iter()
                                .filter(|a| !this.book.exists(Kind::from_id(&a.provider), &a.id))
                                .cloned()
                                .collect();
                            this.apply_versioned_book(book, version, None, cx);
                            for account in added {
                                this.invalidate(Kind::from_id(&account.provider), &account.id, cx);
                            }
                        }
                        if let Some(event) = on_saved {
                            cx.emit(event);
                        }
                        cx.emit(AccountEvent::Updated);
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn choose(
        &mut self,
        kind: Kind,
        id: String,
        project: String,
        session: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        if self.working || !self.book.exists(kind, &id) {
            return;
        }
        if self.load_error.is_some() {
            self.error = self.load_error.clone();
            cx.notify();
            return;
        }
        let chosen = id.clone();
        let chosen_project = project.clone();
        self.mutate_book(
            move |book| book.select(kind, &chosen_project, &chosen),
            Some(AccountEvent::Select {
                kind,
                id,
                project,
                session,
            }),
            cx,
        );
    }

    pub(crate) fn rename(&mut self, kind: Kind, id: String, label: String, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        if self.load_error.is_some() {
            self.error = self.load_error.clone();
            cx.notify();
            return;
        }
        if let Err(error) = self.book.clone().rename(kind, &id, &label) {
            self.error = Some(error);
            cx.notify();
            return;
        }
        self.mutate_book(move |book| book.rename(kind, &id, &label), None, cx);
    }

    pub(crate) fn start_auth(
        &mut self,
        kind: Kind,
        id: &str,
        adding: Option<Account>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.working
            || self
                .signin
                .as_ref()
                .is_some_and(|s| !s.complete && s.error.is_none())
        {
            return false;
        }
        if adding.is_some() && self.load_error.is_some() {
            self.error = self.load_error.clone();
            cx.notify();
            return false;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let request = cancel.clone();
        if adding.is_some() {
            self.working = true;
        }
        self.error = None;
        let profile = self.profile(id);
        self.signin = Some(SignIn {
            kind,
            profile: profile.clone(),
            cancel: cancel.clone(),
            complete: false,
            error: None,
            adding,
        });
        // Without the outside world (unit tests) the sign-in stays waiting, as it
        // would while the browser flow is open.
        let Some(outside) = crate::outside::get(cx) else {
            cx.notify();
            return true;
        };
        let work = cx.background_executor().spawn(async move {
            let result = outside.sign_in(kind, &profile, cancel);
            monocode_core::catalog::invalidate(kind, &profile);
            result
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(signin) = &mut this.signin else {
                    return;
                };
                let kind = signin.kind;
                let id = signin.profile.id.clone();
                if !Arc::ptr_eq(&signin.cancel, &request) || signin.cancel.load(Ordering::Relaxed) {
                    return;
                }
                match result {
                    Err(error) => {
                        if signin.adding.is_some() {
                            this.working = false;
                            this.error = Some(error.clone());
                        }
                        signin.error = Some(error);
                        cx.notify();
                    }
                    Ok(()) => {
                        if let Some(account) = signin.adding.clone() {
                            this.finish_add_account(kind, account, request, cx);
                        } else {
                            signin.complete = true;
                            this.invalidate(kind, &id, cx);
                            cx.emit(AccountEvent::Authenticated(kind, id));
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
        cx.notify();
        true
    }

    pub(crate) fn finish_add_account(
        &mut self,
        kind: Kind,
        account: Account,
        request: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        self.working = true;
        self.error = None;
        let profile = self.profile(&account.id);
        let store = self.store.clone();
        let book_version = self.book_version.clone();
        let id = account.id.clone();
        let cancelled = request.clone();
        let added = account.clone();
        let work = cx.background_executor().spawn(async move {
            let save = (|| {
                let store = locked(&store)?;
                if cancelled.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let mut book = store.provider_accounts()?;
                if !book.exists(kind, &account.id) {
                    book.accounts.push(account);
                }
                store.save_provider_accounts(&book)?;
                let version = book_version.fetch_add(1, Ordering::SeqCst) + 1;
                Ok::<_, String>(Some((book, version)))
            })();
            if let Err(error) = save {
                let _ = profile.remove_credentials(kind);
                return Err(error);
            }
            save
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let still_active = this.signin.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.cancel, &request) && !s.cancel.load(Ordering::Relaxed)
                });
                if still_active {
                    this.working = false;
                }
                match result {
                    Ok(None) => {
                        if still_active {
                            cx.notify();
                        }
                    }
                    Ok(Some(_)) if !still_active => {
                        // Cancelled after the save began: the credentials went
                        // with the cancel, so the account must not stay.
                        this.rollback_cancelled_add(kind, added, cx);
                    }
                    Ok(Some((book, version))) => {
                        this.apply_versioned_book(book, version, None, cx);
                        if let Some(signin) = &mut this.signin {
                            signin.complete = true;
                            signin.adding = None;
                            signin.error = None;
                        }
                        this.invalidate(kind, &id, cx);
                        cx.emit(AccountEvent::Updated);
                        cx.emit(AccountEvent::Authenticated(kind, id));
                        cx.notify();
                    }
                    Err(error) => {
                        if still_active {
                            this.error = Some(error.clone());
                            if let Some(signin) = &mut this.signin {
                                signin.complete = false;
                                signin.error = Some(error);
                            }
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn rollback_cancelled_add(&mut self, kind: Kind, account: Account, cx: &mut Context<Self>) {
        if account.is_default() {
            return;
        }
        let profile = self.profile(&account.id);
        let store = self.store.clone();
        let book_version = self.book_version.clone();
        let account_id = account.id;
        let work_id = account_id.clone();
        let work = cx.background_executor().spawn(async move {
            accounts::stop_processes(kind, &profile);
            let _ = profile.remove_credentials(kind);
            let store = locked(&store)?;
            let mut book = store.provider_accounts()?;
            if book.exists(kind, &work_id) {
                book.remove(kind, &work_id)?;
                store.save_provider_accounts(&book)?;
            }
            let version = book_version.fetch_add(1, Ordering::SeqCst) + 1;
            Ok::<_, String>((book, version))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Ok((book, version)) = result {
                    let applied = this.apply_versioned_book(book, version, None, cx);
                    this.prune_account(kind, &account_id);
                    if applied {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn invalidate(&mut self, kind: Kind, id: &str, cx: &mut Context<Self>) {
        self.reset_actions
            .retain(|key, _| key.kind != kind || key.profile.id != id);
        let id_key = (kind, id.to_owned());
        self.identities.remove(&id_key);
        self.identity_loading.remove(&id_key);
        self.identity_retry_after.remove(&id_key);
        *self.identity_generation.entry(id_key).or_default() += 1;
        for (key, state) in &mut self.usage {
            if key.kind == kind && key.profile.id == id {
                state.generation += 1;
                state.fetching = false;
                state.snapshot = None;
                state.attempted = None;
            }
        }
        self.refresh_watched_stamps();
        self.refresh(Key::new(kind, self.profile(id), None), true, cx);
        self.identity(kind, id, cx);
    }

    pub(super) fn remove_account(&mut self, account: Account, cx: &mut Context<Self>) {
        if self.working || account.is_default() {
            return;
        }
        if self.load_error.is_some() {
            self.error = self.load_error.clone();
            cx.notify();
            return;
        }
        let kind = Kind::from_id(&account.provider);
        let profile = self.profile(&account.id);
        if !self.book.exists(kind, &account.id) {
            return;
        }
        self.working = true;
        self.error = None;
        cx.emit(AccountEvent::Removing(kind, account.id.clone()));
        let store = self.store.clone();
        let book_version = self.book_version.clone();
        let account_id = account.id.clone();
        let work = cx.background_executor().spawn(async move {
            accounts::stop_processes(kind, &profile);
            profile.remove_credentials(kind)?;
            let store = locked(&store)?;
            let mut book = store.provider_accounts()?;
            if book.exists(kind, &account_id) {
                book.remove(kind, &account_id)?;
            }
            store.save_provider_accounts(&book)?;
            let version = book_version.fetch_add(1, Ordering::SeqCst) + 1;
            Ok::<_, String>((book, version))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.working = false;
                match result {
                    Ok((book, version)) => {
                        this.apply_versioned_book(book, version, Some((kind, &account.id)), cx);
                        this.prune_account(kind, &account.id);
                        cx.emit(AccountEvent::Updated);
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn cancel_auth(&mut self, cx: &mut Context<Self>) {
        if let Some(signin) = self.signin.take() {
            signin.cancel.store(true, Ordering::Relaxed);
            if !signin.complete && signin.adding.is_some() {
                self.working = false;
                cx.background_executor()
                    .spawn(async move {
                        accounts::stop_processes(signin.kind, &signin.profile);
                        let _ = signin.profile.remove_credentials(signin.kind);
                    })
                    .detach();
            }
        }
        cx.notify();
    }
}

impl Drop for AccountData {
    fn drop(&mut self) {
        if let Some(signin) = &self.signin {
            signin.cancel.store(true, Ordering::Relaxed);
        }
    }
}

struct Editor {
    kind: Kind,
    id: Option<String>,
    input: Entity<Input>,
    in_footer: bool,
    previous_focus: Option<gpui::FocusHandle>,
    _submit: Subscription,
    _changed: Subscription,
}

struct Picker {
    kind: Kind,
    project: String,
    session: Option<i64>,
    index: usize,
}

pub(crate) struct Accounts {
    pub(super) data: Entity<AccountData>,
    editor: Option<Editor>,
    revealed: HashSet<(Kind, String)>,
    modal_auth: bool,
    footer_auth: Option<(Kind, String)>,
    dialog_focus: gpui::FocusHandle,
    dialog_presented: bool,
    previous_focus: Option<gpui::FocusHandle>,
    picker_focus: gpui::FocusHandle,
    picker: Option<Picker>,
    last_display_prefs: (bool, bool),
    _data_observation: Subscription,
    _data_events: Subscription,
    _prefs_observation: Subscription,
}
impl EventEmitter<AccountUiEvent> for Accounts {}

impl Accounts {
    #[cfg(test)]
    fn new(root: PathBuf, book: Book, store: Database, cx: &mut Context<Self>) -> Self {
        let data = cx.new(|cx| {
            AccountData::new_with_fetchers(Some(root), book, None, store, None, None, cx)
        });
        Self::from_data(data, cx)
    }

    fn from_data(data: Entity<AccountData>, cx: &mut Context<Self>) -> Self {
        let data_observation = cx.observe(&data, |this, data, cx| {
            let data = data.read(cx);
            let working = data.working;
            if data.signin.is_none() {
                this.modal_auth = false;
                this.dialog_presented = false;
                this.footer_auth = None;
            }
            if let Some(editor) = &this.editor {
                editor
                    .input
                    .update(cx, |input, _| input.set_read_only(working));
            }
            cx.notify();
        });
        let data_events = cx.subscribe(&data, |this, _, event: &AccountEvent, cx| {
            if matches!(event, AccountEvent::Updated) {
                this.editor = None;
                cx.notify();
            }
        });
        let last_display_prefs = display_preferences(cx);
        let prefs_observation = cx.observe_global::<crate::settings::Preferences>(|this, cx| {
            let next = display_preferences(cx);
            if next != this.last_display_prefs {
                this.last_display_prefs = next;
                cx.notify();
            }
        });
        Self {
            data,
            editor: None,
            revealed: HashSet::new(),
            modal_auth: false,
            footer_auth: None,
            dialog_focus: cx.focus_handle(),
            dialog_presented: false,
            previous_focus: None,
            picker_focus: cx.focus_handle(),
            picker: None,
            last_display_prefs,
            _data_observation: data_observation,
            _data_events: data_events,
            _prefs_observation: prefs_observation,
        }
    }

    pub(crate) fn has_modal_auth(&self, cx: &App) -> bool {
        self.modal_auth && self.data.read(cx).signin.is_some()
    }

    /// The sign-in modal or the usage footer's account picker holds the
    /// keyboard over the workspace.
    pub(crate) fn modal_open(&self, cx: &App) -> bool {
        self.has_modal_auth(cx) || self.picker.is_some()
    }

    #[cfg(test)]
    pub(crate) fn open_modal_for_test(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |data, _| {
            data.signin = Some(SignIn {
                kind: Kind::Codex,
                profile: data.profile(accounts::DEFAULT),
                cancel: Arc::new(AtomicBool::new(false)),
                complete: false,
                error: None,
                adding: None,
            });
        });
        self.modal_auth = true;
        cx.notify();
    }

    pub(crate) fn close_picker(&mut self, cx: &mut Context<Self>) {
        if self.picker.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn has_footer_auth(&self, kind: Kind, id: &str, cx: &App) -> bool {
        !self.modal_auth
            && self
                .footer_auth
                .as_ref()
                .is_some_and(|(k, i)| *k == kind && i == id)
            && self
                .data
                .read(cx)
                .signin
                .as_ref()
                .is_some_and(|s| s.kind == kind && s.profile.id == id && s.adding.is_none())
    }

    pub(crate) fn choose(
        &mut self,
        kind: Kind,
        id: String,
        project: String,
        session: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        self.data
            .update(cx, |data, cx| data.choose(kind, id, project, session, cx));
    }

    pub(crate) fn begin_auth(
        &mut self,
        kind: Kind,
        id: &str,
        adding: Option<Account>,
        cx: &mut Context<Self>,
    ) {
        if self
            .data
            .update(cx, |data, cx| data.start_auth(kind, id, adding, cx))
        {
            self.modal_auth = true;
            self.footer_auth = None;
            self.dialog_presented = false;
            cx.emit(AccountUiEvent::AuthStarted);
            cx.notify();
        }
    }

    pub(crate) fn begin_footer_auth(&mut self, kind: Kind, id: &str, cx: &mut Context<Self>) {
        if self
            .data
            .update(cx, |data, cx| data.start_auth(kind, id, None, cx))
        {
            self.modal_auth = false;
            self.dialog_presented = false;
            self.footer_auth = Some((kind, id.to_owned()));
            cx.notify();
        }
    }

    pub(crate) fn clear_footer_auth(&mut self, cx: &mut Context<Self>) {
        if self.modal_auth {
            self.footer_auth = None;
            return;
        }
        let clear = self
            .data
            .read(cx)
            .signin
            .as_ref()
            .is_none_or(|s| s.adding.is_none() && (s.complete || s.error.is_some()));
        if clear {
            self.footer_auth = None;
            self.data.update(cx, |data, cx| {
                if data.signin.is_some() {
                    data.signin = None;
                    cx.notify();
                }
            });
        }
    }

    pub(crate) fn hide_emails(&mut self) {
        self.revealed.clear();
    }

    pub(crate) fn open_picker(
        &mut self,
        kind: Kind,
        selected: &str,
        project: &str,
        session: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picker = Some(Picker {
            kind,
            project: project.into(),
            session,
            index: self
                .data
                .read(cx)
                .accounts(kind)
                .iter()
                .position(|a| a.id == selected)
                .unwrap_or_default(),
        });
        window.focus(&self.picker_focus, cx);
        cx.notify();
    }

    fn picker_key(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let rows = self.data.read(cx).accounts(picker.kind);
        if rows.is_empty() {
            return;
        }
        let len = rows.len();
        let selected_id = match event.keystroke.key.as_str() {
            "down" => {
                picker.index = (picker.index + 1) % len;
                None
            }
            "up" => {
                picker.index = (picker.index + len - 1) % len;
                None
            }
            "home" => {
                picker.index = 0;
                None
            }
            "end" => {
                picker.index = len - 1;
                None
            }
            "enter" | "space" => {
                let id = rows[picker.index.min(len - 1)].id.clone();
                Some((picker.kind, id, picker.project.clone(), picker.session))
            }
            _ => return,
        };
        if let Some((kind, id, project, session)) = selected_id
            && !self.data.read(cx).working()
        {
            self.choose(kind, id, project, session, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn start_edit(
        &mut self,
        kind: Kind,
        id: Option<String>,
        in_footer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.data.read(cx).working {
            return;
        }
        let value = id
            .as_ref()
            .and_then(|id| {
                self.data
                    .read(cx)
                    .accounts(kind)
                    .iter()
                    .find(|a| a.id == *id)
            })
            .map(|a| a.label.clone())
            .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut input = Input::field(
                format!(
                    "{} {} account",
                    if id.is_some() { "Rename" } else { "New" },
                    kind.label()
                ),
                "Work or Personal",
                crate::theme::content(0.25),
                cx,
            );
            input.set_font_size(12.);
            input.set_max_chars(48);
            input
        });
        input.update(cx, |input, cx| input.set_text(value, cx));
        let submit = cx.subscribe_in(&input, window, |this, _, _: &input::Submitted, _, cx| {
            this.submit_editor(cx)
        });
        let changed = cx.subscribe(&input, |_, _, _: &input::Changed, cx| cx.notify());
        let previous_focus = window.focused(cx);
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.editor = Some(Editor {
            kind,
            id,
            input,
            in_footer,
            previous_focus,
            _submit: submit,
            _changed: changed,
        });
        self.data.update(cx, |data, cx| data.clear_error(cx));
        cx.notify();
    }

    fn submit_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            return;
        };
        if self.data.read(cx).working {
            return;
        }
        let label = editor.input.read(cx).text().to_string();
        if label.trim().is_empty() {
            return;
        }
        let kind = editor.kind;
        let id = editor.id.clone();
        if let Some(id) = id {
            self.data
                .update(cx, |data, cx| data.rename(kind, id, label, cx));
        } else {
            let added = self
                .data
                .update(cx, |data, _| data.book.clone().add(kind, &label));
            match added {
                Ok(account) => {
                    self.data.update(cx, |data, cx| {
                        data.start_auth(kind, &account.id.clone(), Some(account), cx);
                    });
                }
                Err(error) => {
                    self.data.update(cx, |data, cx| {
                        data.error = Some(error);
                        cx.notify();
                    });
                }
            }
        }
        if self.data.read(cx).working
            && let Some(editor) = &self.editor
        {
            editor
                .input
                .update(cx, |input, _| input.set_read_only(true));
        }
    }

    #[cfg(test)]
    pub(crate) fn set_editor_text_for_test(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(editor) = &self.editor {
            editor
                .input
                .update(cx, |input, cx| input.set_text(text.to_owned(), cx));
        }
    }

    fn remove(&mut self, account: Account, window: &mut Window, cx: &mut Context<Self>) {
        if self.data.read(cx).working || account.is_default() {
            return;
        }
        let answer = window.prompt(
            gpui::PromptLevel::Critical,
            &format!("Remove “{}”?", account.label),
            Some("Its stored credentials will be deleted and any running turns for this account will stop. Existing conversations stay in history, but cannot continue until you switch accounts."),
            &["Remove account", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.data
                    .update(cx, |data, cx| data.remove_account(account, cx));
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "monocode-accounts-test-{}",
                monocode_core::util::ids::new_id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn usage_cache_preserves_stale_data_on_errors_and_separates_accounts_and_pi_billing() {
        let snapshot = Snapshot {
            windows: vec![usage::Window {
                used_percent: 40.,
                minutes: 300,
                resets_at: None,
            }],
            ..Default::default()
        };
        let mut state = Cached::default();
        state.complete(Ok(snapshot));
        state.complete(Err(FetchError::failed("Offline")));
        assert_eq!(
            state.snapshot.as_ref().unwrap().windows[0].used_percent,
            40.
        );
        state.complete(Err(FetchError::not_signed_in("Not signed in")));
        assert!(state.snapshot.is_none());
        assert_ne!(
            Key::new(Kind::Codex, Profile::new("a", Path::new("/fixture")), None),
            Key::new(Kind::Codex, Profile::new("b", Path::new("/fixture")), None)
        );
        assert_eq!(
            Key::new(Kind::Codex, Profile::new("a", Path::new("/fixture")), None),
            Key::new(Kind::Codex, Profile::at("a", None), None)
        );
        assert_eq!(
            Key::new(Kind::Pi, Profile::default(), Some("anthropic/model-a")),
            Key::new(Kind::Pi, Profile::default(), Some("pi:anthropic/model-b"))
        );
        assert_ne!(
            Key::new(Kind::Pi, Profile::default(), Some("anthropic/model")),
            Key::new(Kind::Pi, Profile::default(), Some("openai-codex/model"))
        );
    }

    #[gpui::test]
    fn startup_load_error_blocks_persisting_until_a_reload_succeeds(cx: &mut gpui::TestAppContext) {
        let dir = TempDir::new();
        let db_path = dir.path().join("monocode.db");
        {
            let store = monocode_core::store::Store::open(&db_path).unwrap();
            let mut book = Book::default();
            book.add(Kind::Codex, "Work").unwrap();
            store.save_provider_accounts(&book).unwrap();
            store.save_setting("provider-accounts", "not-json").unwrap();
        }
        let store = Database::new(monocode_core::store::Store::open(&db_path).unwrap());
        cx.update(|cx| install(store.clone(), cx));
        let data = cx.update(|cx| get(cx).unwrap());
        data.update(cx, |data, cx| {
            assert!(data.load_error().is_some());
            assert!(data.error().is_some());
            data.clear_error(cx);
            assert_eq!(data.error(), data.load_error());
            data.choose(Kind::Codex, accounts::DEFAULT.into(), "/p".into(), None, cx);
            assert!(data.error().is_some());
        });
        cx.run_until_parked();
        assert_eq!(
            locked(&store)
                .unwrap()
                .setting("provider-accounts")
                .unwrap()
                .as_deref(),
            Some("not-json"),
            "read-only load error must not overwrite existing provider-accounts"
        );
        // Once the stored value is fixed and reload runs, persistence works again.
        let mut recovered = Book::default();
        let acc = recovered.add(Kind::Codex, "Work").unwrap();
        locked(&store)
            .unwrap()
            .save_provider_accounts(&recovered)
            .unwrap();
        data.update(cx, |data, cx| data.reload(cx));
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(data.load_error().is_none());
            assert!(data.exists(Kind::Codex, &acc.id));
        });
    }

    #[gpui::test]
    fn book_is_reloaded_before_persist_so_external_edits_survive(cx: &mut gpui::TestAppContext) {
        let dir = TempDir::new();
        let db_path = dir.path().join("monocode.db");
        let (acc_a, acc_b) = {
            let store = monocode_core::store::Store::open(&db_path).unwrap();
            let mut book = Book::default();
            let a = book.add(Kind::Codex, "Original").unwrap();
            let b = book.add(Kind::Codex, "Removed externally").unwrap();
            store.save_provider_accounts(&book).unwrap();
            (a, b)
        };
        let store = Database::new(monocode_core::store::Store::open(&db_path).unwrap());
        cx.update(|cx| install(store.clone(), cx));
        // Simulate another process/app renaming acc_a and deleting acc_b.
        {
            let s = locked(&store).unwrap();
            let mut fresh = s.provider_accounts().unwrap();
            fresh
                .rename(Kind::Codex, &acc_a.id, "Renamed externally")
                .unwrap();
            fresh.remove(Kind::Codex, &acc_b.id).unwrap();
            s.save_provider_accounts(&fresh).unwrap();
        }
        let data = cx.update(|cx| get(cx).unwrap());
        data.update(cx, |data, cx| {
            data.choose(Kind::Codex, acc_a.id.clone(), "/work".into(), None, cx);
        });
        cx.run_until_parked();
        let saved = locked(&store).unwrap().provider_accounts().unwrap();
        assert_eq!(
            saved.account_label(Kind::Codex, &acc_a.id).as_deref(),
            Some("Renamed externally")
        );
        assert!(!saved.exists(Kind::Codex, &acc_b.id));
        assert_eq!(saved.selected(Kind::Codex, "/work"), acc_a.id);
        data.read_with(cx, |data, _| {
            assert_eq!(
                data.account_label(Kind::Codex, &acc_a.id).as_deref(),
                Some("Renamed externally")
            );
            assert!(!data.exists(Kind::Codex, &acc_b.id));
        });
    }

    #[gpui::test]
    fn failed_identity_load_clears_loading_and_retries_after_backoff(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| install(store, cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        data.update(cx, |data, cx| {
            data.set_identity_fetcher(Arc::new(move |_, _| {
                if calls_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                    None
                } else {
                    Some(accounts::Identity {
                        email: Some("ada@example.com".into()),
                        ..Default::default()
                    })
                }
            }));
            data.identity(Kind::Codex, accounts::DEFAULT, cx);
            assert!(data.is_identity_loading(Kind::Codex, accounts::DEFAULT));
        });
        cx.run_until_parked();
        data.update(cx, |data, cx| {
            assert!(!data.is_identity_loading(Kind::Codex, accounts::DEFAULT));
            assert!(data.identity_for(Kind::Codex, accounts::DEFAULT).is_none());
            // Immediate retry is suppressed by backoff.
            data.identity(Kind::Codex, accounts::DEFAULT, cx);
            assert!(!data.is_identity_loading(Kind::Codex, accounts::DEFAULT));
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        cx.executor().advance_clock(IDENTITY_RETRY_BACKOFF);
        data.update(cx, |data, cx| {
            data.identity(Kind::Codex, accounts::DEFAULT, cx);
        });
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(!data.is_identity_loading(Kind::Codex, accounts::DEFAULT));
            assert_eq!(
                data.identity_for(Kind::Codex, accounts::DEFAULT)
                    .and_then(|i| i.email.as_deref()),
                Some("ada@example.com")
            );
        });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[gpui::test]
    fn failed_add_account_save_rolls_back_credentials_and_skips_usage_invalidate(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = TempDir::new();
        let db_path = dir.path().join("monocode.db");
        let store = Database::new(monocode_core::store::Store::open(&db_path).unwrap());
        cx.update(|cx| install(store.clone(), cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let account = Account {
            id: "account-rollback".into(),
            provider: "codex".into(),
            label: "Rollback".into(),
        };
        let profile_dir = data.read_with(cx, |data, _| {
            let profile = data.profile(&account.id);
            profile.directory(Kind::Codex).unwrap().unwrap()
        });
        std::fs::create_dir_all(&profile_dir).unwrap();
        std::fs::write(profile_dir.join("auth.json"), "{}").unwrap();
        assert!(profile_dir.exists());

        // Sabotage save by writing invalid JSON to provider-accounts and switching
        // store file read-only on save? Even simpler: corrupt `provider-accounts`
        // so `store.provider_accounts()` inside `finish_add_account` fails.
        locked(&store)
            .unwrap()
            .save_setting("provider-accounts", "not-json")
            .unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        data.update(cx, |data, cx| {
            data.signin = Some(SignIn {
                kind: Kind::Codex,
                profile: data.profile(&account.id),
                cancel: cancel.clone(),
                complete: false,
                error: None,
                adding: Some(account.clone()),
            });
            data.finish_add_account(Kind::Codex, account.clone(), cancel, cx);
        });
        cx.run_until_parked();
        assert!(
            !profile_dir.exists(),
            "credentials must be removed on save error"
        );
        data.read_with(cx, |data, _| {
            assert!(!data.exists(Kind::Codex, &account.id));
            assert!(data.error().is_some());
            assert!(
                data.usage_state(Kind::Codex, &account.id, None).is_none(),
                "invalidate must be skipped on failed add"
            );
            assert!(
                data.signin
                    .as_ref()
                    .is_some_and(|s| !s.complete && s.error.is_some())
            );
        });
    }

    /// A signed-in new account whose save to the book has been started.
    fn add_account_in_flight(
        cx: &mut gpui::TestAppContext,
    ) -> (TempDir, Database, Entity<AccountData>, Account) {
        let dir = TempDir::new();
        let store = Database::new(
            monocode_core::store::Store::open(&dir.path().join("monocode.db")).unwrap(),
        );
        cx.update(|cx| install(store.clone(), cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let account = Account {
            id: "cancelled-account".into(),
            provider: "codex".into(),
            label: "Cancelled".into(),
        };
        data.update(cx, |data, cx| {
            let cancel = Arc::new(AtomicBool::new(false));
            data.signin = Some(SignIn {
                kind: Kind::Codex,
                profile: data.profile(&account.id),
                cancel: cancel.clone(),
                complete: false,
                error: None,
                adding: Some(account.clone()),
            });
            data.finish_add_account(Kind::Codex, account.clone(), cancel, cx);
        });
        (dir, store, data, account)
    }

    fn assert_not_added(
        cx: &mut gpui::TestAppContext,
        store: &Database,
        data: &Entity<AccountData>,
        account: &Account,
    ) {
        data.read_with(cx, |data, _| {
            assert!(!data.exists(Kind::Codex, &account.id));
            assert!(!data.working());
        });
        assert!(
            !locked(store)
                .unwrap()
                .provider_accounts()
                .unwrap()
                .exists(Kind::Codex, &account.id),
            "a cancelled sign-in must not leave an account without credentials"
        );
    }

    #[gpui::test]
    fn cancelling_while_an_added_account_is_saved_leaves_the_book_unchanged(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, store, data, account) = add_account_in_flight(cx);
        data.update(cx, |data, cx| data.cancel_auth(cx));
        cx.run_until_parked();
        assert_not_added(cx, &store, &data, &account);
    }

    #[gpui::test]
    fn cancelling_after_an_added_account_was_saved_removes_it_again(cx: &mut gpui::TestAppContext) {
        let (_dir, store, data, account) = add_account_in_flight(cx);
        while cx.dispatcher.tick(true) {}
        assert!(
            locked(&store)
                .unwrap()
                .provider_accounts()
                .unwrap()
                .exists(Kind::Codex, &account.id),
            "the save finished before the cancel"
        );
        data.update(cx, |data, cx| data.cancel_auth(cx));
        cx.run_until_parked();
        assert_not_added(cx, &store, &data, &account);
    }

    #[gpui::test]
    fn cancelled_add_completion_does_not_clobber_next_signin_or_error_state(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, store, data, account_a) = add_account_in_flight(cx);
        let updated = Arc::new(AtomicUsize::new(0));
        let updated_count = updated.clone();
        cx.update(|cx| {
            cx.subscribe(&data, move |_, event: &AccountEvent, _| {
                if matches!(event, AccountEvent::Updated) {
                    updated_count.fetch_add(1, Ordering::SeqCst);
                }
            })
            .detach();
        });

        // 1. Cancel A before its background save runs, then start adding B.
        let account_b = Account {
            id: "account-next-b".into(),
            provider: "codex".into(),
            label: "Next B".into(),
        };
        data.update(cx, |data, cx| {
            data.cancel_auth(cx);
            assert!(data.start_auth(Kind::Codex, &account_b.id, Some(account_b.clone()), cx));
        });
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(
                data.working(),
                "cancelled pre-save completion must not clear the next sign-in's working lock"
            );
            assert!(data.error().is_none());
            assert!(!data.exists(Kind::Codex, &account_a.id));
            let signin = data.signin.as_ref().expect("next sign-in must stay active");
            assert_eq!(signin.profile.id, account_b.id);
            assert!(!signin.complete);
            assert!(signin.error.is_none());
        });

        // 2. Finish saving C in the background, cancel C, and immediately start adding D.
        let account_c = Account {
            id: "account-cancelled-c".into(),
            provider: "codex".into(),
            label: "Cancelled C".into(),
        };
        let account_d = Account {
            id: "account-next-d".into(),
            provider: "codex".into(),
            label: "Next D".into(),
        };
        data.update(cx, |data, cx| {
            data.cancel_auth(cx);
            let cancel = Arc::new(AtomicBool::new(false));
            data.signin = Some(SignIn {
                kind: Kind::Codex,
                profile: data.profile(&account_c.id),
                cancel: cancel.clone(),
                complete: false,
                error: None,
                adding: Some(account_c.clone()),
            });
            data.finish_add_account(Kind::Codex, account_c.clone(), cancel, cx);
        });
        while cx.dispatcher.tick(true) {}
        assert!(
            locked(&store)
                .unwrap()
                .provider_accounts()
                .unwrap()
                .exists(Kind::Codex, &account_c.id),
            "C finished saving before cancel"
        );
        let updated_before_c_cancel = updated.load(Ordering::SeqCst);
        data.update(cx, |data, cx| {
            data.cancel_auth(cx);
            assert!(data.start_auth(Kind::Codex, &account_d.id, Some(account_d.clone()), cx));
        });
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(
                data.working(),
                "cancelled post-save rollback must not clear the next sign-in's working lock"
            );
            assert!(data.error().is_none());
            assert!(!data.exists(Kind::Codex, &account_c.id));
            let signin = data.signin.as_ref().expect("sign-in D must stay active");
            assert_eq!(signin.profile.id, account_d.id);
            assert!(!signin.complete);
            assert!(signin.error.is_none());
        });
        assert_eq!(
            updated.load(Ordering::SeqCst),
            updated_before_c_cancel,
            "rolling back a cancelled add must not emit Updated and dismiss an active editor"
        );
        assert!(
            !locked(&store)
                .unwrap()
                .provider_accounts()
                .unwrap()
                .exists(Kind::Codex, &account_c.id),
            "cancelled post-save add C must still be rolled back while D is signing in"
        );

        // Let D finish saving and verify it lands cleanly.
        data.update(cx, |data, cx| {
            let cancel = data.signin.as_ref().unwrap().cancel.clone();
            data.finish_add_account(Kind::Codex, account_d.clone(), cancel, cx);
        });
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(!data.working());
            assert!(data.exists(Kind::Codex, &account_d.id));
            assert!(!data.exists(Kind::Codex, &account_c.id));
            assert!(
                data.signin
                    .as_ref()
                    .is_some_and(|s| s.complete && s.error.is_none())
            );
        });
        assert!(
            locked(&store)
                .unwrap()
                .provider_accounts()
                .unwrap()
                .exists(Kind::Codex, &account_d.id)
        );

        // 3. Corrupt the store so E's save fails in the background, then cancel E.
        locked(&store)
            .unwrap()
            .save_setting("provider-accounts", "not-json")
            .unwrap();
        let account_e = Account {
            id: "account-cancelled-err-e".into(),
            provider: "codex".into(),
            label: "Cancelled Err E".into(),
        };
        data.update(cx, |data, cx| {
            data.cancel_auth(cx);
            let cancel = Arc::new(AtomicBool::new(false));
            data.signin = Some(SignIn {
                kind: Kind::Codex,
                profile: data.profile(&account_e.id),
                cancel: cancel.clone(),
                complete: false,
                error: None,
                adding: Some(account_e.clone()),
            });
            data.finish_add_account(Kind::Codex, account_e.clone(), cancel, cx);
        });
        while cx.dispatcher.tick(true) {}
        data.update(cx, |data, cx| data.cancel_auth(cx));
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(!data.working());
            assert!(
                data.error().is_none(),
                "a cancelled add-account whose save fails must not surface an error banner"
            );
            assert!(data.signin.is_none());
        });

        // 4. Same failed save for F, cancelled and immediately followed by starting G.
        let account_f = Account {
            id: "account-cancelled-err-f".into(),
            provider: "codex".into(),
            label: "Cancelled Err F".into(),
        };
        let account_g = Account {
            id: "account-next-g".into(),
            provider: "codex".into(),
            label: "Next G".into(),
        };
        data.update(cx, |data, cx| {
            let cancel = Arc::new(AtomicBool::new(false));
            data.signin = Some(SignIn {
                kind: Kind::Codex,
                profile: data.profile(&account_f.id),
                cancel: cancel.clone(),
                complete: false,
                error: None,
                adding: Some(account_f.clone()),
            });
            data.finish_add_account(Kind::Codex, account_f.clone(), cancel, cx);
        });
        while cx.dispatcher.tick(true) {}
        data.update(cx, |data, cx| {
            data.cancel_auth(cx);
            assert!(data.start_auth(Kind::Codex, &account_g.id, Some(account_g.clone()), cx));
        });
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(
                data.working(),
                "failed cancelled add must not clear the next sign-in's working lock"
            );
            assert!(
                data.error().is_none(),
                "failed cancelled add must not overwrite AccountData::error"
            );
            let signin = data.signin.as_ref().expect("sign-in G must stay active");
            assert_eq!(signin.profile.id, account_g.id);
            assert!(!signin.complete);
            assert!(
                signin.error.is_none(),
                "failed cancelled add must not mark the next sign-in as failed"
            );
        });
    }

    #[gpui::test]
    fn idle_usage_clock_does_not_notify_without_changes_and_prunes_unwatched_keys(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| install(store, cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let notifies = Arc::new(AtomicUsize::new(0));
        let count = notifies.clone();
        cx.update(|cx| {
            cx.observe(&data, move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
            })
            .detach();
        });
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetch_count = fetches.clone();
        data.update(cx, |data, cx| {
            data.set_usage_fetcher(Arc::new(move |_, _, _| {
                fetch_count.fetch_add(1, Ordering::SeqCst);
                Ok(Snapshot::default())
            }));
            // Unwatched fetch (e.g. from Settings Providers page)
            data.refresh_account(Kind::Claude, accounts::DEFAULT, None, true, cx);
        });
        cx.run_until_parked();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        let after_initial = notifies.load(Ordering::SeqCst);
        data.update(cx, |data, cx| {
            data.tick_visible(cx);
        });
        assert_eq!(
            notifies.load(Ordering::SeqCst),
            after_initial,
            "30s clock tick with unchanged state must not notify"
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Advance past UNWATCHED_TTL: unwatched key is pruned.
        cx.executor()
            .advance_clock(UNWATCHED_TTL + Duration::from_secs(1));
        data.update(cx, |data, cx| {
            data.tick_visible(cx);
        });
        data.read_with(cx, |data, _| {
            assert!(
                data.usage_state(Kind::Claude, accounts::DEFAULT, None)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    fn watched_keys_stay_alive_and_refresh_on_clock_while_ui_edits_do_not_notify_data(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| install(store, cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let ui = cx.update(|cx| ui(cx).unwrap());
        let data_notifies = Arc::new(AtomicUsize::new(0));
        let count = data_notifies.clone();
        cx.update(|cx| {
            cx.observe(&data, move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
            })
            .detach();
        });
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetch_count = fetches.clone();
        let watch = data.update(cx, |data, cx| {
            data.set_usage_fetcher(Arc::new(move |_, _, _| {
                fetch_count.fetch_add(1, Ordering::SeqCst);
                Ok(Snapshot::default())
            }));
            let watch = data.watch_key(Key::new(Kind::Codex, Profile::default(), None), cx);
            data.refresh_account(Kind::Codex, accounts::DEFAULT, None, true, cx);
            watch
        });
        cx.run_until_parked();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // UI-only changes (picker movement) notify UI but not AccountData observers.
        let before_ui = data_notifies.load(Ordering::SeqCst);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| crate::usage_footer::UsageFooter::new(Kind::Codex, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |_, window, cx| {
                ui.update(cx, |ui, cx| {
                    ui.open_picker(Kind::Codex, accounts::DEFAULT, "/p", None, window, cx);
                });
            })
            .unwrap();
        assert_eq!(data_notifies.load(Ordering::SeqCst), before_ui);

        // Watched key survives past REFRESH_INTERVAL and refreshes automatically on the clock.
        cx.executor().advance_clock(Duration::from_secs(899));
        cx.run_until_parked();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        cx.executor().advance_clock(Duration::from_secs(31));
        cx.run_until_parked();
        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        drop(watch);
    }

    #[gpui::test]
    fn a_failed_fetch_with_nothing_to_show_retries_soon_and_backs_off(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| install(store, cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetch_count = fetches.clone();
        // Two passing failures, then the CLI answers.
        let watch = data.update(cx, |data, cx| {
            data.set_usage_fetcher(Arc::new(move |_, _, _| {
                if fetch_count.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(FetchError::failed("Antigravity usage request timed out."))
                } else {
                    Ok(Snapshot::default())
                }
            }));
            let watch = data.watch_key(Key::new(Kind::Antigravity, Profile::default(), None), cx);
            data.refresh_account(Kind::Antigravity, accounts::DEFAULT, None, true, cx);
            watch
        });
        cx.run_until_parked();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        let tick = |cx: &mut gpui::TestAppContext, secs| {
            cx.executor().advance_clock(Duration::from_secs(secs));
            data.update(cx, |data, cx| {
                data.tick_visible(cx);
            });
            cx.run_until_parked();
        };
        tick(cx, 30);
        assert_eq!(fetches.load(Ordering::SeqCst), 2, "first retry after 30s");
        tick(cx, 30);
        assert_eq!(fetches.load(Ordering::SeqCst), 2, "the second waits 60s");
        tick(cx, 30);
        assert_eq!(fetches.load(Ordering::SeqCst), 3);
        data.read_with(cx, |data, _| {
            let state = data
                .usage_state(Kind::Antigravity, accounts::DEFAULT, None)
                .unwrap();
            assert!(state.snapshot.is_some() && state.error.is_none());
            assert_eq!(state.failures, 0);
        });
        // A shown snapshot refreshes on the normal interval again.
        tick(cx, 30);
        assert_eq!(fetches.load(Ordering::SeqCst), 3);
        drop(watch);

        // No subscription is an answer, not a passing failure.
        let mut cached = Cached::default();
        cached.complete(Err(FetchError::unavailable("No usage.")));
        assert_eq!(cached.retry_after(), None);
        let mut cached = Cached::default();
        cached.complete(Err(FetchError::failed("busy")));
        assert_eq!(cached.retry_after(), Some(FAILED_RETRY));
        for _ in 0..10 {
            cached.complete(Err(FetchError::failed("busy")));
        }
        assert_eq!(cached.retry_after(), Some(Snapshot::REFRESH_INTERVAL));
    }

    #[gpui::test]
    fn choose_emits_select_only_after_save_succeeds_and_not_on_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = TempDir::new();
        let db_path = dir.path().join("monocode.db");
        let work = {
            let store = monocode_core::store::Store::open(&db_path).unwrap();
            let mut book = Book::default();
            let work = book.add(Kind::Codex, "Work").unwrap();
            store.save_provider_accounts(&book).unwrap();
            work
        };
        let store = Database::new(monocode_core::store::Store::open(&db_path).unwrap());
        cx.update(|cx| install(store.clone(), cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let selected = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let selected_ref = selected.clone();
        cx.update(|cx| {
            cx.subscribe(&data, move |_, event: &AccountEvent, _| {
                if let AccountEvent::Select { id, .. } = event {
                    selected_ref.lock().unwrap().push(id.clone());
                }
            })
            .detach();
        });

        // Corrupt provider-accounts so save fails.
        locked(&store)
            .unwrap()
            .save_setting("provider-accounts", "not-json")
            .unwrap();
        data.update(cx, |data, cx| {
            data.choose(Kind::Codex, work.id.clone(), "/p".into(), Some(1), cx);
        });
        assert!(selected.lock().unwrap().is_empty());
        cx.run_until_parked();
        assert!(
            selected.lock().unwrap().is_empty(),
            "failed save must not emit Select"
        );
        data.read_with(cx, |data, _| assert!(data.error().is_some()));

        // Restore valid store and choose again: Select emits only after save completes.
        let mut book = Book::default();
        book.accounts.push(work.clone());
        locked(&store)
            .unwrap()
            .save_provider_accounts(&book)
            .unwrap();
        data.update(cx, |data, cx| {
            data.choose(Kind::Codex, work.id.clone(), "/p".into(), Some(1), cx);
        });
        assert!(
            selected.lock().unwrap().is_empty(),
            "Select must wait for background save"
        );
        cx.run_until_parked();
        assert_eq!(*selected.lock().unwrap(), vec![work.id]);
    }

    #[gpui::test]
    fn removing_an_account_announces_it_once(cx: &mut gpui::TestAppContext) {
        let dir = TempDir::new();
        let db_path = dir.path().join("monocode.db");
        let account = {
            let store = monocode_core::store::Store::open(&db_path).unwrap();
            let mut book = Book::default();
            let account = book.add(Kind::Codex, "Work").unwrap();
            store.save_provider_accounts(&book).unwrap();
            account
        };
        let store = Database::new(monocode_core::store::Store::open(&db_path).unwrap());
        cx.update(|cx| install(store.clone(), cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let removing = Arc::new(AtomicUsize::new(0));
        let count = removing.clone();
        cx.update(|cx| {
            cx.subscribe(&data, move |_, event: &AccountEvent, _| {
                if matches!(event, AccountEvent::Removing(..)) {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            })
            .detach();
        });
        data.update(cx, |data, cx| data.remove_account(account.clone(), cx));
        cx.run_until_parked();
        assert_eq!(removing.load(Ordering::SeqCst), 1);
        data.read_with(cx, |data, _| {
            assert!(!data.exists(Kind::Codex, &account.id))
        });
        assert!(
            !locked(&store)
                .unwrap()
                .provider_accounts()
                .unwrap()
                .exists(Kind::Codex, &account.id)
        );
    }

    #[gpui::test]
    fn removed_account_is_not_refetched_or_stuck_in_fetching(cx: &mut gpui::TestAppContext) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| install(store.clone(), cx));
        let data = cx.update(|cx| get(cx).unwrap());
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetch_count = fetches.clone();
        let removed = data.update(cx, |data, cx| {
            data.set_usage_fetcher(Arc::new(move |_, _, _| {
                fetch_count.fetch_add(1, Ordering::SeqCst);
                Ok(Snapshot::default())
            }));
            let acc = data.add_test_account(Kind::Codex, "Temp");
            data.refresh_account(Kind::Codex, &acc.id, None, true, cx);
            acc
        });
        cx.run_until_parked();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Remove the account from the book, then ask to refresh and tick the clock.
        data.update(cx, |data, cx| {
            data.apply_loaded_book(Book::default(), None, cx);
            data.refresh_account(Kind::Codex, &removed.id, None, true, cx);
            data.tick_visible(cx);
        });
        cx.run_until_parked();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        data.read_with(cx, |data, _| {
            assert!(data.usage_state(Kind::Codex, &removed.id, None).is_none());
            assert_eq!(
                data.status(Kind::Codex, &removed.id).label,
                "Account removed"
            );
        });
    }

    #[test]
    fn window_presentation_is_reset_aware_and_consistent_in_remaining_mode() {
        let w = usage::Window {
            used_percent: 95.,
            minutes: 300,
            resets_at: Some(1_000),
        };
        let expired_used = WindowPresentation::new(&w, 1_000, false);
        assert_eq!(expired_used.used, 0.);
        assert_eq!(expired_used.shown, 0.);
        assert_eq!(expired_used.fraction(), 0.);
        assert!(!expired_used.full);

        let expired_remaining = WindowPresentation::new(&w, 1_000, true);
        assert_eq!(expired_remaining.used, 0.);
        assert_eq!(expired_remaining.shown, 100.);
        assert_eq!(expired_remaining.fraction(), 1.);

        let active_remaining = WindowPresentation::new(&w, 999, true);
        assert_eq!(active_remaining.used, 95.);
        assert_eq!(active_remaining.shown, 5.);
        assert!((active_remaining.fraction() - 0.05).abs() < 1e-6);
        assert_eq!(active_remaining.short_label(), "5% left");
    }

    #[gpui::test]
    fn visible_usage_clock_idles_when_unused_and_wakes_on_watch_or_refresh(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| install(store, cx));
        let data = cx.update(|cx| get(cx).unwrap());
        // Open a bare visible window (no UsageFooter) so Rule::Visible jobs can run.
        let _window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| cx.new(|_| gpui::Empty))
                .unwrap()
        });
        cx.run_until_parked();

        // First 30 s beat sees nothing watched or cached and goes idle.
        cx.executor().advance_clock(USAGE_CLOCK_INTERVAL);
        cx.run_until_parked();
        let after_first = data.read_with(cx, |data, _| data.visible_ticks);
        assert_eq!(after_first, 1);

        cx.executor().advance_clock(USAGE_CLOCK_INTERVAL * 5);
        cx.run_until_parked();
        assert_eq!(
            data.read_with(cx, |data, _| data.visible_ticks),
            after_first,
            "idle usage clock must not wake every 30 s when nothing is watched or cached"
        );

        let fetches = Arc::new(AtomicUsize::new(0));
        let fetch_count = fetches.clone();
        let codex_key = Key::new(Kind::Codex, Profile::default(), None);
        let watch = data.update(cx, |data, cx| {
            data.set_usage_fetcher(Arc::new(move |_, _, _| {
                fetch_count.fetch_add(1, Ordering::SeqCst);
                Ok(Snapshot::default())
            }));
            data.watch_key(codex_key.clone(), cx)
        });
        cx.run_until_parked();
        let after_watch = data.read_with(cx, |data, _| data.visible_ticks);
        assert!(
            after_watch > after_first,
            "watching a key wakes the idle usage clock"
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        cx.executor().advance_clock(USAGE_CLOCK_INTERVAL);
        cx.run_until_parked();
        let after_cadence = data.read_with(cx, |data, _| data.visible_ticks);
        assert!(
            after_cadence > after_watch,
            "watched key keeps the 30 s usage clock ticking"
        );

        // Dropping the watch keeps the clock alive only until the unwatched entry expires.
        drop(watch);
        cx.executor()
            .advance_clock(UNWATCHED_TTL + USAGE_CLOCK_INTERVAL);
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(
                data.usage_state(Kind::Codex, accounts::DEFAULT, None)
                    .is_none(),
                "unwatched entry is pruned once UNWATCHED_TTL passes"
            );
        });
        let after_prune = data.read_with(cx, |data, _| data.visible_ticks);
        cx.executor().advance_clock(USAGE_CLOCK_INTERVAL * 5);
        cx.run_until_parked();
        assert_eq!(
            data.read_with(cx, |data, _| data.visible_ticks),
            after_prune,
            "usage clock returns to idle once watches and cached entries are empty"
        );

        // An unwatched refresh while idle wakes the clock so UNWATCHED_TTL pruning still runs.
        data.update(cx, |data, cx| {
            data.refresh_account(Kind::Claude, accounts::DEFAULT, None, true, cx);
        });
        cx.run_until_parked();
        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        cx.executor()
            .advance_clock(UNWATCHED_TTL + USAGE_CLOCK_INTERVAL);
        cx.run_until_parked();
        data.read_with(cx, |data, _| {
            assert!(
                data.usage_state(Kind::Claude, accounts::DEFAULT, None)
                    .is_none(),
                "unwatched refresh entry is pruned after waking the idle clock"
            );
        });
        let after_unwatched_prune = data.read_with(cx, |data, _| data.visible_ticks);
        cx.executor().advance_clock(USAGE_CLOCK_INTERVAL * 5);
        cx.run_until_parked();
        assert_eq!(
            data.read_with(cx, |data, _| data.visible_ticks),
            after_unwatched_prune,
            "usage clock returns to idle after pruning the unwatched refresh entry"
        );
    }
}
