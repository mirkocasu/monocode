//! A paired phone browses and drives this workspace. The core host pairs and
//! serves devices; the shell answers their requests from its own state, through
//! the same paths as the sidebar, composer and Changes panel.
mod composer;

use super::{new_chat_choice::hidden_providers, *};
use crate::{
    accounts::Tone,
    mobile::{catalog as mobile_catalog, project, transcript as turns},
    notifications::delivery,
    pickers,
};
use gpui::{EntityId, Task};
use monocode_core::util::paths::is_remote_path;
use monocode_core::{
    agent::{AccessMode, Settings, TurnInfo},
    mobile::{
        AppMethod, Attendance, Catalog, CatalogMono, CatalogProject, CatalogRequest, Event, Invite,
        MobileHost, Push, Report, Request, Status, WatchStart, notify, watch,
    },
    transcript::Row,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// At most this often while a reply streams: about 20 frames a second.
const PUSH_INTERVAL: Duration = Duration::from_millis(50);
const USAGE_WAIT: Duration = Duration::from_secs(10);
/// Turns a conversation opens on when the phone does not say.
const DEFAULT_TAIL: usize = 3;
const MAX_PAGE: usize = 100;
const READ_TURNS: usize = 30;
/// Under the host's 25 second wait; the phone asks again with the same ID.
const GIT_ACTION_WAIT: Duration = Duration::from_secs(20);
const MAX_RECEIPTS: usize = 1000;
const MAX_GIT_JOBS: usize = 100;
const MAX_ATTACHMENTS: usize = 10;
const MAX_MESSAGE: usize = 100_000;

#[derive(Default)]
pub(super) struct Mobile {
    host: Option<MobileHost>,
    /// The visible pairing code, until it expires, is used or is closed.
    pub(super) invite: Option<Invite>,
    /// Commands by device-scoped ID, so a phone's retry never runs one twice.
    receipts: HashMap<String, Receipt>,
    receipt_order: VecDeque<String>,
    /// Git actions can outlast a request; the phone asks again until done.
    git_jobs: HashMap<String, GitJob>,
    git_order: VecDeque<String>,
    watches: HashMap<String, Watch>,
    push_scheduled: bool,
    #[cfg(test)]
    catalog_builds: usize,
    /// Persisted session IDs, which stay stable for paired phones.
    ids: HashMap<i64, String>,
    /// Sessions whose current turn a phone started: their approvals,
    /// questions and finish are sent to it.
    started: HashSet<i64>,
    /// The last message of each Mono conversation, by session, cached until
    /// its update time or row count changes.
    mono_previews: HashMap<i64, MonoPreview>,
    /// Cached Mono launch cards keyed by Mono id to skip rebuilding every push.
    mono_launches: HashMap<String, CachedLaunches>,
}

#[derive(Clone)]
struct MonoPreview {
    updated_at: u64,
    rows_len: usize,
    text: String,
}

#[derive(Clone)]
struct CachedLaunches {
    signature: Vec<(i64, &'static str, String, String, String, String)>,
    cards: HashMap<i64, Value>,
}

struct CatalogEntry {
    id: i64,
    project: String,
    summary: Session,
    live: Option<mobile_catalog::LiveSession>,
    draft: bool,
}

enum Receipt {
    Pending(String),
    Done(String, Result<Value, String>),
}
struct GitJob {
    signature: String,
    result: Arc<crate::schedule::Slot<Result<Value, String>>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for GitJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Target {
    Session(i64),
    Mono(String),
}

/// A conversation read from disk, reused until the session opens on desktop.
struct Saved {
    id: i64,
    settings: Settings,
    receipts: monocode_core::agent::TurnReceipts,
    rows: Vec<Row>,
    harness: String,
    cwd: String,
    /// The store cursor for turns above `rows`: a long Mono loads only its
    /// newest page.
    history: Option<i64>,
    /// The Mono's name, so its saved turns are drawn as Mono turns, as they
    /// are once its chat opens, and keep their heights when it does.
    mono: Option<String>,
    /// The cards of the sessions the Mono started, as they stood on reading.
    launches: HashMap<i64, Value>,
}

/// How an older page's turns are drawn, as the conversation's own are.
struct PageLook {
    mono: Option<String>,
    launches: HashMap<i64, Value>,
    cwd: String,
    harness: String,
    model: Option<String>,
}

/// A read's answer, or the store page it still needs.
enum Read {
    Done(Value),
    /// The turns before the loaded rows, from the page at this cursor.
    Page(i64),
}

struct Watch {
    target: Target,
    tail: usize,
    /// The first turn the watch carries; the window grows from here.
    from: Option<String>,
    incremental: bool,
    baseline: Option<watch::Baseline>,
    saved: Option<Arc<Saved>>,
    loading: bool,
    dirty: bool,
    turns: turns::TurnCache,
    observed: Option<EntityId>,
    _observers: Vec<Subscription>,
}

/// What a session's turns are built from, live or saved.
struct Snapshot<'a> {
    usage_limit: Value,
    rows: &'a [Row],
    turns: &'a HashMap<usize, TurnInfo>,
    cwd: &'a str,
    harness: &'a str,
    model: Option<String>,
    busy: bool,
    waiting: Option<&'static str>,
    mono: Option<String>,
    pending: Vec<turns::Pending>,
    approvals: Value,
    /// A Mono's launched sessions, as the phone's cards show them.
    launches: &'a HashMap<i64, Value>,
    /// The question the agent waits on, as the phone's card shows it; null
    /// for none, as always for a saved conversation.
    question: Value,
    /// The store cursor for turns above `rows`, which the phone pages in
    /// through `conversation.older`.
    history: Option<i64>,
}
impl Snapshot<'_> {
    fn source(&self) -> turns::Source<'_> {
        turns::Source {
            rows: self.rows,
            turns: self.turns,
            cwd: self.cwd,
            harness: self.harness,
            model_name: self.model.as_deref().map(|model| {
                pickers::cached_model_name(Kind::from_id(self.harness), Some(model)).to_string()
            }),
            busy: self.busy,
            waiting: self.waiting,
            mono: self.mono.as_deref(),
            pending: &self.pending,
            launches: self.launches,
        }
    }
}

/// A visual document's component tree, as its first render draws it.
fn visual_tree(body: &str) -> Result<Value, String> {
    use monocode_core::visual::{VisualDocument, VisualRuntime};
    let visual: VisualDocument = serde_json::from_str(body).map_err(|e| e.to_string())?;
    visual.validate()?;
    let tree = VisualRuntime::new(&visual.source)?.render()?;
    serde_json::to_value(tree).map_err(|e| e.to_string())
}

/// The path percent-encoded like `encodeURIComponent`, as paired phones already
/// know projects by it.
pub(super) fn project_id(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
fn hex(color: u32) -> String {
    format!("#{:06x}", color & 0xff_ffff)
}
fn string(params: &Value, key: &str) -> Option<String> {
    params[key].as_str().map(str::to_owned)
}

#[allow(clippy::type_complexity)]
fn mobile_models_context(
    shell: &Shell,
    cwd: &str,
    cx: &App,
) -> (
    Vec<String>,
    Vec<crate::settings::ModelChoice>,
    Vec<Value>,
    serde_json::Map<String, Value>,
    Vec<(Kind, monocode_core::accounts::Profile)>,
) {
    let hidden = hidden_providers(&shell.workspace.preferences, cwd);
    let hidden_models = shell.workspace.preferences.hidden_models_for(cwd);
    let center = crate::accounts::get(cx).map(|c| c.read(cx));
    let account_kinds: Vec<Kind> = Kind::ALL
        .into_iter()
        .filter(|k| monocode_core::accounts::supports_profiles(*k))
        .collect();
    let accounts: Vec<Value> = center
        .map(|center| {
            account_kinds
                .iter()
                .flat_map(|kind| center.accounts(*kind))
                .map(|a| {
                    let mut value = json!({"id": a.id, "provider": a.provider, "label": a.label});
                    if a.id == monocode_core::accounts::DEFAULT {
                        value["isDefault"] = json!(true);
                    }
                    value
                })
                .collect()
        })
        .unwrap_or_default();
    let selected: serde_json::Map<String, Value> = account_kinds
        .iter()
        .map(|k| {
            (
                k.id().to_owned(),
                json!(center.map(|c| c.selected_id(*k, cwd)).unwrap_or_default()),
            )
        })
        .collect();
    let profiles: Vec<(Kind, monocode_core::accounts::Profile)> = Kind::ALL
        .into_iter()
        .map(|k| {
            let profile = center.map(|c| c.selected(k, cwd)).unwrap_or_default();
            (k, profile)
        })
        .collect();
    (hidden, hidden_models, accounts, selected, profiles)
}

#[allow(clippy::too_many_arguments)]
fn build_mobile_models_payload(
    kind: Kind,
    model: Option<String>,
    settings: HashMap<String, String>,
    access: AccessMode,
    account: Option<String>,
    hidden: Vec<String>,
    hidden_models: Vec<crate::settings::ModelChoice>,
    accounts: Vec<Value>,
    selected: serde_json::Map<String, Value>,
    profiles: Vec<(Kind, monocode_core::accounts::Profile)>,
    outside: Option<&dyn crate::outside::Outside>,
) -> Value {
    let account = account.filter(|_| monocode_core::accounts::supports_profiles(kind));
    let harnesses: Vec<Kind> = profiles
        .iter()
        .map(|(k, _)| *k)
        .filter(|k| !hidden.iter().any(|h| h == k.id()))
        .filter(|k| outside.is_some_and(|outside| outside.binary(*k).is_some()))
        .collect();
    let mut current_model = mobile_catalog::model_id(kind, model.as_deref());
    let models: Vec<Value> = profiles
        .iter()
        .filter(|(k, _)| harnesses.contains(k))
        .flat_map(|(k, profile)| {
            let rows = outside
                .and_then(|outside| outside.models(*k, profile).ok())
                .unwrap_or_default();
            let current = (*k == kind)
                .then(|| mobile_catalog::current_model_id(kind, model.as_deref(), &rows));
            if let Some(id) = &current {
                current_model = id.clone();
            }
            mobile_catalog::visible_models(*k, current.as_deref(), rows, &hidden_models)
                .into_iter()
                .map(move |m| catalog_model(*k, m))
        })
        .collect();
    let mut current = json!({
        "harness": kind.id(),
        "model": current_model,
        "modelSettings": settings,
        "runtimeMode": access.id(),
    });
    if let Some(account) = account {
        current["providerAccountId"] = json!(account);
    }
    json!({
        "harnesses": harnesses.iter().map(|k| json!({"id": k.id(), "label": k.label()})).collect::<Vec<_>>(),
        "models": models,
        "runtimeModes": crate::conversation::mobile_access_modes()
            .map(|(id, label, hint)| json!({"id": id, "label": label, "hint": hint}))
            .collect::<Vec<_>>(),
        "accounts": accounts,
        "selectedAccounts": selected,
        "current": current,
    })
}

impl Shell {
    pub(super) fn init_mobile_host(&mut self, cx: &mut Context<Self>) {
        if !crate::outside::live(cx) {
            return;
        }
        let Some(path) = self
            .store
            .data_dir()
            .map(|dir| dir.join("mobile-access.json"))
        else {
            return;
        };
        let (host, events) = match MobileHost::open(path) {
            Ok(opened) => opened,
            Err(error) => {
                self.error = Some(format!("Mobile access: {error}"));
                return;
            }
        };
        host.enable_catalog_pull();
        self.mobile.host = Some(host);
        // Close the link and release the router mapping with the app.
        cx.on_app_quit(|this, _| {
            this.shutdown_mobile_host();
            async {}
        })
        .detach();
        cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this
                    .update_in(cx, |this, window, cx| {
                        this.handle_mobile_event(event, window, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn shutdown_mobile_host(&mut self) {
        self.mobile.git_jobs.clear();
        self.mobile.git_order.clear();
        self.mobile.watches.clear();
        if let Some(host) = &self.mobile.host {
            host.shutdown();
        }
    }

    pub(super) fn mobile_status(&self) -> Option<Status> {
        self.mobile.host.as_ref().map(MobileHost::status)
    }

    pub(super) fn mobile_configure(
        &mut self,
        enabled: bool,
        open_router: bool,
        remote_address: String,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.mobile.host.clone() else {
            return;
        };
        if !enabled {
            self.mobile.invite = None;
            self.mobile.watches.clear();
            self.mobile.git_jobs.clear();
            self.mobile.git_order.clear();
        }
        // Binding the port and reading the keyring can block.
        let work = cx
            .background_executor()
            .spawn(async move { host.configure(enabled, open_router, &remote_address) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.error = Some(format!("Mobile access: {error}"));
                }
                this.sync_settings(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Starts listening if needed, awaits configuration, and opens an invite
    /// without polling.
    pub(super) fn mobile_pair(&mut self, cx: &mut Context<Self>) {
        let Some(status) = self.mobile_status() else {
            return;
        };
        if status.enabled && status.listening {
            self.mobile_invite(cx);
            return;
        }
        let Some(host) = self.mobile.host.clone() else {
            return;
        };
        let work = cx
            .background_executor()
            .spawn(async move { host.configure(true, status.open_router, &status.remote_address) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        if this
                            .mobile_status()
                            .is_some_and(|s| s.enabled && s.listening)
                        {
                            this.mobile_invite(cx);
                        }
                    }
                    Err(error) => {
                        this.error = Some(format!("Mobile access: {error}"));
                    }
                }
                this.sync_settings(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn mobile_invite(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.mobile.host.clone() else {
            return;
        };
        let work = cx.background_executor().spawn(async move { host.invite() });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(invite) => this.mobile.invite = Some(invite),
                    Err(error) => this.error = Some(format!("Mobile access: {error}")),
                }
                this.sync_settings(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn mobile_cancel_invite(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.mobile.host {
            host.cancel_invite();
        }
        self.mobile.invite = None;
        self.sync_settings(cx);
    }

    pub(super) fn mobile_revoke(&mut self, device_id: &str, cx: &mut Context<Self>) {
        if let Some(host) = &self.mobile.host
            && let Err(error) = host.revoke(device_id)
        {
            self.error = Some(format!("Mobile access: {error}"));
        }
        self.sync_settings(cx);
    }

    fn handle_mobile_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Request(request) => self.handle_mobile_request(request, window, cx),
            Event::Catalog(request) => self.pull_mobile_catalog(request, cx),
            Event::Watch(start) => self.start_mobile_watch(start, cx),
            Event::WatchStop(id) => {
                self.mobile.watches.remove(&id);
            }
        }
    }

    // MARK: catalog

    /// Projects on the rail and those Monos work in.
    fn mobile_projects(&self, cx: &App) -> Vec<String> {
        let mut paths: Vec<String> = Vec::new();
        let monos = self
            .monos
            .as_ref()
            .map(|m| {
                m.read(cx)
                    .monos()
                    .iter()
                    .flat_map(|mono| mono.projects.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for path in self.workspace.projects().iter().cloned().chain(monos) {
            if !path.is_empty()
                && path != "~"
                && !paths.iter().any(|p| {
                    monocode_core::files::path_key(p) == monocode_core::files::path_key(&path)
                })
            {
                paths.push(path);
            }
        }
        paths
    }

    fn mobile_project_path(&self, id: &str, cx: &App) -> Result<String, String> {
        self.mobile_projects(cx)
            .into_iter()
            .find(|path| project_id(path) == id)
            .ok_or_else(|| "Project is no longer available".into())
    }

    /// What a new session in `cwd` starts with, as a new desktop tab would.
    fn mobile_defaults(&self, cwd: &str, cx: &App) -> (Kind, Option<String>, AccessMode) {
        let choice = self.new_chat_choice(cwd);
        let model = choice
            .model
            .and_then(|model| monocode_core::store::native_model(&model, choice.kind.id()));
        (choice.kind, model, crate::pickers::default_access(cx))
    }

    fn mobile_catalog_sessions(&self, paths: &[String], cx: &App) -> Vec<CatalogEntry> {
        self.order
            .iter()
            .filter(|id| !self.sessions.is_sidebar_hidden(**id))
            .filter_map(|&id| {
                let metadata = self.session_metadata(id, cx)?;
                let draft = metadata.has_any_draft();
                let summary = metadata.summary;
                if summary.archived
                    || !summary.has_messages
                    || self.orchestration_worker(id)
                    || self
                        .monos
                        .as_ref()
                        .is_some_and(|m| m.read(cx).hidden_session(id))
                {
                    return None;
                }
                let key = monocode_core::files::path_key(&summary.cwd);
                let project = paths
                    .iter()
                    .find(|path| monocode_core::files::path_key(path) == key)?;
                let live = self.sessions.view(id).map(|view| {
                    let view = view.read(cx);
                    mobile_catalog::LiveSession {
                        loaded: view.history_loaded(),
                        metadata: monocode_core::store::MobileSessionMetadata {
                            model: view.mobile_model().map(str::to_owned),
                            branch: view.branch_name().map(str::to_owned),
                            worktree_cwd: view.settings().worktree_cwd.clone(),
                            worktree_removed: view.settings().worktree_removed,
                            access: view.settings().access,
                        },
                        busy: view.is_busy(),
                        waiting: match view.mobile_waiting(cx) {
                            Some(crate::conversation::MobileWaiting::Approval) => Some("approval"),
                            Some(crate::conversation::MobileWaiting::Question) => Some("question"),
                            None => None,
                        },
                    }
                });
                Some(CatalogEntry {
                    id,
                    project: project_id(project),
                    summary: summary.clone(),
                    live,
                    draft,
                })
            })
            .collect()
    }

    fn pull_mobile_catalog(&mut self, request: CatalogRequest, cx: &mut Context<Self>) {
        let task = self.build_mobile_catalog(cx);
        cx.spawn(async move |_, _| request.reply(task.await))
            .detach();
    }

    fn build_mobile_catalog(&mut self, cx: &mut Context<Self>) -> Task<Result<Catalog, String>> {
        #[cfg(test)]
        {
            self.mobile.catalog_builds += 1;
        }
        let paths = self.mobile_projects(cx);
        let projects: Vec<CatalogProject> = paths
            .iter()
            .map(|path| {
                let appearance = self.appearance(path, cx);
                let (kind, model, access) = self.mobile_defaults(path, cx);
                CatalogProject {
                    id: project_id(path),
                    path: path.clone(),
                    name: appearance.label(path),
                    machine: "Desktop".into(),
                    branch: String::new(),
                    color: hex(appearance.color(path)),
                    additions: 0,
                    deletions: 0,
                    default_harness: kind.id().into(),
                    default_model_name: pickers::cached_model_name(kind, model.as_deref())
                        .to_string(),
                    default_runtime_mode: access.id().into(),
                    default_model: model.map(|model| mobile_catalog::model_id(kind, Some(&model))),
                    mascot: appearance.mascot,
                }
            })
            .collect();
        let entries = self.mobile_catalog_sessions(&paths, cx);
        struct LiveMonoSnapshot {
            status: String,
            busy: bool,
            history_loaded: bool,
            rows_len: usize,
            harness: String,
            model: String,
            last_message: String,
            last_active_at: u64,
        }
        let monos: Vec<(monocode_core::mono::Mono, Option<LiveMonoSnapshot>)> = self
            .monos
            .as_ref()
            .map(|m| {
                let manager = m.read(cx);
                manager
                    .monos()
                    .iter()
                    .map(|mono| {
                        let live = manager.open_chat(&mono.id).map(|chat| {
                            let chat = chat.read(cx);
                            let history_loaded = chat.history_loaded();
                            let rows = chat.transcript().read(cx).source_rows();
                            let rows_len = rows.len();
                            let last_message = if !history_loaded {
                                self.mobile
                                    .mono_previews
                                    .get(&chat.summary().id)
                                    .filter(|cached| cached.updated_at == chat.summary().updated_at)
                                    .map(|cached| cached.text.clone())
                                    .unwrap_or_default()
                            } else if !chat.is_busy()
                                && let Some(cached) =
                                    self.mobile.mono_previews.get(&chat.summary().id)
                                && cached.updated_at == chat.summary().updated_at
                                && cached.rows_len == rows_len
                            {
                                cached.text.clone()
                            } else {
                                turns::last_message_text(rows)
                            };
                            LiveMonoSnapshot {
                                status: chat.mono_status().to_owned(),
                                busy: chat.is_busy(),
                                history_loaded,
                                rows_len,
                                harness: chat.summary().provider.clone(),
                                model: mobile_catalog::model_id(
                                    Kind::from_id(&chat.summary().provider),
                                    chat.mobile_model(),
                                ),
                                last_message,
                                last_active_at: chat.summary().updated_at,
                            }
                        });
                        (mono.clone(), live)
                    })
                    .collect()
            })
            .unwrap_or_default();
        // A Mono's conversation not open here still shows its last message
        // on the phone, read from its saved history.
        let saved_monos: Vec<(i64, Option<u64>)> = monos
            .iter()
            .filter(|(_, live)| live.is_none())
            .filter_map(|(mono, _)| mono.session_id)
            .map(|id| (id, self.sessions.summary(id).map(|s| s.updated_at)))
            .collect();
        let mut previews = self.mobile.mono_previews.clone();
        for (mono, live) in &monos {
            if let (Some(id), Some(live)) = (mono.session_id, live)
                && live.history_loaded
                && !live.busy
            {
                previews.insert(
                    id,
                    MonoPreview {
                        updated_at: live.last_active_at,
                        rows_len: live.rows_len,
                        text: live.last_message.clone(),
                    },
                );
            }
        }
        let store = self.store.clone();
        let mut ids = self.mobile.ids.clone();
        let work = cx.background_executor().spawn(async move {
            let saved = {
                let store = locked(&store)?;
                for id in entries
                    .iter()
                    .map(|entry| entry.id)
                    .chain(monos.iter().filter_map(|(mono, _)| mono.session_id))
                {
                    if let std::collections::hash_map::Entry::Vacant(entry) = ids.entry(id)
                        && let Ok(value) = store.persisted_session_id(id)
                    {
                        entry.insert(value);
                    }
                }
                for (id, updated_at) in &saved_monos {
                    let fresh = previews
                        .get(id)
                        .is_some_and(|p| updated_at.is_some_and(|at| at == p.updated_at));
                    if fresh {
                        continue;
                    }
                    let Ok(history) = store.load(*id) else {
                        continue;
                    };
                    let text = turns::last_message_text(&history.rows);
                    previews.insert(
                        *id,
                        MonoPreview {
                            updated_at: updated_at.unwrap_or(0),
                            rows_len: history.rows.len(),
                            text,
                        },
                    );
                }
                previews.retain(|id, _| monos.iter().any(|(mono, _)| mono.session_id == Some(*id)));
                store.mobile_session_metadata()?
            };
            let mut branches = HashMap::new();
            let projects: Vec<CatalogProject> = projects
                .into_iter()
                .map(|mut project| {
                    project.branch = mobile_catalog::checkout_branch(&project.path, &mut branches);
                    project
                })
                .collect();
            let mut sessions = Vec::new();
            for entry in entries {
                let Some(id) = ids.get(&entry.id) else {
                    continue;
                };
                let metadata = mobile_catalog::metadata(
                    saved.get(&entry.id).unwrap_or(&Default::default()),
                    entry.live.as_ref(),
                );
                let branch = if !metadata.worktree_removed
                    && metadata
                        .branch
                        .as_ref()
                        .is_none_or(|branch| branch.is_empty())
                {
                    mobile_catalog::checkout_branch(
                        metadata
                            .worktree_cwd
                            .as_deref()
                            .unwrap_or(&entry.summary.cwd),
                        &mut branches,
                    )
                } else {
                    String::new()
                };
                let mut session = mobile_catalog::session(
                    &entry.summary,
                    id,
                    &entry.project,
                    &metadata,
                    entry.live.as_ref(),
                    &branch,
                );
                session.draft = entry.draft;
                sessions.push(session);
            }
            sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
            let monos: Vec<CatalogMono> = monos
                .into_iter()
                .map(|(mono, live)| {
                    let session_id = mono.session_id.and_then(|id| ids.get(&id).cloned());
                    let preview = mono.session_id.and_then(|id| previews.get(&id));
                    let mut entry = CatalogMono {
                        id: mono.id.clone(),
                        name: mono.label(),
                        mascot: mono.mascot,
                        color: hex(mono.color),
                        project_ids: mono.projects.iter().map(|p| project_id(p)).collect(),
                        unread: 0,
                        status: "idle".into(),
                        busy: false,
                        live: live.is_some(),
                        last_message: preview.map_or_else(String::new, |p| p.text.clone()),
                        last_active_at: preview.map_or(0, |p| p.updated_at),
                        session_id,
                        subsessions: mono.subsessions,
                        harness: None,
                        model: None,
                    };
                    if let Some(live) = live {
                        entry.status = live.status;
                        entry.busy = live.busy;
                        entry.harness = Some(live.harness);
                        entry.model = Some(live.model);
                        entry.last_message = live.last_message;
                        entry.last_active_at = live.last_active_at;
                    }
                    entry
                })
                .collect();
            Ok::<_, String>((
                // `monoTools`: this desktop answers the phone's Mono profile,
                // editing, reset, delete and create; the older app doesn't,
                // and its phones hide them. `push`: it notifies phones through
                // Expo, so they no longer post their own alerts. `monoFiles`:
                // it reads and saves a Mono's soul and memory for the phone.
                Catalog {
                    projects,
                    monos,
                    sessions,
                    mono_tools: true,
                    push: true,
                    mono_files: true,
                },
                ids,
                previews,
            ))
        });
        cx.spawn(async move |this, cx| {
            let (catalog, ids, previews) = work.await?;
            let _ = this.update(cx, |this, _| {
                this.mobile.ids = ids;
                this.mobile.mono_previews = previews;
            });
            Ok(catalog)
        })
    }

    // MARK: requests

    fn mobile_target(&self, id: &str, cx: &App) -> Result<Target, String> {
        if let Some(mono) = id.strip_prefix("mono:") {
            return self
                .monos
                .as_ref()
                .is_some_and(|m| m.read(cx).contains(mono))
                .then(|| Target::Mono(mono.to_owned()))
                .ok_or_else(|| "Mono is no longer available".into());
        }
        let session = self
            .mobile
            .ids
            .iter()
            .find(|(_, persisted)| *persisted == id)
            .map(|(id, _)| *id)
            .or_else(|| self.store.resolve_existing_session_id_cached(id))
            .filter(|id| self.sessions.contains(*id))
            .ok_or("Session is no longer available")?;
        Ok(Target::Session(session))
    }

    /// The sessions a Mono started, as the cards in its chat show them on the
    /// phone: the phone's IDs for each and the project it runs in, its title
    /// and how it stands. None for a session's own conversation.
    fn mobile_launches(&mut self, target: &Target, cx: &App) -> HashMap<i64, Value> {
        let Target::Mono(mono_id) = target else {
            return HashMap::new();
        };
        let Some(mono) = self
            .monos
            .as_ref()
            .and_then(|m| m.read(cx).mono(mono_id).cloned())
        else {
            return HashMap::new();
        };
        let views = crate::monos::cards::launch_views(&mono, self, cx);
        let signature: Vec<(i64, &'static str, String, String, String, String)> = {
            let mut sig: Vec<_> = views
                .iter()
                .map(|(&id, view)| {
                    (
                        id,
                        view.state,
                        view.title.clone(),
                        view.harness.clone(),
                        view.cwd.clone(),
                        view.project.clone(),
                    )
                })
                .collect();
            sig.sort_unstable_by_key(|(id, ..)| *id);
            sig
        };
        if let Some(cached) = self.mobile.mono_launches.get(mono_id)
            && cached.signature == signature
        {
            return cached.cards.clone();
        }
        let projects = self.mobile_projects(cx);
        let cards: HashMap<i64, Value> = views
            .into_iter()
            .map(|(id, view)| {
                // A worktree's session belongs to the project it was made from.
                let cwd = view.cwd.as_str();
                let project = projects
                    .iter()
                    .find(|path| {
                        monocode_core::files::path_key(path) == monocode_core::files::path_key(cwd)
                    })
                    .or_else(|| {
                        mono.projects.iter().find(|path| {
                            projects.contains(path) && cwd.starts_with(path.as_str())
                        })
                    });
                let name = match project {
                    Some(path) => self.appearance(path, cx).label(path),
                    None => std::path::Path::new(cwd)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                };
                let phone_id = self.mobile_session_id(id);
                let card = json!({
                    "id": phone_id,
                    "projectId": project_id(project.map_or(cwd, String::as_str)),
                    "project": name,
                    "title": monocode_core::session_title::display_title(&view.title, &view.harness),
                    "harness": view.harness,
                    // One the desktop can't find any more reads as done.
                    "state": if view.state == "unavailable" { "done" } else { view.state },
                });
                (id, card)
            })
            .collect();
        self.mobile.mono_launches.insert(
            mono_id.clone(),
            CachedLaunches {
                signature,
                cards: cards.clone(),
            },
        );
        cards
    }

    pub(super) fn mobile_session_id(&mut self, id: i64) -> String {
        if let Some(value) = self.mobile.ids.get(&id) {
            return value.clone();
        }
        let Some(value) = self.store.persisted_session_id_cached(id) else {
            return id.to_string();
        };
        self.mobile.ids.insert(id, value.clone());
        value
    }

    fn handle_mobile_request(
        &mut self,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match request.method {
            AppMethod::ConversationRead | AppMethod::ConversationOlder => {
                self.mobile_read(request, cx)
            }
            AppMethod::ModelsList => self.mobile_models(request, cx),
            AppMethod::AccountsUsage => self.mobile_usage(request, cx),
            AppMethod::MonoDocument => self.mobile_document(request, cx),
            AppMethod::MonoProfile
            | AppMethod::MonoUpdate
            | AppMethod::MonoReset
            | AppMethod::MonoDelete
            | AppMethod::MonoCreate => self.mobile_mono(request, cx),
            AppMethod::MonoFile | AppMethod::MonoSaveFile => self.mobile_mono_file(request, cx),
            AppMethod::ProjectFileHighlight => {
                let job = string(&request.params, "job").unwrap_or_default();
                let from = request.params["from"].as_u64().unwrap_or(0) as usize;
                request.reply(Ok(project::file_highlight(&job, from)));
            }
            AppMethod::ProjectGitAction => self.mobile_git_action(request, cx),
            AppMethod::ComposerRead => self.mobile_composer_read(request, cx),
            AppMethod::ProjectChanges
            | AppMethod::ProjectWorktrees
            | AppMethod::ProjectFiles
            | AppMethod::ProjectFile
            | AppMethod::ProjectSearch
            | AppMethod::ProjectGit => self.mobile_project(request, cx),
            AppMethod::SessionStart
            | AppMethod::SessionHandoff
            | AppMethod::ConversationSend
            | AppMethod::ComposerWrite
            | AppMethod::SessionConfigure
            | AppMethod::SessionRespondApproval
            | AppMethod::SessionResumeUsage
            | AppMethod::SessionResumeUsageAtReset
            | AppMethod::SessionAnswerQuestion
            | AppMethod::SessionKeepQuestionOpen
            | AppMethod::SessionCancel
            | AppMethod::SessionRename
            | AppMethod::SessionDelete
            | AppMethod::SessionArchive => self.mobile_command(request, window, cx),
        }
    }

    /// Project reads run on the background executor against a checked root.
    fn mobile_project(&mut self, request: Request, cx: &mut Context<Self>) {
        let params = request.params.clone();
        let cwd =
            match self.mobile_project_path(&string(&params, "projectId").unwrap_or_default(), cx) {
                Ok(cwd) => cwd,
                Err(error) => return request.reply(Err(error)),
            };
        let method = request.method;
        let device = request.device_id.clone();
        let work = cx.background_executor().spawn(async move {
            let cwd = PathBuf::from(cwd);
            let worktree = params["worktreePath"].as_str();
            let path = string(&params, "path").unwrap_or_default();
            match method {
                AppMethod::ProjectWorktrees => project::worktrees(&cwd),
                AppMethod::ProjectChanges => {
                    project::changes(&project::resolve_root(&cwd, worktree)?, worktree)
                }
                AppMethod::ProjectFiles => {
                    project::files(&project::resolve_root(&cwd, worktree)?, &path)
                }
                AppMethod::ProjectFile => {
                    project::file(&project::resolve_root(&cwd, worktree)?, &path)
                }
                AppMethod::ProjectSearch => project::search(
                    &device,
                    &project::resolve_root(&cwd, worktree)?,
                    params["query"].as_str().unwrap_or_default(),
                ),
                AppMethod::ProjectGit => project::git(&project::resolve_root(&cwd, worktree)?),
                _ => Err("Unsupported mobile operation".into()),
            }
        });
        cx.spawn(async move |_, _| request.reply(work.await))
            .detach();
    }

    /// Staging, committing, pushing and pull requests, as the Changes panel
    /// runs them. A slow action keeps running; the phone asks again with the
    /// same command ID until it is done, and asking again never reruns it.
    fn mobile_git_action(&mut self, request: Request, cx: &mut Context<Self>) {
        let signature = request.params.to_string();
        let result = match self.mobile.git_jobs.get(&request.command_id) {
            Some(job) if job.signature != signature => {
                return request.reply(Err(
                    "Command ID was already used with different input".into()
                ));
            }
            Some(job) => job.result.clone(),
            None => {
                let cwd = match self.mobile_project_path(
                    &string(&request.params, "projectId").unwrap_or_default(),
                    cx,
                ) {
                    Ok(cwd) => cwd,
                    Err(error) => return request.reply(Err(error)),
                };
                let result = crate::schedule::Slot::new();
                let slot = result.clone();
                let cancel = Arc::new(AtomicBool::new(false));
                let task_cancel = cancel.clone();
                let params = request.params.clone();
                let chosen = cx
                    .try_global::<crate::settings::Preferences>()
                    .and_then(|p| p.background_text_model());
                let outside = crate::outside::get(cx);
                cx.background_executor()
                    .spawn(async move {
                        let cwd = PathBuf::from(cwd);
                        let outcome = project::resolve_root(&cwd, params["worktreePath"].as_str())
                            .and_then(|root| {
                                project::git_action(
                                    &root,
                                    &params,
                                    outside.as_deref(),
                                    chosen,
                                    task_cancel,
                                )
                            });
                        slot.set(outcome);
                    })
                    .detach();
                if self.mobile.git_jobs.len() >= MAX_GIT_JOBS
                    && let Some(oldest) = self.mobile.git_order.pop_front()
                {
                    self.mobile.git_jobs.remove(&oldest);
                }
                self.mobile.git_order.push_back(request.command_id.clone());
                self.mobile.git_jobs.insert(
                    request.command_id.clone(),
                    GitJob {
                        signature,
                        result: result.clone(),
                        cancel,
                    },
                );
                result
            }
        };
        let timeout = cx.background_executor().timer(GIT_ACTION_WAIT);
        cx.spawn(async move |this, cx| {
            match crate::schedule::within(result.wait(), timeout).await {
                Some(done) => {
                    // The Changes panel and badges read the new state too.
                    let _ = this.update(cx, |this, cx| this.sync_git(cx));
                    request.reply(done)
                }
                None => request.reply(Ok(json!({"pending": true}))),
            }
        })
        .detach();
    }

    /// A conversation as the phone shows it: its latest turns, or a page of
    /// older ones before a turn it already has.
    fn mobile_read(&mut self, request: Request, cx: &mut Context<Self>) {
        let conversation = string(&request.params, "conversationId").unwrap_or_default();
        let target = match self.mobile_target(&conversation, cx) {
            Ok(target) => target,
            Err(error) => return request.reply(Err(error)),
        };
        let older = request.method == AppMethod::ConversationOlder;
        let before = string(&request.params, "before").unwrap_or_default();
        let limit = (request.params["limit"]
            .as_u64()
            .unwrap_or(DEFAULT_TAIL as u64) as usize)
            .clamp(1, MAX_PAGE);
        // Before a turn of an older page the phone already holds: the store
        // has the rest.
        if older && let Some((cursor, at)) = page_turn(&before) {
            return self.mobile_older_page(request, &target, cursor, Some(at), limit, cx);
        }
        let page = move |snapshot: &Snapshot| -> Result<Read, String> {
            let source = snapshot.source();
            let list = turns::prepare(&source);
            let ids = list.ids();
            if older {
                let (start, end, more) = watch::before(ids, &before, limit)?;
                // At the top of the loaded rows; a long Mono keeps the rest in
                // the store.
                if start == end
                    && let Some(cursor) = snapshot.history
                {
                    return Ok(Read::Page(cursor));
                }
                return Ok(Read::Done(json!({
                    "turns": list.build(&source, start..end),
                    "older": more || snapshot.history.is_some(),
                })));
            }
            let start = ids.len().saturating_sub(READ_TURNS);
            Ok(Read::Done(json!({
                "id": conversation,
                "messages": turns::messages(snapshot.rows),
                "turns": list.build(&source, start..ids.len()),
                "busy": snapshot.busy,
                "approvals": snapshot.approvals,
                "usageLimit": snapshot.usage_limit,
                "older": start > 0 || snapshot.history.is_some(),
                "question": snapshot.question,
            })))
        };
        match self.with_live_snapshot(&target, cx, &page) {
            Some(Ok(Read::Done(value))) => request.reply(Ok(value)),
            Some(Ok(Read::Page(cursor))) => {
                self.mobile_older_page(request, &target, cursor, None, limit, cx)
            }
            Some(Err(error)) => request.reply(Err(error)),
            None => {
                let load = self.load_saved(&target, cx);
                cx.spawn(async move |this, cx| {
                    match load.await.and_then(|saved| page(&saved_snapshot(&saved))) {
                        Ok(Read::Done(value)) => request.reply(Ok(value)),
                        Ok(Read::Page(cursor)) => {
                            let _ = this.update(cx, |this, cx| {
                                this.mobile_older_page(request, &target, cursor, None, limit, cx)
                            });
                        }
                        Err(error) => request.reply(Err(error)),
                    }
                })
                .detach();
            }
        }
    }

    /// Turns from the store page at `cursor`, above the loaded rows: before
    /// its turn starting at row `before`, or with none its newest. Their IDs
    /// name the page, so the turns the phone has keep theirs.
    fn mobile_older_page(
        &mut self,
        request: Request,
        target: &Target,
        cursor: i64,
        before: Option<usize>,
        limit: usize,
        cx: &mut Context<Self>,
    ) {
        let (session, name) = match target {
            Target::Session(id) => (Some(*id), None),
            Target::Mono(mono) => {
                let found = self.monos.as_ref().and_then(|m| {
                    let mono = m.read(cx).mono(mono)?;
                    Some((mono.session_id, mono.label()))
                });
                (found.as_ref().and_then(|f| f.0), found.map(|f| f.1))
            }
        };
        let Some(session) = session else {
            return request.reply(Ok(json!({"turns": [], "older": false})));
        };
        // Drawn as the loaded turns are, from the open chat or the summary.
        let look = self
            .with_live_snapshot(target, cx, |s| PageLook {
                mono: s.mono.clone(),
                launches: s.launches.clone(),
                cwd: s.cwd.to_owned(),
                harness: s.harness.to_owned(),
                model: s.model.clone(),
            })
            .unwrap_or_else(|| {
                let summary = self.sessions.summary(session).cloned();
                PageLook {
                    mono: name,
                    launches: self.mobile_launches(target, cx),
                    cwd: summary.as_ref().map(|s| s.cwd.clone()).unwrap_or_default(),
                    harness: summary.map(|s| s.provider).unwrap_or_default(),
                    model: None,
                }
            });
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let store = locked(&store)?;
            older_page(&store, session, cursor, before, limit, look)
        });
        cx.spawn(async move |_, _| request.reply(work.await))
            .detach();
    }

    /// Runs `f` on the open chat's transcript when its history is in memory.
    fn with_live_snapshot<T>(
        &mut self,
        target: &Target,
        cx: &App,
        f: impl FnOnce(&Snapshot) -> T,
    ) -> Option<T> {
        let (view, mono) = match target {
            Target::Session(id) => (self.sessions.view(*id)?.clone(), None),
            Target::Mono(id) => {
                let manager = self.monos.as_ref()?.read(cx);
                let name = manager.mono(id).map(|m| m.label());
                (manager.open_chat(id)?, name)
            }
        };
        if !view.read(cx).history_loaded() {
            return None;
        }
        // Built for every streamed frame, so only once there's history to show.
        let launches = self.mobile_launches(target, cx);
        let chat = view.read(cx);
        let waiting = match chat.mobile_waiting(cx) {
            Some(crate::conversation::MobileWaiting::Approval) => Some("Waiting for approval"),
            Some(crate::conversation::MobileWaiting::Question) => Some("Waiting for answers"),
            None => None,
        };
        let snapshot = Snapshot {
            usage_limit: chat.mobile_usage_limit(cx),
            rows: chat.transcript().read(cx).source_rows(),
            turns: chat.receipts(),
            cwd: &chat.summary().cwd,
            harness: &chat.summary().provider,
            model: chat.mobile_model().map(str::to_owned),
            busy: chat.is_busy(),
            waiting,
            mono,
            pending: chat.mobile_pending(cx),
            approvals: chat.mobile_approvals(),
            launches: &launches,
            question: chat.mobile_question(cx),
            history: chat.transcript().read(cx).older_history_cursor(),
        };
        Some(f(&snapshot))
    }

    fn load_saved(
        &mut self,
        target: &Target,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<Saved>, String>> {
        let (id, mono) = match target {
            Target::Session(id) => (Some(*id), None),
            Target::Mono(mono) => {
                let manager = self.monos.as_ref().map(|m| m.read(cx));
                let found = manager.and_then(|m| m.mono(mono));
                (found.and_then(|m| m.session_id), found.map(|m| m.label()))
            }
        };
        let summary = id.and_then(|id| self.sessions.summary(id).cloned());
        let launches = self.mobile_launches(target, cx);
        let store = self.store.clone();
        cx.background_executor().spawn(async move {
            let Some(id) = id else {
                // A Mono that has not talked yet.
                return Ok(Arc::new(Saved {
                    id: 0,
                    settings: Settings::default(),
                    receipts: Default::default(),
                    rows: Vec::new(),
                    harness: String::new(),
                    cwd: String::new(),
                    history: None,
                    mono,
                    launches,
                }));
            };
            let rows = store.remote().load(id)?.rows;
            let store = locked(&store)?;
            let history = store.history_before(id)?;
            let settings = store.agent_settings(id)?.unwrap_or_default();
            let receipts = store.turn_receipts(id)?;
            let (harness, cwd) = match summary {
                Some(summary) => (summary.provider, summary.cwd),
                None => store
                    .session(id)?
                    .map(|s| (s.provider, s.cwd))
                    .ok_or("Session is no longer available")?,
            };
            Ok(Arc::new(Saved {
                id,
                settings,
                receipts,
                rows,
                harness,
                cwd,
                history,
                mono,
                launches,
            }))
        })
    }

    // MARK: watches

    fn start_mobile_watch(&mut self, start: WatchStart, cx: &mut Context<Self>) {
        let target = match self.mobile_target(&start.conversation_id, cx) {
            Ok(target) => target,
            Err(error) => return start.accept(Err(error)),
        };
        let id = start.id.clone();
        self.mobile.watches.insert(
            id,
            Watch {
                target,
                tail: (start.tail.unwrap_or(DEFAULT_TAIL as u64) as usize).clamp(1, MAX_PAGE),
                from: start.from.clone(),
                incremental: start.incremental,
                baseline: None,
                saved: None,
                loading: false,
                dirty: true,
                turns: turns::TurnCache::default(),
                observed: None,
                _observers: Vec::new(),
            },
        );
        start.accept(Ok(()));
        // The phone waits for its first frame; send it straight away.
        self.push_mobile_watches(cx);
    }

    fn mark_mobile_watch_dirty(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(watch) = self.mobile.watches.get_mut(id) {
            watch.dirty = true;
            self.schedule_mobile_push(cx);
        }
    }

    fn mark_target_watches_dirty(&mut self, target: &Target, cx: &mut Context<Self>) {
        let mut any = false;
        for watch in self.mobile.watches.values_mut() {
            if &watch.target == target {
                watch.dirty = true;
                any = true;
            }
        }
        if any {
            self.schedule_mobile_push(cx);
        }
    }

    fn reset_target_watches(&mut self, target: &Target) {
        for watch in self.mobile.watches.values_mut() {
            if &watch.target == target {
                watch.saved = None;
                watch.observed = None;
                watch._observers.clear();
                watch.dirty = true;
            }
        }
    }

    pub(super) fn arm_mobile_watches_for_session(&mut self, session: i64, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .mobile
            .watches
            .iter()
            .filter(|(_, watch)| watch.target == Target::Session(session))
            .map(|(id, _)| id.clone())
            .collect();
        self.arm_watch_ids(&ids, cx);
    }

    pub(super) fn arm_mobile_watches(&mut self, cx: &mut Context<Self>) {
        self.mobile.mono_launches.clear();
        let ids: Vec<String> = self.mobile.watches.keys().cloned().collect();
        self.arm_watch_ids(&ids, cx);
    }

    fn arm_watch_ids(&mut self, ids: &[String], cx: &mut Context<Self>) {
        let mut armed = false;
        for id in ids {
            let before = self.mobile.watches.get(id).and_then(|w| w.observed);
            self.observe_mobile_watch(id, cx);
            if let Some(watch) = self.mobile.watches.get_mut(id)
                && watch.observed != before
            {
                watch.saved = None;
                watch.dirty = true;
                armed = true;
            }
        }
        if armed {
            self.schedule_mobile_push(cx);
        }
    }

    pub(super) fn invalidate_mobile_watch_saved(&mut self, session: i64) {
        for watch in self.mobile.watches.values_mut() {
            if watch.target == Target::Session(session) {
                watch.saved = None;
            }
        }
    }

    fn schedule_mobile_push(&mut self, cx: &mut Context<Self>) {
        if self.mobile.push_scheduled || self.mobile.watches.is_empty() {
            return;
        }
        self.mobile.push_scheduled = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PUSH_INTERVAL).await;
            let _ = this.update(cx, |this, cx| {
                this.mobile.push_scheduled = false;
                this.push_mobile_watches(cx);
            });
        })
        .detach();
    }

    /// Follows the chat a watch shows, so each change becomes a frame.
    fn observe_mobile_watch(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(watch) = self.mobile.watches.get(id) else {
            return;
        };
        let view = match &watch.target {
            Target::Session(session) => self.sessions.view(*session).cloned(),
            Target::Mono(mono) => self.monos.as_ref().and_then(|m| m.read(cx).open_chat(mono)),
        };
        let Some(view) = view else {
            return;
        };
        if watch.observed == Some(view.entity_id()) {
            return;
        }
        let transcript = view.read(cx).transcript().clone();
        let watch_id = id.to_owned();
        let watch_id_tx = watch_id.clone();
        let observers = vec![
            cx.observe(&view, move |this, _, cx| {
                this.mark_mobile_watch_dirty(&watch_id, cx);
            }),
            cx.observe(&transcript, move |this, _, cx| {
                this.mark_mobile_watch_dirty(&watch_id_tx, cx);
            }),
        ];
        if let Some(watch) = self.mobile.watches.get_mut(id) {
            watch.observed = Some(view.entity_id());
            watch._observers = observers;
            watch.saved = None;
        }
    }

    fn push_mobile_watches(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.mobile.host.clone() else {
            return;
        };
        let ids: Vec<String> = self
            .mobile
            .watches
            .iter()
            .filter(|(_, watch)| watch.dirty)
            .map(|(id, _)| id.clone())
            .collect();
        let mut again = false;
        for id in ids {
            self.observe_mobile_watch(&id, cx);
            let Some(watch) = self.mobile.watches.get_mut(&id) else {
                continue;
            };
            watch.dirty = false;
            let target = watch.target.clone();
            let (tail, from, incremental) = (watch.tail, watch.from.clone(), watch.incremental);
            let saved = watch.saved.clone();
            let mut turn_cache = std::mem::take(&mut watch.turns);
            let frame = |snapshot: &Snapshot, turn_cache: &mut turns::TurnCache| {
                let source = snapshot.source();
                let list = turns::prepare(&source);
                let ids = list.ids();
                let (start, from, older) = watch::window(ids, from.as_deref(), tail);
                // Turns above the loaded rows are older history too.
                let older = older || snapshot.history.is_some();
                let built = list.build_cached(&source, start..ids.len(), turn_cache);
                (
                    from,
                    older,
                    built,
                    snapshot.busy,
                    snapshot.question.clone(),
                    snapshot.approvals.clone(),
                    snapshot.usage_limit.clone(),
                )
            };
            let (live, built) = match self
                .with_live_snapshot(&target, cx, |snapshot| frame(snapshot, &mut turn_cache))
            {
                Some(built) => (true, built),
                None => match saved {
                    Some(saved) => (false, frame(&saved_snapshot(&saved), &mut turn_cache)),
                    None => {
                        if let Some(watch) = self.mobile.watches.get_mut(&id) {
                            watch.turns = turn_cache;
                        }
                        self.load_mobile_watch(&id, cx);
                        continue;
                    }
                },
            };
            let Some(watch) = self.mobile.watches.get_mut(&id) else {
                continue;
            };
            watch.turns = turn_cache;
            if live {
                watch.saved = None;
            }
            let (from, older, built, busy, question, approvals, usage_limit) = built;
            watch.from = from;
            let Some((update, baseline)) = watch::update_arcs(
                watch.baseline.as_ref(),
                watch::Conversation {
                    busy,
                    older,
                    question: &question,
                    turns: &built,
                    approvals: &approvals,
                    usage_limit: &usage_limit,
                },
                incremental,
            ) else {
                continue;
            };
            match host.push(&id, update) {
                Ok(()) => watch.baseline = Some(baseline),
                // The phone is behind; the next push sends from the old baseline.
                Err(Push::Busy) => {
                    watch.dirty = true;
                    again = true;
                }
                Err(Push::Gone) => {
                    self.mobile.watches.remove(&id);
                }
            }
        }
        if again {
            self.schedule_mobile_push(cx);
        }
    }

    /// A watched session that is not open is read from disk once.
    fn load_mobile_watch(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(watch) = self.mobile.watches.get_mut(id) else {
            return;
        };
        if watch.loading {
            return;
        }
        watch.loading = true;
        let target = watch.target.clone();
        let load = self.load_saved(&target, cx);
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |this, cx| {
                let Some(watch) = this.mobile.watches.get_mut(&id) else {
                    return;
                };
                watch.loading = false;
                match result {
                    Ok(saved) => {
                        let limited = saved.settings.usage_limit.is_some();
                        let target = watch.target.clone();
                        watch.saved = Some(saved);
                        watch.dirty = true;
                        // A limited conversation needs the desktop clock even when
                        // first opened from a phone: reset labels and eligibility
                        // must advance without another transcript row arriving.
                        if limited {
                            let view = match target {
                                Target::Session(session) => this.ensure_session(session, cx),
                                Target::Mono(mono) => this
                                    .monos
                                    .clone()
                                    .and_then(|m| m.update(cx, |m, cx| m.pane_chat(&mono, cx))),
                            };
                            if let Some(view) = view {
                                view.update(cx, |v, cx| v.load(cx));
                            }
                        }
                        this.push_mobile_watches(cx);
                    }
                    Err(error) => {
                        if let Some(host) = &this.mobile.host {
                            let _ = host.push(&id, json!({"error": error}));
                        }
                        this.mobile.watches.remove(&id);
                    }
                }
            });
        })
        .detach();
    }

    // MARK: commands

    fn mobile_command(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) {
        let signature = json!([request.method.as_str(), request.params]).to_string();
        match self.mobile.receipts.get(&request.command_id) {
            Some(Receipt::Pending(seen) | Receipt::Done(seen, _)) if *seen != signature => {
                return request.reply(Err(
                    "Command ID was already used with different input".into()
                ));
            }
            Some(Receipt::Done(_, result)) => return request.reply(result.clone()),
            Some(Receipt::Pending(_)) => {
                return request.reply(Err("Desktop is still working on this; try again".into()));
            }
            None => {}
        }
        if self.mobile.receipts.len() >= MAX_RECEIPTS
            && let Some(oldest) = self.mobile.receipt_order.pop_front()
        {
            self.mobile.receipts.remove(&oldest);
        }
        self.mobile
            .receipt_order
            .push_back(request.command_id.clone());
        self.mobile.receipts.insert(
            request.command_id.clone(),
            Receipt::Pending(signature.clone()),
        );
        let command = request.command_id.clone();
        let finish = move |this: &mut Shell, request: Request, result: Result<Value, String>| {
            // A failed command may be retried with the same ID.
            match &result {
                Ok(_) => {
                    this.mobile.receipts.insert(
                        command.clone(),
                        Receipt::Done(signature.clone(), result.clone()),
                    );
                }
                Err(_) => {
                    this.mobile.receipts.remove(&command);
                }
            }
            request.reply(result);
        };
        match request.method {
            AppMethod::SessionStart => self.mobile_start(request, finish, cx),
            AppMethod::SessionHandoff => self.mobile_handoff(request, finish, cx),
            AppMethod::ConversationSend => self.mobile_send(request, finish, cx),
            method => {
                let result = self.mobile_session_command(method, &request.params, window, cx);
                finish(self, request, result);
            }
        }
    }

    fn mobile_session_command(
        &mut self,
        method: AppMethod,
        params: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        let conversation = string(params, "conversationId").unwrap_or_default();
        let target = self.mobile_target(&conversation, cx)?;
        let reply = json!({"sessionId": conversation});
        match (method, &target) {
            (AppMethod::SessionCancel, Target::Session(id)) => {
                if let Some(view) = self.sessions.view(*id).cloned() {
                    view.update(cx, |v, cx| v.stop_if_busy(cx));
                }
                Ok(reply)
            }
            (AppMethod::SessionCancel, Target::Mono(mono)) => {
                if let Some(chat) = self.monos.as_ref().and_then(|m| m.read(cx).open_chat(mono)) {
                    chat.update(cx, |v, cx| v.stop_if_busy(cx));
                }
                Ok(reply)
            }
            (AppMethod::SessionResumeUsage | AppMethod::SessionResumeUsageAtReset, target) => {
                let automatic = if method == AppMethod::SessionResumeUsageAtReset {
                    Some(
                        params["enabled"]
                            .as_bool()
                            .ok_or("Choose whether to resume at reset")?,
                    )
                } else {
                    None
                };
                let view = match target {
                    Target::Session(id) => self.ensure_session(*id, cx),
                    Target::Mono(mono) => self
                        .monos
                        .clone()
                        .and_then(|m| m.update(cx, |m, cx| m.pane_chat(mono, cx))),
                }
                .ok_or("This conversation is still opening on desktop; try again")?;
                view.update(cx, |v, cx| {
                    v.mobile_resume_usage(&params["token"], automatic, cx)
                })?;
                Ok(reply)
            }
            (AppMethod::SessionConfigure, target) => {
                let view = match target {
                    Target::Session(id) => self.ensure_session(*id, cx),
                    Target::Mono(mono) => self
                        .monos
                        .clone()
                        .and_then(|m| m.update(cx, |m, cx| m.pane_chat(mono, cx))),
                }
                .ok_or("This conversation is still opening on desktop; try again")?;
                let model = match (
                    string(params, "harness").as_deref().and_then(Kind::parse),
                    string(params, "model"),
                ) {
                    (Some(kind), Some(model)) if model.len() <= 256 => {
                        Some((kind, monocode_core::store::native_model(&model, kind.id())))
                    }
                    _ => None,
                };
                let settings = model_settings(params);
                let access = params["runtimeMode"]
                    .as_str()
                    .filter(|mode| {
                        crate::conversation::mobile_access_modes().any(|(id, ..)| id == *mode)
                    })
                    .map(AccessMode::from_id);
                view.update(cx, |v, cx| {
                    v.load(cx);
                    v.mobile_configure(model, &settings, access, cx);
                });
                Ok(reply)
            }
            (AppMethod::SessionRename, Target::Session(id)) => {
                let title = params["title"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                if title.is_empty() || title.chars().count() > 200 {
                    return Err("Enter a title under 200 characters".into());
                }
                let id = *id;
                self.remote_edit(
                    "rename the session",
                    &[id],
                    super::remote_sessions::RemoteEdit::Title(title),
                    cx,
                );
                self.invalidate_chrome(cx);
                cx.notify();
                Ok(reply)
            }
            (AppMethod::SessionArchive, Target::Session(id)) => {
                if self
                    .session_metadata(*id, cx)
                    .is_some_and(|m| !m.summary.archived)
                {
                    self.set_archived(*id, true, false, cx);
                }
                Ok(reply)
            }
            (AppMethod::SessionDelete, Target::Session(id)) => {
                self.delete_session(*id, window, cx);
                Ok(reply)
            }
            (AppMethod::ComposerWrite, _) => self.mobile_composer_write(params, cx),
            (AppMethod::SessionRespondApproval, target) => {
                let view = match target {
                    Target::Session(id) => self.sessions.view(*id).cloned(),
                    Target::Mono(mono) => {
                        self.monos.as_ref().and_then(|m| m.read(cx).open_chat(mono))
                    }
                }
                .ok_or("Open this session on the desktop to respond")?;
                view.update(cx, |v, cx| v.mobile_respond_approval(params, cx))?;
                Ok(reply)
            }
            (AppMethod::SessionAnswerQuestion | AppMethod::SessionKeepQuestionOpen, target) => {
                let view = match target {
                    Target::Session(id) => self.sessions.view(*id).cloned(),
                    Target::Mono(mono) => {
                        self.monos.as_ref().and_then(|m| m.read(cx).open_chat(mono))
                    }
                }
                .ok_or("This question was already answered")?;
                let request_id = params["requestId"]
                    .as_u64()
                    .ok_or("This question was already answered")?;
                // Keeping it open sends no reply, only holds a timed question.
                let answer = method == AppMethod::SessionAnswerQuestion;
                let answered = answer.then(|| &params["reply"]);
                view.update(cx, |v, cx| {
                    v.mobile_answer_question(request_id, answered, cx)
                })?;
                Ok(reply)
            }
            (AppMethod::SessionRename, Target::Mono(_)) => {
                Err("A Mono's conversation can't be renamed".into())
            }
            (AppMethod::SessionArchive | AppMethod::SessionDelete, Target::Mono(_)) => {
                Err("This session can't be changed from the phone".into())
            }
            _ => Err("Unsupported mobile command".into()),
        }
    }

    fn mobile_send(
        &mut self,
        request: Request,
        finish: impl FnOnce(&mut Shell, Request, Result<Value, String>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let conversation = string(&request.params, "conversationId").unwrap_or_default();
        let staged = (|| {
            let target = self.mobile_target(&conversation, cx)?;
            let text = message_text(&request.params)?;
            Ok::<_, String>((target, text))
        })();
        // The composer revision the phone's text was based on.
        let draft_rev = request.params["draftRev"].as_u64();
        let (target, text) = match staged {
            Ok(staged) => staged,
            Err(error) => return finish(self, request, Err(error)),
        };
        let stage = self.stage_mobile_attachments(&request.params, cx);
        cx.spawn(async move |this, cx| {
            let attachments = stage.await;
            let _ = this.update(cx, |this, cx| {
                let result = attachments.and_then(|attachments| match &target {
                    Target::Session(id) => {
                        let view = this
                            .ensure_session(*id, cx)
                            .ok_or("Session is no longer available")?;
                        view.update(cx, |v, cx| {
                            v.clear_composer_text_sent_from_phone(&text, draft_rev, cx);
                            v.mobile_submit(text, attachments, cx)
                        });
                        this.mobile.started.insert(*id);
                        Ok(())
                    }
                    Target::Mono(mono) => this
                        .monos
                        .clone()
                        .ok_or("Mono is no longer available")?
                        .update(cx, |m, cx| {
                            m.mobile_send(
                                mono,
                                text,
                                attachments
                                    .iter()
                                    .map(|p| p.to_string_lossy().into_owned())
                                    .collect(),
                                cx,
                            )
                        }),
                });
                let result = result.map(|()| json!({"sessionId": conversation}));
                this.mark_target_watches_dirty(&target, cx);
                finish(this, request, result);
            });
        })
        .detach();
    }

    /// A reply handoff creates a draft, as the desktop response menu does.
    fn mobile_handoff(
        &mut self,
        request: Request,
        finish: impl FnOnce(&mut Shell, Request, Result<Value, String>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let params = request.params.clone();
        let prepared = (|| {
            let target =
                self.mobile_target(&string(&params, "conversationId").unwrap_or_default(), cx)?;
            if !matches!(target, Target::Session(_)) {
                return Err("A Mono's conversation can't be handed off".to_owned());
            }
            let kind = string(&params, "harness")
                .as_deref()
                .and_then(Kind::parse)
                .ok_or("Choose another provider")?;
            let model = string(&params, "model")
                .filter(|m| !m.is_empty() && m.len() <= 256)
                .ok_or("Choose a model")?;
            let live = self.with_live_snapshot(&target, cx, |snapshot| {
                let source = snapshot.source();
                (snapshot.rows.to_vec(), handoff_turn(&source, &params))
            });
            let Target::Session(id) = target else {
                unreachable!()
            };
            let summary = self
                .sessions
                .summary(id)
                .ok_or("Session is no longer available")?;
            let title = summary.title.clone();
            let account = self.mobile_account(kind, &summary.cwd, &params, cx)?;
            Ok::<_, String>((Target::Session(id), kind, model, live, title, account))
        })();
        let (target, kind, model, live, title, account) = match prepared {
            Ok(value) => value,
            Err(error) => return finish(self, request, Err(error)),
        };
        let saved = self.load_saved(&target, cx);
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let saved = saved.await?;
            if saved.settings.worktree_removed {
                return Err("This working copy was removed".into());
            }
            let snapshot = saved_snapshot(&saved);
            let source = snapshot.source();
            let (rows, built) =
                live.unwrap_or_else(|| (saved.rows.clone(), handoff_turn(&source, &params)));
            let selected = built
                .iter()
                .find(|turn| turn["id"] == params["turnId"])
                .filter(|turn| turn["footer"] == true)
                .ok_or("This reply is no longer available for handoff")?;
            let from = selected["handoffFrom"]
                .as_str()
                .ok_or("This reply can't be handed off")?;
            if kind.id() == from {
                return Err("Choose another provider".into());
            }
            let start = selected["id"]
                .as_str()
                .and_then(|id| id.strip_prefix('t'))
                .and_then(|at| at.parse::<usize>().ok())
                .ok_or("Invalid reply")?;
            let mut settings = Settings {
                account,
                model: monocode_core::store::native_model(&model, kind.id()),
                access: saved.settings.access,
                worktree_cwd: saved.settings.worktree_cwd.clone(),
                handoff: Some(monocode_core::agent::Handoff {
                    from: from.into(),
                    brief: monocode_core::response::handoff(handoff_rows_through(&rows, start)),
                }),
                ..Settings::default()
            };
            let mut chosen = model_settings(&params);
            settings.effort = chosen.remove("effort");
            settings.fast = chosen.remove("fast").as_deref() == Some("true");
            settings.thinking = chosen.remove("thinking").map(|v| v == "true");
            settings.model_settings = chosen;
            let store = locked(&store)?;
            let mut summary = store.create(kind.id(), &saved.cwd)?;
            summary.title = title;
            store.title(summary.id, &summary.title)?;
            store.configure_agent(summary.id, kind.id(), &settings)?;
            Ok::<_, String>((summary, settings))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let result = result.map(|(summary, settings)| {
                    let id = summary.id;
                    this.add(summary, cx);
                    if let Some(view) = this.sessions.view(id).cloned() {
                        view.update(cx, |view, cx| view.install_transfer(settings, None, cx));
                    }
                    this.order.retain(|s| *s != id);
                    this.order.insert(0, id);
                    this.invalidate_chrome(cx);
                    this.save(cx);
                    cx.notify();
                    json!({"sessionId": this.mobile_session_id(id)})
                });
                finish(this, request, result);
            });
        })
        .detach();
    }

    /// A new session from the phone, set up as a new desktop tab would be and
    /// to the phone's model sheet choice, then sent its first message.
    pub(super) fn mobile_start(
        &mut self,
        request: Request,
        finish: impl FnOnce(&mut Shell, Request, Result<Value, String>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let params = request.params.clone();
        let prepared = (|| {
            let text = message_text(&params)?;
            let cwd =
                self.mobile_project_path(&string(&params, "projectId").unwrap_or_default(), cx)?;
            let (default_kind, default_model, default_access) = self.mobile_defaults(&cwd, cx);
            let chosen = string(&params, "harness").as_deref().and_then(Kind::parse);
            let kind = chosen.unwrap_or(default_kind);
            let model = start_model(
                &self.workspace.preferences,
                &cwd,
                chosen,
                string(&params, "model"),
                default_model,
            );
            let access = params["runtimeMode"]
                .as_str()
                .filter(|mode| {
                    crate::conversation::mobile_access_modes().any(|(id, ..)| id == *mode)
                })
                .map_or(default_access, AccessMode::from_id);
            let account = self.mobile_account(kind, &cwd, &params, cx)?;
            Ok::<_, String>((text, cwd, kind, model, access, account))
        })();
        let (text, cwd, kind, model, access, account) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return finish(self, request, Err(error)),
        };
        let defaults = session_loading::NewSessionDefaults::read(
            new_chat_choice::NewChatChoice { kind, model },
            &cwd,
            cx,
        );
        let chosen_settings = model_settings(&params);
        let stage = self.stage_mobile_attachments(&params, cx);
        let store = self.store.clone();
        let new_worktree = params["workspaceMode"] == "worktree";
        let work = cx.background_executor().spawn(async move {
            let attachments = stage.await?;
            let root = PathBuf::from(&cwd);
            let worktree = match params["worktreePath"].as_str() {
                Some(path) => Some(
                    project::resolve_root(&root, Some(path))?
                        .to_string_lossy()
                        .into_owned(),
                ),
                None => None,
            };
            let store = locked(&store)?;
            let (summary, settings) = defaults.create_with(
                &store,
                &cwd,
                session_loading::NewSessionOverrides {
                    access: Some(access),
                    account: Some(account),
                    model_settings: Some(chosen_settings),
                    merge_model_settings: true,
                    new_worktree,
                    worktree_cwd: worktree,
                    ..Default::default()
                },
            )?;
            Ok::<_, String>((summary, settings, attachments))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let result = result.map(|(summary, settings, attachments)| {
                    let id = summary.id;
                    this.mobile.started.insert(id);
                    this.add(summary, cx);
                    if let Some(view) = this.sessions.view(id).cloned() {
                        view.update(cx, |v, cx| {
                            v.install_transfer(settings, None, cx);
                            v.mobile_submit(text, attachments, cx);
                        });
                    }
                    this.order.retain(|s| *s != id);
                    this.order.insert(0, id);
                    this.invalidate_chrome(cx);
                    this.save(cx);
                    cx.notify();
                    json!({"sessionId": this.mobile_session_id(id)})
                });
                finish(this, request, result);
            });
        })
        .detach();
    }

    // MARK: notifications

    /// Sends a session's notice to paired phones: always a Mono's, and
    /// another's while a phone started its current turn, which its finish
    /// ends. Not while the desktop shows that session in front of the user.
    pub(super) fn notify_mobile(
        &mut self,
        summary: &Session,
        category: &str,
        body: &str,
        cx: &mut Context<Self>,
    ) {
        let id = summary.id;
        let from_phone = if category == "agentFinished" {
            self.mobile.started.remove(&id)
        } else {
            self.mobile.started.contains(&id)
        };
        // A Mono's own chat, or one of its habit runs.
        let mono = self.monos.as_ref().and_then(|monos| {
            let mono = monos.read(cx).notification_mono(id)?;
            Some((mono.id.clone(), mono.label(), mono.session_id != Some(id)))
        });
        if self.mobile.host.is_none()
            || (mono.is_none() && !from_phone)
            || (self.window_active && self.notice_session_visible(id, cx))
        {
            return;
        }
        let body = delivery::clip_body(body);
        let notice = match mono {
            Some((mono, name, habit)) => notify::Notice {
                title: name,
                subtitle: None,
                body: if body.is_empty() {
                    "Sent you a message".into()
                } else {
                    body
                },
                // A habit run's question is in its own session, not the
                // Mono's chat: the phone opens it as it does a Mono's
                // sessions, in any project.
                data: if habit && self.sessions.contains(id) {
                    let mut data = self.mobile_notice_session(summary, cx);
                    data["monoId"] = json!(mono);
                    data
                } else {
                    json!({"monoId": mono})
                },
            },
            None => {
                let (project, _) = self.mobile_notice_project(summary, cx);
                notify::Notice {
                    title: monocode_core::session_title::display_title(
                        &summary.title,
                        &summary.provider,
                    )
                    .to_owned(),
                    subtitle: Some(project),
                    body: if body.is_empty() {
                        "Finished".into()
                    } else {
                        body
                    },
                    data: self.mobile_notice_session(summary, cx),
                }
            }
        };
        // A Mono's own messages are their own category; its questions and
        // approvals are like any agent's.
        let category = if self
            .monos
            .as_ref()
            .is_some_and(|monos| monos.read(cx).notification_mono(id).is_some())
            && category != "agentInput"
        {
            "monoMessages"
        } else {
            category
        };
        self.send_mobile_notice(category, notice, cx);
    }

    /// The project a session's notice is filed under, by name and path.
    fn mobile_notice_project(&self, summary: &Session, cx: &App) -> (String, String) {
        let key = monocode_core::files::path_key(&summary.cwd);
        let path = self
            .mobile_projects(cx)
            .into_iter()
            .find(|path| monocode_core::files::path_key(path) == key)
            .unwrap_or_else(|| summary.cwd.clone());
        (self.appearance(&path, cx).label(&path), path)
    }

    /// Where a tap on a session's notice opens it on the phone.
    fn mobile_notice_session(&mut self, summary: &Session, cx: &App) -> Value {
        let (_, path) = self.mobile_notice_project(summary, cx);
        json!({
            "projectId": project_id(&path),
            "sessionId": self.mobile_session_id(summary.id),
        })
    }

    /// A turn the phone started ended with no finish to tell it of, as when
    /// it was stopped: the session's next turns are the desktop's again.
    pub(super) fn mobile_turn_ended(&mut self, id: i64) {
        self.mobile.started.remove(&id);
    }

    /// A Mono's report, posted to its chat on its own.
    pub(super) fn notify_mobile_post(&mut self, session: i64, body: &str, cx: &mut Context<Self>) {
        if let Some(view) = self.notification_chat(session, cx) {
            let summary = view.read(cx).summary().clone();
            self.notify_mobile(&summary, "monoMessages", body, cx);
        }
    }

    /// Hands a notice to the host, which sends it now or, while the user is
    /// at this Mac, once they are away.
    fn send_mobile_notice(
        &mut self,
        category: &str,
        notice: notify::Notice,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.mobile.host.clone() else {
            return;
        };
        if host.push_tokens(category).is_empty() {
            return;
        }
        // Refresh attendance right before handing the notice over so the first
        // alert while at the desk is held without a background 1s poll.
        self.poll_presence(cx);
        host.notice(category, notice);
        if host.has_held_notices() {
            self.wake_mobile_presence(cx);
        }
    }

    pub(super) fn has_held_mobile_notices(&self) -> bool {
        self.mobile
            .host
            .as_ref()
            .is_some_and(MobileHost::has_held_notices)
    }

    /// Tells the host where the user is, so phone notices wait for them to
    /// leave: idle for the chosen time, or the screen locked.
    pub(super) fn poll_presence(&mut self, cx: &App) {
        let Some(host) = self.mobile.host.clone() else {
            return;
        };
        let prefs = &self.workspace.preferences;
        let attendance = match crate::notifications::platform::idle_seconds() {
            Some(idle) if prefs.phone_alerts_when_away => {
                let limit = f64::from(prefs.phone_away_minutes.max(1)) * 60.;
                if idle >= limit || crate::notifications::platform::screen_locked() {
                    Attendance::Away
                } else {
                    Attendance::AtDesk
                }
            }
            _ => Attendance::Ignore,
        };
        let mut report = Report {
            attendance,
            ..Report::default()
        };
        if attendance != Attendance::Ignore {
            for view in self.notification_chats(cx) {
                let chat = view.read(cx);
                if chat.needs_approval() {
                    let id = chat.summary().id;
                    report.waiting.push(self.mobile_session_id(id));
                }
            }
            if self.window_active
                && let Some(id) = self.workspace.active
                && self.notice_session_visible(id, cx)
            {
                report.viewing = Some(self.mobile_session_id(id));
            }
        }
        host.set_presence(report);
    }

    /// The account a new session uses: the phone's pick, checked against the
    /// final provider, else the project's selection.
    fn mobile_account(
        &self,
        kind: Kind,
        cwd: &str,
        params: &Value,
        cx: &App,
    ) -> Result<monocode_core::accounts::Profile, String> {
        let Some(center) = crate::accounts::get(cx) else {
            return Ok(Default::default());
        };
        let center = center.read(cx);
        let Some(id) = params.get("providerAccountId").filter(|v| !v.is_null()) else {
            return Ok(center.selected(kind, cwd));
        };
        if !monocode_core::accounts::supports_profiles(kind) {
            return Err("This provider does not support account switching".into());
        }
        match id.as_str() {
            Some(id) if center.exists(kind, id) => Ok(center.profile(id)),
            _ => Err(
                "Account is no longer available. Choose another account in the model picker."
                    .into(),
            ),
        }
    }

    /// Files a phone sent with a message, as `{ name, mimeType, data }` in
    /// base64, written where pasted files go and checked as attachments are.
    fn stage_mobile_attachments(
        &self,
        params: &Value,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<PathBuf>, String>> {
        let value = params["attachments"].clone();
        let store = self.store.clone();
        cx.background_executor().spawn(async move {
            if value.is_null() {
                return Ok(Vec::new());
            }
            let items = value
                .as_array()
                .filter(|items| items.len() <= MAX_ATTACHMENTS)
                .ok_or(format!("Attach up to {MAX_ATTACHMENTS} files"))?;
            if items.is_empty() {
                return Ok(Vec::new());
            }
            let root = locked(&store)?
                .data_dir()
                .map(Path::to_path_buf)
                .unwrap_or_else(std::env::temp_dir)
                .join("attachments");
            write_attachments(&root, items)
        })
    }

    // MARK: models and accounts

    /// What the phone's model sheet offers: each provider the desktop picker
    /// shows, their models and settings, the permission modes, the accounts,
    /// and what the conversation or a new session in the project runs with.
    fn mobile_models(&mut self, request: Request, cx: &mut Context<Self>) {
        enum ResolvedTarget {
            Ready {
                cwd: String,
                kind: Kind,
                model: Option<String>,
                settings: HashMap<String, String>,
                access: AccessMode,
                account: Option<String>,
            },
            SavedSession {
                id: i64,
                cwd: String,
                kind: Kind,
            },
            SavedMono {
                id: i64,
            },
        }
        let params = request.params.clone();
        let resolved = match string(&params, "conversationId") {
            Some(conversation) => self.mobile_target(&conversation, cx).and_then(|target| {
                let view = match &target {
                    Target::Session(id) => self.sessions.view(*id).cloned(),
                    Target::Mono(mono) => {
                        self.monos.as_ref().and_then(|m| m.read(cx).open_chat(mono))
                    }
                };
                match view {
                    Some(view) => {
                        let v = view.read(cx);
                        Ok(ResolvedTarget::Ready {
                            cwd: v.summary().cwd.clone(),
                            kind: Kind::from_id(&v.summary().provider),
                            model: v.mobile_model().map(str::to_owned),
                            settings: v.mobile_model_settings(),
                            access: v.settings().access,
                            account: Some(v.settings().account.id.clone()),
                        })
                    }
                    None => match target {
                        Target::Session(id) => {
                            let summary = self
                                .sessions
                                .summary(id)
                                .ok_or("Session is no longer available")?;
                            Ok(ResolvedTarget::SavedSession {
                                id,
                                cwd: summary.cwd.clone(),
                                kind: Kind::from_id(&summary.provider),
                            })
                        }
                        // Not open here: what its saved conversation runs with.
                        Target::Mono(mono) => {
                            let id = self
                                .monos
                                .as_ref()
                                .and_then(|m| m.read(cx).mono(&mono)?.session_id)
                                .ok_or(
                                    "This conversation is still opening on desktop; try again",
                                )?;
                            if let Some(summary) = self.sessions.summary(id) {
                                Ok(ResolvedTarget::SavedSession {
                                    id,
                                    cwd: summary.cwd.clone(),
                                    kind: Kind::from_id(&summary.provider),
                                })
                            } else {
                                Ok(ResolvedTarget::SavedMono { id })
                            }
                        }
                    },
                }
            }),
            None => self
                .mobile_project_path(&string(&params, "projectId").unwrap_or_default(), cx)
                .map(|cwd| {
                    let (kind, model, access) = self.mobile_defaults(&cwd, cx);
                    let mut settings = HashMap::new();
                    if let Some(effort) = crate::pickers::preferred_effort(kind.id(), cx) {
                        settings.insert("effort".into(), effort);
                    }
                    ResolvedTarget::Ready {
                        cwd,
                        kind,
                        model,
                        settings,
                        access,
                        account: None,
                    }
                }),
        };
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err(error) => return request.reply(Err(error)),
        };
        let store = self.store.clone();
        match resolved {
            ResolvedTarget::Ready {
                cwd,
                kind,
                model,
                settings,
                access,
                account,
            } => {
                let (hidden, hidden_models, accounts, selected, profiles) =
                    mobile_models_context(self, &cwd, cx);
                let outside = crate::outside::get(cx);
                let work = cx.background_executor().spawn(async move {
                    Ok(build_mobile_models_payload(
                        kind,
                        model,
                        settings,
                        access,
                        account,
                        hidden,
                        hidden_models,
                        accounts,
                        selected,
                        profiles,
                        outside.as_deref(),
                    ))
                });
                cx.spawn(async move |_, _| request.reply(work.await))
                    .detach();
            }
            ResolvedTarget::SavedSession { id, cwd, kind } => {
                let (hidden, hidden_models, accounts, selected, profiles) =
                    mobile_models_context(self, &cwd, cx);
                let outside = crate::outside::get(cx);
                let work = cx.background_executor().spawn(async move {
                    let settings = store.read(|s| s.agent_settings(id))?.unwrap_or_default();
                    Ok(build_mobile_models_payload(
                        kind,
                        settings.model.clone(),
                        mobile_settings_of(&settings),
                        settings.access,
                        Some(settings.account.id.clone()),
                        hidden,
                        hidden_models,
                        accounts,
                        selected,
                        profiles,
                        outside.as_deref(),
                    ))
                });
                cx.spawn(async move |_, _| request.reply(work.await))
                    .detach();
            }
            ResolvedTarget::SavedMono { id } => {
                cx.spawn(async move |this, cx| {
                    let loaded = cx
                        .background_executor()
                        .spawn(async move {
                            store.read(|s| {
                                let session = s
                                    .session(id)?
                                    .ok_or_else(|| "Session is no longer available".to_string())?;
                                let settings = s.agent_settings(id)?.unwrap_or_default();
                                Ok((session.cwd, Kind::from_id(&session.provider), settings))
                            })
                        })
                        .await;
                    let (cwd, kind, settings) = match loaded {
                        Ok(loaded) => loaded,
                        Err(error) => return request.reply(Err(error)),
                    };
                    let Ok(((hidden, hidden_models, accounts, selected, profiles), outside)) = this
                        .read_with(cx, |this, cx| {
                            (
                                mobile_models_context(this, &cwd, cx),
                                crate::outside::get(cx),
                            )
                        })
                    else {
                        return request.reply(Err("Window unavailable".into()));
                    };
                    let payload = cx
                        .background_executor()
                        .spawn(async move {
                            build_mobile_models_payload(
                                kind,
                                settings.model.clone(),
                                mobile_settings_of(&settings),
                                settings.access,
                                Some(settings.account.id.clone()),
                                hidden,
                                hidden_models,
                                accounts,
                                selected,
                                profiles,
                                outside.as_deref(),
                            )
                        })
                        .await;
                    request.reply(Ok(payload));
                })
                .detach();
            }
        }
    }

    /// A document a Mono wrote, for the phone's reader: only one a Mono's
    /// chat lists, read from the store when the roster has no body for it.
    fn mobile_document(&mut self, request: Request, cx: &mut Context<Self>) {
        let id = string(&request.params, "documentId").unwrap_or_default();
        let listed = self
            .monos
            .as_ref()
            .and_then(|monos| monos.read(cx).mobile_document_lookup(&id));
        let Some((mono, session, native, document)) = listed else {
            return request.reply(Err("This document is no longer available".into()));
        };
        // A visual runs here and goes as its rendered tree, which the phone
        // draws with the same dither; its source stays on the desktop.
        let reply = |document: monocode_core::mono::Document| {
            let mut value =
                json!({"title": document.title, "kind": document.kind, "body": document.body});
            if document.kind == "visual" {
                match visual_tree(&document.body) {
                    Ok(tree) => value["tree"] = tree,
                    Err(error) => value["treeError"] = json!(error),
                }
            }
            value
        };
        if let Some(document) = document.clone().filter(|d| !d.body.is_empty()) {
            return request.reply(Ok(reply(document)));
        }
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let db = locked(&store)?;
            match document {
                Some(mut written) if native => {
                    written.body = db.mono_body(&mono, &id)?.unwrap_or_default();
                    Ok(Some(written))
                }
                Some(visual) if visual.kind == "visual" => match session {
                    Some(session) => db.mono_visual(session, &id),
                    None => Ok(None),
                },
                _ => db.mono_document(&id),
            }
        });
        cx.spawn(async move |_, _| {
            request.reply(work.await.and_then(|document| {
                document
                    .map(reply)
                    .ok_or_else(|| "This document is no longer available".into())
            }))
        })
        .detach();
    }

    /// A Mono's details for the phone's profile, or a change to its look.
    fn mobile_mono(&mut self, request: Request, cx: &mut Context<Self>) {
        let id = string(&request.params, "monoId").unwrap_or_default();
        let Some(monos) = self.monos.clone() else {
            return request.reply(Err("Mono is no longer available".into()));
        };
        let result = match request.method {
            AppMethod::MonoCreate => monos.update(cx, |monos, cx| monos.mobile_create(cx)),
            AppMethod::MonoReset | AppMethod::MonoDelete => {
                let reset = request.method == AppMethod::MonoReset;
                let result = monos.update(cx, |monos, cx| {
                    if reset {
                        monos.mobile_reset(&id, cx)
                    } else {
                        monos.mobile_delete(&id, cx)
                    }
                });
                if result.is_ok() {
                    self.mobile.mono_launches.remove(&id);
                    if reset {
                        // A reset chat is a new one: drop any stale saved snapshot so phones follow it.
                        self.reset_target_watches(&Target::Mono(id));
                        self.push_mobile_watches(cx);
                    }
                }
                result
            }
            AppMethod::MonoUpdate => {
                // Projects come as the phone's IDs; the roster keeps paths.
                let mut params = request.params.clone();
                if let Some(add) = string(&request.params, "addProject") {
                    match self.mobile_project_path(&add, cx) {
                        Ok(path) => params["addPath"] = json!(path),
                        Err(error) => return request.reply(Err(error)),
                    }
                }
                if let Some(remove) = string(&request.params, "removeProject") {
                    let paths: Vec<String> = monos
                        .read(cx)
                        .mono(&id)
                        .map(|mono| {
                            mono.projects
                                .iter()
                                .filter(|p| project_id(p) == remove)
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    params["removePaths"] = json!(paths);
                }
                monos.update(cx, |monos, cx| monos.mobile_update(&id, &params, cx))
            }
            AppMethod::MonoProfile => {
                let views = monos
                    .read(cx)
                    .mono(&id)
                    .map(|mono| self.mono_launch_views(mono, cx))
                    .unwrap_or_default();
                let work = monos.update(cx, |monos, cx| monos.mobile_profile(&id, views, cx));
                cx.spawn(async move |_, _| request.reply(work.await))
                    .detach();
                return;
            }
            _ => Err("Unsupported mobile operation".into()),
        };
        request.reply(result);
    }

    /// A Mono's soul or memory for the phone to read, or its edit to save.
    fn mobile_mono_file(&mut self, request: Request, cx: &mut Context<Self>) {
        let id = string(&request.params, "monoId").unwrap_or_default();
        let Some(monos) = self.monos.clone() else {
            return request.reply(Err("Mono is no longer available".into()));
        };
        let work = monos.update(cx, |monos, cx| monos.mobile_file(&id, &request.params, cx));
        cx.spawn(async move |_, _| request.reply(work.await))
            .detach();
    }

    /// The desktop footer's usage windows for a provider's accounts, from the
    /// same cache; only an explicit refresh probes again.
    fn mobile_usage(&mut self, request: Request, cx: &mut Context<Self>) {
        let Some(kind) = request.params["provider"]
            .as_str()
            .and_then(Kind::parse)
            .filter(|k| monocode_core::accounts::supports_profiles(*k))
        else {
            return request.reply(Err(
                "Usage is only available for Claude Code and Codex accounts".into(),
            ));
        };
        let Some(center) = crate::accounts::get(cx) else {
            return request.reply(Ok(json!({"accounts": {}})));
        };
        let refresh = request.params["refresh"] == true;
        let accounts: Vec<String> = center
            .read(cx)
            .accounts(kind)
            .iter()
            .map(|a| a.id.clone())
            .collect();
        center.update(cx, |center, cx| {
            for id in &accounts {
                center.refresh_account(kind, id, None, refresh, cx);
            }
        });
        let fetching = {
            let center = center.read(cx);
            accounts.iter().any(|id| {
                center
                    .usage_state(kind, id, None)
                    .is_some_and(|state| state.fetching)
            })
        };
        let (done_tx, done_rx) = async_channel::bounded::<()>(1);
        let observer = fetching.then(|| {
            let accounts_check = accounts.clone();
            cx.observe(&center, move |_, center, cx| {
                let center = center.read(cx);
                let still_fetching = accounts_check.iter().any(|id| {
                    center
                        .usage_state(kind, id, None)
                        .is_some_and(|state| state.fetching)
                });
                if !still_fetching {
                    let _ = done_tx.try_send(());
                }
            })
        });
        let show_remaining = self.workspace.preferences.show_remaining_usage;
        cx.spawn(async move |_, cx| {
            // Wait briefly for probes in flight, as the footer would.
            if observer.is_some() {
                let timeout = cx.background_executor().timer(USAGE_WAIT);
                let _ = crate::schedule::within(done_rx.recv(), timeout).await;
                drop(observer);
            }
            let result = cx.update(|cx| {
                let center = center.read(cx);
                let now = monocode_core::time::now_ms() as i64;
                let snapshots: serde_json::Map<String, Value> = accounts
                    .iter()
                    .map(|id| {
                        let state = center.usage_state(kind, id, None);
                        let status = center.status(kind, id);
                        let snapshot = state.and_then(|s| s.snapshot.as_ref());
                        let meters: Vec<Value> = snapshot
                            .map(|s| s.windows.as_slice())
                            .unwrap_or_default()
                            .iter()
                            .map(|window| {
                                let presentation = crate::accounts::WindowPresentation::new(
                                    window,
                                    now,
                                    show_remaining,
                                );
                                let reset = match window.resets_at {
                                    None => window.label(),
                                    Some(at) if at <= now => "reset due".into(),
                                    Some(at) => format!(
                                        "Resets in {}",
                                        monocode_core::time::duration(at - now)
                                    ),
                                };
                                json!({
                                    "title": window.short_title(),
                                    "usedPercent": presentation.used,
                                    "percent": presentation.shown,
                                    "label": presentation.short_label(),
                                    "reset": reset,
                                })
                            })
                            .collect();
                        (
                            id.clone(),
                            json!({
                                "status": {
                                    "tone": tone_id(status.tone),
                                    "label": status.label,
                                    "detail": status.detail,
                                },
                                "updatedAt": snapshot.map_or(0, |s| s.updated_at),
                                "stale": state.is_none_or(|s| s.fetching || s.error.is_some()),
                                "meters": meters,
                            }),
                        )
                    })
                    .collect();
                json!({"accounts": snapshots})
            });
            request.reply(Ok(result));
        })
        .detach();
    }
}

fn tone_id(tone: Tone) -> &'static str {
    match tone {
        Tone::Ready => "ready",
        Tone::Low => "low",
        Tone::Exhausted => "exhausted",
        Tone::Checking => "checking",
        _ => "unknown",
    }
}

/// An older page's turn ID, `p{cursor}t{row}`: its page's store cursor and
/// the row its turn starts at.
fn page_turn(id: &str) -> Option<(i64, usize)> {
    let (cursor, row) = id.strip_prefix('p')?.split_once('t')?;
    Some((cursor.parse().ok()?, row.parse().ok()?))
}

/// See `Shell::mobile_older_page`. Before a page's first turn it reads the
/// page before that one.
fn older_page(
    store: &monocode_core::store::Store,
    session: i64,
    mut cursor: i64,
    before: Option<usize>,
    limit: usize,
    mut look: PageLook,
) -> Result<Value, String> {
    if look.harness.is_empty()
        && let Some(saved) = store.session(session)?
    {
        look.harness = saved.provider;
        look.cwd = saved.cwd;
    }
    let mut page = store.load_before(session, cursor, false)?;
    let mut before = before.map(|row| format!("t{row}"));
    loop {
        // The page's turns, or None when the turn asked for is its first.
        let turns = {
            let snapshot = Snapshot {
                rows: &page.rows,
                turns: &page.turns,
                cwd: &look.cwd,
                harness: &look.harness,
                model: look.model.clone(),
                busy: false,
                waiting: None,
                mono: look.mono.clone(),
                pending: Vec::new(),
                approvals: json!([]),
                launches: &look.launches,
                question: Value::Null,
                history: page.before,
                usage_limit: Value::Null,
            };
            let source = snapshot.source();
            let list = turns::prepare(&source);
            let ids = list.ids();
            let end = match &before {
                Some(id) => ids
                    .iter()
                    .position(|turn| turn == id)
                    .ok_or("This part of the conversation is no longer available")?,
                None => ids.len(),
            };
            let start = end.saturating_sub(limit);
            (end > 0).then(|| (start, list.build(&source, start..end)))
        };
        let Some((start, mut built)) = turns else {
            // Before this page's first turn: the page above it, if any.
            let Some(above) = page.before else {
                return Ok(json!({"turns": [], "older": false}));
            };
            cursor = above;
            page = store.load_before(session, cursor, false)?;
            before = None;
            continue;
        };
        for turn in &mut built {
            let id = turn["id"].as_str().map(|id| format!("p{cursor}{id}"));
            if let Some(id) = id {
                turn["id"] = json!(id);
            }
            // Handoffs use the loaded transcript; archived page IDs cannot be resolved there.
            if let Some(turn) = turn.as_object_mut() {
                turn.remove("handoffFrom");
            }
        }
        return Ok(json!({"turns": built, "older": start > 0 || page.before.is_some()}));
    }
}

fn saved_snapshot(saved: &Saved) -> Snapshot<'_> {
    Snapshot {
        usage_limit: crate::conversation::mobile_usage_state(
            crate::conversation::MobileUsage {
                session_id: saved.id,
                provider: &saved.harness,
                model: saved.settings.model.as_deref(),
                settings: &saved.settings,
                receipts: &saved.receipts,
                busy: false,
                remote: is_remote_path(&saved.cwd),
            },
            saved.settings.usage_limit.as_ref(),
        ),
        rows: &saved.rows,
        turns: &saved.receipts,
        cwd: &saved.cwd,
        harness: &saved.harness,
        model: saved.settings.model.clone(),
        busy: false,
        waiting: None,
        mono: saved.mono.clone(),
        pending: Vec::new(),
        approvals: json!([]),
        launches: &saved.launches,
        question: Value::Null,
        history: saved.history,
    }
}

/// Decodes every attachment before writing any, and removes what was written
/// if a later write or the size check fails, so a rejected message leaves no
/// files behind.
fn write_attachments(root: &Path, items: &[Value]) -> Result<Vec<PathBuf>, String> {
    use base64::Engine;
    let mut decoded = Vec::new();
    for item in items {
        let name = item["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty() && name.len() <= 255)
            .ok_or("An attachment is missing its name")?;
        let data = item["data"]
            .as_str()
            .ok_or_else(|| format!("{name} has no contents"))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| format!("{name} could not be read"))?;
        // Only the file name survives; a phone never picks the folder.
        let safe: String = Path::new(name)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "attachment".into())
            .chars()
            .map(|c| {
                if c.is_control() || c == '/' || c == '\\' {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        decoded.push((safe, bytes));
    }
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let mut paths = Vec::new();
    let written = decoded
        .into_iter()
        .try_for_each(|(safe, bytes)| {
            let path = root.join(format!(
                "mobile-{}-{safe}",
                monocode_core::util::ids::new_id()
            ));
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            paths.push(path);
            Ok::<_, String>(())
        })
        .and_then(|()| monocode_core::composer::validate_attachments(&paths));
    if let Err(error) = written {
        for path in &paths {
            let _ = std::fs::remove_file(path);
        }
        return Err(error);
    }
    Ok(paths)
}

fn message_text(params: &Value) -> Result<String, String> {
    let text = params["text"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let attached = params["attachments"]
        .as_array()
        .is_some_and(|a| !a.is_empty());
    if (text.is_empty() && !attached) || text.chars().count() > MAX_MESSAGE {
        return Err("Enter a message under 100,000 characters".into());
    }
    Ok(text)
}

/// A model sheet's settings, keeping only well-formed ones.
fn model_settings(params: &Value) -> HashMap<String, String> {
    params["modelSettings"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            let value = value.as_str()?;
            (key.len() <= 64 && value.len() <= 64).then(|| (key.clone(), value.to_owned()))
        })
        .collect()
}

/// A prompt can span several rows; the next turn starts after its response.
fn handoff_rows_through(rows: &[Row], start: usize) -> &[Row] {
    let response = (start..rows.len())
        .find(|&at| !rows[at].is_prompt())
        .unwrap_or(rows.len());
    let end = (response..rows.len())
        .find(|&at| rows[at].is_prompt())
        .unwrap_or(rows.len());
    &rows[..end]
}

/// Build only the selected turn, including its settled/provider metadata.
fn handoff_turn(source: &turns::Source<'_>, params: &Value) -> Vec<Value> {
    let list = turns::prepare(source);
    list.ids()
        .iter()
        .position(|id| params["turnId"].as_str() == Some(id.as_str()))
        .map(|at| list.build(source, at..at + 1))
        .unwrap_or_default()
}

fn mobile_settings_of(settings: &Settings) -> HashMap<String, String> {
    let mut values = settings.model_settings.clone();
    if let Some(effort) = &settings.effort {
        values.insert("effort".into(), effort.clone());
    }
    values.insert("fast".into(), settings.fast.to_string());
    if let Some(thinking) = settings.thinking {
        values.insert("thinking".into(), thinking.to_string());
    }
    values
}

fn title_case(value: &str) -> String {
    let mut chars = value.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// A catalog model as the phone's model sheet lists it, with its settings.
fn catalog_model(kind: Kind, model: monocode_core::catalog::Model) -> Value {
    let toggle = |id: &str, label: &str| {
        json!({
            "id": id, "label": label, "kind": "toggle", "value": "false",
            "options": [{"value": "true", "label": "On"}, {"value": "false", "label": "Off"}],
        })
    };
    let mut settings = Vec::new();
    if !model.efforts.is_empty() {
        settings.push(json!({
            "id": "effort",
            "label": "Reasoning",
            "kind": "select",
            "value": model.default_effort.clone().or_else(|| model.efforts.first().cloned()).unwrap_or_default(),
            "options": model.efforts.iter().map(|e| json!({"value": e, "label": title_case(e)})).collect::<Vec<_>>(),
        }));
    }
    if model.fast {
        settings.push(toggle("fast", "Fast"));
    }
    if model.thinking {
        settings.push(toggle("thinking", "Thinking"));
    }
    for control in &model.controls {
        let is_toggle = control.choices.len() == 2
            && control
                .choices
                .iter()
                .all(|(value, _)| value == "true" || value == "false");
        settings.push(json!({
            "id": control.id,
            "label": control.name,
            "kind": if is_toggle { "toggle" } else { "select" },
            "value": control.current,
            "options": control.choices.iter().map(|(value, label)| json!({"value": value, "label": label})).collect::<Vec<_>>(),
        }));
    }
    json!({
        "id": mobile_catalog::model_id(kind, Some(&model.id)),
        "harness": kind.id(),
        "name": pickers::model_display_name(kind, &model.id, &model.name).to_string(),
        "settings": settings,
    })
}

/// The model a provider picked by the phone starts with: project, then Settings.
fn explicit_model(prefs: &crate::settings::Preferences, cwd: &str, kind: Kind) -> Option<String> {
    new_chat_choice::NewChatChoice::explicit(prefs, cwd, kind)
        .model
        .and_then(|model| monocode_core::store::native_model(&model, kind.id()))
}

/// The model a phone-started session gets: the phone's own pick, else the
/// project then Settings model of an explicit provider, else the new-chat default.
fn start_model(
    prefs: &crate::settings::Preferences,
    cwd: &str,
    chosen: Option<Kind>,
    requested: Option<String>,
    default_model: Option<String>,
) -> Option<String> {
    match (chosen, requested) {
        (Some(kind), Some(model)) if model.len() <= 256 => {
            monocode_core::store::native_model(&model, kind.id())
        }
        (Some(kind), _) => explicit_model(prefs, cwd, kind),
        _ => default_model,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn approval_commands_report_missing_sessions_closed_monos_and_stale_requests(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, saved, _) = super::super::tests::window(cx);
        window
            .update(cx, |shell, window, cx| {
                let command = AppMethod::SessionRespondApproval;
                shell.mobile.ids.insert(saved, "saved".into());
                let params = json!({"conversationId":"saved", "requestId":"7", "token":"old", "decision":"allow"});
                assert!(
                    shell
                        .mobile_session_command(command, &params, window, cx)
                        .unwrap_err()
                        .contains("resolved or replaced")
                );
                let summary = shell.sessions.summary(saved).unwrap().clone();
                shell.sessions.evict_view(saved, cx);
                assert!(
                    shell
                        .mobile_session_command(command, &params, window, cx)
                        .unwrap_err()
                        .contains("Open this session")
                );
                shell.add_loaded(summary, cx);
                assert!(
                    shell
                        .mobile_session_command(
                            command,
                            &json!({"conversationId":"missing"}),
                            window,
                            cx
                        )
                        .unwrap_err()
                        .contains("no longer available")
                );
                let manager = shell.monos.clone().unwrap();
                let id = manager.update(cx, |m, _| {
                    m.create_test_mono(vec!["/work/monocode".into()]).id.clone()
                });
                assert!(
                    shell
                        .mobile_session_command(
                            command,
                            &json!({"conversationId":format!("mono:{id}")}),
                            window,
                            cx
                        )
                        .unwrap_err()
                        .contains("Open this session")
                );
            })
            .unwrap();
    }

    #[test]
    fn reply_handoff_keeps_split_prompts_and_excludes_later_turns() {
        let rows = [
            ("user", "First part", true),
            ("user", "Second part", false),
            ("assistant", "First reply", true),
            ("user", "Later request", true),
            ("assistant", "Later reply", true),
        ]
        .into_iter()
        .map(|(role, text, first)| Row {
            role: role.into(),
            text: text.into(),
            first,
            sent_at: None,
            action: None,
        })
        .collect::<Vec<_>>();
        assert_eq!(handoff_rows_through(&rows, 0), &rows[..3]);
        assert_eq!(handoff_rows_through(&rows, 3), rows.as_slice());
    }

    #[gpui::test]
    fn mobile_catalog_matches_sidebar_visibility_for_saved_and_open_sessions(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, saved, blank) = super::super::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                let paths = shell.mobile_projects(cx);
                let ids = |shell: &Shell, cx: &App| {
                    shell
                        .mobile_catalog_sessions(&paths, cx)
                        .into_iter()
                        .map(|entry| entry.id)
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    ids(shell, cx),
                    vec![saved],
                    "empty tabs must stay out of the phone's history"
                );
                let summary = shell.sessions.summary(saved).unwrap().clone();
                shell.sessions.evict_view(saved, cx);
                let entries = shell.mobile_catalog_sessions(&paths, cx);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].id, saved);
                assert!(
                    entries[0].live.is_none(),
                    "history must not need an open desktop view"
                );
                shell.sessions.set_draft(saved, true);
                assert!(shell.mobile_catalog_sessions(&paths, cx)[0].draft);
                shell.sessions.set_draft(saved, false);
                shell.sessions.set_composer_draft(saved, true);
                assert!(shell.mobile_catalog_sessions(&paths, cx)[0].draft);
                shell.sessions.set_composer_draft(saved, false);
                assert!(!shell.mobile_catalog_sessions(&paths, cx)[0].draft);
                shell.add_loaded(summary, cx);
                let view = shell.sessions[&saved].clone();
                shell.sessions.set_sidebar_hidden(saved, true);
                assert!(ids(shell, cx).is_empty());
                shell.sessions.set_sidebar_hidden(saved, false);
                view.update(cx, |chat, _| chat.set_archived(true));
                assert!(ids(shell, cx).is_empty());
                shell.sessions[&blank].update(cx, |chat, _| chat.summary_mut().has_messages = true);
                assert_eq!(
                    ids(shell, cx),
                    vec![blank],
                    "a real conversation with a default title is still history"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn saved_and_live_usage_tokens_match_and_shell_routes_continuation_controls(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id, _) = super::super::tests::window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&id].update(cx, |v, cx| v.load(cx))
            })
            .unwrap();
        cx.run_until_parked();
        let conversation = window
            .update(cx, |shell, _, cx| {
                let conversation = shell.mobile_session_id(id);
                shell.sessions[&id].update(cx, |v, cx| {
                    v.mobile_configure(
                        Some((Kind::Codex, Some("fixture-model".into()))),
                        &HashMap::new(),
                        None,
                        cx,
                    );
                    v.settings_mut().usage_limit = Some(monocode_core::usage::Limit {
                        resets_at: Some(monocode_core::time::now_ms() as i64 + 60_000),
                        resume_at_reset: false,
                    });
                    let token = v.mobile_usage_limit(cx)["token"].clone();
                    v.mobile_resume_usage(&token, Some(true), cx).unwrap();
                });
                conversation
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                let store = locked(&shell.store).unwrap();
                let summary = shell.sessions.summary(id).unwrap().clone();
                let saved = Saved {
                    id,
                    settings: store.agent_settings(id).unwrap().unwrap(),
                    receipts: Default::default(),
                    rows: store.load(id).unwrap().rows,
                    harness: summary.provider,
                    cwd: summary.cwd,
                    history: None,
                    mono: None,
                    launches: HashMap::new(),
                };
                drop(store);
                let from_disk = saved_snapshot(&saved).usage_limit;
                let live = shell
                    .with_live_snapshot(&Target::Session(id), cx, |s| s.usage_limit.clone())
                    .unwrap();
                assert_eq!(from_disk["token"], live["token"]);
                let params = json!({
                    "conversationId": conversation,
                    "token": from_disk["token"],
                    "enabled": false,
                });
                let at_reset = AppMethod::SessionResumeUsageAtReset;
                shell
                    .mobile_session_command(at_reset, &params, window, cx)
                    .unwrap();
                let resume_at_reset = |shell: &Shell, cx: &gpui::App| {
                    shell.sessions[&id]
                        .read(cx)
                        .settings()
                        .usage_limit
                        .as_ref()
                        .unwrap()
                        .resume_at_reset
                };
                assert!(!resume_at_reset(shell, cx));
                let stale = shell.mobile_session_command(at_reset, &params, window, cx);
                assert!(stale.unwrap_err().contains("changed"));
                shell.sessions[&id].update(cx, |v, _| {
                    v.settings_mut().usage_limit.as_mut().unwrap().resets_at = None;
                    v.set_mono_for_test(Some(monocode_core::agent::MonoContext {
                        mono: Default::default(),
                        root: "/fixture".into(),
                        executable: "/fixture/binary".into(),
                    }));
                });
                let token = shell.sessions[&id].read(cx).mobile_usage_limit(cx)["token"].clone();
                let params = json!({"conversationId": conversation, "token": token});
                let resume = AppMethod::SessionResumeUsage;
                shell
                    .mobile_session_command(resume, &params, window, cx)
                    .unwrap();
                assert!(
                    shell.sessions[&id]
                        .read(cx)
                        .settings()
                        .usage_limit
                        .is_none()
                );
                let paused = shell.mobile_session_command(resume, &params, window, cx);
                assert!(paused.unwrap_err().contains("no longer paused"));
                shell.close_pane(id, window, cx);
                shell.forget_session(id, cx);
                let gone = shell.mobile_session_command(resume, &params, window, cx);
                assert!(gone.unwrap_err().contains("no longer available"));
            })
            .unwrap();
    }

    #[test]
    fn saved_usage_state_carries_provider_reset_and_recomputes_eligibility() {
        let reset = monocode_core::time::now_ms() as i64 + 7 * 24 * 3_600_000;
        let mut saved = Saved {
            id: 42,
            settings: Settings {
                usage_limit: Some(monocode_core::usage::Limit {
                    resets_at: Some(reset),
                    resume_at_reset: true,
                }),
                ..Default::default()
            },
            receipts: Default::default(),
            rows: Vec::new(),
            harness: "codex".into(),
            cwd: "/fixture".into(),
            history: None,
            mono: None,
            launches: HashMap::new(),
        };
        let state = saved_snapshot(&saved).usage_limit;
        assert_eq!(state["resetsAt"], reset);
        assert_eq!(state["canResume"], false);
        assert_eq!(state["resumeAtReset"], true);
        saved.settings.usage_limit.as_mut().unwrap().resets_at =
            Some(monocode_core::time::now_ms() as i64 - 1);
        let state = saved_snapshot(&saved).usage_limit;
        assert_eq!(state["canResume"], true);
        assert_eq!(state["resetLabel"], "Limit has reset");
        saved.cwd = "remote://host/fixture".into();
        let remote = saved_snapshot(&saved).usage_limit;
        assert_eq!(remote["canResume"], false);
        assert_eq!(remote["canAutoResume"], false);
        saved.settings.usage_limit = None;
        assert!(saved_snapshot(&saved).usage_limit.is_null());
    }

    fn models_payload(outside: Option<&dyn crate::outside::Outside>) -> Value {
        build_mobile_models_payload(
            Kind::Claude,
            None,
            HashMap::new(),
            AccessMode::default(),
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            serde_json::Map::new(),
            Kind::ALL.map(|k| (k, Default::default())).to_vec(),
            outside,
        )
    }

    #[test]
    fn the_phone_is_offered_the_harnesses_and_models_the_seam_finds() {
        let model = monocode_core::catalog::Model {
            alias_target: None,
            id: "fake-model".into(),
            name: "Fake".into(),
            efforts: vec![],
            default_effort: None,
            fast: false,
            thinking: false,
            default: true,
            tiers: vec![],
            controls: vec![],
        };
        let fake = crate::outside::fake::Fake {
            missing: vec![Kind::Cursor],
            models: vec![model],
            ..Default::default()
        };
        let payload = models_payload(Some(&fake));
        let harnesses = payload["harnesses"].as_array().unwrap();
        assert_eq!(harnesses.len(), Kind::ALL.len() - 1);
        assert!(harnesses.iter().all(|h| h["id"] != Kind::Cursor.id()));
        assert_eq!(payload["models"].as_array().unwrap().len(), harnesses.len());
        assert_eq!(fake.asked("models"), harnesses.len());
    }

    #[test]
    fn the_phone_is_offered_nothing_without_a_seam() {
        let payload = models_payload(None);
        assert!(payload["harnesses"].as_array().unwrap().is_empty());
        assert!(payload["models"].as_array().unwrap().is_empty());
    }

    #[test]
    fn model_choices_use_the_same_ids_as_session_cards_and_normalize_back_for_the_cli() {
        let model = monocode_core::catalog::Model {
            alias_target: None,
            id: "claude-opus-5-5".into(),
            name: "Claude Opus 5.5".into(),
            efforts: vec!["high".into()],
            default_effort: Some("high".into()),
            fast: true,
            thinking: false,
            default: true,
            tiers: vec![],
            controls: vec![],
        };
        assert_eq!(
            mobile_catalog::current_model_id(Kind::Claude, None, std::slice::from_ref(&model)),
            "claude:opus-5-5"
        );
        assert_eq!(
            mobile_catalog::current_model_id(
                Kind::Claude,
                Some("opus"),
                std::slice::from_ref(&model)
            ),
            "claude:opus"
        );
        let choice = catalog_model(Kind::Claude, model);
        assert_eq!(choice["id"], "claude:opus-5-5");
        assert_eq!(choice["name"], "Claude Opus 5.5");
        assert_eq!(choice["settings"][0]["value"], "high");
        assert_eq!(
            monocode_core::store::native_model(choice["id"].as_str().unwrap(), "claude").as_deref(),
            Some("claude-opus-5-5")
        );
    }

    #[test]
    fn remote_projects_keep_hidden_providers_in_the_model_sheet() {
        let prefs = crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
            hidden_providers: vec!["claude".into()],
            ..Default::default()
        });
        assert_eq!(hidden_providers(&prefs, "/work/project"), ["claude"]);
        assert!(hidden_providers(&prefs, "remote://env/work/project").is_empty());
    }

    #[test]
    fn a_project_hidden_provider_is_left_out_of_the_model_sheet_for_local_projects() {
        let mut prefs =
            crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
                hidden_providers: vec!["claude".into()],
                ..Default::default()
            });
        prefs
            .project_providers
            .entry("/work/project".into())
            .or_default()
            .hidden = vec!["codex".into()];
        assert_eq!(
            hidden_providers(&prefs, "/work/project"),
            ["claude", "codex"]
        );
        assert_eq!(hidden_providers(&prefs, "/work/other"), ["claude"]);
        assert!(hidden_providers(&prefs, "remote://env/work/project").is_empty());
    }

    #[test]
    fn an_explicit_phone_provider_without_a_model_uses_its_configured_model() {
        let mut prefs =
            crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
                default_models: [("claude".into(), "claude-opus-5-5".into())].into(),
                ..Default::default()
            });
        assert_eq!(
            explicit_model(&prefs, "/work/project", Kind::Claude).as_deref(),
            Some("claude-opus-5-5")
        );
        let project = prefs
            .project_providers
            .entry("/work/project".into())
            .or_default();
        project.models = [("claude".into(), "claude-sonnet-5-5".into())].into();
        assert_eq!(
            explicit_model(&prefs, "/work/project", Kind::Claude).as_deref(),
            Some("claude-sonnet-5-5")
        );
        assert_eq!(explicit_model(&prefs, "/work/project", Kind::Codex), None);
    }

    #[test]
    fn an_explicit_phone_provider_that_is_the_default_ignores_the_recent_model() {
        let mut prefs =
            crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
                recent_models: vec![crate::settings::ModelChoice {
                    provider: "claude".into(),
                    model: Some("claude-haiku-5-5".into()),
                }],
                ..Default::default()
            });
        let choice = new_chat_choice::resolve(&prefs, "/work/project");
        assert_eq!(choice.kind, Kind::Claude);
        let recent = choice
            .model
            .and_then(|model| monocode_core::store::native_model(&model, "claude"));
        assert_eq!(recent.as_deref(), Some("claude-haiku-5-5"));
        let start = |prefs: &crate::settings::Preferences, chosen, requested: Option<&str>| {
            start_model(
                prefs,
                "/work/project",
                chosen,
                requested.map(Into::into),
                recent.clone(),
            )
        };
        // Omitted: the new-chat default, recent model included.
        assert_eq!(start(&prefs, None, None).as_deref(), recent.as_deref());
        // Explicit without a model: the harness default, not the recent model.
        assert_eq!(start(&prefs, Some(Kind::Claude), None), None);
        prefs
            .default_models
            .insert("claude".into(), "claude-opus-5-5".into());
        assert_eq!(
            start(&prefs, Some(Kind::Claude), None).as_deref(),
            Some("claude-opus-5-5")
        );
        // Explicit with a model: that model.
        assert_eq!(
            start(&prefs, Some(Kind::Claude), Some("claude:sonnet-5-5")).as_deref(),
            Some("claude-sonnet-5-5")
        );
    }

    #[test]
    fn project_ids_match_the_earlier_desktop_encoding() {
        assert_eq!(project_id("/Users/me/My App"), "%2FUsers%2Fme%2FMy%20App");
        assert_eq!(project_id("C:\\code\\é"), "C%3A%5Ccode%5C%C3%A9");
        assert_eq!(project_id("a-b_c.d!~*'()"), "a-b_c.d!~*'()");
    }

    #[test]
    fn older_page_turns_name_their_page_and_window_turns_do_not() {
        assert_eq!(page_turn("p42t7"), Some((42, 7)));
        assert_eq!(page_turn("p-3t0"), Some((-3, 0)));
        // The loaded window's own turns, and anything malformed, are not pages.
        assert_eq!(page_turn("t7"), None);
        assert_eq!(page_turn("p42"), None);
        assert_eq!(page_turn("pxtn"), None);
    }

    #[test]
    fn the_message_length_limit_counts_characters() {
        let cjk = "字".repeat(40_000);
        assert!(cjk.len() > MAX_MESSAGE);
        assert_eq!(message_text(&json!({"text": cjk})).unwrap(), cjk);
        assert!(message_text(&json!({"text": "字".repeat(MAX_MESSAGE + 1)})).is_err());
    }

    #[test]
    fn a_rejected_attachment_leaves_no_files_behind() {
        use base64::Engine;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let root = crate::shell::scratch_dir::ScratchDir::new("mobile-attachments");
        let files = || std::fs::read_dir(&root).map_or(0, |dir| dir.count());
        let good = json!({"name": "a.txt", "data": encode(b"first")});

        let undecodable = json!({"name": "b.txt", "data": "not base64!"});
        assert!(write_attachments(&root, &[good.clone(), undecodable]).is_err());
        assert_eq!(files(), 0);

        let unnamed = json!({"name": " ", "data": encode(b"x")});
        assert!(write_attachments(&root, &[good.clone(), unnamed]).is_err());
        assert_eq!(files(), 0);

        let too_big = json!({"name": "big.bin", "data": encode(&vec![0; 21 * 1024 * 1024])});
        assert!(write_attachments(&root, &[good.clone(), too_big]).is_err());
        assert_eq!(files(), 0);

        let paths = write_attachments(&root, &[good]).unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"first");
    }

    #[test]
    fn messages_need_text_or_files_and_settings_drop_malformed_values() {
        assert!(message_text(&json!({"text": "  "})).is_err());
        assert_eq!(message_text(&json!({"text": " hi "})).unwrap(), "hi");
        assert!(message_text(&json!({"text": "", "attachments": [{}]})).is_ok());
        let settings = model_settings(&json!({"modelSettings": {"effort": "high", "bad": 3}}));
        assert_eq!(settings.len(), 1);
        assert_eq!(settings["effort"], "high");
    }

    #[gpui::test]
    fn a_watch_armed_before_desktop_opens_the_session_gets_live_pushes_and_drops_stale_saved(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::transcript::Role as RowRole;
        let (window, saved_id, _) = super::super::tests::window(cx);
        let dir = crate::shell::scratch_dir::ScratchDir::new("mobile-host-b4");
        let (host, _events) = MobileHost::open(dir.join("mobile-access.json")).unwrap();
        let (conv_id, mut frames, watch_id) = window
            .update(cx, |shell, _, cx| {
                // Close/unload the session from `shell.sessions` so the watch starts cold.
                shell.sessions.evict_view(saved_id, cx);
                {
                    let store = locked(&shell.store).unwrap();
                    store
                        .write_rows(
                            saved_id,
                            0,
                            &[
                                Row {
                                    role: RowRole::User,
                                    text: "hi".into(),
                                    first: true,
                                    sent_at: Some(1_000),
                                    action: None,
                                },
                                Row {
                                    role: RowRole::Assistant,
                                    text: "first".into(),
                                    first: true,
                                    sent_at: None,
                                    action: None,
                                },
                            ],
                        )
                        .unwrap();
                }
                let conv_id = shell.mobile_session_id(saved_id);
                shell.mobile.host = Some(host.clone());
                let (start, _accepted, frames) = host.open_watch(&conv_id, None, None, true);
                let watch_id = start.id.clone();
                shell.start_mobile_watch(start, cx);
                (conv_id, frames, watch_id)
            })
            .unwrap();
        cx.run_until_parked();
        let initial = frames
            .try_recv()
            .expect("cold watch receives initial saved frame");
        assert!(initial.to_string().contains("first"));

        // Now the desktop opens the session and streams a new message.
        window
            .update(cx, |shell, _, cx| {
                let view = shell.ensure_session(saved_id, cx).unwrap();
                view.update(cx, |v, cx| {
                    v.load(cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        while frames.try_recv().is_ok() {}

        window
            .update(cx, |shell, _, cx| {
                let view = shell.sessions[&saved_id].clone();
                view.update(cx, |v, cx| {
                    v.transcript().update(cx, |t, cx| {
                        let start = t.source_rows().len();
                        t.patch(
                            start,
                            vec![Row {
                                role: RowRole::Assistant,
                                text: "second".into(),
                                first: true,
                                sent_at: None,
                                action: None,
                            }],
                            cx,
                        );
                    });
                    cx.notify();
                });
            })
            .unwrap();
        cx.background_executor.advance_clock(PUSH_INTERVAL);
        cx.run_until_parked();
        let mut pushed = String::new();
        while let Ok(frame) = frames.try_recv() {
            pushed.push_str(&frame.to_string());
        }
        assert!(
            pushed.contains("second"),
            "watch armed after desktop opened {conv_id} must push live update: {pushed}"
        );

        // Unloading history must clear any stale `saved` snapshot on the watch.
        window
            .update(cx, |shell, _, _| {
                shell.invalidate_mobile_watch_saved(saved_id);
                assert!(shell.mobile.watches[&watch_id].saved.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn only_changed_mobile_watches_are_pushed(cx: &mut gpui::TestAppContext) {
        use monocode_core::transcript::Role as RowRole;
        let (window, session_a, session_b) = super::super::tests::window(cx);
        let dir = crate::shell::scratch_dir::ScratchDir::new("mobile-host-p6");
        let (host, _events) = MobileHost::open(dir.join("mobile-access.json")).unwrap();
        window
            .update(cx, |shell, _, cx| {
                for id in [session_a, session_b] {
                    shell.sessions[&id].update(cx, |v, cx| v.load(cx));
                }
            })
            .unwrap();
        cx.run_until_parked();
        let (mut frames_a, mut frames_b, watch_b_id) = window
            .update(cx, |shell, _, cx| {
                shell.mobile.host = Some(host.clone());
                for id in [session_a, session_b] {
                    shell.sessions[&id].update(cx, |v, cx| {
                        v.transcript().update(cx, |t, cx| {
                            t.patch(
                                0,
                                vec![
                                    Row {
                                        role: RowRole::User,
                                        text: "q".into(),
                                        first: true,
                                        sent_at: Some(1_000),
                                        action: None,
                                    },
                                    Row {
                                        role: RowRole::Assistant,
                                        text: "init".into(),
                                        first: true,
                                        sent_at: None,
                                        action: None,
                                    },
                                ],
                                cx,
                            );
                        });
                    });
                }
                let id_a = shell.mobile_session_id(session_a);
                let id_b = shell.mobile_session_id(session_b);
                let (start_a, _, frames_a) = host.open_watch(id_a, None, None, true);
                let (start_b, _, frames_b) = host.open_watch(id_b, None, None, true);
                let watch_b_id = start_b.id.clone();
                shell.start_mobile_watch(start_a, cx);
                shell.start_mobile_watch(start_b, cx);
                (frames_a, frames_b, watch_b_id)
            })
            .unwrap();
        cx.run_until_parked();
        assert!(frames_a.try_recv().is_ok());
        assert!(frames_b.try_recv().is_ok());
        window
            .update(cx, |shell, _, cx| {
                shell
                    .mobile
                    .watches
                    .get_mut(&watch_b_id)
                    .unwrap()
                    .turns
                    .builds = 0;
                shell.sessions[&session_a].update(cx, |v, cx| {
                    v.transcript().update(cx, |t, cx| {
                        let start = t.source_rows().len();
                        t.patch(
                            start,
                            vec![Row {
                                role: RowRole::Assistant,
                                text: "updated-a".into(),
                                first: true,
                                sent_at: None,
                                action: None,
                            }],
                            cx,
                        );
                    });
                    cx.notify();
                });
            })
            .unwrap();
        cx.background_executor.advance_clock(PUSH_INTERVAL);
        cx.run_until_parked();
        assert!(frames_a.try_recv().is_ok());
        assert!(frames_b.try_recv().is_err());
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.mobile.watches[&watch_b_id].turns.builds, 0);
            })
            .unwrap();
    }

    #[gpui::test]
    fn catalog_is_built_only_when_pulled_not_on_an_idle_timer(cx: &mut gpui::TestAppContext) {
        let (window, _, _) = super::super::tests::window(cx);
        cx.background_executor
            .advance_clock(Duration::from_secs(10));
        cx.run_until_parked();
        let mut rx = window
            .update(cx, |shell, window, cx| {
                assert_eq!(shell.mobile.catalog_builds, 0);
                let (req, rx) = CatalogRequest::channel();
                shell.handle_mobile_event(Event::Catalog(req), window, cx);
                rx
            })
            .unwrap();
        cx.run_until_parked();
        let catalog = rx.try_recv().unwrap().unwrap();
        assert!(!catalog.projects.is_empty());
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.mobile.catalog_builds, 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn mono_reset_drops_stale_saved_snapshot_on_watched_mono(cx: &mut gpui::TestAppContext) {
        use monocode_core::transcript::Role as RowRole;
        let (window, _, _) = super::super::tests::window(cx);
        let dir = crate::shell::scratch_dir::ScratchDir::new("mobile-mono-reset");
        let (host, _events) = MobileHost::open(dir.join("mobile-access.json")).unwrap();
        let (mono_id, mut frames, watch_id) = window
            .update(cx, |shell, _, cx| {
                let store = shell.store.clone();
                let shell_weak = cx.weak_entity();
                let prefs = shell.workspace.preferences.clone();
                let manager: gpui::Entity<crate::monos::Monos> = cx.new(|cx| {
                    crate::monos::Monos::new(
                        store.clone(),
                        shell_weak,
                        prefs,
                        None,
                        crate::ui::AnchorSlot::default(),
                        cx,
                    )
                });
                let mono_id = manager.update(cx, |m, _| {
                    let db = locked(&store).unwrap();
                    let summary = db.create("codex", "/tmp").unwrap();
                    db.write_rows(
                        summary.id,
                        0,
                        &[
                            Row {
                                role: RowRole::User,
                                text: "old prompt".into(),
                                first: true,
                                sent_at: Some(1_000),
                                action: None,
                            },
                            Row {
                                role: RowRole::Assistant,
                                text: "old reply".into(),
                                first: true,
                                sent_at: None,
                                action: None,
                            },
                        ],
                    )
                    .unwrap();
                    let mono = m.create_test_mono(Vec::new());
                    mono.session_id = Some(summary.id);
                    mono.id.clone()
                });
                shell.monos = Some(manager);
                shell.mobile.host = Some(host.clone());
                let conv_id = format!("mono:{mono_id}");
                let (start, _, frames) = host.open_watch(&conv_id, None, None, true);
                let watch_id = start.id.clone();
                shell.start_mobile_watch(start, cx);
                (mono_id, frames, watch_id)
            })
            .unwrap();
        cx.run_until_parked();
        let initial = frames.try_recv().unwrap();
        assert!(initial.to_string().contains("old reply"));

        window
            .update(cx, |shell, window, cx| {
                assert!(shell.mobile.watches[&watch_id].saved.is_some());
                let (req, _rx) = Request::channel(
                    "mono-reset-1",
                    AppMethod::MonoReset,
                    json!({"monoId": mono_id}),
                );
                shell.handle_mobile_request(req, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let mut after_reset = None;
        while let Ok(frame) = frames.try_recv() {
            after_reset = Some(frame);
        }
        let after_reset = after_reset.expect("watch should emit cleared frame after mono reset");
        assert_eq!(after_reset["order"], json!([]));
    }

    #[gpui::test]
    fn disabling_mobile_cancels_queued_git_jobs(cx: &mut gpui::TestAppContext) {
        let (window, _, _) = super::super::tests::window(cx);
        let dir = crate::shell::scratch_dir::ScratchDir::new("mobile-git-cancel");
        let (host, _events) = MobileHost::open(dir.join("mobile-access.json")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        window
            .update(cx, |shell, _, cx| {
                shell.mobile.host = Some(host);
                shell.mobile.git_jobs.insert(
                    "cmd-1".into(),
                    GitJob {
                        signature: "sig".into(),
                        result: crate::schedule::Slot::new(),
                        cancel: cancel.clone(),
                    },
                );
                assert!(!cancel.load(Ordering::Relaxed));
                shell.mobile_configure(false, false, String::new(), cx);
            })
            .unwrap();
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[gpui::test]
    fn a_remote_session_registered_a_moment_ago_has_its_phone_id_at_once(
        cx: &mut gpui::TestAppContext,
    ) {
        let db = Database::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        );
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| Shell::new(db.clone(), vec![], "/work/app".into(), None, window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        let (handle, expected) = {
            let store = locked(&db).unwrap();
            let project = store
                .remember_remote_project("env", &json!({"id":"project","cwd":"/host/repo"}))
                .unwrap();
            let id = store
                .register_remote_summary(&project, &json!({"id":"host-1","title":"T"}))
                .unwrap()
                .id;
            (id, "remote:env:host-1")
        };
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.mobile_session_id(handle), expected);
                assert_eq!(
                    shell.mobile.ids.get(&handle).map(String::as_str),
                    Some(expected)
                );
                let unknown = shell.mobile_session_id(-7);
                assert_eq!(unknown, "-7");
                assert!(!shell.mobile.ids.contains_key(&-7));
            })
            .unwrap();
    }

    #[gpui::test]
    fn mobile_target_session_id_and_models_skip_the_writer_mutex(cx: &mut gpui::TestAppContext) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("mobile-nonblocking");
        let store = monocode_core::store::Store::open(&dir.join("native.db")).unwrap();
        let closed = store.create("codex", "/work/app").unwrap();
        let persisted = store.persisted_session_id(closed.id).unwrap();
        let summaries = vec![closed.clone()];
        let db = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| Shell::new(db.clone(), summaries, "/work/app".into(), None, window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let db = db.clone();
            move || {
                let _guard = db.lock().unwrap();
                held_tx.send(()).unwrap();
                done_rx.recv().unwrap();
            }
        });
        held_rx.recv().unwrap();

        let mut models_rx = crate::store::forbid_store_locks(|| {
            window
                .update(cx, |shell, window, cx| {
                    assert_eq!(shell.mobile_session_id(closed.id), persisted);
                    assert_eq!(
                        shell.mobile_target(&persisted, cx).unwrap(),
                        Target::Session(closed.id)
                    );
                    let (req, rx) = Request::channel(
                        "models-1",
                        AppMethod::ModelsList,
                        json!({"conversationId": persisted}),
                    );
                    shell.handle_mobile_request(req, window, cx);
                    rx
                })
                .unwrap()
        });
        cx.run_until_parked();
        assert!(models_rx.try_recv().unwrap().is_ok());

        done_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[gpui::test]
    fn mobile_presence_scheduler_has_zero_idle_wakeups_and_releases_when_setting_turns_off(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        // With no held notices, advancing the clock must never wake the presence job.
        window
            .update(visual, |shell, _, _| {
                shell.notification_state.probe.presence_ticks = 0;
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(10));
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(
                    shell.notification_state.probe.presence_ticks, 0,
                    "presence scheduler must stay parked with zero wakeups when nothing is held"
                );
            })
            .unwrap();

        // Attach a paired host (disabled for push delivery so no network calls happen)
        // and hold a notice while AtDesk; waking the scheduler polls until released.
        let dir = crate::shell::scratch_dir::ScratchDir::new("mobile-presence");
        let path = dir.join("mobile-access.json");
        std::fs::write(
            &path,
            json!({
                "enabled": true,
                "devices": [{
                    "id": "phone-1",
                    "name": "iPhone",
                    "fingerprint": "fp-1",
                    "push": { "token": "ExponentPushToken[test]", "disabled": [] }
                }]
            })
            .to_string(),
        )
        .unwrap();
        let (host, _events) = MobileHost::open(path).unwrap();
        host.set_presence(Report {
            attendance: Attendance::AtDesk,
            ..Report::default()
        });
        host.notice(
            "agentFinished",
            notify::Notice {
                title: "Session".into(),
                subtitle: None,
                body: "Finished".into(),
                data: json!({"sessionId": "s1"}),
            },
        );
        assert!(host.has_held_notices());

        // Disable delivery on the host before releasing so the test never hits the network.
        host.configure(false, false, "").unwrap();

        window
            .update(visual, |shell, _, cx| {
                shell.mobile.host = Some(host.clone());
                assert!(shell.has_held_mobile_notices());
                shell.update_preferences(cx, |p| p.phone_alerts_when_away = false);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(
                    !shell.has_held_mobile_notices(),
                    "turning off phone_alerts_when_away immediately releases held notices"
                );
            })
            .unwrap();

        // After release, the scheduler returns to idle with zero wakeups.
        window
            .update(visual, |shell, _, _| {
                shell.notification_state.probe.presence_ticks = 0;
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(10));
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.notification_state.probe.presence_ticks, 0);
            })
            .unwrap();
    }
}
