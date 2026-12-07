//! The live model catalogs each provider publishes. No inference.
mod claude;
pub(crate) mod devin;
mod model_id;
use crate::{
    agent::control,
    process,
    provider::{self, Kind, Wire},
    util::run::{Failure, Keep, Run},
};
pub use model_id::{desktop_model, native_model, phone_model, same_model};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    sync::{mpsc, Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

const CATALOG_BYTES: usize = 2 * 1024 * 1024;
const REMOTE_CATALOG_TTL: Duration = Duration::from_secs(300);

/// Installed providers and their project-specific catalogs on a remote host.
/// The host owns discovery, credentials, catalog caching, and model defaults.
#[derive(Clone)]
pub struct RemoteCatalog {
    pub providers: Vec<Kind>,
    pub models: std::collections::HashMap<Kind, Vec<Model>>,
    pub errors: std::collections::HashMap<Kind, String>,
}

type InflightCatalog = Arc<(Mutex<Option<Result<RemoteCatalog, String>>>, Condvar)>;
fn remote_inflight() -> &'static Mutex<HashMap<String, InflightCatalog>> {
    static INFLIGHT: OnceLock<Mutex<HashMap<String, InflightCatalog>>> = OnceLock::new();
    INFLIGHT.get_or_init(Default::default)
}

fn remote_full_cache() -> &'static Mutex<HashMap<String, (RemoteCatalog, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (RemoteCatalog, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn remote_env_cache() -> &'static Mutex<HashMap<String, (RemoteCatalog, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (RemoteCatalog, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Ends an in-flight remote catalog fetch however it exits so waiters never hang.
struct RemoteInFlight {
    cwd: String,
    slot: InflightCatalog,
}
impl Drop for RemoteInFlight {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(Err("Remote catalog fetch canceled".into()));
                cvar.notify_all();
            }
        }
        let mut inflight = remote_inflight().lock().unwrap_or_else(|e| e.into_inner());
        if inflight
            .get(&self.cwd)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.slot))
        {
            inflight.remove(&self.cwd);
        }
    }
}

/// Stores the latest remote catalog in memory (never on disk) for `cwd` and
/// its remote environment so subsequent picker opens render immediately.
pub fn remember_remote_catalog(cwd: &str, catalog: &RemoteCatalog) {
    let now = Instant::now();
    remote_full_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cwd.into(), (catalog.clone(), now));
    if let Some(remote) = crate::util::paths::parse_remote_path(cwd) {
        remote_env_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(remote.environment_id, (catalog.clone(), now));
    }
}

/// Returns `(catalog, is_stale)` for `cwd` if cached in memory. Falls back to
/// the latest catalog from the same remote environment (marked stale) so
/// switching projects on the same host renders immediately while refreshing.
pub fn cached_full_remote_catalog(cwd: &str) -> Option<(RemoteCatalog, bool)> {
    if let Some((catalog, at)) = remote_full_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(cwd)
        .cloned()
    {
        return Some((catalog, at.elapsed() >= REMOTE_CATALOG_TTL));
    }
    let remote = crate::util::paths::parse_remote_path(cwd)?;
    remote_env_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&remote.environment_id)
        .map(|(catalog, _)| (catalog.clone(), true))
}

fn remote_provider_cached_ok(catalog: &RemoteCatalog, kind: Kind) -> bool {
    !catalog.errors.contains_key(&kind)
        && (!catalog.providers.contains(&kind)
            || catalog
                .models
                .get(&kind)
                .is_some_and(|models| !models.is_empty()))
}

pub fn remote_catalog_blocking(cwd: &str) -> Result<RemoteCatalog, String> {
    let (slot, leader) = {
        let mut inflight = remote_inflight().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = inflight.get(cwd) {
            (existing.clone(), false)
        } else {
            let created = Arc::new((Mutex::new(None), Condvar::new()));
            inflight.insert(cwd.to_owned(), created.clone());
            (created, true)
        }
    };
    if !leader {
        let (lock, cvar) = &*slot;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        return guard
            .clone()
            .unwrap_or_else(|| Err("Remote catalog fetch canceled".into()));
    }
    let _guard = RemoteInFlight {
        cwd: cwd.to_owned(),
        slot: slot.clone(),
    };
    let result = crate::remote::default_connections()
        .and_then(|connections| remote_catalog_with(&connections, cwd));
    if let Ok(catalog) = &result {
        remember_remote_catalog(cwd, catalog);
    }
    {
        let (lock, cvar) = &*slot;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(result.clone());
        cvar.notify_all();
    }
    result
}

/// [`remote_catalog_blocking`] through the caller's own connections.
pub fn remote_catalog_with(
    connections: &crate::remote::Connections,
    cwd: &str,
) -> Result<RemoteCatalog, String> {
    let remote = crate::util::paths::parse_remote_path(cwd).ok_or("Invalid remote project")?;
    let machine = connections.machine_for_environment(&remote.environment_id)?;
    let descriptor = connections.descriptor(&machine.id)?;
    let providers: Vec<Kind> = descriptor["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str().and_then(Kind::parse))
        .collect();
    let project = connections
        .project_id(&machine.id, &remote.host_path)?
        .ok_or("Remote project is unavailable")?;
    let response = connections
        .request(&machine.id, "models.list", json!({"projectId":project}))
        .inspect_err(|_| connections.forget_project(&machine.id, &remote.host_path))?;
    remote_catalog_response(&response, providers)
}

fn extract_remote_models(mut catalog: RemoteCatalog, kind: Kind) -> Result<Vec<Model>, String> {
    if !catalog.providers.contains(&kind) {
        return Err(format!(
            "{} CLI is not installed on this machine",
            kind.label()
        ));
    }
    if let Some(error) = catalog.errors.remove(&kind) {
        return Err(error);
    }
    catalog
        .models
        .remove(&kind)
        .filter(|models| !models.is_empty())
        .ok_or_else(|| format!("{} returned an empty model catalog", kind.label()))
}

pub fn remote_models_blocking(cwd: &str, provider: &str) -> Result<Vec<Model>, String> {
    let kind = Kind::parse(provider).ok_or("Unknown remote provider")?;
    let catalog = match cached_full_remote_catalog(cwd) {
        Some((cached, false)) if remote_provider_cached_ok(&cached, kind) => cached,
        _ => remote_catalog_blocking(cwd)?,
    };
    extract_remote_models(catalog, kind)
}

/// [`remote_models_blocking`] through the caller's own connections.
pub fn remote_models_with(
    connections: &crate::remote::Connections,
    cwd: &str,
    provider: &str,
) -> Result<Vec<Model>, String> {
    let kind = Kind::parse(provider).ok_or("Unknown remote provider")?;
    let catalog = remote_catalog_with(connections, cwd)?;
    extract_remote_models(catalog, kind)
}

fn remote_catalog_response(value: &Value, providers: Vec<Kind>) -> Result<RemoteCatalog, String> {
    if !value["models"].is_object() || !value["errors"].is_object() {
        return Err("Invalid remote model catalog".into());
    }
    let mut models = std::collections::HashMap::new();
    let mut errors = std::collections::HashMap::new();
    for kind in &providers {
        if let Some(error) = value["errors"][kind.id()].as_str() {
            errors.insert(*kind, error.into());
        }
        if let Some(rows) = value["models"][kind.id()].as_array() {
            let mut seen = std::collections::HashSet::new();
            let mut entries = rows
                .iter()
                .filter_map(|row| {
                    let id = row["id"].as_str()?;
                    if row["hidden"] == true || !seen.insert(id) {
                        return None;
                    }
                    let mut model = model(id, row["name"].as_str().unwrap_or(id));
                    model.default = row["isDefault"] == true;
                    for setting in row["settings"].as_array().into_iter().flatten() {
                        let Some(id) = setting["id"].as_str() else {
                            continue;
                        };
                        let choices: Vec<(String, String)> = setting["options"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|choice| {
                                let value = choice["value"].as_str()?;
                                Some((
                                    value.into(),
                                    choice["label"].as_str().unwrap_or(value).into(),
                                ))
                            })
                            .collect();
                        let current = setting["value"].as_str().unwrap_or("");
                        match id {
                            id if control::is_host_effort(id) => {
                                model.efforts =
                                    choices.iter().map(|(value, _)| value.clone()).collect();
                                model.default_effort =
                                    (!current.is_empty()).then(|| current.into());
                            }
                            control::SERVICE_TIER => {
                                model.tiers = choices
                                    .into_iter()
                                    .filter(|(value, _)| value != control::DEFAULT_TIER)
                                    .collect()
                            }
                            control::FAST => model.fast = true,
                            control::THINKING if setting["kind"] == "toggle" => {
                                model.thinking = true
                            }
                            _ if !choices.is_empty() => model.controls.push(ModelControl {
                                id: id.into(),
                                name: setting["label"].as_str().unwrap_or(id).into(),
                                current: current.into(),
                                choices,
                            }),
                            _ => {}
                        }
                    }
                    Some(model)
                })
                .collect::<Vec<_>>();
            // The host's default wins; its first model stands in when it names none.
            if !entries.iter().any(|model| model.default) {
                if let Some(first) = entries.first_mut() {
                    first.default = true;
                }
            }
            models.insert(*kind, entries);
        }
    }
    Ok(RemoteCatalog {
        providers,
        models,
        errors,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    /// Concrete id behind a moving provider alias, retained for comparisons.
    #[serde(default)]
    pub alias_target: Option<String>,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub default: bool,
    pub tiers: Vec<(String, String)>,
    #[serde(default)]
    pub controls: Vec<ModelControl>,
}
impl Model {
    /// Whether `id` names this catalog entry directly, via its `alias_target`,
    /// or through provider spelling normalization (`same_model`).
    pub fn matches(&self, kind: Kind, id: &str) -> bool {
        same_model(kind.id(), id, &self.id)
            || self
                .alias_target
                .as_deref()
                .is_some_and(|target| same_model(kind.id(), id, target))
    }
}
/// Finds the catalog entry for `id`, preferring an exact id match before
/// matching normalized spellings or `alias_target`.
pub fn find_model<'a>(models: &'a [Model], kind: Kind, id: Option<&str>) -> Option<&'a Model> {
    match id {
        Some(id) => models
            .iter()
            .find(|m| m.id == id)
            .or_else(|| models.iter().find(|m| m.matches(kind, id))),
        None => models.iter().find(|m| m.default).or_else(|| models.first()),
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelControl {
    pub id: String,
    pub name: String,
    pub current: String,
    pub choices: Vec<(String, String)>,
}
type Account = (Kind, crate::accounts::Profile);
#[derive(Default)]
struct CatalogCache {
    entries: Vec<(Kind, crate::accounts::Profile, Arc<[Model]>, Instant)>,
    /// Every account a probe has started for, so `invalidate_all` reaches
    /// probes still in flight.
    generation: HashMap<Account, u64>,
    in_flight: HashMap<Account, Arc<Probe>>,
    /// Model names from every cached catalog, first catalog first.
    names: HashMap<(Kind, String), String>,
}
impl CatalogCache {
    fn reindex(&mut self) {
        self.names.clear();
        for (kind, _, models, _) in &self.entries {
            for model in models.iter() {
                self.names
                    .entry((*kind, model.id.clone()))
                    .or_insert_with(|| model.name.clone());
                if let Some(target) = &model.alias_target {
                    self.names
                        .entry((*kind, target.clone()))
                        .or_insert_with(|| model.name.clone());
                }
            }
        }
    }
}
/// One catalog probe that later callers for the same account wait on instead
/// of starting their own cold CLI.
#[derive(Default)]
struct Probe {
    result: Mutex<Option<Result<Arc<[Model]>, String>>>,
    done: Condvar,
}
impl Probe {
    fn finish(&self, result: Result<Arc<[Model]>, String>) {
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(result);
            self.done.notify_all();
        }
    }
    fn wait(&self) -> Result<Arc<[Model]>, String> {
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(result) = slot.as_ref() {
                return result.clone();
            }
            slot = self.done.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
    }
}
/// Ends a probe however it ends, so its waiters never hang.
struct InFlight {
    account: Account,
    probe: Arc<Probe>,
}
impl Drop for InFlight {
    fn drop(&mut self) {
        let mut cache = lock();
        if cache
            .in_flight
            .get(&self.account)
            .is_some_and(|probe| Arc::ptr_eq(probe, &self.probe))
        {
            cache.in_flight.remove(&self.account);
        }
        drop(cache);
        self.probe.finish(Err("Model discovery stopped".into()));
    }
}
fn lock() -> std::sync::MutexGuard<'static, CatalogCache> {
    static CACHE: OnceLock<Mutex<CatalogCache>> = OnceLock::new();
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
/// Each Claude probe is a cold CLI start that may refresh the account's OAuth
/// token, so its catalog is kept until a CLI update or sign-in invalidates it.
fn fresh_for(kind: Kind) -> Duration {
    if kind == Kind::Claude {
        Duration::from_secs(6 * 60 * 60)
    } else {
        Duration::from_secs(300)
    }
}
/// A CLI update changes every account's catalog for that provider.
pub fn invalidate_all(kind: Kind) {
    let mut cache = lock();
    for (account, generation) in cache.generation.iter_mut() {
        if account.0 == kind {
            *generation += 1;
        }
    }
    cache.in_flight.retain(|(k, _), _| *k != kind);
    cache.entries.retain(|(k, ..)| *k != kind);
    cache.reindex();
}
pub fn invalidate(kind: Kind, account: &crate::accounts::Profile) {
    let mut cache = lock();
    let key = (kind, account.clone());
    cache.in_flight.remove(&key);
    *cache.generation.entry(key).or_default() += 1;
    cache
        .entries
        .retain(|(k, p, _, _)| *k != kind || p != account);
    cache.reindex();
}
/// A model's catalog name from any account's cached catalog, without querying.
pub fn cached_name(kind: Kind, id: &str) -> Option<String> {
    let cache = lock();
    if let Some(name) = cache.names.get(&(kind, id.to_owned())) {
        return Some(name.clone());
    }
    cache
        .entries
        .iter()
        .filter(|(k, ..)| *k == kind)
        .find_map(|(_, _, models, _)| {
            models
                .iter()
                .find(|m| m.matches(kind, id))
                .map(|m| m.name.clone())
        })
}
/// Whether two model ids refer to the same model for `kind`, either directly
/// by spelling or by matching the same cached catalog entry (e.g. an alias and
/// its `alias_target`).
pub fn same_cached_model(kind: Kind, left: &str, right: &str) -> bool {
    if same_model(kind.id(), left, right) {
        return true;
    }
    let cache = lock();
    cache
        .entries
        .iter()
        .filter(|(k, ..)| *k == kind)
        .any(|(_, _, models, _)| {
            models
                .iter()
                .any(|m| m.matches(kind, left) && m.matches(kind, right))
        })
}
/// A model's name for display, without querying: a cached catalog's name,
/// then the app's built-in label, then the id itself.
pub fn display_name(kind: Kind, id: &str) -> String {
    cached_name(kind, id)
        .or_else(|| builtin_name(id))
        .unwrap_or_else(|| id.into())
}
/// Built-in labels for ids no cached catalog lists.
pub fn builtin_name(id: &str) -> Option<String> {
    if let Some(name) = desktop_model_name(id) {
        return Some(name.into());
    }
    if let Some(name) = claude_builtin_name(id) {
        return Some(name);
    }
    if let Some(name) = antigravity_builtin_name(id) {
        return Some(name);
    }
    let parts = id.strip_prefix("gpt-")?;
    let parts: Vec<String> = parts
        .split('-')
        .map(|part| match part {
            "codex" => "Codex".into(),
            "sol" => "Sol".into(),
            "astra" => "Astra".into(),
            "mini" => "Mini".into(),
            "max" => "Max".into(),
            other => other.to_owned(),
        })
        .collect();
    Some(format!("GPT-{}", parts.join("-")))
}
fn claude_builtin_name(id: &str) -> Option<String> {
    let rest = id
        .strip_prefix("claude:")
        .or_else(|| id.strip_prefix("claude-"))?;
    let rest = rest.split('[').next()?.trim();
    let parts: Vec<&str> = rest.split('-').filter(|p| !p.is_empty()).collect();
    let is_version = |part: &str| {
        part.len() != 8
            && part
                .split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    };
    let start = parts.iter().position(|part| is_version(part))?;
    if start == 0 {
        return None;
    }
    let family: Vec<String> = parts[..start]
        .iter()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect();
    let version: Vec<&str> = parts[start..]
        .iter()
        .take_while(|part| is_version(part))
        .copied()
        .collect();
    Some(format!("Claude {} {}", family.join(" "), version.join(".")))
}
fn antigravity_builtin_name(id: &str) -> Option<String> {
    let raw = id.strip_prefix("antigravity:").unwrap_or(id);
    let raw = raw.split('[').next()?.trim();
    if raw.is_empty() || raw.contains(char::is_whitespace) {
        return None;
    }
    match raw {
        "gemini-pro-orchestrator-neon" => return Some("Orchestrator (Neon)".into()),
        "gemini-pro-orchestrator-argon" => return Some("Orchestrator (Argon)".into()),
        "gemini-pro-orchestrator" => return Some("Orchestrator (Carbon)".into()),
        _ => {}
    }
    let rest = raw.strip_prefix("gemini-")?;
    let parts: Vec<&str> = rest.split('-').filter(|p| !p.is_empty()).collect();
    let is_version = |part: &str| {
        part.len() != 8
            && part
                .split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    };
    let version_len = parts.iter().take_while(|part| is_version(part)).count();
    if version_len == 0 || version_len >= parts.len() {
        return None;
    }
    let version = parts[..version_len].join(".");
    let tail = &parts[version_len..];
    let effort = (tail.len() > 1)
        .then(|| match *tail.last()? {
            "minimal" => Some("Minimal"),
            "low" => Some("Low"),
            "medium" => Some("Medium"),
            "high" => Some("High"),
            "xhigh" => Some("XHigh"),
            "max" => Some("Max"),
            _ => None,
        })
        .flatten();
    let family_slice = if effort.is_some() {
        &tail[..tail.len() - 1]
    } else {
        tail
    };
    let family_tokens: Vec<&str> = family_slice
        .iter()
        .copied()
        .filter(|part| *part != "tiered")
        .collect();
    if family_tokens.is_empty() {
        return None;
    }
    let capitalize = |word: &str| {
        let mut chars = word.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
            None => String::new(),
        }
    };
    let mut family = Vec::with_capacity(family_tokens.len());
    let mut ix = 0;
    while ix < family_tokens.len() {
        if family_tokens[ix] == "flash" && family_tokens.get(ix + 1) == Some(&"lite") {
            family.push("Flash-Lite".to_owned());
            ix += 2;
        } else {
            family.push(capitalize(family_tokens[ix]));
            ix += 1;
        }
    }
    Some(format!("Gemini {version} {}", family.join(" ")))
}

/// Strips a trailing effort suffix from an already-formatted Antigravity Gemini
/// model label (e.g. `"Gemini 4 Neon Medium"` -> `"Gemini 4 Neon"`), so effort
/// is only presented by the dedicated effort selector.
pub fn strip_antigravity_effort(name: &str) -> &str {
    let trimmed = name.trim();
    if !trimmed.starts_with("Gemini ") {
        return trimmed;
    }
    let without_suffix = [
        " (Extra High)",
        " (Minimal)",
        " (Low)",
        " (Medium)",
        " (High)",
        " (XHigh)",
        " (Max)",
        " Extra High",
        " Minimal",
        " Low",
        " Medium",
        " High",
        " XHigh",
        " Max",
    ]
    .iter()
    .find_map(|suffix| {
        let len = trimmed.len().checked_sub(suffix.len())?;
        trimmed.is_char_boundary(len).then_some(())?;
        trimmed[len..]
            .eq_ignore_ascii_case(suffix)
            .then_some(trimmed[..len].trim_end())
    });
    match without_suffix {
        Some(base) if base.split_whitespace().count() >= 3 => base,
        _ => trimmed,
    }
}
fn desktop_model_name(id: &str) -> Option<&'static str> {
    Some(match id {
        "sonnet" => "Sonnet",
        "opus" => "Opus",
        "haiku" => "Haiku",
        "claude:sonnet-5" | "claude-sonnet-5" => "Claude Sonnet 5",
        "claude:opus-5" | "claude-opus-5" => "Claude Opus 5",
        "claude:opus-5-5" | "claude-opus-5-5" => "Claude Opus 5.5",
        "claude:fable-5" | "claude-fable-5" => "Claude Fable 5",
        "claude:opus-4.6" | "claude-opus-4-6" => "Opus 4.6",
        "claude:sonnet-4.6" | "cursor:claude-sonnet-4-6" | "claude-sonnet-4-6" => "Sonnet 4.6",
        "claude:haiku-4.5" | "claude-haiku-4-5" => "Haiku 4.5",
        "claude:opus-4.5" | "claude-opus-4-5" => "Opus 4.5",
        "cursor:composer-2.5" | "composer-2.5" => "Composer 2.5",
        "cursor:gpt-5.4" | "opencode:gpt-5.4" | "gpt-5.4" => "GPT-5.4",
        "cursor:grok-4.6" => "Cursor Grok 4.6",
        "grok:grok-4.6" | "grok-4.6" => "Grok 4.6",
        "grok:grok-4.5" | "opencode:grok-4.5" | "grok-4.5" => "Grok 4.5",
        "opencode:glm-5" => "GLM 5",
        "opencode:minimax-m2.5" => "MiniMax M2.5",
        "opencode:kimi-k2.5" => "Kimi K2.5",
        "opencode:deepseek-v4-flash" => "DeepSeek V4 Flash",
        "opencode:qwen-3.5" => "Qwen 3.5",
        "opencode:claude-sonnet-4.6" => "Claude Sonnet 4.6",
        "pi:default" | "omp:default" => "Default",
        "fx:zai/glm-5.2-fast" | "zai/glm-5.2-fast" => "GLM 5.2 Fast",
        "hermes:default" => "Configured model",
        "antigravity:gemini-3.8-flash-high" | "gemini-3.8-flash-high" => "Gemini 3.8 Flash (High)",
        "devin:adaptive" | "adaptive" => "Adaptive",
        _ => return None,
    })
}
/// Account-scoped catalog for immediate display while a refresh runs.
pub fn cached_models_for(kind: Kind, account: &crate::accounts::Profile) -> Option<Arc<[Model]>> {
    lock()
        .entries
        .iter()
        .find(|(k, profile, _, _)| *k == kind && profile == account)
        .map(|(_, _, models, _)| models.clone())
}
pub fn models_for_blocking(
    kind: Kind,
    account: &crate::accounts::Profile,
) -> Result<Vec<Model>, String> {
    cached_probe(kind, account, || probe(kind, account)).map(|models| models.to_vec())
}
/// A fresh cached catalog, the result of a probe already running for the
/// account, or a new probe whose result is cached unless an invalidation
/// arrived while it ran.
fn cached_probe(
    kind: Kind,
    account: &crate::accounts::Profile,
    probe: impl FnOnce() -> Result<Vec<Model>, String>,
) -> Result<Arc<[Model]>, String> {
    let key = (kind, account.clone());
    let mut cache = lock();
    if let Some((_, _, models, _)) = cache.entries.iter().find(|(k, profile, _, at)| {
        *k == kind && profile == account && at.elapsed() < fresh_for(kind)
    }) {
        return Ok(models.clone());
    }
    if let Some(running) = cache.in_flight.get(&key).cloned() {
        drop(cache);
        return running.wait();
    }
    let generation = *cache.generation.entry(key.clone()).or_default();
    let running = InFlight {
        account: key.clone(),
        probe: Arc::default(),
    };
    cache.in_flight.insert(key.clone(), running.probe.clone());
    drop(cache);
    let result = probe().and_then(|models| {
        if models.is_empty() {
            Err(format!("{} returned an empty model catalog", kind.label()))
        } else {
            Ok(Arc::<[Model]>::from(models))
        }
    });
    if let Ok(models) = &result {
        let mut cache = lock();
        if cache.generation.get(&key) == Some(&generation) {
            cache
                .entries
                .retain(|(k, profile, _, _)| *k != kind || profile != account);
            cache
                .entries
                .push((kind, account.clone(), models.clone(), Instant::now()));
            cache.reindex();
        }
    }
    running.probe.finish(result.clone());
    result
}
fn probe(kind: Kind, account: &crate::accounts::Profile) -> Result<Vec<Model>, String> {
    let value = match kind.wire() {
        Wire::None => return Err(kind.unavailable_hint()),
        _ if kind == Kind::Fx => cli_json(kind, &["models", "--json"])?,
        Wire::Acp | Wire::OpenCode | Wire::Pi => provider::catalog_for(kind, account.clone())?,
        Wire::Codex | Wire::Claude => {
            query_provider(kind, "model/list", json!({"limit":100}), account)?
        }
    };
    let rows = if kind == Kind::Codex {
        &value["result"]["data"]
    } else {
        &value["response"]["response"]["models"]
    };
    let mut models: Vec<_> = if kind == Kind::Fx {
        fx_models(&value)
    } else if kind == Kind::Devin {
        devin::catalog_models(&value)
    } else if matches!(kind.wire(), Wire::Acp | Wire::OpenCode) {
        acp_models(&value)
    } else if kind == Kind::Pi {
        scope_to_enabled(pi_models(kind, &value), &pi_enabled_models())
    } else if kind.is_pi() {
        pi_models(kind, &value)
    } else if kind == Kind::Claude {
        claude::models(rows)
    } else {
        rows.as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                if row["hidden"] == true {
                    return None;
                }
                let id = if kind == Kind::Codex {
                    row["model"].as_str().or(row["id"].as_str())
                } else {
                    row["value"].as_str().or(row["id"].as_str())
                }?;
                let efforts: Vec<String> = if kind == Kind::Codex {
                    row["supportedReasoningEfforts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e["reasoningEffort"].as_str().map(str::to_owned))
                        .collect()
                } else {
                    row["supportedEffortLevels"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e.as_str().map(str::to_owned))
                        .collect()
                };
                let tiers = row["serviceTiers"]
                    .as_array()
                    .filter(|v| !v.is_empty())
                    .or_else(|| row["additionalSpeedTiers"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|t| {
                        let id = t.as_str().or_else(|| t["id"].as_str())?;
                        if id == "default" {
                            return None;
                        }
                        Some((
                            id.to_owned(),
                            t["name"]
                                .as_str()
                                .unwrap_or(if id == "fast" { "Fast" } else { id })
                                .to_owned(),
                        ))
                    })
                    .collect();
                let thinking = row["supportsAdaptiveThinking"] == true;
                Some(Model {
                    id: id.into(),
                    name: row["displayName"].as_str().unwrap_or(id).into(),
                    alias_target: None,
                    default_effort: row["defaultReasoningEffort"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| efforts.iter().find(|e| *e == "high").cloned()),
                    efforts,
                    fast: row["supportsFastMode"] == true,
                    thinking,
                    default: row["isDefault"] == true,
                    tiers,
                    controls: Vec::new(),
                })
            })
            .collect()
    };
    if kind == Kind::Fx {
        if let Ok(status) = cli_json(kind, &["status", "--json"]) {
            if let Some(id) = status["model"].as_str() {
                if !models.iter().any(|m| m.id == id) {
                    models.insert(0, model(id, id));
                }
            }
        }
    }
    Ok(models)
}

fn model(id: &str, name: &str) -> Model {
    Model {
        id: id.into(),
        name: name.into(),
        alias_target: None,
        efforts: Vec::new(),
        default_effort: None,
        fast: false,
        thinking: false,
        default: false,
        tiers: Vec::new(),
        controls: Vec::new(),
    }
}
fn leaves<'a>(values: &'a Value, out: &mut Vec<&'a Value>) {
    for value in values.as_array().into_iter().flatten() {
        if value["options"].is_array() {
            leaves(&value["options"], out);
        } else {
            out.push(value);
        }
    }
}
/// Whether an ACP session config option selects the effort. Agents name it
/// differently, and some only mark it by category; the on/off `thinking`
/// switch shares that category without being an effort.
pub(crate) fn acp_effort_option(id: &str, option: &Value) -> bool {
    matches!(
        id,
        "effort" | "reasoning" | "reasoning_effort" | "thought_level" | "thinking_level"
    ) || (option["category"] == "thought_level" && id != "thinking")
}
fn acp_models(value: &Value) -> Vec<Model> {
    let configs: Vec<_> = value["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let option = configs.iter().find(|o| o["id"] == "model").or_else(|| {
        configs
            .iter()
            .find(|o| o["category"] == "model" && o["id"] != "provider")
    });
    let mut rows = Vec::new();
    if let Some(option) = option {
        leaves(&option["options"], &mut rows);
    }
    if rows.is_empty() {
        leaves(&value["models"]["availableModels"], &mut rows);
    }
    if rows.is_empty() {
        leaves(&value["models"], &mut rows);
    }
    if rows.is_empty() {
        leaves(&value["availableModels"], &mut rows);
    }
    let is_effort = |o: &&&Value| {
        o["type"] != "boolean" && acp_effort_option(o["id"].as_str().unwrap_or(""), o)
    };
    let effort = configs.iter().find(is_effort);
    let mut choices = Vec::new();
    if let Some(effort) = effort {
        leaves(&effort["options"], &mut choices);
    }
    let efforts: Vec<String> = choices
        .iter()
        .filter_map(|o| o.as_str().or_else(|| o["value"].as_str()))
        .map(str::to_owned)
        .collect();
    let current = option
        .and_then(|o| o["currentValue"].as_str())
        .or_else(|| value["models"]["currentModelId"].as_str());
    let mut seen = std::collections::HashSet::new();
    rows.into_iter()
        .filter_map(|row| {
            let id = row
                .as_str()
                .or_else(|| row["value"].as_str())
                .or_else(|| row["modelId"].as_str())
                .or_else(|| row["id"].as_str())?;
            if !seen.insert(id.to_owned()) || row["hidden"] == true {
                return None;
            }
            let mut model = model(
                id,
                row["name"]
                    .as_str()
                    .or_else(|| row["label"].as_str())
                    .unwrap_or(id),
            );
            // Some ACP servers change thinking controls when the model changes.
            // A probe response is authoritative, including fixed-effort models.
            let probed = value["_monocodeThoughtLevels"].get(id);
            let row_config: Vec<_> = probed.unwrap_or(row)["configOptions"]
                .as_array()
                .into_iter()
                .flatten()
                .collect();
            let row_effort = row_config.iter().find(is_effort);
            let mut row_choices = Vec::new();
            if let Some(option) = row_effort {
                leaves(&option["options"], &mut row_choices);
            }
            model.efforts = if row_effort.is_none() && probed.is_none() {
                efforts.clone()
            } else {
                row_choices
                    .iter()
                    .filter_map(|o| o.as_str().or_else(|| o["value"].as_str()))
                    .map(str::to_owned)
                    .collect()
            };
            model.default_effort = effort
                .and_then(|o| o["currentValue"].as_str())
                .map(str::to_owned);
            model.default_effort = row_effort
                .and_then(|o| o["currentValue"].as_str())
                .map(str::to_owned)
                .or_else(|| {
                    if probed.is_none() {
                        model.default_effort.clone()
                    } else {
                        None
                    }
                });
            model.fast = configs
                .iter()
                .chain(row_config.iter())
                .any(|o| o["id"] == "fast" || o["category"] == "fast");
            let options = if row_config.is_empty() {
                &configs
            } else {
                &row_config
            };
            model.controls = options
                .iter()
                .filter_map(|option| {
                    let id = option["id"].as_str()?;
                    if matches!(id, "model" | "provider" | "mode" | "fast")
                        || matches!(option["category"].as_str(), Some("model" | "mode"))
                        || acp_effort_option(id, option)
                    {
                        return None;
                    }
                    let mut choices = Vec::new();
                    leaves(&option["options"], &mut choices);
                    let choices: Vec<_> = if option["type"] == "boolean" {
                        vec![("false".into(), "Off".into()), ("true".into(), "On".into())]
                    } else {
                        choices
                            .into_iter()
                            .filter_map(|choice| {
                                let value = choice.as_str().or_else(|| choice["value"].as_str())?;
                                Some((
                                    value.into(),
                                    choice["name"]
                                        .as_str()
                                        .or_else(|| choice["label"].as_str())
                                        .unwrap_or(value)
                                        .into(),
                                ))
                            })
                            .collect()
                    };
                    if choices.is_empty() {
                        return None;
                    }
                    Some(ModelControl {
                        id: id.into(),
                        name: option["name"]
                            .as_str()
                            .or_else(|| option["label"].as_str())
                            .unwrap_or(id)
                            .into(),
                        current: option["currentValue"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| option["currentValue"].to_string()),
                        choices,
                    })
                })
                .collect();
            model.default = current == Some(id);
            Some(model)
        })
        .collect()
}
fn fx_models(value: &Value) -> Vec<Model> {
    value
        .as_array()
        .or_else(|| value["models"].as_array())
        .or_else(|| value["ids"].as_array())
        .or_else(|| value["data"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row
                .as_str()
                .or_else(|| row["id"].as_str())
                .or_else(|| row["model"].as_str())?;
            Some(model(
                id,
                row["name"]
                    .as_str()
                    .or_else(|| row["displayName"].as_str())
                    .unwrap_or(id),
            ))
        })
        .collect()
}
/// Read-only CLI catalog probes bound output and clean up their processes,
/// with an absolute deadline even for noisy children.
fn cli_json(kind: Kind, args: &[&str]) -> Result<Value, String> {
    let binary =
        provider::resolve(kind).ok_or_else(|| format!("{} CLI not installed", kind.label()))?;
    let output = Run::gui(binary)
        .args(args)
        .stdout(Keep::Head(CATALOG_BYTES))
        .stderr(Keep::Nothing)
        .deadline(Duration::from_secs(20))
        .supervised()
        .run_blocking()
        .map_err(|failure| match failure {
            Failure::TimedOut => "Model discovery timed out".to_owned(),
            failure => failure.to_string(),
        })?;
    if output.truncated {
        return Err("Model catalog exceeded 2 MiB".into());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let start = text
        .find(['{', '['])
        .ok_or("Provider returned no JSON model catalog")?;
    serde_json::from_str(&text[start..]).map_err(|e| format!("Invalid model catalog: {e}"))
}
fn pi_models(kind: Kind, value: &Value) -> Vec<Model> {
    let mut seen = std::collections::HashSet::new();
    let mut models: Vec<_> = value
        .get("models")
        .unwrap_or(value)
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            let provider = row["provider"].as_str()?;
            let id = format!("{provider}/{id}");
            if !seen.insert(id.clone()) {
                return None;
            }
            let mut model = model(&id, row["name"].as_str().unwrap_or(&id));
            if row["reasoning"] == true {
                model.efforts = ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
                    .map(str::to_owned)
                    .to_vec();
                model.default_effort = Some("medium".into());
            }
            model.fast = kind == Kind::Omp;
            Some(model)
        })
        .collect();
    models.sort_by(|a, b| a.name.cmp(&b.name));
    models
}
fn pi_agent_dir() -> Option<std::path::PathBuf> {
    if let Some(value) = std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
        let path = std::path::PathBuf::from(value);
        if let Ok(suffix) = path.strip_prefix("~") {
            return crate::util::env::home().map(|h| h.join(suffix));
        }
        return path.is_absolute().then_some(path);
    }
    crate::util::env::home().map(|h| h.join(".pi/agent"))
}
/// The `enabledModels` scope saved with Pi's `/models`. Pi's RPC lists every
/// authenticated model, while its own picker opens on this scope; omp already
/// applies it before answering.
fn pi_enabled_models() -> Vec<String> {
    pi_agent_dir()
        .and_then(|dir| std::fs::read_to_string(dir.join("settings.json")).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|settings| {
            settings["enabledModels"].as_array().map(|patterns| {
                patterns
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
        })
        .unwrap_or_default()
}
/// Keep the models a scope names. No scope, or one that names nothing
/// installed, keeps the whole catalog, as Pi does.
fn scope_to_enabled(models: Vec<Model>, patterns: &[String]) -> Vec<Model> {
    if patterns.is_empty() {
        return models;
    }
    let scoped: Vec<_> = models
        .iter()
        .filter(|model| patterns.iter().any(|p| pi_scope_matches(p, &model.id)))
        .cloned()
        .collect();
    if scoped.is_empty() {
        models
    } else {
        scoped
    }
}
/// Pi's scope rules: an optional `:thinking` level is ignored; globs match
/// `provider/id` or the bare id; anything else is an exact, case-insensitive
/// `provider/id` or bare id.
fn pi_scope_matches(pattern: &str, id: &str) -> bool {
    let pattern = pattern.trim();
    let pattern = match pattern.rsplit_once(':') {
        Some((head, "off" | "minimal" | "low" | "medium" | "high" | "xhigh")) => head,
        _ => pattern,
    };
    let bare = id.split_once('/').map_or(id, |(_, model)| model);
    if !pattern.contains(['*', '?']) {
        return pattern.eq_ignore_ascii_case(id) || pattern.eq_ignore_ascii_case(bare);
    }
    let mut glob = String::from("(?i)^");
    for c in pattern.chars() {
        match c {
            '*' => glob.push_str("[^/]*"),
            '?' => glob.push_str("[^/]"),
            c => glob.push_str(&regex::escape(&c.to_string())),
        }
    }
    glob.push('$');
    regex::Regex::new(&glob).is_ok_and(|glob| glob.is_match(id) || glob.is_match(bare))
}

fn send(out: &mut impl Write, v: Value) -> Result<(), String> {
    writeln!(out, "{v}")
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}
/// Read-only account probes use the same bounded, supervised app-server transport.
pub fn codex_request_blocking(
    account: &crate::accounts::Profile,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    query_provider_in_cwd(Kind::Codex, method, params, account, None)
        .map(|value| value["result"].clone())
}
pub(crate) fn codex_request_in_cwd_blocking(
    account: &crate::accounts::Profile,
    cwd: &std::path::Path,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    query_provider_in_cwd(Kind::Codex, method, params, account, Some(cwd))
        .map(|value| value["result"].clone())
}
fn query_provider(
    kind: Kind,
    method: &str,
    params: Value,
    account: &crate::accounts::Profile,
) -> Result<Value, String> {
    query_provider_in_cwd(kind, method, params, account, None)
}
fn query_provider_in_cwd(
    kind: Kind,
    method: &str,
    params: Value,
    account: &crate::accounts::Profile,
    cwd: Option<&std::path::Path>,
) -> Result<Value, String> {
    let binary =
        provider::resolve(kind).ok_or_else(|| format!("{} CLI not installed", kind.label()))?;
    let mut run = Run::gui(binary);
    if let Some(dir) = cwd.filter(|dir| dir.is_dir()) {
        run.command_mut().current_dir(dir);
    }
    account.apply(kind, run.command_mut())?;
    let run = if kind == Kind::Codex {
        run.arg("app-server")
    } else {
        run.args([
            "--print",
            "--verbose",
            "--no-session-persistence",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--strict-mcp-config",
            "--mcp-config",
            "{\"mcpServers\":{}}",
            "--settings",
            "{\"disableAllHooks\":true}",
        ])
    };
    let (mut child, _registration) = run.spawn_piped().map_err(|e| e.to_string())?;
    let _account_process = crate::accounts::track(child.id(), kind, account);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::sync_channel(8);
    let reader = thread::spawn(move || loop {
        let mut line = Vec::new();
        match stdout
            .by_ref()
            .take((CATALOG_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)
        {
            Ok(0) | Err(_) => break,
            Ok(_) if line.len() > CATALOG_BYTES => break,
            Ok(_) => {
                if tx.send(line).is_err() {
                    break;
                }
            }
        }
    });
    let result = (|| {
        if kind == Kind::Codex {
            send(
                &mut stdin,
                json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"monocode_native_catalog","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}}),
            )?;
        } else {
            send(
                &mut stdin,
                json!({"type":"control_request","request_id":"init-models","request":{"subtype":"initialize"}}),
            )?;
        }
        let deadline =
            Instant::now() + Duration::from_secs(if method == "model/list" { 15 } else { 20 });
        let mut request_deadline = Instant::now() + Duration::from_secs(12);
        let operation = if method == "model/list" {
            "model discovery"
        } else {
            "usage request"
        };
        let mut catalog_rows = Vec::new();
        let mut cursors = std::collections::HashSet::new();
        let mut claude_asked = false;
        loop {
            let receive_deadline = if kind == Kind::Codex && method == "model/list" {
                deadline.min(request_deadline)
            } else {
                deadline
            };
            let line = rx
                .recv_timeout(receive_deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| format!("{} {operation} timed out or exited", kind.label()))?;
            let Ok(mut v) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if kind == Kind::Codex {
                if v.get("method").is_some() && v.get("id").is_some() {
                    if v["method"] == "currentTime/read" {
                        send(
                            &mut stdin,
                            json!({"id":v["id"],"result":{"currentTimeAt":crate::time::now_ms()/1000}}),
                        )?;
                    } else {
                        send(
                            &mut stdin,
                            json!({"id":v["id"],"error":{"code":-32601,"message":"Unsupported method"}}),
                        )?;
                    }
                    continue;
                }
                if v["id"] == 1 {
                    if v.get("error").is_some_and(|error| !error.is_null()) {
                        return Err(v["error"]["message"]
                            .as_str()
                            .unwrap_or("Codex initialization failed")
                            .to_owned());
                    }
                    send(&mut stdin, json!({"method":"initialized"}))?;
                    send(&mut stdin, json!({"id":2,"method":method,"params":params}))?;
                    request_deadline = Instant::now() + Duration::from_secs(12);
                }
                if v["id"] == 2 {
                    if v.get("error").is_some_and(|error| !error.is_null()) {
                        return Err(v["error"].to_string());
                    }
                    if method == "model/list" {
                        catalog_rows.extend(
                            v["result"]["data"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .cloned(),
                        );
                        if let Some(cursor) =
                            v["result"]["nextCursor"].as_str().filter(|s| !s.is_empty())
                        {
                            if !cursors.insert(cursor.to_owned()) {
                                return Err("Codex model catalog repeated a page cursor".into());
                            }
                            let mut next = params.clone();
                            next["cursor"] = cursor.into();
                            send(&mut stdin, json!({"id":2,"method":method,"params":next}))?;
                            request_deadline = Instant::now() + Duration::from_secs(12);
                            continue;
                        }
                        v["result"]["data"] = catalog_rows.into();
                    }
                    return Ok(v);
                }
            } else {
                let initialized = v["response"]["request_id"] == "init-models"
                    && v["response"]["subtype"] == "success"
                    || v["type"] == "system"
                        && matches!(v["subtype"].as_str(), Some("init" | "initialized"));
                if initialized && !claude_asked {
                    claude_asked = true;
                    send(
                        &mut stdin,
                        json!({"type":"control_request","request_id":"list-models","request":{"subtype":"list_models"}}),
                    )?;
                }
                if v["response"]["request_id"] == "list-models" {
                    if v["response"]["subtype"] != "success" {
                        return Err(v["response"]["error"]
                            .as_str()
                            .unwrap_or("Claude model discovery failed")
                            .into());
                    }
                    return Ok(v);
                }
            }
        }
    })();
    // A cold Claude probe is often the first process to refresh an expired
    // OAuth token. Let it exit on stdin EOF instead of killing it mid-save;
    // the reader ends with the process, so it is detached rather than joined.
    drop(stdin);
    drop(rx);
    process::retire(child);
    drop(reader);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_catalog_keeps_hydrogen_extra_high_model_capability() {
        let mut value = json!({
            "configOptions": [
                {"id":"model", "category":"model", "currentValue":"gemini-4-argon", "options":[
                    {"value":"gemini-4-argon", "name":"Gemini 4 Argon"},
                    {"value":"gemini-4-hydrogen", "name":"Gemini 4 Hydrogen"}
                ]},
                {"id":"thought_level", "category":"thought_level", "currentValue":"medium", "options":[
                    {"value":"low"},{"value":"medium"},{"value":"high"}
                ]}
            ],
            "models":{"availableModels":[
                {"modelId":"gemini-4-argon-low"}, {"modelId":"gemini-4-argon-medium"}, {"modelId":"gemini-4-argon-high"},
                {"modelId":"gemini-4-hydrogen-low"}, {"modelId":"gemini-4-hydrogen-medium"}, {"modelId":"gemini-4-hydrogen-high"}, {"modelId":"gemini-4-hydrogen-xhigh"}
            ]}
        });
        value["_monocodeThoughtLevels"]["gemini-4-hydrogen"] = json!({"configOptions":[{"id":"thought_level","category":"thought_level","currentValue":"medium","options":[{"value":"low"},{"value":"medium"},{"value":"high"},{"value":"xhigh"}]}]});
        let models = acp_models(&value);
        let hydrogen = models
            .iter()
            .find(|model| model.id == "gemini-4-hydrogen")
            .unwrap();
        assert!(
            hydrogen.efforts.iter().any(|effort| effort == "xhigh"),
            "Hydrogen Extra High is missing from the picker: {:?}",
            hydrogen.efforts
        );
        assert!(!models
            .iter()
            .find(|model| model.id == "gemini-4-argon")
            .unwrap()
            .efforts
            .iter()
            .any(|effort| effort == "xhigh"));
    }

    #[test]
    fn pi_catalog_follows_the_enabled_models_scope() {
        let rows = pi_models(
            Kind::Pi,
            &json!({"models":[
                {"provider":"openai-codex","id":"gpt-6-sol","name":"Sol"},
                {"provider":"openai-codex","id":"gpt-5.5","name":"5.5"},
                {"provider":"zai-coding-cn","id":"glm-5.3","name":"GLM"},
                {"provider":"github-copilot","id":"claude-sonnet-5","name":"Sonnet"},
                {"provider":"stepfun","id":"step-5-preview","name":"Step"}
            ]}),
        );
        let ids = |patterns: &[&str]| {
            let patterns: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
            scope_to_enabled(rows.clone(), &patterns)
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&[]).len(), 5, "no scope keeps every model");
        assert_eq!(
            ids(&["OpenAI-Codex/GPT-6-Sol", "glm-5.3:high", "github-copilot/*"]),
            [
                "zai-coding-cn/glm-5.3",
                "openai-codex/gpt-6-sol",
                "github-copilot/claude-sonnet-5",
            ]
        );
        assert_eq!(ids(&["*sonnet*"]), ["github-copilot/claude-sonnet-5"]);
        assert_eq!(ids(&["gpt-?.5"]), ["openai-codex/gpt-5.5"]);
        assert_eq!(
            ids(&["missing/model"]).len(),
            5,
            "a scope naming nothing installed falls back to the full list"
        );
    }
    #[test]
    fn cached_catalogs_are_account_scoped_and_invalidated_together() {
        let account = crate::accounts::Profile {
            id: "catalog-cache-test".into(),
            root: None,
        };
        let other = crate::accounts::Profile {
            id: "catalog-cache-other".into(),
            root: None,
        };
        lock().entries.push((
            Kind::Claude,
            account.clone(),
            vec![model("opus", "Opus test")].into(),
            Instant::now() - Duration::from_secs(301),
        ));
        assert_eq!(
            cached_models_for(Kind::Claude, &account).unwrap()[0].id,
            "opus"
        );
        assert!(cached_models_for(Kind::Claude, &other).is_none());
        assert!(cached_models_for(Kind::Codex, &account).is_none());
        invalidate(Kind::Claude, &account);
        assert!(cached_models_for(Kind::Claude, &account).is_none());
    }

    #[test]
    fn built_in_names_cover_both_id_forms_and_capitalise_gpt_parts() {
        assert_eq!(
            builtin_name("claude-opus-5-5").as_deref(),
            Some("Claude Opus 5.5")
        );
        assert_eq!(builtin_name("claude:opus-4.6").as_deref(), Some("Opus 4.6"));
        assert_eq!(builtin_name("opus").as_deref(), Some("Opus"));
        assert_eq!(builtin_name("gpt-6.1-sol").as_deref(), Some("GPT-6.1-Sol"));
        assert_eq!(
            builtin_name("gpt-6-codex-max").as_deref(),
            Some("GPT-6-Codex-Max")
        );
        assert_eq!(builtin_name("a-model-nobody-listed"), None);
        assert_eq!(
            display_name(Kind::Codex, "a-model-nobody-listed"),
            "a-model-nobody-listed"
        );
    }

    fn test_account(id: &str) -> crate::accounts::Profile {
        crate::accounts::Profile {
            id: id.into(),
            root: None,
        }
    }

    #[test]
    fn concurrent_callers_share_one_probe() {
        let account = test_account("catalog-in-flight-test");
        let (started, wait_started) = mpsc::channel();
        let (release, wait_release) = mpsc::channel::<()>();
        let first = {
            let account = account.clone();
            thread::spawn(move || {
                cached_probe(Kind::Pi, &account, || {
                    started.send(()).unwrap();
                    wait_release.recv().unwrap();
                    Ok(vec![model("pi-model", "Pi model")])
                })
            })
        };
        wait_started.recv().unwrap();
        let key = (Kind::Pi, account.clone());
        let probe = lock().in_flight.get(&key).cloned().unwrap();
        let second = {
            let account = account.clone();
            thread::spawn(move || {
                cached_probe(Kind::Pi, &account, || {
                    panic!("a second probe started for the same account")
                })
            })
        };
        // The map, the running probe and `probe` hold it; the waiter is the fourth.
        while Arc::strong_count(&probe) < 4 {
            thread::yield_now();
        }
        release.send(()).unwrap();
        let first = first.join().unwrap().unwrap();
        let second = second.join().unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!lock().in_flight.contains_key(&key));
        invalidate(Kind::Pi, &account);
    }

    #[test]
    fn a_failed_or_panicking_probe_releases_its_waiters() {
        let account = test_account("catalog-failed-probe-test");
        let error = cached_probe(Kind::Hermes, &account, || Ok(Vec::new())).unwrap_err();
        assert!(error.contains("empty model catalog"), "{error}");
        let panicked = thread::spawn({
            let account = account.clone();
            move || cached_probe(Kind::Hermes, &account, || panic!("probe crashed"))
        })
        .join();
        assert!(panicked.is_err());
        assert!(!lock()
            .in_flight
            .contains_key(&(Kind::Hermes, account.clone())));
        let models = cached_probe(Kind::Hermes, &account, || Ok(vec![model("h", "H")])).unwrap();
        assert_eq!(models[0].id, "h");
        invalidate(Kind::Hermes, &account);
    }

    #[test]
    fn an_update_during_a_first_probe_is_not_cached() {
        let account = test_account("catalog-first-probe-test");
        let stale = cached_probe(Kind::Grok, &account, || {
            invalidate_all(Kind::Grok);
            Ok(vec![model("old", "Before the update")])
        })
        .unwrap();
        assert_eq!(stale[0].id, "old");
        assert!(cached_models_for(Kind::Grok, &account).is_none());
        let fresh = cached_probe(Kind::Grok, &account, || {
            Ok(vec![model("new", "After the update")])
        })
        .unwrap();
        assert_eq!(fresh[0].id, "new");
        invalidate(Kind::Grok, &account);
    }

    #[test]
    fn cached_reads_share_the_catalog_and_name_models_from_an_index() {
        let account = test_account("catalog-shared-read-test");
        cached_probe(Kind::OpenCode, &account, || {
            Ok(vec![model("opencode:shared-read", "Shared read")])
        })
        .unwrap();
        let first = cached_models_for(Kind::OpenCode, &account).unwrap();
        let second = cached_models_for(Kind::OpenCode, &account).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(lock()
            .names
            .contains_key(&(Kind::OpenCode, "opencode:shared-read".into())));
        assert_eq!(
            cached_name(Kind::OpenCode, "opencode:shared-read").as_deref(),
            Some("Shared read")
        );
        invalidate(Kind::OpenCode, &account);
        assert_eq!(cached_name(Kind::OpenCode, "opencode:shared-read"), None);
    }

    #[test]
    fn the_remote_hosts_default_model_is_the_only_default() {
        let catalog = remote_catalog_response(
            &json!({"models":{
                "codex":[{"id":"codex:a","name":"A"},{"id":"codex:b","name":"B"},{"id":"codex:c","name":"C","isDefault":true}],
                "claude":[{"id":"claude:a","name":"A","hidden":true},{"id":"claude:b","name":"B"}]
            },"errors":{}}),
            vec![Kind::Codex, Kind::Claude],
        )
        .unwrap();
        let defaults = |kind| {
            catalog.models[&kind]
                .iter()
                .filter(|model| model.default)
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(defaults(Kind::Codex), ["codex:c"]);
        assert_eq!(defaults(Kind::Claude), ["claude:b"]);
    }

    #[test]
    fn a_remote_catalog_refresh_asks_the_host_only_for_its_models() {
        use crate::remote::test_host::host_fixture;
        let reply = json!({"result":{"models":{"codex":[{"id":"gpt-fixture","name":"Fixture"}]},"errors":{}}});
        let (url, requests, server) = host_fixture(vec![
            json!({"result":{"protocolVersion":1,"environmentId":"env","name":"Server"}}),
            json!({"result":{"protocolVersion":1,"environmentId":"env","providers":["codex"]}}),
            json!({"result":[{"id":"p1","cwd":"/home/code"}]}),
            reply.clone(),
            reply,
        ]);
        let dir = tempfile::tempdir().unwrap();
        let connections = crate::remote::Connections::new(dir.path());
        connections.connect("".into(), url, "a".repeat(43)).unwrap();
        for _ in 0..2 {
            let catalog = remote_catalog_with(&connections, "remote://env/home/code").unwrap();
            assert_eq!(catalog.models[&Kind::Codex][0].id, "gpt-fixture");
        }
        server.join().unwrap();
        let methods: Vec<_> = requests
            .iter()
            .map(|request| request.payload["method"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            methods,
            [
                "environment.describe",
                "environment.describe",
                "projects.list",
                "models.list",
                "models.list"
            ]
        );
    }

    #[test]
    fn remote_catalog_keeps_host_ids_defaults_settings_and_provider_errors() {
        let catalog = remote_catalog_response(&json!({"models":{
            "codex":[{"id":"codex:gpt-test","nativeId":"gpt-test","harness":"codex","name":"Host model","settings":[
                {"id":"reasoningEffort","kind":"select","value":"high","options":[{"value":"low","label":"Low"},{"value":"high","label":"High"}]},
                {"id":"serviceTier","kind":"select","value":"default","options":[{"value":"default","label":"Standard"},{"value":"fast","label":"Fast"}]},
                {"id":"context","label":"Context window","kind":"select","value":"1m","options":[{"value":"1m","label":"1M"}]}]},
                {"id":"codex:gpt-test","name":"Duplicate"}],
            "claude":[{"id":"claude:opus","name":"Opus","settings":[{"id":"fast","kind":"toggle"},{"id":"thinking","kind":"toggle"}]}]
        },"errors":{"devin":"Sign in on the host"}}), vec![Kind::Codex,Kind::Claude,Kind::Devin]).unwrap();
        assert_eq!(catalog.models[&Kind::Codex].len(), 1);
        let model = &catalog.models[&Kind::Codex][0];
        assert_eq!(model.id, "codex:gpt-test");
        assert!(model.default);
        assert_eq!(model.efforts, ["low", "high"]);
        assert_eq!(model.default_effort.as_deref(), Some("high"));
        assert_eq!(model.tiers, [("fast".into(), "Fast".into())]);
        assert_eq!(model.controls[0].id, "context");
        assert_eq!(model.controls[0].current, "1m");
        assert!(catalog.models[&Kind::Claude][0].fast);
        assert!(catalog.models[&Kind::Claude][0].thinking);
        assert_eq!(catalog.errors[&Kind::Devin], "Sign in on the host");
        assert!(!catalog.models.contains_key(&Kind::Cursor));
    }
    #[test]
    fn remote_catalog_caches_per_cwd_and_falls_back_by_environment() {
        let cwd = "remote://catalog-cache-test/repo-a";
        let sibling = "remote://catalog-cache-test/repo-b";
        assert!(cached_full_remote_catalog(cwd).is_none());
        let catalog = RemoteCatalog {
            providers: vec![Kind::Codex],
            models: HashMap::from([(Kind::Codex, vec![model("codex:gpt-test", "Test")])]),
            errors: Default::default(),
        };
        remember_remote_catalog(cwd, &catalog);
        let (hit, stale) = cached_full_remote_catalog(cwd).unwrap();
        assert!(!stale);
        assert_eq!(hit.providers, [Kind::Codex]);
        assert_eq!(hit.models[&Kind::Codex][0].id, "codex:gpt-test");
        let (fallback, fallback_stale) = cached_full_remote_catalog(sibling).unwrap();
        assert!(fallback_stale);
        assert_eq!(fallback.providers, [Kind::Codex]);
        assert!(cached_full_remote_catalog("remote://other-env/repo-a").is_none());
    }
    #[test]
    fn remote_provider_cached_ok_requires_no_error_and_non_empty_models() {
        let catalog = RemoteCatalog {
            providers: vec![Kind::Codex, Kind::Claude, Kind::Devin],
            models: HashMap::from([
                (Kind::Codex, vec![model("codex:gpt-test", "Test")]),
                (Kind::Claude, vec![model("claude:opus", "Opus")]),
                (Kind::Devin, vec![]),
            ]),
            errors: HashMap::from([(Kind::Claude, "Sign in on the host".into())]),
        };
        assert!(remote_provider_cached_ok(&catalog, Kind::Codex));
        assert!(!remote_provider_cached_ok(&catalog, Kind::Claude));
        assert!(!remote_provider_cached_ok(&catalog, Kind::Devin));
        assert!(remote_provider_cached_ok(&catalog, Kind::Cursor));
    }
    #[test]
    fn acp_catalogs_accept_grouped_options_and_legacy_models() {
        let rows = acp_models(&json!({"configOptions":[
            {"id":"model","category":"model","currentValue":"a","options":[{"group":"Anthropic","options":[{"value":"a","name":"A"},{"value":"b","name":"B"}]}]},
            {"id":"thought_level","currentValue":"high","options":[{"value":"low"},{"value":"high"}]}
        ]}));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "A");
        assert!(rows[0].default);
        assert_eq!(rows[0].efforts, vec!["low", "high"]);
        let rows = acp_models(
            &json!({"models":{"currentModelId":"x","availableModels":[{"modelId":"x","name":"X"},{"modelId":"x","name":"Duplicate"}]}}),
        );
        assert_eq!(rows.len(), 1);
        assert!(rows[0].default);
    }
    #[test]
    fn acp_row_effort_options_are_found_under_every_effort_id() {
        for id in [
            "effort",
            "reasoning",
            "reasoning_effort",
            "thought_level",
            "thinking_level",
        ] {
            let rows = acp_models(&json!({"models":[{"value":"m","name":"M","configOptions":[
                {"id":id,"currentValue":"high","options":[{"value":"low"},{"value":"high"}]},
                {"id":"context","currentValue":"1m","options":[{"value":"1m"}]}
            ]}]}));
            assert_eq!(rows[0].efforts, ["low", "high"], "{id}");
            assert_eq!(rows[0].default_effort.as_deref(), Some("high"), "{id}");
            assert_eq!(rows[0].controls.len(), 1, "{id} must not also be a control");
            assert_eq!(rows[0].controls[0].id, "context");
        }
    }
    #[test]
    fn an_unknown_provider_has_no_catalog_and_names_models_by_id() {
        let error = models_for_blocking(Kind::Unknown, &Default::default()).unwrap_err();
        assert!(error.contains("does not know"), "{error}");
        assert_eq!(display_name(Kind::Unknown, "some-model"), "some-model");
        assert_eq!(display_name(Kind::Claude, "claude:opus-4.6"), "Opus 4.6");
    }
    #[test]
    fn pi_catalog_keeps_the_upstream_provider_in_model_ids() {
        let rows = pi_models(
            Kind::Omp,
            &json!({"models":[{"provider":"openai","id":"same","name":"A","reasoning":true},{"provider":"anthropic","id":"same","name":"B"}]}),
        );
        assert_eq!(rows[0].id, "openai/same");
        assert_eq!(rows[1].id, "anthropic/same");
        assert!(rows[0].efforts.contains(&"xhigh".into()));
        assert!(rows[1].efforts.is_empty());
        assert!(rows.iter().all(|m| m.fast));
    }
    #[test]
    fn parameterized_cursor_catalog_keeps_thinking_and_context_controls() {
        let rows = acp_models(
            &json!({"models":[{"value":"opus","name":"Opus","configOptions":[
                {"id":"thinking","category":"thought_level","name":"Thinking","currentValue":"false","options":[{"value":"false","name":"Off"},{"value":"true","name":"On"}]},
                {"id":"context","name":"Context window","currentValue":"300k","options":[{"value":"300k","name":"300K"},{"value":"1m","name":"1M"}]}
            ]}]}),
        );
        assert!(rows[0].efforts.is_empty());
        assert_eq!(rows[0].controls.len(), 2);
        assert_eq!(rows[0].controls[0].current, "false");
        assert_eq!(rows[0].controls[1].choices[1], ("1m".into(), "1M".into()));
    }
    #[test]
    fn find_model_and_builtin_name_handle_claude_aliases_and_versions() {
        assert_eq!(
            builtin_name("claude-fable-5-2").as_deref(),
            Some("Claude Fable 5.2")
        );
        assert_eq!(
            builtin_name("claude-fable-5-2[1m]").as_deref(),
            Some("Claude Fable 5.2")
        );
        assert_eq!(
            builtin_name("claude-sonnet-5-5-20261101").as_deref(),
            Some("Claude Sonnet 5.5")
        );
        let mut fable = model("fable", "Fable 5.2");
        fable.alias_target = Some("claude-fable-5-2".into());
        let models = [fable];
        assert_eq!(
            find_model(&models, Kind::Claude, Some("claude-fable-5-2")).map(|m| m.id.as_str()),
            Some("fable")
        );
        assert_eq!(
            find_model(&models, Kind::Claude, Some("claude:fable-5.2[1m]")).map(|m| m.id.as_str()),
            Some("fable")
        );
    }
    #[test]
    fn builtin_name_formats_antigravity_gemini_and_orchestrator_models() {
        for (id, expected) in [
            ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"),
            ("gemini-pro-orchestrator-argon", "Orchestrator (Argon)"),
            ("gemini-pro-orchestrator", "Orchestrator (Carbon)"),
            ("gemini-4-carbon-high", "Gemini 4 Carbon"),
            ("antigravity:gemini-4-carbon-high", "Gemini 4 Carbon"),
            ("gemini-4-neon-medium", "Gemini 4 Neon"),
            ("gemini-4-neon-xhigh", "Gemini 4 Neon"),
            ("gemini-4-hydrogen-medium", "Gemini 4 Hydrogen"),
            ("gemini-4-hydrogen-tiered-high", "Gemini 4 Hydrogen"),
            ("gemini-4-hydrogen-tiered-xhigh", "Gemini 4 Hydrogen"),
            ("gemini-4-carbon", "Gemini 4 Carbon"),
            ("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite"),
            ("gemini-3-8-flash", "Gemini 3.8 Flash"),
        ] {
            assert_eq!(builtin_name(id).as_deref(), Some(expected), "{id}");
            assert_eq!(display_name(Kind::Antigravity, id), expected, "{id}");
        }
        assert_eq!(builtin_name("Gemini 4 Carbon High"), None);
        assert_eq!(builtin_name("Saved Model"), None);
        assert_eq!(
            strip_antigravity_effort("Gemini 4 Neon Medium"),
            "Gemini 4 Neon"
        );
        assert_eq!(
            strip_antigravity_effort("Gemini 4 Carbon High"),
            "Gemini 4 Carbon"
        );
        assert_eq!(
            strip_antigravity_effort("Gemini 4 Hydrogen Extra High"),
            "Gemini 4 Hydrogen"
        );
        assert_eq!(
            strip_antigravity_effort("Gemini 4 Hydrogen (XHigh)"),
            "Gemini 4 Hydrogen"
        );
        assert_eq!(
            strip_antigravity_effort("Gemini 3.5 Flash-Lite"),
            "Gemini 3.5 Flash-Lite"
        );
        assert_eq!(
            strip_antigravity_effort("Orchestrator (Neon)"),
            "Orchestrator (Neon)"
        );
        assert_eq!(strip_antigravity_effort("Gemini 4 High"), "Gemini 4 High");
        assert_eq!(strip_antigravity_effort("Opus 5.5 High"), "Opus 5.5 High");

        let models = [model("gemini-4-neon", "Gemini 4 Neon")];
        assert_eq!(
            find_model(&models, Kind::Antigravity, Some("gemini-4-neon-medium"))
                .map(|m| m.id.as_str()),
            Some("gemini-4-neon")
        );
    }
}
