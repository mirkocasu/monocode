//! The adapter over the desktop schema: no imported sessions, replacement IDs,
//! or history conversion on open.
mod accounts;
pub(super) mod blocks;
mod edit;
mod settings;
#[cfg(test)]
mod tests;
mod window;
pub use window::{HistoryPage, PAGE_TURNS};

#[derive(Debug)]
pub struct OpenedConversation {
    pub transcript: Transcript,
    pub settings: Option<Settings>,
    pub receipts: TurnReceipts,
    pub context: Option<Usage>,
    pub follow_ups: crate::follow_up::State,
    pub before: Option<i64>,
    pub edits: Vec<String>,
}

use super::{desktop_contract, keys, sessions::started_caller, Reminder, Session, Store};
use crate::{
    agent::{control, Settings, TurnReceipts},
    catalog::{desktop_model, native_model},
    context::Usage,
    provider::Kind,
    transcript::{Row, Transcript},
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

pub(super) struct Shared {
    columns: HashSet<String>,
    ids: RefCell<Ids>,
    /// Tables seen to exist; a table is never dropped, so only a yes is kept.
    tables: RefCell<HashSet<String>>,
    pub(super) threads_root: std::cell::OnceCell<Option<PathBuf>>,
    /// Native tables whose schema this store has already created or migrated.
    ensured: RefCell<HashSet<&'static str>>,
    /// The sidecar table of native-only keys, read on demand.
    sidecar: Connection,
    snapshots: RefCell<HashMap<i64, HistoryRevision>>,
    /// Cache changes of the open transaction, applied only once it commits.
    pending: RefCell<Vec<Refresh>>,
    block_cache: RefCell<BlockCache>,
    /// Row changes executed on `conn` by `Store::update_columns`, which always
    /// keeps `block_cache` synchronized with `sessions.blocks_json`.
    tracked_changes: std::cell::Cell<u64>,
    /// The first block sequence of each indexed Mono's row numbering.
    windows: RefCell<HashMap<i64, i64>>,
    queues: RefCell<HashMap<i64, String>>,
    account_source: RefCell<Option<crate::accounts::Book>>,
    preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    read_only: bool,
    pub(super) read_cache: std::sync::Arc<super::ReadCache>,
    /// Which conversations are remote, valid while no write has touched either database.
    pub(super) remote_index: RefCell<Option<std::sync::Arc<super::remote::RemoteIndex>>>,
    #[cfg(test)]
    pub(super) remote_index_builds: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) full_block_parses: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) merged_blocks_count: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) blob_reads: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) session_updates: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) search_projected_sessions: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) detach_agent_decodes: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) sidecar_opens: std::cell::Cell<usize>,
}

/// What a committed write makes current, or no longer worth keeping.
enum Refresh {
    Revision(i64, HistoryRevision),
    CachedBlocks(i64, CachedSessionBlocks),
    Queue(i64, String),
    Forget(i64, String),
}

const MAX_BLOCK_CACHE: usize = 12;
/// The encoded histories kept for tail merges, all sessions together. The
/// newest one stays even when it alone is larger.
const MAX_BLOCK_CACHE_BYTES: usize = 32 << 20;

/// One source block as a write needs it: its stored JSON, not a parsed copy.
/// Only the tail a write merges into is parsed again.
struct CachedBlock {
    json: String,
    rows_len: usize,
    hash: [u8; 32],
    is_user: bool,
    is_draft: bool,
    is_work_candidate: bool,
}

impl CachedBlock {
    fn new(value: &Value, rows_len: usize) -> Result<Self, String> {
        Ok(Self {
            json: encode(value)?,
            rows_len,
            hash: HistoryRevision::block_hash(value),
            is_user: desktop_contract::is_user(value),
            is_draft: desktop_contract::is_draft(value),
            is_work_candidate: crate::mono::work::is_candidate(value),
        })
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        Self::new(value, blocks::project_block(value)?.len())
    }
}

struct CachedSessionBlocks {
    blocks: Vec<CachedBlock>,
    revision: HistoryRevision,
    work_stamp_absent: bool,
    data_version: i64,
    untracked_changes: u64,
}

impl CachedSessionBlocks {
    fn bytes(&self) -> usize {
        self.blocks.iter().map(|b| b.json.len()).sum()
    }

    /// Whether `raw` is exactly these blocks as a write stores them, so the
    /// database needs no parse to tell another window's edit apart.
    fn stored_as(&self, raw: &str) -> bool {
        let Some(mut rest) = raw.strip_prefix('[') else {
            return false;
        };
        for (ix, block) in self.blocks.iter().enumerate() {
            if ix > 0 {
                let Some(next) = rest.strip_prefix(',') else {
                    return false;
                };
                rest = next;
            }
            let Some(next) = rest.strip_prefix(block.json.as_str()) else {
                return false;
            };
            rest = next;
        }
        rest == "]"
    }
}

#[derive(Default)]
struct BlockCache {
    entries: HashMap<i64, CachedSessionBlocks>,
    order: Vec<i64>,
    bytes: usize,
}

impl BlockCache {
    /// Moves the entry out for a write, which puts it back once it commits.
    fn take(&mut self, id: i64) -> Option<CachedSessionBlocks> {
        self.order.retain(|&existing| existing != id);
        let entry = self.entries.remove(&id)?;
        self.bytes -= entry.bytes();
        Some(entry)
    }

    fn insert(&mut self, id: i64, entry: CachedSessionBlocks) {
        self.remove(id);
        self.bytes += entry.bytes();
        self.order.push(id);
        self.entries.insert(id, entry);
        while self.order.len() > MAX_BLOCK_CACHE
            || (self.order.len() > 1 && self.bytes > MAX_BLOCK_CACHE_BYTES)
        {
            let oldest = self.order.remove(0);
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes -= entry.bytes();
            }
        }
    }

    fn remove(&mut self, id: i64) {
        self.take(id);
    }
}

/// Both directions of the session identity map, so neither is a scan.
#[derive(Default)]
struct Ids {
    persisted: HashMap<i64, String>,
    handles: HashMap<String, i64>,
}

/// A revision guard, rather than another owned copy of every rich source block.
/// Keep this small guard even when a view releases its history: pending writes
/// must still refuse a source edit made by another window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HistoryRevision([u8; 32]);
impl HistoryRevision {
    fn block_hash(block: &Value) -> [u8; 32] {
        let mut hash = Sha256::new();
        Self::push(&mut hash, block);
        hash.finalize().into()
    }
    fn of_hashes(len: usize, hashes: impl Iterator<Item = [u8; 32]>) -> Self {
        let mut hash = Self::start(len);
        for item in hashes {
            hash.update(item);
        }
        Self(hash.finalize().into())
    }
    fn of(blocks: &[Value]) -> Self {
        Self::of_hashes(blocks.len(), blocks.iter().map(Self::block_hash))
    }
    fn start(len: usize) -> Sha256 {
        let mut hash = Sha256::new();
        hash.update((len as u64).to_le_bytes());
        hash
    }
    fn push(hash: &mut Sha256, block: &Value) {
        fn size(hash: &mut Sha256, len: usize) {
            hash.update((len as u64).to_le_bytes());
        }
        fn value(hash: &mut Sha256, item: &Value) {
            match item {
                Value::Null => hash.update([0]),
                Value::Bool(boolean) => hash.update([1, u8::from(*boolean)]),
                Value::Number(number) => {
                    hash.update([2]);
                    // serde_json treats floating negative zero as equal to
                    // positive zero, while retaining its distinction from an integer.
                    let number = if number.is_f64() && number.as_f64() == Some(0.0) {
                        "0.0".into()
                    } else {
                        number.to_string()
                    };
                    size(hash, number.len());
                    hash.update(number.as_bytes());
                }
                Value::String(text) => {
                    hash.update([3]);
                    size(hash, text.len());
                    hash.update(text.as_bytes());
                }
                Value::Array(values) => {
                    hash.update([4]);
                    size(hash, values.len());
                    for item in values {
                        value(hash, item);
                    }
                }
                Value::Object(fields) => {
                    hash.update([5]);
                    size(hash, fields.len());
                    // Be canonical even if another crate enables preserve_order.
                    let mut fields: Vec<_> = fields.iter().collect();
                    fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
                    for (key, item) in fields {
                        size(hash, key.len());
                        hash.update(key.as_bytes());
                        value(hash, item);
                    }
                }
            }
        }
        value(hash, block);
    }
    fn matches(&self, blocks: &[Value]) -> bool {
        *self == Self::of(blocks)
    }
}

pub(super) fn sql<T>(result: rusqlite::Result<T>) -> Result<T, String> {
    result.map_err(|e| e.to_string())
}
pub(super) fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, String> {
    serde_json::from_str(raw).map_err(|e| e.to_string())
}
/// SQLite integers are signed; a larger value saturates rather than wrapping.
pub(super) fn db_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
pub(super) fn encode<T: serde::Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}
pub(crate) fn handle(id: &str) -> i64 {
    let bytes = Sha256::digest(id.as_bytes());
    (i64::from_le_bytes(bytes[..8].try_into().unwrap()) & ((1_i64 << 53) - 1)).max(1)
}
pub(super) fn table_exists(conn: &Connection, table: &str) -> Result<bool, String> {
    sql(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |r| r.get(0),
    ))
}
/// Clock slack between a prompt's send time and its run's start.
const START_SLACK_MS: u64 = 1_000;
/// A prompt's run start. No run starts before its prompt was sent: an earlier
/// start was copied from another turn and marks a steer, not a new turn.
fn turn_start(block: &Value) -> Option<u64> {
    block["startedAt"].as_u64().filter(|at| {
        block["sentAt"]
            .as_u64()
            .is_none_or(|sent| at.saturating_add(START_SLACK_MS) >= sent)
    })
}
/// Turn keys are row offsets, including invisible document/card metadata rows.
/// Never substitute the session's current model for missing historical provenance.
pub(super) fn project_turns(blocks: &[Value]) -> Result<TurnReceipts, String> {
    let mut turns = HashMap::new();
    let mut offset = 0;
    let mut root_turn = None;
    for block in blocks {
        let rows = blocks::project(std::slice::from_ref(block))?;
        if let Some(prompt) = rows.iter().rposition(Row::is_prompt) {
            let model = &block["turnModel"];
            let duration = block["durationMs"].as_u64();
            let started_at = turn_start(block);
            let turn = offset + prompt + 1;
            if started_at.is_some() {
                root_turn = Some(turn);
            }
            let joined_turn =
                (block["role"] == "user" && block["sentAt"].is_number() && started_at.is_none())
                    .then_some(root_turn)
                    .flatten();
            let metrics = block
                .get("turnMetrics")
                .filter(|value| value.is_object())
                .and_then(|value| serde_json::from_value(value.clone()).ok());
            if model.is_object()
                || duration.is_some()
                || started_at.is_some()
                || metrics.is_some()
                || block["providerTurnId"].is_string()
                || joined_turn.is_some()
            {
                turns.insert(
                    offset + prompt + 1,
                    crate::agent::TurnInfo {
                        joined_turn,
                        provider_turn_id: block["providerTurnId"].as_str().map(str::to_owned),
                        provider: model["harness"].as_str().unwrap_or("").into(),
                        model: model["name"].as_str().unwrap_or("").into(),
                        model_id: model["id"].as_str().map(str::to_owned),
                        duration_ms: duration.unwrap_or(0),
                        duration_known: duration.is_some(),
                        started_at,
                        completed_at: started_at
                            .and_then(|at| at.checked_add(duration.unwrap_or(0))),
                        metrics,
                    },
                );
            }
        }
        offset += rows.len();
    }
    Ok(turns)
}

impl Store {
    /// Open the same sessions, notes and reminders as the desktop app. Only a
    /// brand-new file gets a schema; existing schema/data is not migrated.
    /// `:memory:` gives an isolated store with the full desktop schema.
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with(path, false, None)
    }
    pub fn open_read_only(path: &Path) -> Result<Self, String> {
        Self::open_with(path, true, None)
    }
    pub fn open_read_only_shared(
        path: &Path,
        preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
        read_cache: std::sync::Arc<super::ReadCache>,
    ) -> Result<Self, String> {
        Self::open_internal(path, true, Some(preferences), Some(read_cache), true)
    }
    #[cfg(test)]
    pub(crate) fn open_with_preferences(
        path: &Path,
        read_only: bool,
        preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    ) -> Result<Self, String> {
        Self::open_with(path, read_only, Some(preferences))
    }
    pub fn open_search_reader(
        path: &Path,
        preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    ) -> Result<Self, String> {
        Self::open_internal(path, true, Some(preferences), None, false)
    }
    fn open_with(
        path: &Path,
        read_only: bool,
        preferences: Option<std::sync::Arc<crate::desktop_preferences::DesktopPreferences>>,
    ) -> Result<Self, String> {
        Self::open_internal(path, read_only, preferences, None, true)
    }
    fn open_internal(
        path: &Path,
        read_only: bool,
        preferences: Option<std::sync::Arc<crate::desktop_preferences::DesktopPreferences>>,
        read_cache: Option<std::sync::Arc<super::ReadCache>>,
        open_sidecar: bool,
    ) -> Result<Self, String> {
        let memory = path == Path::new(":memory:");
        let exists = !memory && path.exists();
        if !read_only && !exists {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let flags = if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        };
        let conn = sql(Connection::open_with_flags(path, flags))?;
        sql(conn.busy_timeout(std::time::Duration::from_secs(5)))?;
        sql(conn.execute_batch("PRAGMA foreign_keys=ON;"))?;
        if !exists && !read_only {
            sql(conn.execute_batch("PRAGMA journal_mode=WAL;"))?;
            let tx = sql(conn.unchecked_transaction())?;
            sql(tx.execute_batch(include_str!("shared_schema.sql")))?;
            sql(tx.commit())?;
        }
        let columns = sql(sql(conn.prepare("PRAGMA table_info(sessions)"))?
            .query_map([], |r| r.get::<_, String>(1)))?
        .collect::<rusqlite::Result<HashSet<_>>>()
        .map_err(|e| e.to_string())?;
        for required in [
            "id",
            "cwd",
            "harness",
            "model",
            "model_settings",
            "runtime_mode",
            "title",
            "provider_session_id",
            "blocks_json",
            "created_at",
            "updated_at",
        ] {
            if !columns.contains(required) {
                return Err(format!(
                    "Unsupported Monocode database: missing sessions.{required}. No schema changes were made."
                ));
            }
        }
        let sidecar = if open_sidecar {
            settings::open(path, read_only)?
        } else {
            settings::volatile_empty()?
        };
        let store = Self {
            conn,
            contribution_cache_id: super::NEXT_STORE_ID
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            path: path.into(),
            composer_draft_signal: Default::default(),
            shared: Shared {
                columns,
                ids: RefCell::new(Ids::default()),
                tables: RefCell::new(HashSet::new()),
                ensured: RefCell::new(HashSet::new()),
                threads_root: std::cell::OnceCell::new(),
                sidecar,
                snapshots: RefCell::new(HashMap::new()),
                pending: RefCell::new(Vec::new()),
                block_cache: RefCell::new(BlockCache::default()),
                tracked_changes: std::cell::Cell::new(0),
                windows: RefCell::new(HashMap::new()),
                queues: RefCell::new(HashMap::new()),
                account_source: RefCell::new(None),
                preferences: preferences.unwrap_or_else(|| {
                    std::sync::Arc::new(
                        path.parent()
                            .filter(|_| !memory)
                            .map(crate::desktop_preferences::DesktopPreferences::load)
                            .unwrap_or_default(),
                    )
                }),
                read_only,
                read_cache: read_cache
                    .unwrap_or_else(|| std::sync::Arc::new(super::ReadCache::default())),
                remote_index: RefCell::new(None),
                #[cfg(test)]
                remote_index_builds: std::cell::Cell::new(0),
                #[cfg(test)]
                full_block_parses: std::cell::Cell::new(0),
                #[cfg(test)]
                merged_blocks_count: std::cell::Cell::new(0),
                #[cfg(test)]
                blob_reads: std::cell::Cell::new(0),
                #[cfg(test)]
                session_updates: std::cell::Cell::new(0),
                #[cfg(test)]
                search_projected_sessions: std::cell::Cell::new(0),
                #[cfg(test)]
                detach_agent_decodes: std::cell::Cell::new(0),
                #[cfg(test)]
                sidecar_opens: std::cell::Cell::new(usize::from(open_sidecar)),
            },
        };
        if open_sidecar {
            // Register only identities here. No blocks_json is read at startup.
            store.register_all()?;
            if let Ok(entries) = settings::with_prefix(&store.shared.sidecar, keys::EDIT_RECOVERY) {
                let reasons = entries
                    .into_iter()
                    .filter_map(|(k, v)| {
                        let id = k.strip_prefix(keys::EDIT_RECOVERY)?.parse::<i64>().ok()?;
                        Some((id, (!v.is_empty()).then_some(v)))
                    })
                    .collect();
                store.shared.read_cache.set_all_edit_recovery(reasons);
            }
            if store.has_table("notes").unwrap_or(false) {
                let _ = store.list_notes();
            }
        }
        Ok(store)
    }
    pub fn read_cache(&self) -> &std::sync::Arc<super::ReadCache> {
        &self.shared.read_cache
    }
    /// Where native-only tables live: the sidecar beside the desktop
    /// database, which the desktop schema never sees.
    pub(super) fn native_db(&self) -> &Connection {
        &self.shared.sidecar
    }
    /// A read-only snapshot of desktop preferences, shared by this store's
    /// consumers. Reopening the store refreshes it without per-message WebKit I/O.
    pub fn desktop_preferences(&self) -> &crate::desktop_preferences::DesktopPreferences {
        &self.shared.preferences
    }
    pub fn desktop_preferences_arc(
        &self,
    ) -> &std::sync::Arc<crate::desktop_preferences::DesktopPreferences> {
        &self.shared.preferences
    }

    /// A WAL reader for background search, independent of the writer's mutex.
    /// In-memory fixture stores must continue using their original connection.
    pub fn search_reader(&self) -> Result<Option<Self>, String> {
        if self.path == Path::new(":memory:") {
            return Ok(None);
        }
        Self::open_search_reader(&self.path, self.shared.preferences.clone()).map(Some)
    }

    /// Resolve only a persisted identity; unlike CLI handle parsing this never
    /// treats a stale numeric-looking desktop ID as an existing session.
    pub fn resolve_existing_session_id(&self, id: &str) -> Option<i64> {
        let exists = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [id],
                |r| r.get::<_, bool>(0),
            )
            .ok()?;
        exists.then(|| self.register(id).ok()).flatten()
    }
    /// UI handles are stable hashes; the database always retains its original IDs.
    pub fn persisted_session_id(&self, id: i64) -> Result<String, String> {
        if id < 0 {
            if let Some(remote) = self.remote_session(id)? {
                return Ok(format!(
                    "remote:{}:{}",
                    remote.project.environment_id,
                    remote.session_id.unwrap_or_else(|| id.to_string())
                ));
            }
        }
        if let Some(original) = self.shared.ids.borrow().persisted.get(&id) {
            return Ok(original.clone());
        }
        // A session another process created after this store opened.
        self.register_all()?;
        self.shared
            .ids
            .borrow()
            .persisted
            .get(&id)
            .cloned()
            .ok_or_else(|| "Session no longer exists".into())
    }
    pub fn resolve_session_id(&self, id: &str) -> Result<i64, String> {
        if let Some(key) = self.shared.ids.borrow().handles.get(id) {
            return Ok(*key);
        }
        if sql(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        ))? {
            return self.register(id);
        }
        id.parse::<i64>().map_err(|_| "Unknown session ID".into())
    }
    pub(super) fn register(&self, id: &str) -> Result<i64, String> {
        let key = handle(id);
        let mut ids = self.shared.ids.borrow_mut();
        if ids
            .persisted
            .get(&key)
            .is_some_and(|existing| existing != id)
        {
            return Err("Session identity collision; the database has not been modified".into());
        }
        ids.persisted.insert(key, id.into());
        ids.handles.insert(id.into(), key);
        self.shared.read_cache.register_id(key, id);
        Ok(key)
    }
    fn register_all(&self) -> Result<(), String> {
        let mut query = sql(self.conn.prepare("SELECT id FROM sessions"))?;
        for id in sql(query.query_map([], |r| r.get::<_, String>(0)))? {
            self.register(&sql(id)?)?;
        }
        Ok(())
    }
    /// Runs `create` on the first call for `table` only, so its DDL and schema
    /// queries are not repeated on every use.
    pub(super) fn ensure_once(
        &self,
        table: &'static str,
        create: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if !self.shared.ensured.borrow().contains(table) {
            create()?;
            self.shared.ensured.borrow_mut().insert(table);
        }
        Ok(())
    }
    pub(super) fn has_table(&self, table: &str) -> Result<bool, String> {
        if self.shared.tables.borrow().contains(table) {
            return Ok(true);
        }
        let found = table_exists(&self.conn, table)?;
        if found {
            self.shared.tables.borrow_mut().insert(table.into());
        }
        Ok(found)
    }
    pub(super) fn is_read_only(&self) -> bool {
        self.shared.read_only
    }
    /// The connection for writes. A read-only store refuses here, before any
    /// SQL runs or any cached state changes, so no writer can forget the check.
    pub(super) fn writer(&self) -> Result<&Connection, String> {
        if self.shared.read_only {
            Err("This Monocode store is read-only".into())
        } else {
            Ok(&self.conn)
        }
    }
    /// Runs `body` as one atomic write. Nested calls join the open transaction.
    /// The optimistic-lock caches change only if it commits, so a rolled-back
    /// write never leaves a revision this process did not store.
    pub(super) fn transaction<T>(
        &self,
        body: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let conn = self.writer()?;
        if !conn.is_autocommit() {
            return body();
        }
        let tx = sql(conn.unchecked_transaction())?;
        self.shared.pending.borrow_mut().clear();
        let result = body();
        let refreshes = std::mem::take(&mut *self.shared.pending.borrow_mut());
        let value = result?;
        sql(tx.commit())?;
        for refresh in refreshes {
            match refresh {
                Refresh::Revision(id, revision) => {
                    self.shared.snapshots.borrow_mut().insert(id, revision);
                    self.shared.block_cache.borrow_mut().remove(id);
                }
                Refresh::CachedBlocks(id, cache) => {
                    self.shared
                        .snapshots
                        .borrow_mut()
                        .insert(id, cache.revision);
                    self.shared.block_cache.borrow_mut().insert(id, cache);
                }
                Refresh::Queue(id, queue) => {
                    self.shared.queues.borrow_mut().insert(id, queue);
                }
                Refresh::Forget(id, original) => {
                    let mut ids = self.shared.ids.borrow_mut();
                    ids.persisted.remove(&id);
                    ids.handles.remove(&original);
                    drop(ids);
                    self.shared.read_cache.forget_id(id, &original);
                    self.shared.snapshots.borrow_mut().remove(&id);
                    self.shared.block_cache.borrow_mut().remove(id);
                    self.shared.queues.borrow_mut().remove(&id);
                    self.shared.windows.borrow_mut().remove(&id);
                }
            }
        }
        Ok(value)
    }
    /// The blocks this process may overwrite: refused when another window
    /// changed them since this process last read or wrote them.
    pub(super) fn current_blocks(&self, id: i64) -> Result<Vec<Value>, String> {
        let blocks = self.session_blocks(id)?;
        if self
            .shared
            .snapshots
            .borrow()
            .get(&id)
            .is_some_and(|revision| !revision.matches(&blocks))
        {
            return Err("This conversation changed in another window. Reopen it before saving; its data was preserved.".into());
        }
        Ok(blocks)
    }
    /// Notes the queue as this write leaves it, for the next queue write to check.
    pub(super) fn remember_queue(&self, id: i64, encoded: String) {
        if !self.has_column("queued_messages_json") {
            return;
        }
        self.shared
            .pending
            .borrow_mut()
            .push(Refresh::Queue(id, encoded));
    }
    /// Notes the queue as this process last read it from the database.
    pub(super) fn note_queue_read(&self, id: i64, encoded: &str) {
        self.shared.queues.borrow_mut().insert(id, encoded.into());
    }
    /// Refuses a queue write over a queue another window changed.
    pub(super) fn check_queue(&self, id: i64, stored: &str) -> Result<(), String> {
        if self
            .shared
            .queues
            .borrow()
            .get(&id)
            .is_some_and(|expected| expected != stored)
        {
            return Err("The message queue changed in another window. Reopen it before saving; its data was preserved.".into());
        }
        Ok(())
    }
    /// The queue column's text, which is `[]` on a schema without one.
    pub(super) fn stored_queue(&self, id: i64) -> Result<String, String> {
        let field = self.column_or("queued_messages_json", "'[]'");
        sql(self.conn.query_row(
            &format!("SELECT {field} FROM sessions WHERE id=?1"),
            [self.persisted_session_id(id)?],
            |r| r.get(0),
        ))
    }
    pub(super) fn has_column(&self, name: &str) -> bool {
        self.shared.columns.contains(name)
    }
    pub(super) fn column_or(&self, name: &str, fallback: &str) -> String {
        if self.has_column(name) {
            name.into()
        } else {
            fallback.into()
        }
    }
    /// Updates session columns. A column an older desktop schema lacks is an
    /// error: a state change must not report success and revert on restart.
    pub(super) fn patch(&self, id: i64, fields: &[(&str, Value)]) -> Result<(), String> {
        if let Some((name, _)) = fields.iter().find(|(name, _)| !self.has_column(name)) {
            return Err(format!(
                "This Monocode database has no sessions.{name} column. Open it once in the desktop app to update it."
            ));
        }
        self.update_columns(id, fields)
    }
    /// Updates only the columns the schema has. For columns that merely index or
    /// summarise other saved state, which an older desktop schema may lack.
    pub(super) fn patch_available(&self, id: i64, fields: &[(&str, Value)]) -> Result<(), String> {
        let available: Vec<_> = fields
            .iter()
            .filter(|(name, _)| self.has_column(name))
            .cloned()
            .collect();
        self.update_columns(id, &available)
    }
    /// Remote sessions keep their columns on the host, so local column writes
    /// and reads do not apply to them.
    fn is_remote(&self, id: i64) -> Result<bool, String> {
        Ok(id < 0 && self.is_remote_id(id)?)
    }
    fn update_columns(&self, id: i64, fields: &[(&str, Value)]) -> Result<(), String> {
        let conn = self.writer()?;
        if fields.is_empty() || self.is_remote(id)? {
            return Ok(());
        }
        let id = self.persisted_session_id(id)?;
        let updates = fields
            .iter()
            .enumerate()
            .map(|(ix, (name, _))| format!("{name}=?{}", ix + 2))
            .collect::<Vec<_>>()
            .join(",");
        let mut values = vec![rusqlite::types::Value::Text(id)];
        values.extend(fields.iter().map(|(_, v)| match v {
            Value::Null => rusqlite::types::Value::Null,
            Value::Bool(v) => rusqlite::types::Value::Integer(i64::from(*v)),
            Value::Number(v) => rusqlite::types::Value::Integer(v.as_i64().unwrap_or(i64::MAX)),
            Value::String(v) => rusqlite::types::Value::Text(v.clone()),
            v => rusqlite::types::Value::Text(v.to_string()),
        }));
        let before = conn.total_changes();
        sql(conn.execute(
            &format!("UPDATE sessions SET {updates} WHERE id=?1"),
            rusqlite::params_from_iter(values),
        ))?;
        let after = conn.total_changes();
        self.shared
            .tracked_changes
            .set(self.shared.tracked_changes.get() + after.saturating_sub(before));
        #[cfg(test)]
        self.shared
            .session_updates
            .set(self.shared.session_updates.get() + 1);
        Ok(())
    }
    fn data_version(&self) -> Result<i64, String> {
        sql(self.conn.query_row("PRAGMA data_version", [], |r| r.get(0)))
    }
    fn untracked_changes(&self) -> u64 {
        self.conn
            .total_changes()
            .saturating_sub(self.shared.tracked_changes.get())
    }
    /// Encoded byte size of `id`'s cached `blocks_json` history, if cached.
    pub fn cached_blob_bytes(&self, id: i64) -> Option<usize> {
        self.shared
            .block_cache
            .borrow()
            .entries
            .get(&id)
            .map(CachedSessionBlocks::bytes)
    }
    pub fn setting(&self, key: &str) -> Result<Option<String>, String> {
        settings::get(&self.shared.sidecar, key)
    }
    pub fn save_setting(&self, key: &str, value: &str) -> Result<(), String> {
        self.writer()?;
        settings::put(&self.shared.sidecar, key, value)
    }
    /// Removes the settings named in `keys`, and those starting with `prefix`.
    pub fn delete_settings(&self, keys: &[String], prefix: Option<&str>) -> Result<(), String> {
        self.writer()?;
        for key in keys {
            sql(self
                .shared
                .sidecar
                .execute("DELETE FROM settings WHERE key=?1", [key]))?;
        }
        if let Some(prefix) = prefix {
            settings::remove(&self.shared.sidecar, prefix, prefix)?;
        }
        Ok(())
    }
    /// Runs `body` inside one sidecar transaction (joining an already open one).
    pub(super) fn sidecar_transaction<T>(
        &self,
        body: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        self.writer()?;
        let conn = &self.shared.sidecar;
        if !conn.is_autocommit() {
            return body();
        }
        let tx = sql(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        ))?;
        let out = body()?;
        sql(tx.commit())?;
        Ok(out)
    }
    /// Removes the settings under `prefix` whose value `stale` accepts.
    pub fn forget_settings_where(
        &self,
        prefix: &str,
        stale: impl FnMut(&str) -> bool,
    ) -> Result<usize, String> {
        self.writer()?;
        settings::remove_where(&self.shared.sidecar, prefix, stale)
    }
    pub(super) fn forget_settings(&self, exact: &str, prefix: &str) -> Result<(), String> {
        self.writer()?;
        settings::remove(&self.shared.sidecar, exact, prefix)
    }
    /// Replaces a key's value from its current stored one, atomically, so two
    /// processes sharing the sidecar never overwrite each other's change.
    /// Nested calls join the open transaction.
    pub fn update_setting(
        &self,
        key: &str,
        update: impl FnOnce(Option<String>) -> Result<String, String>,
    ) -> Result<(), String> {
        self.writer()?;
        let conn = &self.shared.sidecar;
        if !conn.is_autocommit() {
            return settings::put(conn, key, &update(settings::get(conn, key)?)?);
        }
        let tx = sql(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        ))?;
        let next = update(settings::get(conn, key)?)?;
        settings::put(conn, key, &next)?;
        sql(tx.commit())
    }
    pub(super) fn read_agent(&self, id: i64) -> Result<Option<Settings>, String> {
        #[cfg(test)]
        self.shared
            .detach_agent_decodes
            .set(self.shared.detach_agent_decodes.get() + 1);
        let fields = ["harness", "model", "model_settings", "runtime_mode"]
            .into_iter()
            .map(str::to_owned)
            .chain(
                ["worktree_cwd", "worktree_removed", "provider_account_id"]
                    .into_iter()
                    .map(|name| self.column_or(name, "NULL")),
            )
            .chain([
                "cwd".to_owned(),
                "provider_session_id".to_owned(),
                self.column_or(
                    "has_user_message",
                    "CASE WHEN blocks_json!='[]' THEN 1 ELSE 0 END",
                ),
            ])
            .collect::<Vec<_>>()
            .join(",");
        let raw = sql(self
            .conn
            .query_row(
                &format!("SELECT {fields} FROM sessions WHERE id=?1"),
                [self.persisted_session_id(id)?],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<bool>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, bool>(9)?,
                    ))
                },
            )
            .optional())?;
        let Some((
            provider,
            model,
            controls,
            access,
            cwd,
            removed,
            account,
            project,
            provider_id,
            has_messages,
        )) = raw
        else {
            return Ok(None);
        };
        let mut controls: HashMap<String, String> = parse(&controls)?;
        let mut settings: Settings = self
            .setting(&keys::agent(id))?
            .map(|raw| parse(&raw))
            .transpose()?
            .unwrap_or_default();
        settings.model = native_model(&model, &provider);
        // A prior native launch may have created an untouched default blank.
        // Seed only that blank, never a saved or resumed conversation's model.
        let default_controls = controls.iter().all(|(key, value)| {
            (key == "fast" && value == "false") || (key == "serviceTier" && value == "default")
        });
        if settings.model.is_none()
            && default_controls
            && settings.revision == 0
            && !has_messages
            && provider_id.is_none()
        {
            if let Some(defaults) = self
                .desktop_preferences()
                .session_defaults(&provider, &project)
            {
                settings.model = defaults.model;
                controls = defaults.model_settings;
            }
        }
        settings.access = crate::agent::AccessMode::from_id(&access);
        settings.set_controls(Kind::from_id(&provider), controls);
        settings.worktree_cwd = cwd;
        settings.worktree_removed = removed.unwrap_or(false);
        settings.account.id = account.unwrap_or_else(|| crate::accounts::DEFAULT.into());
        Ok(Some(settings))
    }
    /// The receipts the history carries, and whether a user message in it ever
    /// opened Operator access. A conversation imported from the desktop app
    /// has no saved grant, so the history is the only record of one.
    pub(super) fn read_history_record(&self, id: i64) -> Result<(TurnReceipts, bool), String> {
        let blocks = self.session_blocks(id)?;
        let operator = blocks.iter().any(|block| {
            block["role"] == "user"
                && block["draft"] != true
                && block["internal"] != true
                && (block["monocode"] == true
                    || ["mono", "monocode"].into_iter().any(|command| {
                        crate::composer::consume_command(
                            block["text"].as_str().unwrap_or_default(),
                            command,
                        )
                        .is_some()
                    }))
        });
        Ok((project_turns(&blocks)?, operator))
    }
    /// The receipts the history carries. Desktop blocks are authoritative, so
    /// this is the only place they are read from.
    pub(super) fn read_turn_receipts(&self, id: i64) -> Result<TurnReceipts, String> {
        project_turns(&self.session_blocks(id)?)
    }
    pub(super) fn save_agent(&self, id: i64, settings: &Settings) -> Result<(), String> {
        let current = self.read_agent(id)?.unwrap_or_default();
        let mut controls = current.model_settings;
        controls.extend(settings.model_settings.clone());
        let (provider, saved_model): (String, String) = sql(self.conn.query_row(
            "SELECT harness,model FROM sessions WHERE id=?1",
            [self.persisted_session_id(id)?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ))?;
        let kind = Kind::from_id(&provider);
        let effort_key = control::effort_key(kind, &controls);
        if let Some(effort) = &settings.effort {
            controls.insert(effort_key.into(), effort.clone());
        } else {
            controls.remove(effort_key);
        }
        controls.insert(control::FAST.into(), settings.fast.to_string());
        if let Some(tier) = &settings.service_tier {
            controls.insert(control::SERVICE_TIER.into(), tier.clone());
        }
        if let Some(thinking) = settings.thinking {
            controls.insert(control::THINKING.into(), thinking.to_string());
        }
        let mut fields = vec![
            ("model_settings", json!(encode(&controls)?)),
            ("runtime_mode", json!(settings.access.id())),
        ];
        if settings.model != native_model(&saved_model, &provider) {
            fields.push((
                "model",
                json!(desktop_model(settings.model.as_deref(), &provider)),
            ));
        }
        self.patch(id, &fields)?;
        self.patch_available(
            id,
            &[
                ("worktree_cwd", json!(settings.worktree_cwd)),
                ("worktree_removed", json!(settings.worktree_removed)),
                ("provider_account_id", json!(settings.account.id)),
            ],
        )?;
        self.save_setting(&keys::agent(id), &encode(settings)?)
    }
    /// Add native turn receipts to their original desktop prompt objects.
    /// Unknown rich fields and existing provenance are retained verbatim.
    pub(super) fn save_turns(&self, id: i64, turns: &TurnReceipts) -> Result<(), String> {
        if turns.is_empty() {
            return Ok(());
        }
        self.transaction(|| {
            let mut blocks = self.current_blocks(id)?;
            let (session_provider, session_model): (String, String) = sql(self.conn.query_row(
                "SELECT harness,model FROM sessions WHERE id=?1",
                [self.persisted_session_id(id)?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ))?;
            let mut offset = 0;
            let mut changed = false;
            for block in &mut blocks {
                let rows = blocks::project(std::slice::from_ref(block))?;
                let turn = rows
                    .iter()
                    .rposition(Row::is_prompt)
                    .map(|prompt| offset + prompt + 1);
                offset += rows.len();
                let Some(info) = turn.and_then(|turn| turns.get(&turn)) else {
                    continue;
                };
                let mut fields = Vec::new();
                if !info.provider.is_empty() && (!info.model.is_empty() || info.model_id.is_some())
                {
                    let mut model = json!({"harness":info.provider});
                    if !info.model.is_empty() {
                        model["name"] = json!(info.model);
                    }
                    if let Some(id) = &info.model_id {
                        model["id"] = json!(if info.provider == session_provider
                            && native_model(&session_model, &session_provider).as_ref() == Some(id)
                        {
                            session_model.clone()
                        } else if id.starts_with(&format!("{}:", info.provider)) {
                            id.clone()
                        } else {
                            desktop_model(Some(id), &info.provider)
                        });
                    }
                    fields.push(("turnModel", model));
                }
                if info.has_duration() {
                    fields.push(("durationMs", json!(info.duration_ms)));
                }
                if let Some(id) = &info.provider_turn_id {
                    fields.push(("providerTurnId", json!(id)));
                }
                if let Some(at) = info.started_at {
                    // A native root prompt is written with its send time before
                    // its turn receipt arrives; the desktop schema calls it startedAt.
                    // A message sent after that start is a steer, never its root.
                    if block["id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("gpui-"))
                        && block["startedAt"].is_null()
                        && block["sentAt"]
                            .as_u64()
                            .is_none_or(|sent| at.saturating_add(START_SLACK_MS) >= sent)
                    {
                        block["startedAt"] = json!(at);
                        if block["sentAt"].as_u64() == Some(at) {
                            block.as_object_mut().unwrap().remove("sentAt");
                        }
                        changed = true;
                    }
                }
                if let Some(metrics) = info.metrics.filter(|metrics| metrics.reported()) {
                    let mut value = json!({
                        "inputTokens": metrics.input_tokens,
                        "outputTokens": metrics.output_tokens,
                        "cacheReadTokens": metrics.cache_read_tokens,
                        "cacheWriteTokens": metrics.cache_write_tokens,
                        "cacheHitPercent": metrics.cache_hit_percent,
                    });
                    if let Some(api_duration_ms) = metrics.api_duration_ms {
                        value["apiDurationMs"] = json!(api_duration_ms);
                    }
                    if let Some(cost_usd) = metrics.cost_usd {
                        value["costUsd"] = json!(cost_usd);
                    }
                    if let Some(total_cost_usd) = metrics.total_cost_usd {
                        value["totalCostUsd"] = json!(total_cost_usd);
                    }
                    fields.push(("turnMetrics", value));
                }
                for (key, value) in fields {
                    if block[key].is_null() {
                        block[key] = value;
                        changed = true;
                    } else if key == "turnModel" {
                        if let (Some(saved), Some(incoming)) =
                            (block[key].as_object_mut(), value.as_object())
                        {
                            for (name, value) in incoming {
                                if !saved.contains_key(name) {
                                    saved.insert(name.clone(), value.clone());
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            if changed {
                self.store_blocks(id, &blocks)?;
            }
            Ok(())
        })
    }
    pub fn context_usage(&self, id: i64) -> Result<Option<Usage>, String> {
        if self.is_remote(id)? {
            return Ok(None);
        }
        let fields = format!(
            "{},{}",
            self.column_or("context_used", "NULL"),
            self.column_or("context_window", "NULL")
        );
        let (used, window) = sql(self.conn.query_row(
            &format!("SELECT {fields} FROM sessions WHERE id=?1"),
            [self.persisted_session_id(id)?],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
        ))?;
        let cache_ttl_ms = self
            .setting(&format!("cache-ttl:{id}"))?
            .and_then(|ttl| ttl.parse().ok());
        Ok(used.filter(|u| *u >= 0).map(|used| Usage {
            used: used as u64,
            window: window.filter(|w| *w > 0).map(|w| w as u64),
            cache_ttl_ms,
            cost_total_usd: None,
            compaction_window: None,
        }))
    }
    /// The blocks whose rows this store numbers: an indexed Mono's window, or
    /// the whole history of one stored as a blob.
    pub(super) fn session_blocks(&self, id: i64) -> Result<Vec<Value>, String> {
        let original = self.persisted_session_id(id)?;
        if let Some(from) = self.history_window(id, &original)? {
            self.indexed_blocks(&original, from, i64::MAX)
        } else {
            let raw: String = sql(self.conn.query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [original],
                |r| r.get(0),
            ))?;
            #[cfg(test)]
            self.shared
                .full_block_parses
                .set(self.shared.full_block_parses.get() + 1);
            parse(&raw)
        }
    }
    fn turn_receipt_from_block(
        block: &Value,
        rows: &[Row],
        offset: usize,
        root_turn: &mut Option<usize>,
    ) -> Option<(usize, crate::agent::TurnInfo)> {
        let prompt = rows.iter().rposition(Row::is_prompt)?;
        let model = &block["turnModel"];
        let duration = block["durationMs"].as_u64();
        let started_at = turn_start(block);
        let turn = offset + prompt + 1;
        if started_at.is_some() {
            *root_turn = Some(turn);
        }
        let joined_turn =
            (block["role"] == "user" && block["sentAt"].is_number() && started_at.is_none())
                .then_some(*root_turn)
                .flatten();
        let metrics = block
            .get("turnMetrics")
            .filter(|value| value.is_object())
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        if model.is_object()
            || duration.is_some()
            || started_at.is_some()
            || metrics.is_some()
            || block["providerTurnId"].is_string()
            || joined_turn.is_some()
        {
            Some((
                turn,
                crate::agent::TurnInfo {
                    joined_turn,
                    provider_turn_id: block["providerTurnId"].as_str().map(str::to_owned),
                    provider: model["harness"].as_str().unwrap_or("").into(),
                    model: model["name"].as_str().unwrap_or("").into(),
                    model_id: model["id"].as_str().map(str::to_owned),
                    duration_ms: duration.unwrap_or(0),
                    duration_known: duration.is_some(),
                    started_at,
                    completed_at: started_at.and_then(|at| at.checked_add(duration.unwrap_or(0))),
                    metrics,
                },
            ))
        } else {
            None
        }
    }
    fn block_is_operator(block: &Value) -> bool {
        block["role"] == "user"
            && block["draft"] != true
            && block["internal"] != true
            && (block["monocode"] == true
                || ["mono", "monocode"].into_iter().any(|command| {
                    crate::composer::consume_command(
                        block["text"].as_str().unwrap_or_default(),
                        command,
                    )
                    .is_some()
                }))
    }
    pub(super) fn load_local(&self, id: i64) -> Result<Transcript, String> {
        let original = self.persisted_session_id(id)?;
        if let Some(from) = self.history_window(id, &original)? {
            // Project one source block at a time. A long Mono must not retain
            // a second complete JSON history alongside its display rows.
            // The scalar count and the rows share one SQLite read snapshot.
            let mut query = sql(self.conn.prepare(
                "SELECT block_json,(SELECT count(*) FROM mono_blocks WHERE session_id=?1 AND seq>=?2)
                 FROM mono_blocks WHERE session_id=?1 AND seq>=?2 ORDER BY seq",
            ))?;
            let mut records = sql(query.query(params![original, from]))?;
            let mut rows = Vec::new();
            let mut digest = HistoryRevision::start(0);
            let mut first = true;
            while let Some(record) = sql(records.next())? {
                if first {
                    digest = HistoryRevision::start(sql(record.get::<_, i64>(1))? as usize);
                    first = false;
                }
                let raw: String = sql(record.get(0))?;
                let block: Value = parse(&raw)?;
                digest.update(HistoryRevision::block_hash(&block));
                rows.extend(blocks::project_block(&block)?);
            }
            self.shared
                .snapshots
                .borrow_mut()
                .insert(id, HistoryRevision(digest.finalize().into()));
            return Ok(Transcript { rows });
        }
        let data_version = self.data_version()?;
        let untracked_changes = self.untracked_changes();
        let raw: String = sql(self.conn.query_row(
            "SELECT blocks_json FROM sessions WHERE id=?1",
            [original],
            |r| r.get(0),
        ))?;
        #[cfg(test)]
        self.shared
            .full_block_parses
            .set(self.shared.full_block_parses.get() + 1);
        let blocks: Vec<Value> = parse(&raw)?;
        let mut rows = Vec::new();
        let mut block_rows = Vec::with_capacity(blocks.len());
        for block in &blocks {
            let projected = blocks::project_block(block)?;
            block_rows.push(projected.len());
            rows.extend(projected);
        }
        self.remember_blocks(
            id,
            &raw,
            &blocks,
            &block_rows,
            data_version,
            untracked_changes,
        )?;
        Ok(Transcript { rows })
    }
    /// Notes the revision of a whole history just read, and keeps it for the
    /// next streamed write when that write could reuse it as stored.
    fn remember_blocks(
        &self,
        id: i64,
        raw: &str,
        blocks: &[Value],
        block_rows: &[usize],
        data_version: i64,
        untracked_changes: u64,
    ) -> Result<(), String> {
        if self.shared.read_only {
            let revision = HistoryRevision::of(blocks);
            self.shared.snapshots.borrow_mut().insert(id, revision);
            return Ok(());
        }
        let cached_blocks: Vec<CachedBlock> = blocks
            .iter()
            .zip(block_rows)
            .map(|(block, rows)| CachedBlock::new(block, *rows))
            .collect::<Result<_, _>>()?;
        let revision =
            HistoryRevision::of_hashes(cached_blocks.len(), cached_blocks.iter().map(|b| b.hash));
        self.shared.snapshots.borrow_mut().insert(id, revision);
        let cached = CachedSessionBlocks {
            blocks: cached_blocks,
            revision,
            work_stamp_absent: false,
            data_version,
            untracked_changes,
        };
        let mut cache = self.shared.block_cache.borrow_mut();
        if cached.stored_as(raw) {
            cache.insert(id, cached);
        } else {
            cache.remove(id);
        }
        Ok(())
    }
    pub(super) fn open_conversation_local(
        &self,
        id: i64,
        include_edits: bool,
    ) -> Result<OpenedConversation, String> {
        let original = self.persisted_session_id(id)?;
        let mut rows = Vec::new();
        let mut receipts = HashMap::new();
        let mut operator = false;
        let mut root_turn = None;
        let mut draft_hint: Option<(usize, Value)> = None;
        let mut blob_blocks: Vec<Value> = Vec::new();
        let before;
        if let Some(from) = self.history_window(id, &original)? {
            let mut query = sql(self.conn.prepare(
                "SELECT block_json,(SELECT count(*) FROM mono_blocks WHERE session_id=?1 AND seq>=?2)
                 FROM mono_blocks WHERE session_id=?1 AND seq>=?2 ORDER BY seq",
            ))?;
            let mut records = sql(query.query(params![original, from]))?;
            let mut digest = HistoryRevision::start(0);
            let mut first = true;
            while let Some(record) = sql(records.next())? {
                if first {
                    digest = HistoryRevision::start(sql(record.get::<_, i64>(1))? as usize);
                    first = false;
                }
                let raw: String = sql(record.get(0))?;
                let block: Value = parse(&raw)?;
                digest.update(HistoryRevision::block_hash(&block));
                operator |= Self::block_is_operator(&block);
                if draft_hint.is_none() && block["draft"] == true {
                    draft_hint = Some((rows.len(), block.clone()));
                }
                let block_rows = blocks::project_block(&block)?;
                if let Some((turn, info)) =
                    Self::turn_receipt_from_block(&block, &block_rows, rows.len(), &mut root_turn)
                {
                    receipts.insert(turn, info);
                }
                rows.extend(block_rows);
            }
            self.shared
                .snapshots
                .borrow_mut()
                .insert(id, HistoryRevision(digest.finalize().into()));
            before = self.history_cursor(id).ok().flatten();
        } else {
            let data_version = self.data_version()?;
            let untracked_changes = self.untracked_changes();
            let raw: String = sql(self.conn.query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [original],
                |r| r.get(0),
            ))?;
            #[cfg(test)]
            self.shared
                .full_block_parses
                .set(self.shared.full_block_parses.get() + 1);
            let blocks: Vec<Value> = parse(&raw)?;
            let mut block_rows = Vec::with_capacity(blocks.len());
            for block in &blocks {
                operator |= Self::block_is_operator(block);
                if draft_hint.is_none() && block["draft"] == true {
                    draft_hint = Some((rows.len(), block.clone()));
                }
                let projected = blocks::project_block(block)?;
                if let Some((turn, info)) =
                    Self::turn_receipt_from_block(block, &projected, rows.len(), &mut root_turn)
                {
                    receipts.insert(turn, info);
                }
                block_rows.push(projected.len());
                rows.extend(projected);
            }
            self.remember_blocks(
                id,
                &raw,
                &blocks,
                &block_rows,
                data_version,
                untracked_changes,
            )?;
            blob_blocks = blocks;
            before = None;
        }
        let follow_ups = self.follow_ups_from_blocks(
            id,
            &blob_blocks,
            draft_hint.as_ref().map(|(at, b)| (*at, b)),
        )?;
        // Sidecars are best-effort: a bad one must not hide the history.
        let mut settings = self.agent_settings(id).unwrap_or_else(|error| {
            eprintln!("Cannot read the settings of session {id}: {error}");
            None
        });
        if let Some(settings) = settings.as_mut() {
            settings.operator_enabled |= operator;
        }
        let context = self.context_usage(id).ok().flatten();
        let _ = self.edit_recovery_reason(id);
        let edits = if include_edits {
            self.restored_session_edits(id, &rows)
                .unwrap_or_else(|error| {
                    eprintln!("Cannot read the edits of session {id}: {error}");
                    crate::transcript::edited_paths(&rows)
                })
        } else {
            Vec::new()
        };
        Ok(OpenedConversation {
            transcript: Transcript { rows },
            settings,
            receipts,
            context,
            follow_ups,
            before,
            edits,
        })
    }
    /// A new Mono card carries the session's UI handle; the desktop schema
    /// names the session by its own id.
    fn restore_card_sessions(&self, added: &mut [Value]) {
        for card in added
            .iter_mut()
            .filter_map(|block| block.get_mut("monoCard"))
        {
            if card["type"] != "session" {
                continue;
            }
            if let Some(original) = card["sessionId"]
                .as_i64()
                .and_then(|handle| self.persisted_session_id(handle).ok())
            {
                card["sessionId"] = json!(original);
            }
        }
    }
    /// Replaces the session's history, as one write that refreshes its revision.
    pub(super) fn store_blocks(&self, id: i64, blocks: &[Value]) -> Result<(), String> {
        self.store_blocks_with_updated_at(id, blocks, false)
    }
    fn store_blocks_with_updated_at(
        &self,
        id: i64,
        blocks: &[Value],
        bump_updated_at: bool,
    ) -> Result<(), String> {
        self.transaction(|| {
            let original = self.persisted_session_id(id)?;
            let mut fields = Vec::with_capacity(4);
            if let Some(from) = self.history_window(id, &original)? {
                self.store_indexed_blocks(&original, from, blocks)?;
            } else {
                fields.push(("blocks_json", Value::String(encode(&blocks)?)));
            }
            // Blocks before an indexed window count too, and were never read.
            let (has_user, draft) = self.user_flags(id, &original, blocks)?;
            for (col, val) in [
                ("has_user_message", json!(has_user)),
                ("is_draft", json!(draft)),
            ] {
                if self.has_column(col) {
                    fields.push((col, val));
                }
            }
            if bump_updated_at {
                fields.push(("updated_at", json!(crate::time::now_ms())));
            }
            if !fields.is_empty() {
                self.patch(id, &fields)?;
            }
            self.stamp_work(id, blocks)?;
            self.shared
                .pending
                .borrow_mut()
                .push(Refresh::Revision(id, HistoryRevision::of(blocks)));
            Ok(())
        })
    }
    /// Whether the history holds a user block, and whether one is a draft: the
    /// one definition of the sidebar's `has_user_message` for every writer.
    fn user_flags(
        &self,
        id: i64,
        original: &str,
        blocks: &[Value],
    ) -> Result<(bool, bool), String> {
        if self.history_window(id, original)?.is_some() {
            sql(self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM mono_blocks WHERE session_id=?1 AND is_user=1),
                 EXISTS(SELECT 1 FROM mono_blocks WHERE session_id=?1 AND is_user=1 AND is_draft=1)",
                [original],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            ))
        } else {
            Ok((
                blocks.iter().any(desktop_contract::is_user),
                blocks.iter().any(desktop_contract::is_draft),
            ))
        }
    }
    /// Replace the window's blocks, from sequence `from` on. Earlier blocks are
    /// outside every row index this store handed out, so they stay untouched.
    fn store_indexed_blocks(
        &self,
        original: &str,
        from: i64,
        blocks: &[Value],
    ) -> Result<(), String> {
        let mut query = sql(self.conn.prepare(
            "SELECT seq,block_id,block_json FROM mono_blocks WHERE session_id=?1 AND seq>=?2 ORDER BY seq",
        ))?;
        let mut old = HashMap::new();
        // New blocks always land inside the window, after everything stored.
        let first = from.max(1);
        let mut max_seq = sql(self.conn.query_row(
            "SELECT coalesce(max(seq),0) FROM mono_blocks WHERE session_id=?1",
            [original],
            |row| row.get::<_, i64>(0),
        ))?
        .max(first - 1);
        for row in sql(query.query_map(params![original, from], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }))? {
            let (seq, id, raw) = sql(row)?;
            old.insert(id, (seq, parse::<Value>(&raw)?));
        }
        let retained: HashSet<_> = blocks.iter().filter_map(|b| b["id"].as_str()).collect();
        if retained.len() != blocks.len() {
            return Err("Indexed conversation contains missing or duplicate block IDs".into());
        }
        let mut previous = 0;
        let mut appended = false;
        let mut resequence = false;
        for block in blocks {
            if let Some((seq, _)) = old.get(block["id"].as_str().unwrap()) {
                if appended || *seq <= previous {
                    resequence = true;
                }
                previous = *seq;
            } else {
                appended = true;
            }
        }
        if resequence {
            // An explicit insertion/reorder changes turn positions. Payloads
            // and block identities survive, in one enclosing transaction.
            sql(self.conn.execute(
                "DELETE FROM mono_turns WHERE session_id=?1 AND seq>=?2",
                params![original, from],
            ))?;
            sql(self.conn.execute(
                "DELETE FROM mono_blocks WHERE session_id=?1 AND seq>=?2",
                params![original, from],
            ))?;
            old.clear();
            max_seq = first - 1;
        } else {
            for (id, (seq, _)) in &old {
                if !retained.contains(id.as_str()) {
                    sql(self.conn.execute(
                        "DELETE FROM mono_turns WHERE session_id=?1 AND seq=?2",
                        params![original, seq],
                    ))?;
                    sql(self.conn.execute(
                        "DELETE FROM mono_blocks WHERE session_id=?1 AND block_id=?2",
                        params![original, id],
                    ))?;
                }
            }
        }
        let mut after_handoff = false;
        for (ix, block) in blocks.iter().enumerate() {
            let id = block["id"].as_str().unwrap();
            let (seq, changed) = match old.get(id) {
                Some((seq, old)) => (*seq, old != block),
                None => {
                    max_seq += 1;
                    (max_seq, true)
                }
            };
            if changed {
                let search = desktop_contract::search_text(block);
                sql(self.conn.execute("INSERT INTO mono_blocks(session_id,seq,block_id,block_json,search_text,is_user,is_draft)
                    VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(session_id,seq) DO UPDATE SET block_json=excluded.block_json,
                    search_text=excluded.search_text,is_user=excluded.is_user,is_draft=excluded.is_draft",
                    params![original,seq,id,encode(block)?,search,block["role"]=="user",desktop_contract::is_draft(block)]))?;
            }
            if desktop_contract::starts_turn(block, ix == 0, after_handoff) {
                sql(self.conn.execute(
                    "INSERT OR IGNORE INTO mono_turns(session_id,seq) VALUES(?1,?2)",
                    params![original, seq],
                ))?;
            }
            after_handoff = block["role"] == "handoff";
        }
        Ok(())
    }
    pub(super) fn write_local_rows(
        &self,
        id: i64,
        start: usize,
        rows: &[Row],
    ) -> Result<(), String> {
        self.transaction(|| {
            let original = self.persisted_session_id(id)?;
            if self.history_window(id, &original)?.is_some() {
                return self.write_rows_with(id, start, rows, |_| Ok(()));
            }
            let data_version = self.data_version()?;
            let untracked = self.untracked_changes();
            let mut raw_blob: Option<String> = None;
            fn read_blob<'a>(
                store: &Store,
                original: &str,
                slot: &'a mut Option<String>,
            ) -> Result<&'a str, String> {
                if slot.is_none() {
                    #[cfg(test)]
                    store
                        .shared
                        .blob_reads
                        .set(store.shared.blob_reads.get() + 1);
                    *slot = Some(sql(store.conn.query_row(
                        "SELECT blocks_json FROM sessions WHERE id=?1",
                        [original],
                        |r| r.get(0),
                    ))?);
                }
                Ok(slot.as_deref().unwrap())
            }
            let cached = match self.shared.block_cache.borrow_mut().take(id) {
                Some(c) if c.data_version == data_version && c.untracked_changes == untracked => {
                    Some(c)
                }
                Some(c) => {
                    let raw = read_blob(self, &original, &mut raw_blob)?;
                    c.stored_as(raw).then_some(c)
                }
                None => None,
            };
            let Some(mut cached) = cached else {
                let raw = read_blob(self, &original, &mut raw_blob)?;
                #[cfg(test)]
                self.shared
                    .full_block_parses
                    .set(self.shared.full_block_parses.get() + 1);
                let current: Vec<Value> = parse(raw)?;
                if self
                    .shared
                    .snapshots
                    .borrow()
                    .get(&id)
                    .is_some_and(|revision| !revision.matches(&current))
                {
                    return Err("This conversation changed in another window. Reopen it before saving; its data was preserved.".into());
                }
                #[cfg(test)]
                self.shared
                    .merged_blocks_count
                    .set(self.shared.merged_blocks_count.get() + current.len());
                let mut next = blocks::merge(&current, start, rows)?;
                if next.len() > current.len() {
                    self.restore_card_sessions(&mut next[current.len()..]);
                }
                let mut cached_blocks = Vec::with_capacity(next.len());
                for block in &next {
                    cached_blocks.push(CachedBlock::from_value(block)?);
                }
                return self.commit_cached_blob(id, cached_blocks, !rows.is_empty(), false);
            };
            let mut prefix_blocks = 0usize;
            let mut prefix_rows = 0usize;
            for block in &cached.blocks {
                if prefix_rows + block.rows_len > start {
                    break;
                }
                prefix_rows += block.rows_len;
                prefix_blocks += 1;
            }
            if prefix_rows == start
                && rows
                    .first()
                    .is_some_and(|r| !r.first || r.role == crate::transcript::Role::Attachments)
            {
                while prefix_blocks > 0 {
                    prefix_blocks -= 1;
                    let len = cached.blocks[prefix_blocks].rows_len;
                    prefix_rows -= len;
                    if len > 0 {
                        break;
                    }
                }
            }
            let tail_values: Vec<Value> = cached.blocks[prefix_blocks..]
                .iter()
                .map(|b| parse(&b.json))
                .collect::<Result<_, _>>()?;
            #[cfg(test)]
            self.shared
                .merged_blocks_count
                .set(self.shared.merged_blocks_count.get() + tail_values.len());
            let mut merged_tail = blocks::merge(&tail_values, start - prefix_rows, rows)?;
            if merged_tail.len() > tail_values.len() {
                self.restore_card_sessions(&mut merged_tail[tail_values.len()..]);
            }
            if merged_tail == tail_values {
                cached.data_version = data_version;
                cached.untracked_changes = untracked;
                self.shared
                    .pending
                    .borrow_mut()
                    .push(Refresh::CachedBlocks(id, cached));
                return Ok(());
            }
            let had_work = cached.blocks.iter().any(|b| b.is_work_candidate);
            let mut old_tail = cached.blocks.split_off(prefix_blocks).into_iter();
            for (ix, val) in merged_tail.iter().enumerate() {
                let old = old_tail.next().filter(|_| tail_values.get(ix) == Some(val));
                cached.blocks.push(match old {
                    Some(old) => old,
                    None => CachedBlock::from_value(val)?,
                });
            }
            self.commit_cached_blob(
                id,
                cached.blocks,
                !rows.is_empty(),
                cached.work_stamp_absent && !had_work,
            )
        })
    }
    fn commit_cached_blob(
        &self,
        id: i64,
        blocks: Vec<CachedBlock>,
        bump_updated_at: bool,
        skip_work_stamp_if_empty: bool,
    ) -> Result<(), String> {
        let total_len =
            2 + blocks.len().saturating_sub(1) + blocks.iter().map(|b| b.json.len()).sum::<usize>();
        let mut encoded = String::with_capacity(total_len);
        encoded.push('[');
        for (ix, block) in blocks.iter().enumerate() {
            if ix > 0 {
                encoded.push(',');
            }
            encoded.push_str(&block.json);
        }
        encoded.push(']');
        let has_user = blocks.iter().any(|b| b.is_user);
        let is_draft = blocks.iter().any(|b| b.is_draft);
        let has_work = blocks.iter().any(|b| b.is_work_candidate);
        let revision = HistoryRevision::of_hashes(blocks.len(), blocks.iter().map(|b| b.hash));
        // Coalesce blob + metadata columns into a single UPDATE so SQLite does
        // not rewrite the full blocks_json row into the WAL multiple times.
        let mut fields = Vec::with_capacity(4);
        fields.push(("blocks_json", Value::String(encoded)));
        for (col, val) in [
            ("has_user_message", json!(has_user)),
            ("is_draft", json!(is_draft)),
        ] {
            if self.has_column(col) {
                fields.push((col, val));
            }
        }
        if bump_updated_at {
            fields.push(("updated_at", json!(crate::time::now_ms())));
        }
        self.patch(id, &fields)?;
        let work_stamp_absent = if skip_work_stamp_if_empty && !has_work {
            true
        } else if !has_work {
            let key = keys::work_stamp(id);
            let previous = self.setting(&key)?;
            if let Some(previous) = previous {
                self.stamp_work_from_raw(id, &key, &previous, "")?;
                false
            } else {
                true
            }
        } else {
            let work: String = blocks
                .iter()
                .filter(|b| b.is_work_candidate)
                .map(|b| b.json.as_str())
                .collect();
            let key = keys::work_stamp(id);
            let previous = self.setting(&key)?.unwrap_or_default();
            self.stamp_work_from_raw(id, &key, &previous, &work)?;
            false
        };
        let data_version = self.data_version()?;
        let untracked_changes = self.untracked_changes();
        self.shared.pending.borrow_mut().push(Refresh::CachedBlocks(
            id,
            CachedSessionBlocks {
                blocks,
                revision,
                work_stamp_absent,
                data_version,
                untracked_changes,
            },
        ));
        Ok(())
    }
    /// Merges `rows` into the history and stores it, after `adjust` has changed
    /// the merged blocks or the session's other columns, in the same write.
    pub(super) fn write_rows_with(
        &self,
        id: i64,
        start: usize,
        rows: &[Row],
        adjust: impl FnOnce(&mut Vec<Value>) -> Result<(), String>,
    ) -> Result<(), String> {
        self.transaction(|| {
            let current = self.current_blocks(id)?;
            let mut next = blocks::merge(&current, start, rows)?;
            if next.len() > current.len() {
                self.restore_card_sessions(&mut next[current.len()..]);
            }
            adjust(&mut next)?;
            self.store_blocks_with_updated_at(id, &next, !rows.is_empty())?;
            Ok(())
        })
    }
    pub fn reset_provider_id_if(&self, id: i64, expected: Option<&str>) -> Result<(), String> {
        let conn = self.writer()?;
        if self.is_remote(id)? {
            return Ok(());
        }
        sql(conn.execute("UPDATE sessions SET provider_session_id=NULL WHERE id=?1 AND provider_session_id IS ?2",
            params![self.persisted_session_id(id)?,expected]))?;
        Ok(())
    }
    pub(super) fn change_local_provider(&self, id: i64, provider: &str) -> Result<(), String> {
        let conn = self.writer()?;
        sql(conn.execute(
            "UPDATE sessions SET harness=?2,provider_session_id=NULL WHERE id=?1 AND harness<>?2",
            params![self.persisted_session_id(id)?, provider],
        ))?;
        Ok(())
    }
    pub fn replace_title(&self, id: i64, expected: &str, title: &str) -> Result<bool, String> {
        let conn = self.writer()?;
        if id < 0 {
            if let Some(remote) = self.remote_session(id)? {
                if remote.summary.title != expected {
                    return Ok(false);
                }
                self.patch_unbound(id, &json!({"title": title}))?;
                return Ok(true);
            }
        }
        sql(conn.execute(
            "UPDATE sessions SET title=?3 WHERE id=?1 AND title=?2",
            params![self.persisted_session_id(id)?, expected, title],
        ))
        .map(|n| n == 1)
    }
    pub fn session_worktrees(&self) -> Result<HashMap<i64, Option<String>>, String> {
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id,{} FROM sessions",
            self.column_or("worktree_cwd", "NULL")
        )))?;
        let mut out = HashMap::new();
        for row in sql(query.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        }))? {
            let (id, path) = sql(row)?;
            out.insert(self.register(&id)?, path);
        }
        Ok(out)
    }
    pub(super) fn sidebar_hidden_sessions(&self) -> Result<HashSet<i64>, String> {
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id FROM sessions WHERE {}!=0",
            self.column_or("sidebar_hidden", "0")
        )))?;
        let mut out = HashSet::new();
        for id in sql(query.query_map([], |r| r.get::<_, String>(0)))? {
            out.insert(self.register(&sql(id)?)?);
        }
        Ok(out)
    }
    pub(super) fn derived_started_links(&self) -> Result<HashMap<i64, i64>, String> {
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id,{} FROM sessions",
            self.column_or("sidebar_hidden", "0")
        )))?;
        let rows: Vec<(String, bool)> = sql(query.query_map([], |r| Ok((r.get(0)?, r.get(1)?))))?
            .collect::<rusqlite::Result<_>>()
            .map_err(|e| e.to_string())?;
        let ids = rows.iter().map(|(id, _)| id.clone()).collect();
        let shown = rows
            .iter()
            .filter(|(_, hidden)| !hidden)
            .map(|(id, _)| id.clone())
            .collect();
        rows.iter()
            .filter_map(|(id, hidden)| {
                started_caller(id, if *hidden { &shown } else { &ids }).map(|caller| (id, caller))
            })
            .map(|(id, caller)| Ok((self.register(id)?, self.register(caller)?)))
            .collect()
    }
    pub(super) fn pin_sessions(&self, ids: &[i64], pinned: bool) -> Result<(), String> {
        self.transaction(|| {
            for id in ids {
                self.patch(*id, &[("pinned", json!(pinned))])?;
            }
            Ok(())
        })
    }
    pub(super) fn settings_with_prefix(&self, prefix: &str) -> Result<Vec<(i64, String)>, String> {
        Ok(settings::with_prefix(&self.shared.sidecar, prefix)?
            .into_iter()
            .filter_map(|(key, value)| Some((key.strip_prefix(prefix)?.parse().ok()?, value)))
            .collect())
    }
    pub fn draft_sessions(&self) -> Result<HashSet<i64>, String> {
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id FROM sessions WHERE {}!=0",
            self.column_or("is_draft", "0")
        )))?;
        let mut out = HashSet::new();
        for id in sql(query.query_map([], |r| r.get::<_, String>(0)))? {
            out.insert(self.register(&sql(id)?)?);
        }
        Ok(out)
    }
    pub fn groups(&self, cwd: &str) -> Result<crate::session_groups::Groups, String> {
        if let Some(raw) = self.setting(&format!("groups:{cwd}"))? {
            return parse(&raw);
        }
        Ok(self
            .desktop_preferences()
            .groups(cwd, |id| self.resolve_existing_session_id(id))
            .unwrap_or_default())
    }
    pub fn ui_state(&self) -> Result<Option<String>, String> {
        let saved = self.setting("workspace")?;
        let mut workspace = saved.as_deref().map(parse::<Value>).transpose()?;
        if self.has_table("workspace_snapshot")? {
            let raw: Option<String> = sql(self
                .conn
                .query_row(
                    "SELECT snapshot_json FROM workspace_snapshot WHERE id=1",
                    [],
                    |r| r.get(0),
                )
                .optional())?;
            if let Some(raw) = raw {
                let snapshot: Value = parse(&raw)?;
                if workspace.is_none() {
                    workspace = Some(crate::desktop_preferences::workspace_from_snapshot(
                        &snapshot,
                        |id| self.resolve_existing_session_id(id),
                    ));
                } else if let Some(saved) = workspace.as_mut().and_then(Value::as_object_mut) {
                    // Preserve the source snapshot alongside native layouts;
                    // unsupported panes can be recovered without rewriting it.
                    saved
                        .entry("desktop_workspace_snapshot")
                        .or_insert(snapshot);
                }
            }
        }
        if let Some(workspace) = workspace.as_mut() {
            crate::prefs_schema::migrate_workspace(workspace);
        }
        let mut merged = workspace.clone().unwrap_or_else(|| json!({}));
        self.desktop_preferences().apply_workspace(&mut merged);
        if merged.as_object().is_some_and(|object| !object.is_empty()) {
            Ok(Some(merged.to_string()))
        } else {
            Ok(workspace.map(|value| value.to_string()))
        }
    }
    pub fn reminders(&self) -> Result<Vec<Reminder>, String> {
        if !self.has_table("session_reminders")? {
            return Ok(Vec::new());
        }
        let mut query = sql(self.conn.prepare(
            "SELECT session_id,due_at,fired_at FROM session_reminders ORDER BY due_at,session_id",
        ))?;
        let mut out = Vec::new();
        for row in sql(query.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        }))? {
            let (id, due, fired) = sql(row)?;
            out.push(Reminder {
                session_id: self.register(&id)?,
                due_at: due.max(0) as u64,
                fired_at: fired.map(|at| at.max(0) as u64),
            });
        }
        Ok(out)
    }
    pub fn set_reminders(&self, ids: &[i64], due: u64) -> Result<(), String> {
        self.transaction(|| {
            for id in ids {
                sql(self.conn.execute(
                    "INSERT INTO session_reminders(session_id,due_at,fired_at) VALUES(?1,?2,NULL)
                ON CONFLICT(session_id) DO UPDATE SET due_at=excluded.due_at,fired_at=NULL",
                    params![self.persisted_session_id(*id)?, db_int(due)],
                ))?;
            }
            Ok(())
        })
    }
    pub fn snooze_reminder_if(
        &self,
        id: i64,
        expected_due: u64,
        new_due: u64,
    ) -> Result<bool, String> {
        let conn = self.writer()?;
        sql(conn.execute("UPDATE session_reminders SET due_at=?3,fired_at=NULL WHERE session_id=?1 AND due_at=?2",
            params![self.persisted_session_id(id)?, db_int(expected_due), db_int(new_due)])).map(|changed|changed==1)
    }
    pub fn clear_reminders(&self, ids: &[i64], expected: Option<u64>) -> Result<(), String> {
        let conn = self.writer()?;
        for id in ids {
            sql(conn.execute(
                "DELETE FROM session_reminders WHERE session_id=?1 AND (?2 IS NULL OR due_at=?2)",
                params![self.persisted_session_id(*id)?, expected.map(db_int)],
            ))?;
        }
        Ok(())
    }
    pub(super) fn fire_reminders(
        &self,
        due: &[Reminder],
        now: u64,
    ) -> Result<Vec<Reminder>, String> {
        self.transaction(|| {
            let mut fired = Vec::new();
            for reminder in due {
                let changed=sql(self.conn.execute("UPDATE session_reminders SET fired_at=?2 WHERE session_id=?1 AND fired_at IS NULL AND due_at=?3",
                    params![self.persisted_session_id(reminder.session_id)?, db_int(now), db_int(reminder.due_at)]))?;
                if changed == 1 {
                    fired.push(reminder.clone());
                }
            }
            Ok(fired)
        })
    }
    pub(super) fn delete_local(&self, id: i64) -> Result<(), String> {
        let original = self.persisted_session_id(id)?;
        self.transaction(|| {
            for (table, column) in [
                ("session_reminders", "session_id"),
                ("mono_blocks", "session_id"),
                ("mono_turns", "session_id"),
                ("mono_transcripts", "session_id"),
                ("in_flight_sessions", "session_id"),
                ("orchestration_workers", "session_id"),
                ("orchestration_sidebar", "lead_id"),
                ("orchestration_runs", "lead_id"),
            ] {
                if self.has_table(table)? {
                    sql(self.conn.execute(
                        &format!("DELETE FROM {table} WHERE {column}=?1"),
                        [&original],
                    ))?;
                }
            }
            sql(self
                .conn
                .execute("DELETE FROM sessions WHERE id=?1", [&original]))?;
            self.shared
                .pending
                .borrow_mut()
                .push(Refresh::Forget(id, original.clone()));
            Ok(())
        })
    }
    /// Removes the sidecar keys of a deleted session.
    pub(super) fn forget_session_keys(&self, id: i64) -> Result<(), String> {
        self.writer()?;
        for prefix in keys::OWNED {
            settings::remove(
                &self.shared.sidecar,
                &format!("{prefix}{id}"),
                &format!("{prefix}{id}:"),
            )?;
        }
        settings::remove(
            &self.shared.sidecar,
            &format!("{}{id}", super::app_access::APP_LAUNCH_DRAFT),
            &format!("mono-delivered:{id}:"),
        )?;
        Ok(())
    }
    pub fn detach_worktree(
        &self,
        path: &str,
        main: &str,
    ) -> Result<Vec<(Session, Settings)>, String> {
        self.transaction(|| {
            let has_worktree_col = self.has_column("worktree_cwd");
            let worktrees = if has_worktree_col {
                Some(self.session_worktrees()?)
            } else {
                None
            };
            let mut out = Vec::new();
            for mut session in self.local_sessions()? {
                if let Some(worktrees) = &worktrees {
                    let execution = worktrees
                        .get(&session.id)
                        .and_then(|p| p.as_deref())
                        .unwrap_or(&session.cwd);
                    if !crate::util::paths::is_equal_or_inside(execution, path) {
                        continue;
                    }
                }
                let mut settings = self.read_agent(session.id)?.unwrap_or_default();
                let execution = settings.worktree_cwd.as_deref().unwrap_or(&session.cwd);
                if !crate::util::paths::is_equal_or_inside(execution, path) {
                    continue;
                }
                settings.worktree_cwd = Some(execution.into());
                settings.worktree_removed = true;
                settings.revision += 1;
                settings.new_worktree = false;
                settings.worktree_base = None;
                if crate::util::paths::is_equal_or_inside(&session.cwd, path) {
                    session.cwd = main.into();
                }
                session.provider_id = None;
                self.patch(
                    session.id,
                    &[
                        ("cwd", json!(session.cwd)),
                        ("provider_session_id", Value::Null),
                    ],
                )?;
                self.save_agent(session.id, &settings)?;
                out.push((session, settings));
            }
            Ok(out)
        })
    }
    pub fn search_sessions(
        &self,
        query: &str,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(Vec<crate::search::Hit>, bool), String> {
        use std::sync::atomic::Ordering;
        if query.trim().is_empty() || cancel.load(Ordering::Acquire) {
            return Ok((Vec::new(), false));
        }
        let flag = cancel.clone();
        sql(self
            .conn
            .progress_handler(2000, Some(move || flag.load(Ordering::Acquire))))?;
        let matcher = crate::search::LiteralMatcher::new(query);
        let query_lower = query.to_lowercase();
        let can_prefilter = !query_lower.is_empty()
            && !query_lower
                .chars()
                .any(|c| matches!(c, '"' | '\\' | '\n' | '\r' | '\t') || c.is_control())
            && !might_match_synthetic_tool_label(&query_lower);
        let result = (|| {
            let summaries = self.local_sessions()?;
            let mut hits = Vec::new();
            let mut truncated = false;
            let searchable: Vec<Session> = summaries
                .into_iter()
                .filter(|s| !s.archived && s.has_messages)
                .collect();
            'sessions: for summary in &searchable {
                if cancel.load(Ordering::Acquire) {
                    return Ok((Vec::new(), false));
                }
                let original = self.persisted_session_id(summary.id)?;
                let blocks = if self.is_indexed(&original)? {
                    if can_prefilter && query.is_ascii() {
                        let matched: bool = sql(self.conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM mono_blocks WHERE session_id=?1 AND (instr(search_text,?2)>0 OR instr(block_json,'\\u')>0 OR instr(lower(block_json),?2)>0))",
                            params![&original, &query_lower],
                            |r| r.get(0),
                        ))?;
                        if !matched {
                            continue;
                        }
                    }
                    self.indexed_blocks(&original, 0, i64::MAX)?
                } else {
                    let raw: String = sql(self.conn.query_row(
                        "SELECT blocks_json FROM sessions WHERE id=?1",
                        [&original],
                        |r| r.get(0),
                    ))?;
                    if can_prefilter
                        && !raw.contains("\\u")
                        && !contains_ignore_case(&raw, query, &query_lower)
                    {
                        continue;
                    }
                    parse(&raw)?
                };
                #[cfg(test)]
                self.shared
                    .search_projected_sessions
                    .set(self.shared.search_projected_sessions.get() + 1);
                let rows = blocks::project(&blocks)?;
                let mut ix = 0;
                while ix < rows.len() {
                    if cancel.load(Ordering::Acquire) {
                        return Ok((Vec::new(), false));
                    }
                    let from = ix;
                    let mut text = String::new();
                    loop {
                        let body = &rows[ix].text;
                        let mut end = body
                            .len()
                            .min((2 * 1024 * 1024usize).saturating_sub(text.len()));
                        while !body.is_char_boundary(end) {
                            end -= 1;
                        }
                        text.push_str(&body[..end]);
                        truncated |= end < body.len();
                        ix += 1;
                        if ix == rows.len() || rows[ix].first {
                            break;
                        }
                        if cancel.load(Ordering::Acquire) {
                            return Ok((Vec::new(), false));
                        }
                    }
                    if let Some(hit) = crate::search::message_hit(
                        summary,
                        from,
                        &rows[from].role,
                        &text,
                        &matcher,
                        false,
                    ) {
                        hits.push(hit);
                    }
                    if hits.len() >= 400 {
                        truncated = true;
                        break 'sessions;
                    }
                }
            }
            hits.extend(crate::search::titles(&searchable, query));
            Ok((hits, truncated))
        })();
        sql(self.conn.progress_handler(0, None::<fn() -> bool>))?;
        if cancel.load(Ordering::Acquire) {
            Ok((Vec::new(), false))
        } else {
            result
        }
    }
}

fn might_match_synthetic_tool_label(query_lower: &str) -> bool {
    const LABELS: [&str; 29] = [
        "read",
        "write",
        "edit",
        "list",
        "grep",
        "bash",
        "run",
        "find",
        "research",
        "search",
        "tool",
        "agent",
        "tasks",
        "files",
        "update_plan",
        "subagent",
        "terminal",
        "web",
        "command",
        "compacting context…",
        "context compacted",
        "context compaction failed",
        "context compaction cancelled",
        "transferring from",
        "transferred from",
        "transfer from",
        "planning",
        "planned",
        "a chart",
    ];
    if LABELS.iter().any(|label| label.contains(query_lower))
        || ["checking", "checked", "drawing", "drew"]
            .iter()
            .any(|label| label.contains(query_lower))
    {
        return true;
    }
    crate::mono::api::ACTIONS.iter().any(|spec| {
        let c = spec.caption;
        c.doing.to_lowercase().contains(query_lower)
            || c.done.to_lowercase().contains(query_lower)
            || c.target.to_lowercase().contains(query_lower)
    })
}

fn contains_ignore_case(haystack: &str, query: &str, query_lower: &str) -> bool {
    if query.is_ascii() {
        let needle = query.as_bytes();
        haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
    } else {
        haystack.to_lowercase().contains(query_lower)
    }
}
