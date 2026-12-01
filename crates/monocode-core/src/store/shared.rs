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

use super::{desktop_contract, keys, sessions::started_caller, Reminder, Session, Store};
use crate::{
    agent::{control, Settings},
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
    /// The first block sequence of each indexed Mono's row numbering.
    windows: RefCell<HashMap<i64, i64>>,
    queues: RefCell<HashMap<i64, String>>,
    account_source: RefCell<Option<crate::accounts::Book>>,
    preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    read_only: bool,
}

/// What a committed write makes current, or no longer worth keeping.
enum Refresh {
    Revision(i64, HistoryRevision),
    Queue(i64, String),
    Forget(i64, String),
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
    fn of(blocks: &[Value]) -> Self {
        let mut hash = Self::start(blocks.len());
        for block in blocks {
            Self::push(&mut hash, block);
        }
        Self(hash.finalize().into())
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
pub(super) fn project_turns(
    blocks: &[Value],
) -> Result<HashMap<usize, crate::agent::TurnInfo>, String> {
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
    #[cfg(test)]
    pub(crate) fn open_with_preferences(
        path: &Path,
        read_only: bool,
        preferences: std::sync::Arc<crate::desktop_preferences::DesktopPreferences>,
    ) -> Result<Self, String> {
        Self::open_with(path, read_only, Some(preferences))
    }
    fn open_with(
        path: &Path,
        read_only: bool,
        preferences: Option<std::sync::Arc<crate::desktop_preferences::DesktopPreferences>>,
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
        let sidecar = settings::open(path, read_only)?;
        let store = Self {
            conn,
            path: path.into(),
            shared: Shared {
                columns,
                ids: RefCell::new(Ids::default()),
                tables: RefCell::new(HashSet::new()),
                ensured: RefCell::new(HashSet::new()),
                threads_root: std::cell::OnceCell::new(),
                sidecar,
                snapshots: RefCell::new(HashMap::new()),
                pending: RefCell::new(Vec::new()),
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
            },
        };
        // Register only identities here. No blocks_json is read at startup.
        store.register_all()?;
        Ok(store)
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

    /// A WAL reader for background search, independent of the writer's mutex.
    /// In-memory fixture stores must continue using their original connection.
    pub fn search_reader(&self) -> Result<Option<Self>, String> {
        if self.path == Path::new(":memory:") {
            return Ok(None);
        }
        Self::open_with(&self.path, true, Some(self.shared.preferences.clone())).map(Some)
    }

    /// Resolve only a persisted identity; unlike CLI handle parsing this never
    /// treats a stale numeric-looking desktop ID as an existing session.
    pub fn resolve_existing_session_id(&self, id: &str) -> Option<i64> {
        if let Some(handle) = self.shared.ids.borrow().handles.get(id) {
            return Some(*handle);
        }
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
                }
                Refresh::Queue(id, queue) => {
                    self.shared.queues.borrow_mut().insert(id, queue);
                }
                Refresh::Forget(id, original) => {
                    let mut ids = self.shared.ids.borrow_mut();
                    ids.persisted.remove(&id);
                    ids.handles.remove(&original);
                    drop(ids);
                    self.shared.snapshots.borrow_mut().remove(&id);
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
        Ok(id < 0 && self.remote_session(id)?.is_some())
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
        sql(conn.execute(
            &format!("UPDATE sessions SET {updates} WHERE id=?1"),
            rusqlite::params_from_iter(values),
        ))?;
        Ok(())
    }
    pub fn setting(&self, key: &str) -> Result<Option<String>, String> {
        settings::get(&self.shared.sidecar, key)
    }
    pub fn save_setting(&self, key: &str, value: &str) -> Result<(), String> {
        self.writer()?;
        settings::put(&self.shared.sidecar, key, value)
    }
    /// Replaces a key's value from its current stored one, atomically, so two
    /// processes sharing the sidecar never overwrite each other's change.
    pub(super) fn update_setting(
        &self,
        key: &str,
        update: impl FnOnce(Option<String>) -> Result<String, String>,
    ) -> Result<(), String> {
        self.writer()?;
        let conn = &self.shared.sidecar;
        let tx = sql(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        ))?;
        let next = update(settings::get(conn, key)?)?;
        settings::put(conn, key, &next)?;
        sql(tx.commit())
    }
    pub(super) fn read_agent(&self, id: i64) -> Result<Option<Settings>, String> {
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
        // Desktop blocks are authoritative. Native-only legacy metadata remains
        // available, but cannot override a saved desktop turn's identity/time.
        let blocks = self.session_blocks(id)?;
        settings.operator_enabled |= blocks.iter().any(|block| {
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
        for (turn, source) in project_turns(&blocks)? {
            let info = settings.turns.entry(turn).or_default();
            if !source.provider.is_empty() {
                info.provider = source.provider;
            }
            if !source.model.is_empty() {
                info.model = source.model;
            }
            if source.model_id.is_some() {
                info.model_id = source.model_id;
            }
            if source.provider_turn_id.is_some() {
                info.provider_turn_id = source.provider_turn_id;
            }
            if source.joined_turn.is_some() {
                info.joined_turn = source.joined_turn;
            }
            if source.duration_known {
                info.duration_ms = source.duration_ms;
                info.duration_known = true;
            }
            if source.started_at.is_some() {
                info.started_at = source.started_at;
                info.completed_at = source.completed_at;
            }
            if source.metrics.is_some() {
                info.metrics = source.metrics;
            }
        }
        Ok(Some(settings))
    }
    pub(super) fn save_agent(&self, id: i64, settings: &Settings) -> Result<(), String> {
        self.save_turns(id, &settings.turns)?;
        self.save_agent_preferences(id, settings)
    }
    /// Preference-only updates for validated operations which already preserve
    /// their source transcript inside a surrounding transaction (rewind and
    /// worktree cleanup). These must not re-save or re-index turn receipts.
    fn save_agent_preferences(&self, id: i64, settings: &Settings) -> Result<(), String> {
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
    fn save_turns(
        &self,
        id: i64,
        turns: &HashMap<usize, crate::agent::TurnInfo>,
    ) -> Result<(), String> {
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
            if !info.provider.is_empty() && (!info.model.is_empty() || info.model_id.is_some()) {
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
                fields.push(("turnMetrics", json!({"inputTokens":metrics.input_tokens,
                    "outputTokens":metrics.output_tokens,"cacheReadTokens":metrics.cache_read_tokens,
                    "cacheWriteTokens":metrics.cache_write_tokens,"cacheHitPercent":metrics.cache_hit_percent})));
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
        Ok(used.filter(|u| *u >= 0).map(|used| Usage {
            used: used as u64,
            window: window.filter(|w| *w > 0).map(|w| w as u64),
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
            parse(&raw)
        }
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
                HistoryRevision::push(&mut digest, &block);
                rows.extend(blocks::project(std::slice::from_ref(&block))?);
            }
            self.shared
                .snapshots
                .borrow_mut()
                .insert(id, HistoryRevision(digest.finalize().into()));
            return Ok(Transcript { rows });
        }
        let blocks = self.session_blocks(id)?;
        let rows = blocks::project(&blocks)?;
        self.shared
            .snapshots
            .borrow_mut()
            .insert(id, HistoryRevision::of(&blocks));
        Ok(Transcript { rows })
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
        self.transaction(|| {
            let original = self.persisted_session_id(id)?;
            if let Some(from) = self.history_window(id, &original)? {
                self.store_indexed_blocks(&original, from, blocks)?;
            } else {
                self.patch(id, &[("blocks_json", json!(encode(&blocks)?))])?;
            }
            // Blocks before an indexed window count too, and were never read.
            let (has_user, draft) = self.user_flags(id, &original, blocks)?;
            self.patch_available(
                id,
                &[
                    ("has_user_message", json!(has_user)),
                    ("is_draft", json!(draft)),
                ],
            )?;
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
        self.write_rows_with(id, start, rows, |_| Ok(()))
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
            self.restore_card_sessions(&mut next[current.len()..]);
            adjust(&mut next)?;
            self.store_blocks(id, &next)?;
            if !rows.is_empty() {
                self.patch(id, &[("updated_at", json!(crate::time::now_ms()))])?;
            }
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
                self.patch_remote_session(id, json!({"title": title}))?;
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
                    workspace = Some(
                        crate::desktop_preferences::DesktopPreferences::workspace_snapshot(
                            &snapshot,
                            |id| self.resolve_existing_session_id(id),
                        ),
                    );
                } else if let Some(saved) = workspace.as_mut().and_then(Value::as_object_mut) {
                    // Preserve the source snapshot alongside native layouts;
                    // unsupported panes can be recovered without rewriting it.
                    saved
                        .entry("desktop_workspace_snapshot")
                        .or_insert(snapshot);
                }
            }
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
        Ok(())
    }
    pub fn detach_worktree(
        &self,
        path: &str,
        main: &str,
    ) -> Result<Vec<(Session, Settings)>, String> {
        self.transaction(|| {
            let mut out = Vec::new();
            for mut session in self.local_sessions()? {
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
                self.save_agent_preferences(session.id, &settings)?;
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
                let rows = blocks::project(&self.all_blocks(summary.id)?)?;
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
