//! Lock-free-for-UI in-memory mirror of store facts needed on the main thread
//! (session id mappings, edit-recovery guards, and notes for prompt mentions).
use crate::notes::{inject_prompt, slugs_in_text, Note};
use std::collections::HashMap;
use std::sync::RwLock;

#[derive(Default)]
struct Ids {
    persisted: HashMap<i64, String>,
    handles: HashMap<String, i64>,
    remote_persisted: HashMap<i64, String>,
}

/// `revision` counts the changes made through the cache, so a list read from
/// the database before one of them cannot replace what it left.
#[derive(Default)]
struct Notes {
    list: Option<Vec<Note>>,
    revision: u64,
}

#[derive(Default)]
pub struct ReadCache {
    ids: RwLock<Ids>,
    edit_recovery: RwLock<HashMap<i64, Option<String>>>,
    notes: RwLock<Notes>,
}

impl ReadCache {
    pub fn register_id(&self, handle: i64, persisted: &str) {
        let mut ids = self.ids.write().unwrap_or_else(|e| e.into_inner());
        ids.persisted.insert(handle, persisted.to_owned());
        ids.handles.insert(persisted.to_owned(), handle);
    }

    pub fn forget_id(&self, handle: i64, persisted: &str) {
        let mut ids = self.ids.write().unwrap_or_else(|e| e.into_inner());
        ids.persisted.remove(&handle);
        ids.handles.remove(persisted);
        ids.remote_persisted.remove(&handle);
        drop(ids);
        self.edit_recovery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle);
    }

    pub fn set_remote_persisted(&self, entries: impl IntoIterator<Item = (i64, String)>) {
        let mut ids = self.ids.write().unwrap_or_else(|e| e.into_inner());
        ids.remote_persisted.clear();
        ids.remote_persisted.extend(entries);
    }

    pub fn add_remote_persisted(&self, entries: impl IntoIterator<Item = (i64, String)>) {
        self.ids
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remote_persisted
            .extend(entries);
    }

    pub fn persisted_session_id(&self, id: i64) -> Option<String> {
        let ids = self.ids.read().unwrap_or_else(|e| e.into_inner());
        if id < 0 {
            if let Some(remote) = ids.remote_persisted.get(&id) {
                return Some(remote.clone());
            }
        }
        ids.persisted.get(&id).cloned()
    }

    pub fn resolve_existing_session_id(&self, persisted: &str) -> Option<i64> {
        self.ids
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .handles
            .get(persisted)
            .copied()
    }

    pub fn resolve_session_id(&self, raw: &str) -> Result<i64, String> {
        if let Some(id) = self.resolve_existing_session_id(raw) {
            return Ok(id);
        }
        raw.parse::<i64>().map_err(|_| "Unknown session ID".into())
    }

    pub fn edit_recovery_reason(&self, id: i64) -> Option<String> {
        self.edit_recovery
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .and_then(|reason| reason.clone())
    }

    pub fn set_edit_recovery(&self, id: i64, reason: Option<String>) {
        self.edit_recovery
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, reason);
    }

    pub fn set_all_edit_recovery(&self, reasons: HashMap<i64, Option<String>>) {
        *self
            .edit_recovery
            .write()
            .unwrap_or_else(|e| e.into_inner()) = reasons;
    }

    /// The revision to pass to `set_notes` along with a list read from the
    /// database after this call.
    pub fn notes_revision(&self) -> u64 {
        self.notes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }

    /// Replaces the notes with a list read at `revision`, unless a note was
    /// saved or deleted since, whose change that list may not include.
    pub fn set_notes(&self, notes: Vec<Note>, revision: u64) {
        let mut guard = self.notes.write().unwrap_or_else(|e| e.into_inner());
        if guard.revision == revision {
            guard.list = Some(notes);
        }
    }

    pub fn upsert_note(&self, note: Note) {
        let mut guard = self.notes.write().unwrap_or_else(|e| e.into_inner());
        guard.revision += 1;
        let notes = guard.list.get_or_insert_with(Vec::new);
        notes.retain(|existing| existing.id != note.id);
        notes.push(note);
        notes.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
    }

    pub fn remove_note(&self, id: &str) {
        let mut guard = self.notes.write().unwrap_or_else(|e| e.into_inner());
        guard.revision += 1;
        if let Some(notes) = guard.list.as_mut() {
            notes.retain(|existing| existing.id != id);
        }
    }

    pub fn apply_notes_to_turn(&self, text: &str) -> Option<String> {
        let slugs = slugs_in_text(text);
        if slugs.is_empty() {
            return Some(text.into());
        }
        let guard = self.notes.read().unwrap_or_else(|e| e.into_inner());
        let notes = guard.list.as_ref()?;
        let picked = slugs
            .iter()
            .filter_map(|slug| notes.iter().find(|note| &note.slug == slug).cloned())
            .collect::<Vec<_>>();
        Some(inject_prompt(text, &picked))
    }
}
