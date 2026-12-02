//! Shared provider accounts, identities and per-account subscription snapshots.
mod masked;
pub(crate) mod resets;
mod signin;
pub(crate) mod ui;
use crate::{
    input::{self, Input},
    runtime::{Database, locked},
};
use gpui::{
    App, Context, Entity, EventEmitter, Focusable, Global, Subscription, Window, prelude::*,
};
use monocode_core::{
    accounts::{self, Account, AuthAction, Book, Profile},
    provider::Kind,
    usage::{self, FetchError, Snapshot},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const USAGE_CLOCK_INTERVAL: Duration = Duration::from_secs(30);
const UNWATCHED_TTL: Duration = Duration::from_secs(1800);
const IDENTITY_RETRY_BACKOFF: Duration = Duration::from_secs(30);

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

fn load_from_store(store: &Database) -> (Option<PathBuf>, Book, Option<String>) {
    match locked(store) {
        Ok(s) => {
            let dir = s.data_dir().map(Path::to_path_buf);
            match s.provider_accounts() {
                Ok(book) => (dir, book, None),
                Err(err) => (dir, Book::default(), Some(err)),
            }
        }
        Err(err) => (None, Book::default(), Some(err)),
    }
}

pub(crate) fn install(store: Database, cx: &mut App) {
    if cx.try_global::<Shared>().is_some() {
        return;
    }
    let (root, book, load_error) = load_from_store(&store);
    #[cfg(test)]
    let root = root.or_else(|| {
        load_error.is_none().then(|| {
            std::env::temp_dir().join(format!(
                "monocode-test-accounts-{}",
                monocode_core::util::ids::new_id()
            ))
        })
    });
    let data = cx.new(|cx| {
        #[cfg(test)]
        let mut entity =
            AccountData::new_with_fetchers(root, book, load_error, store, None, None, cx);
        #[cfg(not(test))]
        let mut entity = AccountData::new(root, book, load_error, store, cx);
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
}
impl Cached {
    pub(crate) fn complete(&mut self, result: Result<Snapshot, FetchError>) {
        self.fetching = false;
        match result {
            Ok(snapshot) => {
                self.snapshot = Some(snapshot);
                self.error = None;
            }
            Err(error) => {
                if error.unavailable {
                    self.snapshot = None;
                }
                self.error = Some(error);
            }
        }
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

#[derive(Clone)]
pub(crate) enum AccountEvent {
    Updated,
    AuthStarted,
    PickerDismiss,
    Manage,
    Authenticated(Kind, String),
    Removing(Kind, String),
    Select {
        kind: Kind,
        id: String,
        project: String,
        session: Option<i64>,
    },
}

/// Emitted on the shared limited-conversation clock only while at least one
/// conversation has an active usage limit.
#[derive(Clone, Copy)]
pub(crate) struct UsageTick;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Surface {
    Settings,
    InlineSettings,
    Footer,
}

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

/// Keeps the shared limited-conversation clock active while a conversation is
/// rate-limited.
pub(crate) struct LimitedWatch {
    count: Arc<AtomicUsize>,
}
impl Drop for LimitedWatch {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct SignIn {
    pub(super) kind: Kind,
    pub(super) profile: Profile,
    pub(super) surface: Surface,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) complete: bool,
    pub(super) error: Option<String>,
    pub(super) adding: Option<Account>,
    pub(super) started: Instant,
}

pub(crate) struct AccountData {
    pub(super) book: Book,
    lists: HashMap<Kind, Arc<[Account]>>,
    pub(super) root: Option<PathBuf>,
    pub(super) usage: HashMap<Key, Cached>,
    watches: HashMap<Key, Arc<AtomicUsize>>,
    watched_stamps: HashMap<Key, TimeStamp>,
    limited_count: Arc<AtomicUsize>,
    limited_job: Option<crate::schedule::JobId>,
    pub(super) reset_actions: HashMap<Key, resets::ResetAction>,
    pub(super) identities: HashMap<(Kind, String), accounts::Identity>,
    identity_loading: HashSet<(Kind, String)>,
    identity_retry_after: HashMap<(Kind, String), Instant>,
    identity_generation: HashMap<(Kind, String), u64>,
    store: Database,
    load_error: Option<String>,
    pub(super) error: Option<String>,
    pub(super) working: bool,
    pub(super) signin: Option<SignIn>,
    usage_fetcher: Option<UsageFetcher>,
    identity_fetcher: Option<IdentityFetcher>,
    #[cfg(test)]
    pub(crate) provider_loads: usize,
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
        crate::schedule::every(
            cx,
            USAGE_CLOCK_INTERVAL,
            crate::schedule::Rule::Visible,
            |this: &mut Self, _, cx| {
                this.tick_visible(cx);
                crate::schedule::Next::Every
            },
        );
        let limited_count = Arc::new(AtomicUsize::new(0));
        let limited_job = Some(crate::schedule::every(
            cx,
            USAGE_CLOCK_INTERVAL,
            crate::schedule::Rule::Always,
            |this: &mut Self, _, cx| {
                if this.limited_count.load(Ordering::Relaxed) == 0 {
                    return crate::schedule::Next::Idle;
                }
                cx.emit(UsageTick);
                crate::schedule::Next::Every
            },
        ));
        let mut this = Self {
            book,
            lists: HashMap::new(),
            root,
            usage: HashMap::new(),
            watches: HashMap::new(),
            watched_stamps: HashMap::new(),
            limited_count,
            limited_job,
            reset_actions: HashMap::new(),
            identities: HashMap::new(),
            identity_loading: HashSet::new(),
            identity_retry_after: HashMap::new(),
            identity_generation: HashMap::new(),
            store,
            load_error,
            error: None,
            working: false,
            signin: None,
            usage_fetcher,
            identity_fetcher,
            #[cfg(test)]
            provider_loads: 0,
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

    fn apply_loaded_book(&mut self, book: Book, cx: &mut Context<Self>) {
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
            cx.emit(AccountEvent::Removing(kind, id));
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

    fn tick_visible(&mut self, cx: &mut Context<Self>) {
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
    }

    pub(crate) fn watch_key(&mut self, key: Key) -> UsageWatch {
        let count = self
            .watches
            .entry(key)
            .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
            .clone();
        count.fetch_add(1, Ordering::Relaxed);
        self.refresh_watched_stamps();
        UsageWatch { count }
    }

    pub(crate) fn watch_limited(&self, cx: &mut App) -> LimitedWatch {
        let prev = self.limited_count.fetch_add(1, Ordering::Relaxed);
        if prev == 0
            && let Some(job) = self.limited_job
        {
            crate::schedule::wake(job, cx);
        }
        LimitedWatch {
            count: self.limited_count.clone(),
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

    pub(crate) fn has_modal_auth(&self) -> bool {
        self.signin
            .as_ref()
            .is_some_and(|s| s.surface == Surface::Settings)
    }

    pub(crate) fn has_footer_auth(&self, kind: Kind, id: &str) -> bool {
        self.footer_signin(kind, id).is_some()
    }

    pub(super) fn footer_signin(&self, kind: Kind, id: &str) -> Option<&SignIn> {
        self.signin.as_ref().filter(|s| {
            s.surface == Surface::Footer
                && s.kind == kind
                && s.profile.id == id
                && s.adding.is_none()
        })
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
        if room(selected)? > 20. {
            return None;
        }
        self.accounts(kind)
            .iter()
            .filter(|a| a.id != selected)
            .filter_map(|a| {
                let n = room(&a.id)?;
                (n > 20.).then_some((a.clone(), n))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(a, _)| a)
    }

    pub(crate) fn status(&self, kind: Kind, id: &str) -> Status {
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
            if headroom <= 20. {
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
        if !force
            && !Snapshot::refresh_due(
                state.snapshot.as_ref(),
                state
                    .attempted
                    .map(|at| now_inst.saturating_duration_since(at)),
                now_ms,
            )
        {
            return;
        }
        state.fetching = true;
        state.attempted = Some(now_inst);
        let generation = state.generation;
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
                    return;
                }
                let state = this.usage.entry(key.clone()).or_default();
                if state.generation != generation {
                    return;
                }
                let queued = std::mem::take(&mut state.queued);
                let refreshed = result.is_ok();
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
        let work = cx
            .background_executor()
            .spawn(async move { load_from_store(&store) });
        cx.spawn(async move |this, cx| {
            let (dir, book, err) = work.await;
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
                        this.apply_loaded_book(book, cx);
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
        let work = cx.background_executor().spawn(async move {
            let store = locked(&store)?;
            let mut book = store.provider_accounts()?;
            edit(&mut book)?;
            store.save_provider_accounts(&book)?;
            Ok::<_, String>(book)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.working = false;
                match result {
                    Ok(book) => {
                        let added: Vec<_> = book
                            .accounts
                            .iter()
                            .filter(|a| !this.book.exists(Kind::from_id(&a.provider), &a.id))
                            .cloned()
                            .collect();
                        this.apply_loaded_book(book, cx);
                        for account in added {
                            this.invalidate(Kind::from_id(&account.provider), &account.id, cx);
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
        self.mutate_book(move |book| book.select(kind, &chosen_project, &chosen), cx);
        cx.emit(AccountEvent::Select {
            kind,
            id,
            project,
            session,
        });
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
        self.mutate_book(move |book| book.rename(kind, &id, &label), cx);
    }

    pub(crate) fn begin_auth(
        &mut self,
        kind: Kind,
        id: &str,
        adding: Option<Account>,
        cx: &mut Context<Self>,
    ) {
        self.start_auth(kind, id, adding, Surface::Settings, cx);
    }

    pub(crate) fn begin_footer_auth(&mut self, kind: Kind, id: &str, cx: &mut Context<Self>) {
        self.start_auth(kind, id, None, Surface::Footer, cx);
    }

    pub(crate) fn start_auth(
        &mut self,
        kind: Kind,
        id: &str,
        adding: Option<Account>,
        surface: Surface,
        cx: &mut Context<Self>,
    ) {
        if self.working
            || self
                .signin
                .as_ref()
                .is_some_and(|s| !s.complete && s.error.is_none())
        {
            return;
        }
        if adding.is_some() && self.load_error.is_some() {
            self.error = self.load_error.clone();
            cx.notify();
            return;
        }
        let surface = if surface == Surface::Settings && adding.is_some() {
            Surface::InlineSettings
        } else {
            surface
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let request = cancel.clone();
        if surface != Surface::Footer || adding.is_some() {
            self.working = true;
        }
        self.error = None;
        let profile = self.profile(id);
        self.signin = Some(SignIn {
            kind,
            profile: profile.clone(),
            surface,
            cancel: cancel.clone(),
            complete: false,
            error: None,
            adding,
            started: Instant::now(),
        });
        if self.has_modal_auth() {
            cx.emit(AccountEvent::AuthStarted);
        }
        let work = cx.background_executor().spawn(async move {
            let result = accounts::authenticate(kind, &profile, AuthAction::SignIn, cancel);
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
                        if signin.surface != Surface::Footer || signin.adding.is_some() {
                            this.working = false;
                        }
                        signin.error = Some(error.clone());
                        if signin.adding.is_some() {
                            this.error = Some(error);
                        }
                        cx.notify();
                    }
                    Ok(()) => {
                        if let Some(account) = signin.adding.clone() {
                            this.finish_add_account(kind, account, request, cx);
                        } else {
                            if signin.surface != Surface::Footer {
                                this.working = false;
                            }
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
        let id = account.id.clone();
        let work = cx.background_executor().spawn(async move {
            let save = (|| {
                let store = locked(&store)?;
                let mut book = store.provider_accounts()?;
                if !book.exists(kind, &account.id) {
                    book.accounts.push(account);
                }
                store.save_provider_accounts(&book)?;
                Ok::<_, String>(book)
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
                this.working = false;
                let still_active = this.signin.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.cancel, &request) && !s.cancel.load(Ordering::Relaxed)
                });
                match result {
                    Ok(book) => {
                        this.apply_loaded_book(book, cx);
                        if still_active && let Some(signin) = &mut this.signin {
                            signin.complete = true;
                            signin.adding = None;
                            signin.error = None;
                        }
                        this.invalidate(kind, &id, cx);
                        cx.emit(AccountEvent::Updated);
                        cx.emit(AccountEvent::Authenticated(kind, id));
                    }
                    Err(error) => {
                        this.error = Some(error.clone());
                        if let Some(signin) = &mut this.signin {
                            signin.complete = false;
                            signin.error = Some(error);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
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
            Ok::<_, String>(book)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.working = false;
                match result {
                    Ok(book) => {
                        this.apply_loaded_book(book, cx);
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
            if !signin.complete {
                self.working = false;
                if signin.adding.is_some() {
                    cx.background_executor()
                        .spawn(async move {
                            accounts::stop_processes(signin.kind, &signin.profile);
                            let _ = signin.profile.remove_credentials(signin.kind);
                        })
                        .detach();
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn app_reactivated(&mut self, cx: &mut Context<Self>) {
        let Some(signin) = &self.signin else {
            return;
        };
        if signin.complete
            || signin.error.is_some()
            || signin.started.elapsed() < Duration::from_secs(2)
        {
            return;
        }
        let attempt = signin.cancel.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |this, cx| {
                let waiting = this.signin.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.cancel, &attempt) && !s.complete && s.error.is_none()
                });
                if waiting {
                    this.cancel_auth(cx);
                }
            });
        })
        .detach();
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
    surface: Surface,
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
    pub mask_emails: bool,
    pub show_remaining: bool,
    revealed: HashSet<(Kind, String)>,
    dialog_focus: gpui::FocusHandle,
    dialog_presented: bool,
    previous_focus: Option<gpui::FocusHandle>,
    picker_focus: gpui::FocusHandle,
    picker: Option<Picker>,
    _data_observation: Subscription,
    _data_events: Subscription,
}
impl EventEmitter<AccountEvent> for Accounts {}

impl Accounts {
    #[cfg(test)]
    fn new(root: PathBuf, book: Book, store: Database, cx: &mut Context<Self>) -> Self {
        let data = cx.new(|cx| AccountData::new(Some(root), book, None, store, cx));
        Self::from_data(data, cx)
    }

    fn from_data(data: Entity<AccountData>, cx: &mut Context<Self>) -> Self {
        let data_observation = cx.observe(&data, |this, data, cx| {
            let working = data.read(cx).working;
            if let Some(editor) = &this.editor {
                editor
                    .input
                    .update(cx, |input, _| input.set_read_only(working));
            }
            cx.notify();
        });
        let data_events = cx.subscribe(&data, |this, _, event: &AccountEvent, cx| {
            match event {
                AccountEvent::Updated => this.editor = None,
                AccountEvent::AuthStarted if this.data.read(cx).signin.is_some() => {
                    this.dialog_presented = false;
                }
                _ => {}
            }
            cx.emit(event.clone());
        });
        Self {
            data,
            editor: None,
            mask_emails: true,
            show_remaining: false,
            revealed: HashSet::new(),
            dialog_focus: cx.focus_handle(),
            dialog_presented: false,
            previous_focus: None,
            picker_focus: cx.focus_handle(),
            picker: None,
            _data_observation: data_observation,
            _data_events: data_events,
        }
    }

    pub(crate) fn set_display(
        &mut self,
        mask_emails: bool,
        show_remaining: bool,
        cx: &mut Context<Self>,
    ) {
        if self.mask_emails != mask_emails || self.show_remaining != show_remaining {
            self.mask_emails = mask_emails;
            self.show_remaining = show_remaining;
            cx.notify();
        }
    }

    pub(crate) fn has_modal_auth(&self, cx: &App) -> bool {
        self.data.read(cx).has_modal_auth()
    }

    #[cfg(test)]
    pub(crate) fn has_footer_auth(&self, kind: Kind, id: &str, cx: &App) -> bool {
        self.data.read(cx).has_footer_auth(kind, id)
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
        let surface = self
            .editor
            .as_ref()
            .filter(|_| adding.is_some())
            .map_or(Surface::Settings, |editor| editor.surface);
        self.data.update(cx, |data, cx| {
            data.start_auth(kind, id, adding, surface, cx);
        });
    }

    pub(crate) fn begin_footer_auth(&mut self, kind: Kind, id: &str, cx: &mut Context<Self>) {
        self.data
            .update(cx, |data, cx| data.begin_footer_auth(kind, id, cx));
    }

    #[cfg(test)]
    pub(crate) fn app_reactivated(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |data, cx| data.app_reactivated(cx));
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

    fn picker_key(&mut self, event: &gpui::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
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
            "escape" | "tab" => {
                cx.emit(AccountEvent::PickerDismiss);
                None
            }
            _ => return,
        };
        if let Some((kind, id, project, session)) = selected_id {
            self.choose(kind, id, project, session, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn start_edit(
        &mut self,
        kind: Kind,
        id: Option<String>,
        surface: Surface,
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
            surface,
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
        let surface = editor.surface;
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
                        data.start_auth(kind, &account.id.clone(), Some(account), surface, cx);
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
        state.complete(Err(FetchError {
            message: "Offline".into(),
            unavailable: false,
        }));
        assert_eq!(
            state.snapshot.as_ref().unwrap().windows[0].used_percent,
            40.
        );
        state.complete(Err(FetchError {
            message: "Not signed in".into(),
            unavailable: true,
        }));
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
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(&db_path).unwrap(),
        ));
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
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(&db_path).unwrap(),
        ));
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
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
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
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(&db_path).unwrap(),
        ));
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
                surface: Surface::InlineSettings,
                cancel: cancel.clone(),
                complete: false,
                error: None,
                adding: Some(account.clone()),
                started: Instant::now(),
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

    #[gpui::test]
    fn idle_usage_clock_does_not_notify_without_changes_and_prunes_unwatched_keys(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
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
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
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
            let watch = data.watch_key(Key::new(Kind::Codex, Profile::default(), None));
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
}
