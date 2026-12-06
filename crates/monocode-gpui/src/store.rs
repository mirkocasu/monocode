//! GPUI handle over `monocode_core::store::Store`: orders UI-initiated writes
//! on background queues (one per session, plus one for the rest), serves
//! main-thread lookups from `ReadCache`, and keeps file-backed reads and
//! search off the writer mutex.
use monocode_core::{
    desktop_preferences::DesktopPreferences,
    search::Hit,
    store::{ReadCache, Store, thread_folder_session_id, threads_root_for},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, atomic::AtomicBool},
};

#[derive(Clone)]
pub(crate) struct Database {
    inner: Arc<DatabaseInner>,
}

struct DatabaseInner {
    store: Arc<Mutex<Store>>,
    read_cache: Arc<ReadCache>,
    writes: Mutex<WriteQueue>,
    search_reader: Mutex<Option<Store>>,
    read_store: Mutex<Option<Store>>,
    path: PathBuf,
    data_dir: Option<PathBuf>,
    preferences: Arc<DesktopPreferences>,
}

#[cfg(test)]
thread_local! {
    static FRAME_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Panics in tests if `locked()` takes the store mutex while rendering a frame
/// or inside `forbid_store_locks`.
#[cfg(test)]
pub(crate) struct FrameLockGuard;

#[cfg(test)]
impl Drop for FrameLockGuard {
    fn drop(&mut self) {
        FRAME_LOCK_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

#[cfg(test)]
pub(crate) fn frame_lock_guard() -> FrameLockGuard {
    FRAME_LOCK_DEPTH.with(|depth| depth.set(depth.get() + 1));
    FrameLockGuard
}

#[cfg(test)]
pub(crate) fn forbid_store_locks<R>(f: impl FnOnce() -> R) -> R {
    let _guard = frame_lock_guard();
    f()
}

pub(crate) fn locked(store: &Database) -> Result<MutexGuard<'_, Store>, String> {
    #[cfg(test)]
    if FRAME_LOCK_DEPTH.with(|depth| depth.get() > 0) {
        panic!("Store mutex locked on the main thread during a frame");
    }
    store
        .inner
        .store
        .lock()
        .map_err(|_| "Native session store unavailable".into())
}

impl From<Store> for Database {
    fn from(store: Store) -> Self {
        Self::new(store)
    }
}

#[cfg(test)]
impl Database {
    /// Makes `locked` fail, as it does once a holder of the store panicked,
    /// until [`Self::mend`].
    pub(crate) fn poison(&self) {
        let store = self.inner.store.clone();
        let _ = std::thread::spawn(move || {
            let _held = store.lock();
            std::panic::resume_unwind(Box::new("poisoned for the test"));
        })
        .join();
    }
    pub(crate) fn mend(&self) {
        self.inner.store.clear_poison();
    }
}

impl Database {
    pub(crate) fn new(store: Store) -> Self {
        let read_cache = store.read_cache().clone();
        let path = store.database_path().to_path_buf();
        let data_dir = store.data_dir().map(Path::to_path_buf);
        let preferences = store.desktop_preferences_arc().clone();
        Self {
            inner: Arc::new(DatabaseInner {
                store: Arc::new(Mutex::new(store)),
                read_cache,
                writes: Mutex::default(),
                search_reader: Mutex::new(None),
                read_store: Mutex::new(None),
                path,
                data_dir,
                preferences,
            }),
        }
    }

    pub(crate) fn data_dir(&self) -> Option<&Path> {
        self.inner.data_dir.as_deref()
    }

    pub(crate) fn database_path(&self) -> &Path {
        &self.inner.path
    }

    pub(crate) fn remote(&self) -> monocode_core::remote::sessions::RemoteSessions {
        monocode_core::remote::sessions::RemoteSessions::new(self.inner.store.clone())
    }

    pub(crate) fn remote_through(
        &self,
        connections: Arc<monocode_core::remote::Connections>,
    ) -> monocode_core::remote::sessions::RemoteSessions {
        monocode_core::remote::sessions::RemoteSessions::with_connections(
            self.inner.store.clone(),
            connections,
        )
    }

    pub(crate) fn identity(&self) -> usize {
        Arc::as_ptr(&self.inner) as usize
    }

    pub(crate) fn persisted_session_id_cached(&self, id: i64) -> Option<String> {
        self.inner.read_cache.persisted_session_id(id)
    }

    pub(crate) fn resolve_existing_session_id_cached(&self, id: &str) -> Option<i64> {
        self.inner.read_cache.resolve_existing_session_id(id)
    }

    /// A session's handle from its persisted ID, asking the database when the
    /// cache has not seen it, such as one another process created after this
    /// one started. Registers what it finds in the cache. Blocks: for
    /// background threads.
    pub(crate) fn resolve_existing_session_id_reading(
        &self,
        id: &str,
    ) -> Result<Option<i64>, String> {
        if let Some(handle) = self.resolve_existing_session_id_cached(id) {
            return Ok(Some(handle));
        }
        self.read(|store| Ok(store.resolve_existing_session_id(id)))
    }

    /// A session's persisted ID from its handle, asking the database when the
    /// cache has not seen it. Blocks: for background threads.
    pub(crate) fn persisted_session_id_reading(&self, id: i64) -> Result<String, String> {
        match self.persisted_session_id_cached(id) {
            Some(persisted) => Ok(persisted),
            None => self.read(|store| store.persisted_session_id(id)),
        }
    }

    pub(crate) fn resolve_session_id_cached(&self, id: &str) -> Result<i64, String> {
        self.inner.read_cache.resolve_session_id(id)
    }

    pub(crate) fn edit_recovery_reason_cached(&self, id: i64) -> Option<String> {
        self.inner.read_cache.edit_recovery_reason(id)
    }

    pub(crate) fn apply_notes_to_turn_cached(&self, text: &str) -> Option<String> {
        self.inner.read_cache.apply_notes_to_turn(text)
    }

    /// Runs a store mutation that names no session on the background writer,
    /// after the other such writes queued before it, without blocking the UI
    /// thread.
    pub(crate) fn write<T: Send + 'static>(
        &self,
        cx: &gpui::App,
        op: impl FnOnce(&mut Store) -> Result<T, String> + Send + 'static,
    ) -> gpui::Task<Result<T, String>> {
        self.queue(cx, &[], move |db| op(&mut *locked(&db)?))
    }

    /// Runs a mutation of one session's data after that session's earlier
    /// writes and the session-less writes queued before it. Other sessions'
    /// writes, such as a slow round trip to a host, do not hold it up.
    pub(crate) fn write_session<T: Send + 'static>(
        &self,
        cx: &gpui::App,
        id: i64,
        op: impl FnOnce(&mut Store) -> Result<T, String> + Send + 'static,
    ) -> gpui::Task<Result<T, String>> {
        self.queue(cx, &[id], move |db| op(&mut *locked(&db)?))
    }

    /// Like `write_session` for every session in `ids`, for multi-step writes
    /// such as `RemoteSessions` operations that drop the store lock around
    /// network I/O.
    pub(crate) fn write_sessions_db<T: Send + 'static>(
        &self,
        cx: &gpui::App,
        ids: &[i64],
        op: impl FnOnce(Database) -> Result<T, String> + Send + 'static,
    ) -> gpui::Task<Result<T, String>> {
        self.queue(cx, ids, op)
    }

    fn queue<T: Send + 'static>(
        &self,
        cx: &gpui::App,
        ids: &[i64],
        op: impl FnOnce(Database) -> Result<T, String> + Send + 'static,
    ) -> gpui::Task<Result<T, String>> {
        let db = self.clone();
        let (after, done) = self.writes().push(ids);
        cx.background_executor().spawn(async move {
            after.wait().await;
            let result = op(db);
            drop(done);
            result
        })
    }

    /// Resolves once all writes currently queued on this database have finished.
    pub(crate) fn flush_writes(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        self.writes().all().wait()
    }

    /// The queued writes a turn of session `id` must see land before it
    /// starts: the session's own and the session-less ones.
    pub(crate) fn pending_session_writes(&self, id: i64) -> PendingWrites {
        self.writes().before(&[id])
    }

    fn writes(&self) -> MutexGuard<'_, WriteQueue> {
        self.inner.writes.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn app_start_session(
        &self,
        request: monocode_core::app_access::Start<'_>,
    ) -> Result<monocode_core::app_access::Started, String> {
        monocode_core::app_access::start_session(&self.inner.store, request)
    }

    /// Runs a read on a dedicated read-only WAL connection for file-backed
    /// stores, avoiding contention with long background writers.
    pub(crate) fn read<T>(
        &self,
        op: impl FnOnce(&Store) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.inner.path == Path::new(":memory:") {
            return op(&*locked(self)?);
        }
        let mut reader = self
            .inner
            .read_store
            .lock()
            .map_err(|_| "Native session reader unavailable".to_string())?;
        if reader.is_none() {
            *reader = Some(Store::open_read_only_shared(
                &self.inner.path,
                self.inner.preferences.clone(),
                self.inner.read_cache.clone(),
            )?);
        }
        op(reader.as_ref().unwrap())
    }

    /// Searches saved conversations on the long-lived read-only search reader,
    /// without touching the writer mutex or reopening the sidecar per query.
    pub(crate) fn search_sessions(
        &self,
        query: &str,
        cancel: Arc<AtomicBool>,
    ) -> Result<(Vec<Hit>, bool), String> {
        if self.inner.path == Path::new(":memory:") {
            return locked(self)?.search_sessions(query, cancel);
        }
        let mut reader = self
            .inner
            .search_reader
            .lock()
            .map_err(|_| "Search reader unavailable".to_string())?;
        if reader.is_none() {
            *reader = Some(Store::open_search_reader(
                &self.inner.path,
                self.inner.preferences.clone(),
            )?);
        }
        reader.as_ref().unwrap().search_sessions(query, cancel)
    }

    /// Walks and removes stale thread directories outside the store mutex,
    /// locking only to verify which session IDs still exist in SQLite.
    pub(crate) fn sweep_thread_dirs(&self) -> Result<usize, String> {
        let Some(root) = threads_root_for(&self.inner.path) else {
            return Ok(0);
        };
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.to_string()),
        };
        let mut candidates = Vec::new();
        let mut ids = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(thread_folder_session_id)
            else {
                continue;
            };
            ids.push(id.clone());
            candidates.push((id, entry.path()));
        }
        if candidates.is_empty() {
            return Ok(0);
        }
        let missing: HashSet<String> = locked(self)?.missing_session_ids(&ids)?;
        let mut removed = 0;
        for (id, path) in candidates {
            if missing.contains(&id) && std::fs::remove_dir_all(path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    #[cfg(test)]
    pub(crate) fn lock(&self) -> std::sync::LockResult<MutexGuard<'_, Store>> {
        self.inner.store.lock()
    }

    /// Stands for a write of `ids` (session-less when empty) that is still
    /// running, such as a host that has not answered yet, until the returned
    /// sender is dropped.
    #[cfg(test)]
    pub(crate) fn hold_writes(&self, ids: &[i64]) -> async_channel::Sender<()> {
        self.writes().push(ids).1
    }
}

/// The tails of the write queues: each entry closes when its write finishes.
/// A write waits for the tail of every session it names and for the
/// session-less tail, then becomes the new tail of each.
#[derive(Default)]
struct WriteQueue {
    shared: Option<async_channel::Receiver<()>>,
    sessions: HashMap<i64, async_channel::Receiver<()>>,
}

impl WriteQueue {
    fn push(&mut self, ids: &[i64]) -> (PendingWrites, async_channel::Sender<()>) {
        let after = self.before(ids);
        let (done, tail) = async_channel::bounded(1);
        if ids.is_empty() {
            self.shared = Some(tail);
        } else {
            for &id in ids {
                self.sessions.insert(id, tail.clone());
            }
        }
        (after, done)
    }

    fn before(&mut self, ids: &[i64]) -> PendingWrites {
        self.prune();
        let mut tails: Vec<_> = self.shared.iter().cloned().collect();
        for id in ids {
            if let Some(tail) = self.sessions.get(id)
                && !tails.iter().any(|known| known.same_channel(tail))
            {
                tails.push(tail.clone());
            }
        }
        PendingWrites(tails)
    }

    fn all(&mut self) -> PendingWrites {
        self.prune();
        PendingWrites(
            self.shared
                .iter()
                .chain(self.sessions.values())
                .cloned()
                .collect(),
        )
    }

    fn prune(&mut self) {
        if self.shared.as_ref().is_some_and(|tail| tail.is_closed()) {
            self.shared = None;
        }
        self.sessions.retain(|_, tail| !tail.is_closed());
    }
}

/// Writes queued before some point that have not finished yet.
pub(crate) struct PendingWrites(Vec<async_channel::Receiver<()>>);

impl PendingWrites {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) async fn wait(self) {
        for tail in self.0 {
            let _ = tail.recv().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::transcript::{Role, Row};

    #[test]
    #[should_panic(expected = "Store mutex locked on the main thread during a frame")]
    fn locking_store_during_frame_panics() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let db = Database::new(store);
        forbid_store_locks(|| {
            drop(locked(&db));
        });
    }

    #[gpui::test]
    fn queued_writes_execute_in_fifo_order(cx: &mut gpui::TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let db = Database::new(store);
        let order = Arc::new(Mutex::new(Vec::new()));
        cx.update(|cx| {
            for step in 1..=3 {
                let order = order.clone();
                db.write(cx, move |store| {
                    order.lock().unwrap().push(step);
                    store.save_setting("fifo-key", &step.to_string())
                })
                .detach();
            }
        });
        cx.run_until_parked();
        assert_eq!(*order.lock().unwrap(), vec![1, 2, 3]);
        assert_eq!(
            locked(&db).unwrap().setting("fifo-key").unwrap().as_deref(),
            Some("3")
        );
    }

    #[gpui::test]
    fn a_session_write_waits_only_for_its_own_session_and_earlier_shared_writes(
        cx: &mut gpui::TestAppContext,
    ) {
        let db = Database::new(Store::open(Path::new(":memory:")).unwrap());
        let order = Arc::new(Mutex::new(Vec::new()));
        let record = |name: &'static str| {
            let order = order.clone();
            move |_: &mut Store| {
                order.lock().unwrap().push(name);
                Ok(())
            }
        };
        let slow_host = db.hold_writes(&[1]);
        cx.update(|cx| {
            db.write_session(cx, 1, record("a1")).detach();
            db.write_session(cx, 2, record("b1")).detach();
            db.write(cx, record("shared")).detach();
            db.write_session(cx, 1, record("a2")).detach();
        });
        cx.run_until_parked();
        assert_eq!(*order.lock().unwrap(), vec!["b1", "shared"]);
        assert!(db.pending_session_writes(2).is_empty());
        assert!(!db.pending_session_writes(1).is_empty());

        let shared_host = db.hold_writes(&[]);
        cx.update(|cx| db.write_session(cx, 2, record("b2")).detach());
        cx.run_until_parked();
        assert_eq!(*order.lock().unwrap(), vec!["b1", "shared"]);
        assert!(!db.pending_session_writes(2).is_empty());

        drop(shared_host);
        cx.run_until_parked();
        assert_eq!(*order.lock().unwrap(), vec!["b1", "shared", "b2"]);

        drop(slow_host);
        cx.run_until_parked();
        assert_eq!(
            *order.lock().unwrap(),
            vec!["b1", "shared", "b2", "a1", "a2"]
        );
        assert!(db.pending_session_writes(1).is_empty());
    }

    #[gpui::test]
    fn a_write_of_several_sessions_waits_for_each(cx: &mut gpui::TestAppContext) {
        let db = Database::new(Store::open(Path::new(":memory:")).unwrap());
        let ran = Arc::new(AtomicBool::new(false));
        let slow_host = db.hold_writes(&[1]);
        cx.update(|cx| {
            let ran = ran.clone();
            db.write_sessions_db(cx, &[2, 1, 2], move |_| {
                ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .detach();
        });
        cx.run_until_parked();
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!db.pending_session_writes(2).is_empty());
        drop(slow_host);
        cx.run_until_parked();
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(db.pending_session_writes(2).is_empty());
    }

    #[gpui::test]
    fn finished_writes_leave_no_queue_entries_behind(cx: &mut gpui::TestAppContext) {
        let db = Database::new(Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| {
            for id in 0..100 {
                db.write_session(cx, id, |_| Ok(())).detach();
            }
        });
        cx.run_until_parked();
        cx.update(|cx| db.write(cx, |_| Ok(())).detach());
        assert_eq!(db.writes().sessions.len(), 0);
    }

    #[test]
    fn file_search_and_reads_bypass_held_writer_mutex() {
        let dir = std::env::temp_dir().join(format!(
            "monocode-store-readers-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("native.db");
        let store = Store::open(&db_path).unwrap();
        let session = store.create("codex", "/work/app").unwrap();
        store
            .write_rows(
                session.id,
                0,
                &[
                    Row {
                        role: Role::User,
                        text: "prompt".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                    Row {
                        role: Role::Assistant,
                        text: "needle phrase for search reader".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                ],
            )
            .unwrap();
        let note = store.create_note(Some("/work/app".into())).unwrap();
        let mut upsert = note.upsert(true);
        upsert.title = "Read note".into();
        upsert.body = "Body".into();
        store.upsert_note(&upsert).unwrap();
        let db = Database::new(store);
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

        let (hits, truncated) = db
            .search_sessions("needle", Arc::new(AtomicBool::new(false)))
            .unwrap();
        assert!(!truncated);
        assert_eq!(hits.len(), 1);
        assert!(matches!(
            hits[0].target,
            monocode_core::search::Target::Message { session: s, .. } if s == session.id
        ));
        let notes = db.read(|s| s.list_notes()).unwrap();
        assert_eq!(notes.len(), 1);

        done_tx.send(()).unwrap();
        holder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_another_connection_created_resolves_through_the_database() {
        let dir = std::env::temp_dir().join(format!(
            "monocode-store-elsewhere-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("native.db");
        let db = Database::new(Store::open(&db_path).unwrap());
        let elsewhere = Store::open(&db_path).unwrap();
        let created = elsewhere.create("codex", "/work/app").unwrap();
        let persisted = elsewhere.persisted_session_id(created.id).unwrap();

        assert_eq!(db.resolve_existing_session_id_cached(&persisted), None);
        assert_eq!(db.persisted_session_id_cached(created.id), None);
        assert_eq!(
            db.resolve_existing_session_id_reading(&persisted).unwrap(),
            Some(created.id)
        );
        assert_eq!(
            db.resolve_existing_session_id_cached(&persisted),
            Some(created.id)
        );
        assert_eq!(
            db.resolve_existing_session_id_reading("no-such-session")
                .unwrap(),
            None
        );

        let second = elsewhere.create("codex", "/work/app").unwrap();
        let second_persisted = elsewhere.persisted_session_id(second.id).unwrap();
        assert_eq!(
            db.persisted_session_id_reading(second.id).unwrap(),
            second_persisted
        );
        assert_eq!(
            db.persisted_session_id_cached(second.id),
            Some(second_persisted)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_thread_dirs_removes_only_stale_session_folders() {
        let dir = std::env::temp_dir().join(format!(
            "monocode-store-sweep-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("native.db");
        let store = Store::open(&db_path).unwrap();
        let live = store.create("codex", "/work/app").unwrap();
        let stale = store.create("codex", "/work/app").unwrap();
        let live_dir = store.thread_dir(live.id).unwrap().unwrap();
        let stale_dir = store.thread_dir(stale.id).unwrap().unwrap();
        let unencoded_dir = live_dir.parent().unwrap().join("x-invalid");
        let _ = store.delete(stale.id).unwrap();
        std::fs::create_dir_all(&live_dir).unwrap();
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::create_dir_all(&unencoded_dir).unwrap();
        let db = Database::new(store);
        assert_eq!(db.sweep_thread_dirs().unwrap(), 1);
        assert!(live_dir.exists());
        assert!(!stale_dir.exists());
        assert!(unencoded_dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
