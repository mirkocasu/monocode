//! A paired phone controls the workspace through the app that owns it. The
//! host pairs devices, serves the link and checks every request; the app
//! answers them from its own state. No arbitrary app commands are exposed.
use super::catalog::{recent_sessions, session_page, Catalog, WorkspaceCatalog};
use super::notify::{self, Notice};
use super::presence::{self, Held, Presence, Report};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use monocode_mobile_link::{now, Address, Gate, Identity, WatchSink, PORT, VERSION};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// Methods the app answers. Pairing, leaving and the catalog are the host's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppMethod {
    ConversationRead,
    ConversationOlder,
    ModelsList,
    AccountsUsage,
    SessionConfigure,
    SessionRespondApproval,
    SessionHandoff,
    ProjectChanges,
    ProjectWorktrees,
    ProjectFiles,
    ProjectFile,
    ProjectSearch,
    ProjectFileHighlight,
    ProjectGit,
    ProjectGitAction,
    SessionStart,
    ConversationSend,
    SessionResumeUsage,
    SessionResumeUsageAtReset,
    SessionAnswerQuestion,
    SessionKeepQuestionOpen,
    SessionCancel,
    SessionRename,
    SessionDelete,
    SessionArchive,
    ComposerRead,
    ComposerWrite,
    MonoDocument,
    MonoProfile,
    MonoUpdate,
    MonoReset,
    MonoDelete,
    MonoCreate,
    MonoFile,
    MonoSaveFile,
}

impl AppMethod {
    pub const ALL: [Self; 35] = [
        Self::ConversationRead,
        Self::ConversationOlder,
        Self::ModelsList,
        Self::AccountsUsage,
        Self::SessionConfigure,
        Self::SessionRespondApproval,
        Self::SessionHandoff,
        Self::ProjectChanges,
        Self::ProjectWorktrees,
        Self::ProjectFiles,
        Self::ProjectFile,
        Self::ProjectSearch,
        Self::ProjectFileHighlight,
        Self::ProjectGit,
        Self::ProjectGitAction,
        Self::SessionStart,
        Self::ConversationSend,
        Self::SessionResumeUsage,
        Self::SessionResumeUsageAtReset,
        Self::SessionAnswerQuestion,
        Self::SessionKeepQuestionOpen,
        Self::SessionCancel,
        Self::SessionRename,
        Self::SessionDelete,
        Self::SessionArchive,
        Self::ComposerRead,
        Self::ComposerWrite,
        Self::MonoDocument,
        Self::MonoProfile,
        Self::MonoUpdate,
        Self::MonoReset,
        Self::MonoDelete,
        Self::MonoCreate,
        Self::MonoFile,
        Self::MonoSaveFile,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConversationRead => "conversation.read",
            Self::ConversationOlder => "conversation.older",
            Self::ModelsList => "models.list",
            Self::AccountsUsage => "accounts.usage",
            Self::SessionConfigure => "session.configure",
            Self::SessionRespondApproval => "session.respondApproval",
            Self::SessionHandoff => "session.handoff",
            Self::ProjectChanges => "project.changes",
            Self::ProjectWorktrees => "project.worktrees",
            Self::ProjectFiles => "project.files",
            Self::ProjectFile => "project.file",
            Self::ProjectSearch => "project.search",
            Self::ProjectFileHighlight => "project.fileHighlight",
            Self::ProjectGit => "project.git",
            Self::ProjectGitAction => "project.gitAction",
            Self::SessionStart => "session.start",
            Self::ConversationSend => "conversation.send",
            Self::SessionResumeUsage => "session.resumeUsage",
            Self::SessionResumeUsageAtReset => "session.resumeUsageAtReset",
            Self::SessionAnswerQuestion => "session.answerQuestion",
            Self::SessionKeepQuestionOpen => "session.keepQuestionOpen",
            Self::SessionCancel => "session.cancel",
            Self::SessionRename => "session.rename",
            Self::SessionDelete => "session.delete",
            Self::SessionArchive => "session.archive",
            Self::ComposerRead => "composer.read",
            Self::ComposerWrite => "composer.write",
            Self::MonoDocument => "mono.document",
            Self::MonoProfile => "mono.profile",
            Self::MonoUpdate => "mono.update",
            Self::MonoReset => "mono.reset",
            Self::MonoDelete => "mono.delete",
            Self::MonoCreate => "mono.create",
            Self::MonoFile => "mono.file",
            Self::MonoSaveFile => "mono.saveFile",
        }
    }

    pub fn parse(method: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == method)
    }
}

/// Must stay under `crates/mobile-link/src/transport.rs`'s 30 s handler timeout
/// so the phone hears why rather than hitting the link's generic timeout.
const REPLY_WAIT: Duration = Duration::from_secs(25);
const CATALOG_CACHE_TTL: Duration = Duration::from_secs(2);
const MAX_PENDING: usize = 16;
const MAX_WATCHES_PER_DEVICE: usize = 4;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
    /// Where the phone is notified while its app is closed, once it asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<PushRegistration>,
}

/// A phone's Expo push token and the notification categories it turned off.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushRegistration {
    pub token: String,
    #[serde(default)]
    pub disabled: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    enabled: bool,
    #[serde(default)]
    open_router: bool,
    #[serde(default)]
    remote_address: String,
    #[serde(default)]
    devices: Vec<Device>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            open_router: true,
            remote_address: String::new(),
            devices: Vec::new(),
        }
    }
}

/// What Settings shows about mobile access.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub enabled: bool,
    pub listening: bool,
    pub name: String,
    pub fingerprint: Option<String>,
    pub addresses: Vec<Address>,
    pub devices: Vec<Device>,
    pub open_router: bool,
    pub remote_address: String,
    pub router_status: String,
    /// Why the service could not start, when it could not.
    pub error: Option<String>,
}

/// A pairing code: `url` goes in the QR code and expires at `expires` (seconds).
#[derive(Clone, Debug, PartialEq)]
pub struct Invite {
    pub url: String,
    pub expires: u64,
}

/// A phone request for the app to answer with [`Request::reply`].
pub struct Request {
    /// Scoped to the device, stable when the phone retries the same command.
    pub command_id: String,
    /// The paired device that asked; empty for requests the app makes itself.
    pub device_id: String,
    pub method: AppMethod,
    pub params: Value,
    reply: oneshot::Sender<Result<Value, String>>,
}
impl Request {
    pub fn channel(
        command_id: impl Into<String>,
        method: AppMethod,
        params: Value,
    ) -> (Self, oneshot::Receiver<Result<Value, String>>) {
        let (reply, receive) = oneshot::channel();
        (
            Self {
                command_id: command_id.into(),
                device_id: String::new(),
                method,
                params,
                reply,
            },
            receive,
        )
    }
    pub fn reply(self, result: Result<Value, String>) {
        let _ = self.reply.send(result);
    }
}

/// A phone's pull for the current workspace catalog; answered via [`CatalogRequest::reply`].
pub struct CatalogRequest {
    reply: oneshot::Sender<Result<Catalog, String>>,
}
impl CatalogRequest {
    pub fn channel() -> (Self, oneshot::Receiver<Result<Catalog, String>>) {
        let (reply, receive) = oneshot::channel();
        (Self { reply }, receive)
    }
    pub fn reply(self, result: Result<Catalog, String>) {
        let _ = self.reply.send(result);
    }
}

/// A phone starts following a conversation. The app accepts or refuses it
/// with [`WatchStart::accept`], then sends frames with [`MobileHost::push`]
/// until it receives [`Event::WatchStop`] or a push reports [`Push::Gone`].
pub struct WatchStart {
    pub id: String,
    pub conversation_id: String,
    /// How many of the latest turns to open on.
    pub tail: Option<u64>,
    /// The first turn the phone already has, to carry on from instead.
    pub from: Option<String>,
    /// The phone takes field edits and text suffixes.
    pub incremental: bool,
    accept: oneshot::Sender<Result<(), String>>,
}
impl WatchStart {
    pub fn accept(self, result: Result<(), String>) {
        let _ = self.accept.send(result);
    }
}

pub enum Event {
    Request(Request),
    Catalog(CatalogRequest),
    Watch(WatchStart),
    WatchStop(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Push {
    /// The phone has not taken earlier frames; keep the baseline and retry.
    Busy,
    /// The watch has ended.
    Gone,
}

struct Invitation {
    expires: u64,
}
struct Watcher {
    peer: String,
    sink: WatchSink,
}
struct Inner {
    config: Config,
    identity: Option<Identity>,
    endpoint: Option<quinn::Endpoint>,
    invitations: HashMap<String, Invitation>,
    catalog: Arc<Catalog>,
    catalog_pulled: Option<Instant>,
    watches: HashMap<String, Watcher>,
    router_address: Option<Address>,
    router_status: String,
    router_started: bool,
    error: Option<String>,
    /// Notices kept back while the user is at the Mac.
    presence: Presence,
}

/// What to send when held notices are freed: per phone, the ones it takes, or
/// one summary when a crowd of them waits for it.
fn plan_release(inner: &Inner, released: Vec<Held>) -> Vec<(String, Notice)> {
    let mut plan = Vec::new();
    for push in inner.config.devices.iter().filter_map(|d| d.push.as_ref()) {
        let mine: Vec<&Held> = released
            .iter()
            .filter(|held| !push.disabled.contains(&held.category))
            .collect();
        if mine.len() > presence::DIGEST_AFTER {
            plan.push((push.token.clone(), presence::digest(&mine)));
        } else {
            plan.extend(
                mine.into_iter()
                    .map(|held| (push.token.clone(), held.notice.clone())),
            );
        }
    }
    plan
}

struct PendingGuard<'a>(&'a AtomicUsize);
impl<'a> PendingGuard<'a> {
    fn acquire(counter: &'a AtomicUsize, max: usize) -> Option<Self> {
        let prev = counter.fetch_add(1, Ordering::SeqCst);
        let guard = Self(counter);
        if prev >= max {
            drop(guard);
            None
        } else {
            Some(guard)
        }
    }
}
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct MobileHost {
    inner: Arc<Mutex<Inner>>,
    gate: Gate,
    path: PathBuf,
    events: async_channel::Sender<Event>,
    runtime: Arc<OnceLock<tokio::runtime::Runtime>>,
    /// Serializes keyring access without holding `inner`, which the UI reads.
    identity_load: Arc<Mutex<()>>,
    /// Serializes config reads/writes to disk without holding `inner`.
    save_lock: Arc<Mutex<()>>,
    pending: Arc<AtomicUsize>,
    shut_down: Arc<AtomicBool>,
    catalog_pull: Arc<AtomicBool>,
    router: Arc<super::router::Nudge>,
    /// Signalled when the host drops watches the phone did not close.
    watches_ended: Arc<tokio::sync::Notify>,
}

fn unavailable<T>(_: T) -> String {
    "Mobile service unavailable".into()
}

/// `{"token": "ExponentPushToken[…]", "disabled": [category…]}`, or a null
/// token to stop notifying the phone.
fn push_registration(params: &Value) -> Result<Option<PushRegistration>, String> {
    let token = match &params["token"] {
        Value::Null => return Ok(None),
        Value::String(token) => token,
        _ => return Err("Invalid push token".into()),
    };
    let valid = token.len() <= 256
        && token.ends_with(']')
        && (token.starts_with("ExponentPushToken[") || token.starts_with("ExpoPushToken["));
    if !valid {
        return Err("Invalid push token".into());
    }
    let disabled = params["disabled"]
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .filter(|value| value.len() <= 64)
                .take(16)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(PushRegistration {
        token: token.clone(),
        disabled,
    }))
}

impl MobileHost {
    /// Loads `path` (the desktop's `mobile-access.json`) and starts serving
    /// when mobile access is on. The app reads phone requests from the receiver.
    pub fn open(path: PathBuf) -> Result<(Self, async_channel::Receiver<Event>), String> {
        let config: Config = if path.exists() {
            serde_json::from_slice(&std::fs::read(&path).map_err(|e| e.to_string())?)
                .map_err(|e| format!("Mobile settings are invalid: {e}"))?
        } else {
            Config::default()
        };
        let gate = Gate::default();
        for device in &config.devices {
            gate.allow(device.fingerprint.clone(), None);
        }
        let enabled = config.enabled;
        let (events, receiver) = async_channel::bounded(64);
        let host = Self {
            inner: Arc::new(Mutex::new(Inner {
                config,
                identity: None,
                endpoint: None,
                invitations: HashMap::new(),
                catalog: Arc::default(),
                catalog_pulled: None,
                watches: HashMap::new(),
                router_address: None,
                router_status: "Off".into(),
                router_started: false,
                error: None,
                presence: Presence::default(),
            })),
            gate,
            path,
            events,
            runtime: Arc::default(),
            identity_load: Arc::default(),
            save_lock: Arc::default(),
            pending: Arc::default(),
            shut_down: Arc::default(),
            catalog_pull: Arc::default(),
            router: Arc::default(),
            watches_ended: Arc::default(),
        };
        // The keyring read can wait on securityd or an access prompt, and the
        // app opens the host while launching.
        if enabled {
            let starting = host.clone();
            std::thread::Builder::new()
                .name("monocode-mobile-start".into())
                .spawn(move || {
                    if let Err(error) = starting.start() {
                        if let Ok(mut inner) = starting.inner.lock() {
                            inner.error = Some(error);
                        }
                    }
                })
                .map_err(|e| format!("Mobile service could not start: {e}"))?;
        }
        Ok((host, receiver))
    }

    pub fn status(&self) -> Status {
        let (mut status, router_address, remote_address) = {
            let Ok(inner) = self.inner.lock() else {
                return Status::default();
            };
            (
                Status {
                    enabled: inner.config.enabled,
                    listening: inner.endpoint.is_some(),
                    name: String::new(),
                    fingerprint: inner.identity.as_ref().and_then(|v| v.fingerprint().ok()),
                    addresses: Vec::new(),
                    devices: inner.config.devices.clone(),
                    open_router: inner.config.open_router,
                    remote_address: inner.config.remote_address.clone(),
                    router_status: inner.router_status.clone(),
                    error: inner.error.clone(),
                },
                inner.router_address.clone(),
                inner.config.remote_address.clone(),
            )
        };
        status.name = name();
        status.addresses = addresses(router_address.as_ref(), &remote_address);
        status
    }

    /// Whether the app should serve phone requests.
    pub fn enabled(&self) -> bool {
        self.inner.lock().is_ok_and(|inner| inner.config.enabled)
    }

    /// Enables on-demand catalog pulls from the app on `workspace.list` and
    /// stale `sessions.list` requests.
    pub fn enable_catalog_pull(&self) {
        self.catalog_pull.store(true, Ordering::SeqCst);
    }

    /// Creates a local watch sink and its [`WatchStart`] request so callers
    /// can drive the watch pipeline directly without a network peer.
    pub fn open_watch(
        &self,
        conversation_id: impl Into<String>,
        tail: Option<u64>,
        from: Option<String>,
        incremental: bool,
    ) -> (
        WatchStart,
        oneshot::Receiver<Result<(), String>>,
        tokio::sync::mpsc::Receiver<Value>,
    ) {
        let id = uuid::Uuid::new_v4().to_string();
        let (sink, frames) = tokio::sync::mpsc::channel(64);
        if let Ok(mut inner) = self.inner.lock() {
            inner.watches.insert(
                id.clone(),
                Watcher {
                    peer: String::new(),
                    sink,
                },
            );
        }
        let (accept, accepted) = oneshot::channel();
        (
            WatchStart {
                id,
                conversation_id: conversation_id.into(),
                tail,
                from,
                incremental,
                accept,
            },
            accepted,
            frames,
        )
    }

    pub fn configure(
        &self,
        enabled: bool,
        open_router: bool,
        remote_address: &str,
    ) -> Result<(), String> {
        let remote_address = remote_address.trim();
        if !remote_address.is_empty() {
            Address::parse(remote_address)?;
        }
        {
            let _saving = self.save_lock.lock().map_err(unavailable)?;
            let config = {
                let inner = self.inner.lock().map_err(unavailable)?;
                Config {
                    enabled,
                    open_router,
                    remote_address: remote_address.into(),
                    devices: inner.config.devices.clone(),
                }
            };
            self.save(&config)?;
            {
                let mut inner = self.inner.lock().map_err(unavailable)?;
                inner.config = config;
                inner.error = None;
                if !enabled {
                    if let Some(endpoint) = inner.endpoint.take() {
                        endpoint.close(1_u32.into(), b"Mobile access disabled");
                    }
                    for key in inner.invitations.keys() {
                        self.gate.remove(key);
                    }
                    inner.invitations.clear();
                    inner.watches.clear();
                }
            }
            if !enabled {
                self.watches_ended.notify_waiters();
            }
        }
        if enabled {
            if let Err(error) = self.start() {
                self.inner.lock().map_err(unavailable)?.error = Some(error.clone());
                return Err(error);
            }
        }
        super::router::restart(self);
        Ok(())
    }

    /// One visible invitation at a time; a new one revokes the last.
    pub fn invite(&self) -> Result<Invite, String> {
        let identity = self.identity()?;
        let fingerprint = identity.fingerprint()?;
        let join = Identity::generate()?;
        let key = join.fingerprint()?;
        let expires = now() + 15 * 60;
        let (router_address, remote_address) = {
            let mut inner = self.inner.lock().map_err(unavailable)?;
            if !inner.config.enabled || inner.endpoint.is_none() {
                return Err("Enable mobile access first".into());
            }
            for old in inner.invitations.keys() {
                self.gate.remove(old);
            }
            inner.invitations.clear();
            self.gate.allow(key.clone(), Some(expires));
            inner.invitations.insert(key, Invitation { expires });
            (
                inner.router_address.clone(),
                inner.config.remote_address.clone(),
            )
        };
        let invitation = json!({
            "version": VERSION,
            "name": name(),
            "fingerprint": fingerprint,
            "addresses": addresses(router_address.as_ref(), &remote_address),
            "identity": join,
            "expires": expires,
        });
        let code =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&invitation).map_err(|e| e.to_string())?);
        Ok(Invite {
            url: format!("monocode://pair?i={code}"),
            expires,
        })
    }

    pub fn cancel_invite(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            for key in inner.invitations.keys() {
                self.gate.remove(key);
            }
            inner.invitations.clear();
        }
    }

    pub fn revoke(&self, device_id: &str) -> Result<(), String> {
        let _saving = self.save_lock.lock().map_err(unavailable)?;
        let config = {
            let inner = self.inner.lock().map_err(unavailable)?;
            let mut config = inner.config.clone();
            config.devices.retain(|device| device.id != device_id);
            config
        };
        self.save(&config)?;
        let removed_peer = {
            let mut inner = self.inner.lock().map_err(unavailable)?;
            let peer = inner
                .config
                .devices
                .iter()
                .find(|v| v.id == device_id)
                .map(|v| v.fingerprint.clone());
            if let Some(peer) = &peer {
                self.gate.remove(peer);
                inner.watches.retain(|_, watch| &watch.peer != peer);
            }
            inner.config = config;
            peer
        };
        if removed_peer.is_some() {
            self.watches_ended.notify_waiters();
        }
        Ok(())
    }

    /// The app's workspace: `projects`, `monos` and `sessions` (newest first).
    pub fn publish(&self, catalog: Catalog) -> Result<(), String> {
        let mut inner = self.inner.lock().map_err(unavailable)?;
        inner.catalog = Arc::new(catalog);
        inner.catalog_pulled = Some(Instant::now());
        Ok(())
    }

    /// The push tokens of paired phones that take `category`.
    pub fn push_tokens(&self, category: &str) -> Vec<String> {
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        if !inner.config.enabled {
            return Vec::new();
        }
        inner
            .config
            .devices
            .iter()
            .filter_map(|device| device.push.as_ref())
            .filter(|push| !push.disabled.iter().any(|off| off == category))
            .map(|push| push.token.clone())
            .collect()
    }

    /// Whether any phone notices are currently held waiting for the user to be away.
    pub fn has_held_notices(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|inner| inner.presence.has_held())
    }

    /// Tells paired phones that `category` took place: now, or once the user
    /// is away from the Mac.
    pub fn notice(&self, category: &str, notice: Notice) {
        if self.push_tokens(category).is_empty() {
            return;
        }
        let held = match self.inner.lock() {
            Ok(mut inner) => inner.presence.hold(Held {
                category: category.to_owned(),
                notice,
            }),
            Err(_) => return,
        };
        if let Some(held) = held {
            let tokens = self.push_tokens(&held.category);
            self.send(tokens.into_iter().map(|token| (token, held.notice.clone())));
        }
    }

    /// What the app sees of the user. Notices wait while they are at the Mac,
    /// and the ones still worth hearing go out when they leave or the setting
    /// turns off.
    pub fn set_presence(&self, report: Report) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let inner = &mut *inner;
        let released = inner.presence.update(&report, &inner.catalog);
        if released.is_empty() || !inner.config.enabled {
            return;
        }
        let plan = plan_release(inner, released);
        self.send(plan);
    }

    /// Sends each notice to its phone on a thread of its own, forgetting a
    /// phone Expo says is gone.
    fn send(&self, plan: impl IntoIterator<Item = (String, Notice)>) {
        let plan: Vec<(String, Notice)> = plan.into_iter().collect();
        if plan.is_empty() {
            return;
        }
        let host = self.clone();
        std::thread::spawn(move || {
            for (token, notice) in plan {
                match notify::send(std::slice::from_ref(&token), &notice) {
                    Ok(gone) if !gone.is_empty() => {
                        let _ = host.forget_push_tokens(&gone);
                    }
                    Ok(_) => {}
                    Err(error) => eprintln!("Mobile notification not sent: {error}"),
                }
            }
        });
    }

    /// Drops tokens Expo says no longer reach a phone, as when the app was
    /// removed; the phone registers again the next time it connects.
    pub fn forget_push_tokens(&self, tokens: &[String]) -> Result<(), String> {
        let _saving = self.save_lock.lock().map_err(unavailable)?;
        let (config, changed) = {
            let inner = self.inner.lock().map_err(unavailable)?;
            let mut config = inner.config.clone();
            let mut changed = false;
            for device in &mut config.devices {
                if device
                    .push
                    .as_ref()
                    .is_some_and(|push| tokens.contains(&push.token))
                {
                    device.push = None;
                    changed = true;
                }
            }
            (config, changed)
        };
        if changed {
            self.save(&config)?;
            self.inner.lock().map_err(unavailable)?.config = config;
        }
        Ok(())
    }

    /// The watch's next frame.
    pub fn push(&self, id: &str, update: Value) -> Result<(), Push> {
        let mut inner = self.inner.lock().map_err(|_| Push::Gone)?;
        let watch = inner.watches.get(id).ok_or(Push::Gone)?;
        match watch.sink.try_send(update) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err(Push::Busy),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                inner.watches.remove(id);
                Err(Push::Gone)
            }
        }
    }

    /// Stops serving and releases the router mapping; for app shutdown.
    pub fn shutdown(&self) {
        self.shut_down.store(true, Ordering::SeqCst);
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(endpoint) = inner.endpoint.take() {
                endpoint.close(0_u32.into(), b"Desktop closed");
            }
            inner.watches.clear();
        }
        self.watches_ended.notify_waiters();
        self.router.notify();
    }

    fn runtime(&self) -> Result<&tokio::runtime::Runtime, String> {
        if let Some(runtime) = self.runtime.get() {
            return Ok(runtime);
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("monocode-mobile")
            .enable_all()
            .build()
            .map_err(|e| format!("Mobile service could not start: {e}"))?;
        Ok(self.runtime.get_or_init(|| runtime))
    }

    fn start(&self) -> Result<(), String> {
        let identity = self.identity()?;
        let runtime = self.runtime()?;
        let mut inner = self.inner.lock().map_err(unavailable)?;
        if !inner.config.enabled
            || self.shut_down.load(Ordering::SeqCst)
            || inner.endpoint.is_some()
        {
            return Ok(());
        }
        let endpoint = {
            let _context = runtime.enter();
            monocode_mobile_link::server_endpoint(
                &identity,
                self.gate.clone(),
                format!("[::]:{PORT}").parse().unwrap(),
            )
            .map_err(|error| {
                // Another copy of the app (or the earlier desktop) holds the
                // port; phones would reach it instead of this one.
                if address_in_use(&error) {
                    format!("Another MonoCode window or app is already accepting phone connections on port {PORT}. Quit it, then turn Accept connections off and on.")
                } else {
                    error
                }
            })?
        };
        inner.endpoint = Some(endpoint.clone());
        drop(inner);
        let service = self.clone();
        let watching = self.clone();
        runtime.spawn(monocode_mobile_link::serve(
            endpoint,
            self.gate.clone(),
            move |peer, request| {
                let host = service.clone();
                async move { host.handle(&peer, request).await }
            },
            move |peer, request, sink| {
                let host = watching.clone();
                async move { host.watch(&peer, request, sink).await }
            },
        ));
        super::router::restart(self);
        Ok(())
    }

    fn save(&self, config: &Config) -> Result<(), String> {
        let parent = self.path.parent().ok_or("Invalid mobile settings path")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec(config).map_err(|e| e.to_string())?;
        crate::util::fsx::write_private(&self.path, &bytes).map_err(|e| e.to_string())
    }

    /// The desktop's long-lived identity, kept in the OS keyring under the same
    /// entry the earlier desktop app used, so paired phones stay paired.
    fn identity(&self) -> Result<Identity, String> {
        let _loading = self.identity_load.lock().map_err(unavailable)?;
        let paired = {
            let inner = self.inner.lock().map_err(unavailable)?;
            if let Some(identity) = &inner.identity {
                return Ok(identity.clone());
            }
            !inner.config.devices.is_empty()
        };
        let entry = keyring::Entry::new("com.monocode.mobile", &keyring_account(&self.path))
            .map_err(|e| e.to_string())?;
        let identity = match entry.get_password() {
            Ok(value) => serde_json::from_str(&value)
                .map_err(|_| "Saved desktop mobile identity is invalid")?,
            Err(keyring::Error::NoEntry) => {
                if paired {
                    return Err("Desktop mobile identity is missing. Remove paired devices before creating a new identity.".into());
                }
                let identity = Identity::generate()?;
                entry
                    .set_password(&serde_json::to_string(&identity).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
                identity
            }
            Err(error) => return Err(format!("Cannot read desktop mobile identity: {error}")),
        };
        self.inner.lock().map_err(unavailable)?.identity = Some(identity.clone());
        Ok(identity)
    }

    fn enroll(&self, peer: &str, params: &Value) -> Result<Value, String> {
        let _saving = self.save_lock.lock().map_err(unavailable)?;
        let certificate = params["certificate"]
            .as_str()
            .ok_or("Missing device identity")?;
        let proof = params["proof"].as_str().ok_or("Missing device proof")?;
        let (config, id, fingerprint, desktop) = {
            let inner = self.inner.lock().map_err(unavailable)?;
            if !inner.config.enabled {
                return Err("Mobile access disabled".into());
            }
            let invitation = inner
                .invitations
                .get(peer)
                .ok_or("Invitation already used or revoked")?;
            if invitation.expires <= now() {
                return Err("Invitation expired".into());
            }
            let fingerprint = monocode_mobile_link::verify_proof(certificate, peer, proof)?;
            let name = params["name"]
                .as_str()
                .unwrap_or("Phone")
                .trim()
                .chars()
                .take(80)
                .collect::<String>();
            let id = uuid::Uuid::new_v4().to_string();
            let mut config = inner.config.clone();
            config
                .devices
                .retain(|device| device.fingerprint != fingerprint);
            config.devices.push(Device {
                id: id.clone(),
                name,
                fingerprint: fingerprint.clone(),
                push: None,
            });
            let desktop = inner
                .identity
                .as_ref()
                .ok_or("Desktop mobile identity is unavailable")?
                .fingerprint()?;
            (config, id, fingerprint, desktop)
        };
        self.save(&config)?;
        let (router_address, remote_address) = {
            let mut inner = self.inner.lock().map_err(unavailable)?;
            inner.config = config;
            inner.invitations.remove(peer);
            self.gate.remove(peer);
            self.gate.allow(fingerprint, None);
            (
                inner.router_address.clone(),
                inner.config.remote_address.clone(),
            )
        };
        Ok(json!({
            "deviceId": id,
            "name": self::name(),
            "fingerprint": desktop,
            "addresses": addresses(router_address.as_ref(), &remote_address),
        }))
    }

    fn device_leave(&self, peer: &str, device_id: &str) -> Result<Value, String> {
        let _saving = self.save_lock.lock().map_err(unavailable)?;
        let config = {
            let inner = self.inner.lock().map_err(unavailable)?;
            let mut config = inner.config.clone();
            config.devices.retain(|v| v.id != device_id);
            config
        };
        self.save(&config)?;
        {
            let mut inner = self.inner.lock().map_err(unavailable)?;
            inner.config = config;
            self.gate.remove(peer);
            inner.watches.retain(|_, watch| watch.peer != peer);
        }
        self.watches_ended.notify_waiters();
        Ok(Value::Null)
    }

    fn device_push(&self, device_id: &str, params: &Value) -> Result<Value, String> {
        let push = push_registration(params)?;
        let _saving = self.save_lock.lock().map_err(unavailable)?;
        let config = {
            let inner = self.inner.lock().map_err(unavailable)?;
            let mut config = inner.config.clone();
            if let Some(entry) = config.devices.iter_mut().find(|v| v.id == device_id) {
                entry.push = push;
            }
            config
        };
        self.save(&config)?;
        self.inner.lock().map_err(unavailable)?.config = config;
        Ok(Value::Null)
    }

    async fn pull_catalog(&self) -> Result<Arc<Catalog>, String> {
        let Some(_pending) = PendingGuard::acquire(&self.pending, MAX_PENDING) else {
            return Err("Desktop is busy; try again".into());
        };
        let (reply, receive) = oneshot::channel();
        if self
            .events
            .try_send(Event::Catalog(CatalogRequest { reply }))
            .is_err()
        {
            return Err("Desktop is unavailable".into());
        }
        let catalog = tokio::time::timeout(REPLY_WAIT, receive)
            .await
            .map_err(|_| "Desktop did not answer".to_string())
            .and_then(|reply| reply.map_err(|_| "Desktop is unavailable".to_string()))??;
        let catalog = Arc::new(catalog);
        let mut inner = self.inner.lock().map_err(unavailable)?;
        inner.catalog = Arc::clone(&catalog);
        inner.catalog_pulled = Some(Instant::now());
        Ok(catalog)
    }

    async fn handle(&self, peer: &str, request: Value) -> Result<Value, String> {
        if request["version"] != VERSION {
            return Err("Update MonoCode on both devices".into());
        }
        let method = request["method"].as_str().ok_or("Invalid mobile method")?;
        let params = request["params"].clone();
        if !params.is_object() {
            return Err("Invalid mobile parameters".into());
        }
        if method == "device.enroll" {
            return self.enroll(peer, &params);
        }
        let device = {
            let inner = self.inner.lock().map_err(unavailable)?;
            if !inner.config.enabled {
                return Err("Mobile access disabled".into());
            }
            inner
                .config
                .devices
                .iter()
                .find(|device| device.fingerprint == peer)
                .ok_or("Device revoked or not paired")?
                .clone()
        };
        match method {
            "device.leave" => return self.device_leave(peer, &device.id),
            "device.push" => return self.device_push(&device.id, &params),
            "workspace.list" => {
                let catalog = if self.catalog_pull.load(Ordering::SeqCst) {
                    self.pull_catalog().await?
                } else {
                    Arc::clone(&self.inner.lock().map_err(unavailable)?.catalog)
                };
                let (router_address, remote_address) = {
                    let inner = self.inner.lock().map_err(unavailable)?;
                    (
                        inner.router_address.clone(),
                        inner.config.remote_address.clone(),
                    )
                };
                let response = WorkspaceCatalog {
                    projects: &catalog.projects,
                    monos: &catalog.monos,
                    sessions: recent_sessions(&catalog.sessions),
                    addresses: addresses(router_address.as_ref(), &remote_address),
                    mono_tools: catalog.mono_tools,
                    push: catalog.push,
                    mono_files: catalog.mono_files,
                };
                return serde_json::to_value(response).map_err(|e| e.to_string());
            }
            "sessions.list" => {
                let stale = self
                    .inner
                    .lock()
                    .map_err(unavailable)?
                    .catalog_pulled
                    .is_none_or(|at| at.elapsed() > CATALOG_CACHE_TTL);
                let catalog = if self.catalog_pull.load(Ordering::SeqCst) && stale {
                    self.pull_catalog().await?
                } else {
                    Arc::clone(&self.inner.lock().map_err(unavailable)?.catalog)
                };
                return serde_json::to_value(session_page(&catalog.sessions, &params))
                    .map_err(|e| e.to_string());
            }
            _ => {}
        }
        let method = AppMethod::parse(method).ok_or("Unsupported mobile operation")?;
        let command_id = request["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .ok_or("Missing command ID")?;
        let Some(_pending) = PendingGuard::acquire(&self.pending, MAX_PENDING) else {
            return Err("Desktop is busy; try again".into());
        };
        let (reply, receive) = oneshot::channel();
        let sent = self
            .events
            .try_send(Event::Request(Request {
                command_id: format!("{}:{command_id}", device.id),
                device_id: device.id.clone(),
                method,
                params,
                reply,
            }))
            .is_ok();
        let response = if sent {
            tokio::time::timeout(REPLY_WAIT, receive)
                .await
                .map_err(|_| "Desktop did not answer".to_string())
                .and_then(|reply| reply.map_err(|_| "Desktop is unavailable".to_string()))
        } else {
            Err("Desktop is unavailable".to_string())
        };
        let response = response?;
        if !self.gate.admits(peer) {
            return Err("Device revoked".into());
        }
        response
    }

    /// A phone starts watching a conversation. The app sends its state, then
    /// every change, until the phone goes or the watch is stopped.
    async fn watch(&self, peer: &str, request: Value, sink: WatchSink) -> Result<(), String> {
        if request["version"] != VERSION {
            return Err("Update MonoCode on both devices".into());
        }
        if request["method"] != "conversation.watch" {
            return Err("Unsupported mobile operation".into());
        }
        let params = &request["params"];
        let conversation = params["conversationId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .ok_or("Missing workspace item")?
            .to_string();
        let id = uuid::Uuid::new_v4().to_string();
        {
            let mut inner = self.inner.lock().map_err(unavailable)?;
            if !inner.config.enabled {
                return Err("Mobile access disabled".into());
            }
            if !inner
                .config
                .devices
                .iter()
                .any(|device| device.fingerprint == peer)
            {
                return Err("Device revoked or not paired".into());
            }
            inner.watches.retain(|_, watch| !watch.sink.is_closed());
            if inner
                .watches
                .values()
                .filter(|watch| watch.peer == peer)
                .count()
                >= MAX_WATCHES_PER_DEVICE
            {
                return Err("Desktop is busy; try again".into());
            }
            inner.watches.insert(
                id.clone(),
                Watcher {
                    peer: peer.into(),
                    sink: sink.clone(),
                },
            );
        }
        let (accept, accepted) = oneshot::channel();
        let start = Event::Watch(WatchStart {
            id: id.clone(),
            conversation_id: conversation,
            tail: params["tail"].as_u64(),
            from: params["from"]
                .as_str()
                .filter(|from| from.len() <= 256)
                .map(Into::into),
            incremental: params["incremental"] == true,
            accept,
        });
        let accepted = if self.events.try_send(start).is_ok() {
            tokio::time::timeout(REPLY_WAIT, accepted)
                .await
                .map_err(|_| "Desktop did not answer".to_string())
                .and_then(|result| result.map_err(|_| "Desktop is unavailable".to_string()))
                .and_then(|result| result)
        } else {
            Err("Desktop is unavailable".into())
        };
        if let Err(error) = accepted {
            if let Ok(mut inner) = self.inner.lock() {
                inner.watches.remove(&id);
            }
            return Err(error);
        }
        // End the watch with the phone or the host, whichever goes first.
        let host = self.clone();
        tokio::spawn(async move {
            loop {
                let ended = host.watches_ended.notified();
                tokio::pin!(ended);
                // Registered before the look, so a removal cannot slip between.
                ended.as_mut().enable();
                if !host
                    .inner
                    .lock()
                    .is_ok_and(|inner| inner.watches.contains_key(&id))
                {
                    break;
                }
                tokio::select! {
                    _ = sink.closed() => break,
                    _ = ended => {}
                }
            }
            if let Ok(mut inner) = host.inner.lock() {
                inner.watches.remove(&id);
            }
            let _ = host.events.send(Event::WatchStop(id)).await;
        });
        Ok(())
    }

    pub(super) fn router_config(&self) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            inner.config.enabled && inner.config.open_router && inner.endpoint.is_some()
        })
    }
    pub(super) fn router_result(&self, address: Option<Address>, status: String) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.router_address = address;
            inner.router_status = status;
        }
    }
    pub(super) fn router_claim(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|mut inner| !std::mem::replace(&mut inner.router_started, true))
    }
    pub(super) fn router_nudge(&self) -> &super::router::Nudge {
        &self.router
    }
    pub(super) fn is_shut_down(&self) -> bool {
        self.shut_down.load(Ordering::SeqCst)
    }
}

/// The link reports a bind failure as the OS error's text, so the kind is
/// recovered from its message or errno: EADDRINUSE on macOS, Linux and
/// Windows (WSAEADDRINUSE).
fn address_in_use(error: &str) -> bool {
    error.contains("in use")
        || ["os error 48", "os error 98", "os error 10048"]
            .iter()
            .any(|code| error.contains(code))
}

fn keyring_account(path: &Path) -> String {
    format!("desktop:{}", path.display())
}

fn addresses(router_address: Option<&Address>, remote_address: &str) -> Vec<Address> {
    let interfaces = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| {
            let ip = interface.ip();
            if ip.is_loopback()
                || ip.is_unspecified()
                || matches!(ip, std::net::IpAddr::V6(v) if v.is_unicast_link_local())
            {
                None
            } else {
                Some(Address {
                    host: ip.to_string(),
                    port: PORT,
                })
            }
        });
    dedup_addresses(
        Address::parse(remote_address).ok(),
        router_address.cloned(),
        interfaces,
    )
}

fn dedup_addresses(
    remote: Option<Address>,
    router: Option<Address>,
    interfaces: impl IntoIterator<Item = Address>,
) -> Vec<Address> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for address in remote.into_iter().chain(router).chain(interfaces) {
        if seen.insert((address.host.clone(), address.port)) {
            result.push(address);
            if result.len() == 16 {
                break;
            }
        }
    }
    result
}

fn name() -> String {
    hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        MobileHost,
        async_channel::Receiver<Event>,
        Identity,
        Identity,
        tempfile::TempDir,
    ) {
        let join = Identity::generate().unwrap();
        let phone = Identity::generate().unwrap();
        let key = join.fingerprint().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (host, events) = MobileHost::open(dir.path().join("mobile-access.json")).unwrap();
        host.gate.allow(key.clone(), Some(now() + 900));
        {
            let mut inner = host.inner.lock().unwrap();
            inner.config.enabled = true;
            inner.identity = Some(Identity::generate().unwrap());
            inner.invitations.insert(
                key,
                Invitation {
                    expires: now() + 900,
                },
            );
        }
        (host, events, join, phone, dir)
    }

    fn check_pending_start_stays_stopped(shutdown: bool) {
        let (host, _events, _join, _phone, _dir) = fixture();
        host.inner.lock().unwrap().config.open_router = false;
        let loading = host.identity_load.lock().unwrap();
        let starting = host.clone();
        let (entered, waiting) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            entered.send(()).unwrap();
            starting.start()
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        if shutdown {
            host.shutdown();
        } else {
            host.configure(false, false, "").unwrap();
        }
        drop(loading);
        let result = worker.join().unwrap();
        let listening = host.status().listening;
        host.shutdown();
        result.unwrap();
        assert!(!listening, "listener started after shutdown={shutdown}");
    }

    #[test]
    fn pending_start_does_not_listen_after_disable() {
        check_pending_start_stays_stopped(false);
    }

    #[test]
    fn pending_start_does_not_listen_after_shutdown() {
        check_pending_start_stays_stopped(true);
    }

    #[cfg(unix)]
    #[test]
    fn paired_phones_are_saved_readable_only_by_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let (host, _events, join, phone, _dir) = fixture();
        let key = join.fingerprint().unwrap();
        let params = json!({"certificate":phone.certificate,"proof":phone.proof(&key).unwrap(),"name":"iPhone"});
        host.enroll(&key, &params).unwrap();
        let mode = std::fs::metadata(&host.path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn invitation_is_consumed_once_and_only_public_device_metadata_is_persisted() {
        let (host, _events, join, phone, _dir) = fixture();
        let key = join.fingerprint().unwrap();
        let params = json!({"certificate":phone.certificate,"proof":phone.proof(&key).unwrap(),"name":"iPhone"});
        let result = host.enroll(&key, &params).unwrap();
        assert!(result["deviceId"].is_string());
        assert!(!host.gate.admits(&key));
        assert!(host.gate.admits(&phone.fingerprint().unwrap()));
        assert!(host.enroll(&key, &params).is_err());
        let saved = std::fs::read_to_string(&host.path).unwrap();
        assert!(!saved.contains("privateKey") && !saved.contains(&phone.private_key));
        assert_eq!(host.inner.lock().unwrap().config.devices.len(), 1);
    }

    #[test]
    fn invalid_proof_or_expiration_does_not_consume_an_invitation_or_enroll_a_device() {
        let (host, _events, join, phone, _dir) = fixture();
        let key = join.fingerprint().unwrap();
        let params = json!({"certificate":phone.certificate,"proof":phone.proof("different-invitation").unwrap()});
        assert!(host.enroll(&key, &params).is_err());
        {
            let mut inner = host.inner.lock().unwrap();
            assert!(inner.config.devices.is_empty() && inner.invitations.contains_key(&key));
            inner.invitations.get_mut(&key).unwrap().expires = now() - 1;
        }
        let params = json!({"certificate":phone.certificate,"proof":phone.proof(&key).unwrap()});
        assert!(host.enroll(&key, &params).is_err());
        assert!(host.inner.lock().unwrap().config.devices.is_empty() && !host.path.exists());
    }

    fn paired() -> (
        MobileHost,
        async_channel::Receiver<Event>,
        String,
        tempfile::TempDir,
    ) {
        let (host, events, join, phone, dir) = fixture();
        let key = join.fingerprint().unwrap();
        let params = json!({"certificate":phone.certificate,"proof":phone.proof(&key).unwrap()});
        host.enroll(&key, &params).unwrap();
        (host, events, phone.fingerprint().unwrap(), dir)
    }

    #[tokio::test]
    async fn approval_responses_require_pairing_and_reach_the_existing_command_channel() {
        let (host, events, peer, _dir) = paired();
        let request = json!({"version":VERSION,"id":"approval","method":"session.respondApproval", "params":{"conversationId":"mono:m","requestId":"7","token":"instance","decision":"session"}});
        assert!(host.handle("stranger", request.clone()).await.is_err());
        assert!(events.try_recv().is_err());
        let answering = tokio::spawn(async move {
            let Ok(Event::Request(request)) = events.recv().await else {
                panic!("expected approval command")
            };
            assert_eq!(request.method, AppMethod::SessionRespondApproval);
            assert_eq!(request.params["conversationId"], "mono:m");
            assert_eq!(request.params["token"], "instance");
            request.reply(Ok(json!({"sessionId":"mono:m"})));
        });
        assert_eq!(
            host.handle(&peer, request).await.unwrap()["sessionId"],
            "mono:m"
        );
        answering.await.unwrap();
    }

    #[tokio::test]
    async fn usage_continuation_commands_reach_the_desktop_with_their_state_tokens() {
        let (host, events, peer, _dir) = paired();
        let answering = tokio::spawn(async move {
            for method in [
                AppMethod::SessionResumeUsage,
                AppMethod::SessionResumeUsageAtReset,
            ] {
                let Ok(Event::Request(request)) = events.recv().await else {
                    panic!("expected a request");
                };
                assert_eq!(request.method, method);
                assert_eq!(request.params["token"], "paused");
                request.reply(Ok(json!({"sessionId":"s"})));
            }
        });
        for method in ["session.resumeUsage", "session.resumeUsageAtReset"] {
            let result = host.handle(&peer, json!({"version":VERSION,"id":method,"method":method,"params":{"conversationId":"s", "token":"paused", "enabled":true}})).await.unwrap();
            assert_eq!(result["sessionId"], "s");
        }
        answering.await.unwrap();
    }

    #[tokio::test]
    async fn requests_reach_the_app_scoped_to_the_device_and_return_its_answer() {
        let (host, events, peer, _dir) = paired();
        let answering = tokio::spawn(async move {
            let Ok(Event::Request(request)) = events.recv().await else {
                panic!("expected a request");
            };
            assert!(request.command_id.ends_with(":c1"));
            assert!(!request.device_id.is_empty());
            assert_eq!(request.command_id, format!("{}:c1", request.device_id));
            assert_eq!(request.method, AppMethod::SessionCancel);
            request.reply(Ok(json!({"sessionId":"s"})));
        });
        let result = host
            .handle(&peer, json!({"version":VERSION,"id":"c1","method":"session.cancel","params":{"conversationId":"s"}}))
            .await
            .unwrap();
        assert_eq!(result["sessionId"], "s");
        answering.await.unwrap();
        assert!(host
            .handle(
                &peer,
                json!({"version":VERSION,"id":"c2","method":"shell.exec","params":{}})
            )
            .await
            .is_err());
        assert!(host
            .handle(
                "stranger",
                json!({"version":VERSION,"id":"c3","method":"workspace.list","params":{}})
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn the_catalog_answers_workspace_polls_without_the_app() {
        use super::super::catalog::{CatalogProject, CatalogSession};
        let (host, _events, peer, _dir) = paired();
        host.publish(Catalog {
            projects: vec![CatalogProject {
                id: "p".into(),
                ..Default::default()
            }],
            sessions: vec![CatalogSession {
                id: "s".into(),
                project_id: "p".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let catalog = host
            .handle(
                &peer,
                json!({"version":VERSION,"id":"c","method":"workspace.list","params":{}}),
            )
            .await
            .unwrap();
        assert_eq!(catalog["sessions"][0]["id"], "s");
        assert!(catalog["addresses"].is_array());
    }

    #[tokio::test]
    async fn workspace_list_pulls_catalog_from_app_when_enabled() {
        use super::super::catalog::CatalogProject;
        let (host, events, peer, _dir) = paired();
        host.enable_catalog_pull();
        let responder = tokio::spawn(async move {
            let Ok(Event::Catalog(request)) = events.recv().await else {
                panic!("expected a catalog pull");
            };
            request.reply(Ok(Catalog {
                projects: vec![CatalogProject {
                    id: "pulled".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }));
        });
        let catalog = host
            .handle(
                &peer,
                json!({"version":VERSION,"id":"c","method":"workspace.list","params":{}}),
            )
            .await
            .unwrap();
        assert_eq!(catalog["projects"][0]["id"], "pulled");
        responder.await.unwrap();
    }

    #[test]
    fn every_app_method_roundtrips_through_parse_and_wire_name() {
        let mut seen = HashSet::new();
        for method in AppMethod::ALL {
            assert!(seen.insert(method.as_str()));
            assert_eq!(AppMethod::parse(method.as_str()), Some(method));
        }
        assert_eq!(AppMethod::parse("shell.exec"), None);
    }

    #[tokio::test]
    async fn dropping_an_in_flight_request_releases_its_pending_slot() {
        let (host, events, peer, _dir) = paired();
        let dropped = tokio::time::timeout(
            Duration::from_millis(10),
            host.handle(
                &peer,
                json!({"version":VERSION,"id":"c1","method":"session.cancel","params":{"conversationId":"s"}}),
            ),
        )
        .await;
        assert!(dropped.is_err());
        assert_eq!(host.pending.load(Ordering::SeqCst), 0);
        let _ = events.try_recv();
    }

    #[test]
    fn failed_revoke_keeps_device_in_gate_and_config() {
        let (host, _events, join, phone, _dir) = fixture();
        let key = join.fingerprint().unwrap();
        let params = json!({"certificate":phone.certificate,"proof":phone.proof(&key).unwrap()});
        let device_id = host.enroll(&key, &params).unwrap()["deviceId"]
            .as_str()
            .unwrap()
            .to_string();
        let fp = phone.fingerprint().unwrap();
        assert!(host.gate.admits(&fp));
        // Replace the settings file with a directory so save() fails.
        std::fs::remove_file(&host.path).unwrap();
        std::fs::create_dir(&host.path).unwrap();
        assert!(host.revoke(&device_id).is_err());
        assert!(host.gate.admits(&fp));
        assert_eq!(host.status().devices.len(), 1);
    }

    #[test]
    fn duplicate_remote_or_router_addresses_are_removed_preserving_order() {
        let addr = |host: &str| Address {
            host: host.into(),
            port: PORT,
        };
        let deduped = dedup_addresses(
            Some(addr("100.64.0.1")),
            Some(addr("1.2.3.4")),
            [
                addr("192.168.1.10"),
                addr("100.64.0.1"),
                addr("1.2.3.4"),
                addr("10.0.0.5"),
            ],
        );
        assert_eq!(
            deduped,
            vec![
                addr("100.64.0.1"),
                addr("1.2.3.4"),
                addr("192.168.1.10"),
                addr("10.0.0.5"),
            ]
        );
    }

    #[tokio::test]
    async fn a_phone_registers_its_push_token_and_turns_categories_off() {
        let (host, _events, peer, _dir) = paired();
        let register = |params: Value| {
            host.handle(
                &peer,
                json!({"version":VERSION,"id":"p","method":"device.push","params":params}),
            )
        };
        assert!(register(json!({"token":"https://example.com"}))
            .await
            .is_err());
        register(json!({"token":"ExponentPushToken[abc]","disabled":["agentFinished"]}))
            .await
            .unwrap();
        assert_eq!(host.push_tokens("agentInput"), ["ExponentPushToken[abc]"]);
        assert!(host.push_tokens("agentFinished").is_empty());
        let saved = std::fs::read_to_string(&host.path).unwrap();
        assert!(saved.contains("ExponentPushToken[abc]"));
        host.forget_push_tokens(&["ExponentPushToken[abc]".into()])
            .unwrap();
        assert!(host.push_tokens("agentInput").is_empty());
    }
}

#[cfg(test)]
mod signal_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_taken_port_is_recognised_on_every_platform() {
        assert!(address_in_use("Address already in use (os error 48)"));
        assert!(address_in_use("Address already in use (os error 98)"));
        assert!(address_in_use(
            "Only one usage of each socket address is normally permitted. (os error 10048)"
        ));
        assert!(!address_in_use("Permission denied (os error 13)"));
    }

    fn paired_host(dir: &Path) -> (MobileHost, async_channel::Receiver<Event>) {
        let path = dir.join("mobile-access.json");
        std::fs::write(
            &path,
            r#"{"enabled":false,"devices":[{"id":"d1","name":"Phone","fingerprint":"fp1"}]}"#,
        )
        .unwrap();
        let (host, events) = MobileHost::open(path).unwrap();
        host.inner.lock().unwrap().config.enabled = true;
        (host, events)
    }

    async fn watching(
        host: &MobileHost,
        events: &async_channel::Receiver<Event>,
    ) -> (String, tokio::sync::mpsc::Receiver<Value>) {
        let (sink, frames) = tokio::sync::mpsc::channel(4);
        let request = json!({"version":VERSION,"method":"conversation.watch","params":{"conversationId":"c1"}});
        let starting = {
            let host = host.clone();
            tokio::spawn(async move { host.watch("fp1", request, sink).await })
        };
        let Event::Watch(start) = events.recv().await.unwrap() else {
            panic!("the app is asked to start the watch");
        };
        let id = start.id.clone();
        start.accept(Ok(()));
        starting.await.unwrap().unwrap();
        (id, frames)
    }

    async fn stopped(events: &async_channel::Receiver<Event>) -> Option<String> {
        // The phone is still there; only the host can have ended the watch.
        match tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
            Ok(Ok(Event::WatchStop(id))) => Some(id),
            _ => None,
        }
    }

    #[tokio::test]
    async fn revoking_a_device_stops_its_watches_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (host, events) = paired_host(dir.path());
        let (id, _frames) = watching(&host, &events).await;
        host.revoke("d1").unwrap();
        assert_eq!(stopped(&events).await, Some(id));
    }

    #[tokio::test]
    async fn turning_mobile_access_off_stops_every_watch_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (host, events) = paired_host(dir.path());
        let (id, _frames) = watching(&host, &events).await;
        host.configure(false, false, "").unwrap();
        assert_eq!(stopped(&events).await, Some(id));
    }

    #[tokio::test]
    async fn shutting_down_stops_every_watch_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (host, events) = paired_host(dir.path());
        let (id, _frames) = watching(&host, &events).await;
        host.shutdown();
        assert_eq!(stopped(&events).await, Some(id));
    }

    #[test]
    fn a_crowd_of_held_notices_reaches_a_phone_as_one_summary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mobile-access.json");
        let phone = |id: &str, disabled: Value| json!({"id":id,"name":id,"fingerprint":id,"push":{"token":format!("ExponentPushToken[{id}]"),"disabled":disabled}});
        std::fs::write(
            &path,
            json!({"enabled":false,"devices":[
                phone("a", json!([])),
                phone("b", json!(["agentFinished"])),
            ]})
            .to_string(),
        )
        .unwrap();
        let (host, _events) = MobileHost::open(path).unwrap();
        let inner = host.inner.lock().unwrap();
        let held = |category: &str, id: &str| Held {
            category: category.into(),
            notice: Notice {
                title: format!("Session {id}"),
                subtitle: None,
                body: "Finished".into(),
                data: json!({"sessionId":id}),
            },
        };
        let crowd = vec![
            held("agentInput", "1"),
            held("agentFinished", "2"),
            held("agentFinished", "3"),
            held("monoMessages", "4"),
        ];
        let plan = plan_release(&inner, crowd);
        let for_phone = |token: &str| -> Vec<&Notice> {
            plan.iter()
                .filter(|(to, _)| to == token)
                .map(|(_, notice)| notice)
                .collect()
        };
        // Phone a would hear four: one summary. Phone b skips finishes, so
        // it hears two, one by one.
        let a = for_phone("ExponentPushToken[a]");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].title, "4 updates while you were away");
        let b = for_phone("ExponentPushToken[b]");
        assert_eq!(
            b.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(),
            ["Session 1", "Session 4"]
        );
    }
}
