//! Changing a conversation that lives on a host. The host is told or asked
//! first, with the store released, and the store keeps its side afterwards, so
//! no round trip, tunnel set-up or timeout ever holds up the store.
use super::Connections;
use crate::session_groups::WorkItem;
use crate::store::{Recordings, RemoteSession, Store};
use crate::transcript::Transcript;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, MutexGuard};

pub struct RemoteSessions {
    store: Arc<Mutex<Store>>,
    connections: Option<Arc<Connections>>,
}

impl RemoteSessions {
    /// Talks to hosts through the app's shared connections.
    pub fn new(store: Arc<Mutex<Store>>) -> Self {
        Self {
            store,
            connections: None,
        }
    }

    pub fn with_connections(store: Arc<Mutex<Store>>, connections: Arc<Connections>) -> Self {
        Self {
            store,
            connections: Some(connections),
        }
    }

    fn store(&self) -> Result<MutexGuard<'_, Store>, String> {
        self.store
            .lock()
            .map_err(|_| "Native session store unavailable".into())
    }

    fn connections(&self) -> Result<Arc<Connections>, String> {
        match &self.connections {
            Some(connections) => Ok(connections.clone()),
            None => super::default_connections(),
        }
    }

    /// The binding of a conversation on a host, or `None` when the store alone
    /// owns it.
    fn binding(&self, id: i64) -> Result<Option<RemoteSession>, String> {
        let store = self.store()?;
        store.host_binding(id)
    }

    /// The conversation's transcript as the host has it now. A local
    /// conversation reads from the store.
    pub fn load(&self, id: i64) -> Result<Transcript, String> {
        let Some(remote) = self.binding(id)? else {
            return self.store()?.load(id);
        };
        let session = remote.session_id.as_deref().unwrap_or_default();
        let client = self.connections()?;
        let machine = remote.machine(&client)?;
        let mut snapshot = client.load_session(&machine.id, session)?;
        super::attachments::qualify_snapshot(
            &mut snapshot,
            &remote.project.environment_id,
            session,
        );
        Store::project_remote_history(&snapshot).map(|(history, _)| history)
    }

    /// Sends `patch` to the host's copy of a conversation bound to it, then
    /// lets `local` change the store's. Anything else is the store's alone.
    fn change(
        &self,
        id: i64,
        patch: Value,
        local: impl FnOnce(&Store) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(remote) = self.binding(id)? else {
            return local(&*self.store()?);
        };
        let client = self.connections()?;
        let machine = remote.machine(&client)?;
        let mut params = patch.clone();
        params["sessionId"] = json!(remote.session_id);
        params["projectId"] = json!(remote.project.project_id);
        client.request(&machine.id, "sessions.update", params)?;
        self.store()?.apply_remote_patch(id, &patch)
    }

    pub fn set_title(&self, id: i64, title: &str) -> Result<(), String> {
        self.change(id, json!({"title": title}), |store| store.title(id, title))
    }

    /// Renames only a conversation still titled `expected`; false when it is not.
    pub fn replace_title(&self, id: i64, expected: &str, title: &str) -> Result<bool, String> {
        let Some(remote) = self.binding(id)? else {
            return self.store()?.replace_title(id, expected, title);
        };
        if remote.summary.title != expected {
            return Ok(false);
        }
        self.set_title(id, title)?;
        Ok(true)
    }

    pub fn set_archived(&self, id: i64, archived: bool) -> Result<(), String> {
        self.change(id, json!({"archived": archived}), |store| {
            store.set_archived(id, archived)
        })
    }

    pub fn set_pinned(&self, ids: &[i64], pinned: bool) -> Result<(), String> {
        let (hosted, others): (Vec<_>, Vec<_>) = {
            let store = self.store()?;
            let mut hosted = Vec::new();
            let mut others = Vec::new();
            for &id in ids {
                match store.host_binding(id)? {
                    Some(_) => hosted.push(id),
                    None => others.push(id),
                }
            }
            (hosted, others)
        };
        if !others.is_empty() {
            self.store()?.set_pinned(&others, pinned)?;
        }
        for id in hosted {
            self.change(id, json!({"pinned": pinned}), |_| Ok(()))?;
        }
        Ok(())
    }

    pub fn set_work_item(&self, id: i64, item: Option<&WorkItem>) -> Result<(), String> {
        self.change(id, json!({"linkedWorkItem": item}), |store| {
            store.set_work_item(id, item)
        })
    }

    /// Deletes the conversation on its host first, then here. Its recorded
    /// checkpoints are returned to be forgotten once nothing is held.
    pub fn delete(&self, id: i64) -> Result<Recordings, String> {
        let Some(remote) = self.binding(id)? else {
            return self.store()?.delete(id);
        };
        let client = self.connections()?;
        let machine = remote.machine(&client)?;
        client.request(
            &machine.id,
            "sessions.delete",
            json!({"sessionId": remote.session_id, "projectId": remote.project.project_id}),
        )?;
        self.store()?.delete_host_released(id)
    }
}

#[cfg(test)]
mod tests;
