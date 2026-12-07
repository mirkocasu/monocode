//! Host-owned sessions keep only their desktop identity and command receipts here.
//! Transcripts remain on the host and use the same lossless block projection as
//! desktop conversations; no remote row is inserted into the local session table.
use super::{shared, Session, Store};
use crate::{
    agent::{Settings, TurnInfo},
    provider::Kind,
    remote::{Connections, Machine},
    transcript::Transcript,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

const PROJECTS: &str = "remote-projects.v2";
/// What a store method says when asked to do alone what needs the host too:
/// conversations bound to a host change through `RemoteSessions`.
pub const HOST_OWNED: &str =
    "This conversation lives on another machine and changes through its host.";
pub(super) const SESSIONS: &str = "remote-sessions.v1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteProject {
    pub key: String,
    pub environment_id: String,
    pub project_id: String,
    pub cwd: String,
}

/// Local bytes needed to retry the same journaled attachment references.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteUpload {
    pub command_id: String,
    pub id: String,
    pub path: std::path::PathBuf,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteSession {
    pub summary: Session,
    pub project: RemoteProject,
    pub session_id: Option<String>,
    /// Recorded before dispatch, and removed only after a definite receipt.
    #[serde(default)]
    pub outbox: Vec<Value>,
    #[serde(default)]
    pub uploads: Vec<RemoteUpload>,
    /// Definite host rejections retain the original text for explicit recovery.
    #[serde(default)]
    pub rejected: Option<Value>,
    /// Last full host snapshot, used to reconcile changes from other desktops.
    #[serde(default)]
    pub configuration: Option<Value>,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub needs_input: bool,
    /// An app launch whose first turn the host has not confirmed yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<RemoteLaunch>,
}

/// An app launch's first turn, owed to the host until a receipt confirms it.
/// It is the launch's one durable record: whoever sends it reads it under the
/// session's operation lock, so a launch is sent, confirmed or given up once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteLaunch {
    pub text: String,
    /// Send the prompt (`true`) or save it as a host draft.
    pub send: bool,
    /// When the launch was recorded (ms); its start deadline counts from here.
    pub at: u64,
    /// The first turn's command ID, once it is journaled in the outbox.
    #[serde(default)]
    pub command: Option<String>,
    /// A request carrying its commands may have reached the host, so giving
    /// up cannot claim that nothing ran.
    #[serde(default)]
    pub offered: bool,
}
/// A conversation a host listed, as the store now holds it.
pub struct Registered {
    pub summary: Session,
    pub running: bool,
    pub needs_input: bool,
}

/// The persisted identity of the remote conversation `id`, as
/// `Store::persisted_session_id` names it.
fn remote_persisted(id: i64, remote: &RemoteSession) -> (i64, String) {
    (
        id,
        format!(
            "remote:{}:{}",
            remote.project.environment_id,
            remote.session_id.as_deref().unwrap_or(&id.to_string())
        ),
    )
}

/// Remote conversations as of one state of the databases.
pub(super) struct RemoteIndex {
    stamp: [i64; 4],
    /// The bindings the store saved.
    stored: BTreeMap<i64, RemoteSession>,
    /// Those and the desktop's legacy remote tabs, under their canonical ids.
    all: BTreeMap<i64, RemoteSession>,
    /// Every id either holds.
    ids: HashSet<i64>,
}

impl RemoteSession {
    pub fn machine(&self, client: &Connections) -> Result<Machine, String> {
        client
            .list()?
            .into_iter()
            .find(|machine| machine.environment_id == self.project.environment_id)
            .ok_or_else(|| {
                "Machine is no longer connected. Reconnect in Settings → Connections.".into()
            })
    }
    /// The host's current snapshot, with attachment paths qualified. A
    /// conversation that has not sent its first turn has none yet.
    pub fn host_snapshot(&self, client: &Connections) -> Result<Option<Value>, String> {
        let Some(id) = self.session_id.as_deref() else {
            return Ok(None);
        };
        let machine = self.machine(client)?;
        let mut snapshot = client.load_session(&machine.id, id)?;
        crate::remote::attachments::qualify_snapshot(
            &mut snapshot,
            &self.project.environment_id,
            id,
        );
        Ok(Some(snapshot))
    }
}
fn host_settings(project: &RemoteProject, host: &Value) -> Settings {
    let mut settings = Settings {
        model: host["model"].as_str().map(str::to_owned),
        access: crate::agent::AccessMode::from_id(
            host["runtimeMode"].as_str().unwrap_or("supervised"),
        ),
        ..Default::default()
    };
    let kind = host["harness"]
        .as_str()
        .map_or(Kind::Unknown, Kind::from_id);
    settings.set_controls(
        kind,
        host.get("modelSettings")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default(),
    );
    settings.effort = crate::remote::protocol::wire_effort(kind, &settings.model_settings);
    if let Some(cwd) = host["cwd"].as_str().filter(|cwd| *cwd != project.cwd) {
        settings.worktree_cwd = Some(crate::util::paths::remote_path(
            &project.environment_id,
            cwd,
        ));
    }
    settings
}

fn adopt_host_configuration(settings: &mut Settings, host: Settings) {
    settings.model = host.model;
    settings.access = host.access;
    settings.model_settings = host.model_settings;
    settings.effort = host.effort;
    settings.fast = host.fast;
    settings.service_tier = host.service_tier;
    settings.thinking = host.thinking;
    settings.worktree_cwd = host.worktree_cwd;
    settings.revision = settings.revision.saturating_add(1);
}

impl Store {
    pub fn remote_projects(&self) -> Result<BTreeMap<String, RemoteProject>, String> {
        self.remote_projects_with(self.setting(PROJECTS)?)
    }
    /// The desktop's remote projects with `saved`, the native ones, over them.
    fn remote_projects_with(
        &self,
        saved: Option<String>,
    ) -> Result<BTreeMap<String, RemoteProject>, String> {
        let mut projects: BTreeMap<String, RemoteProject> = self
            .desktop_preferences()
            .get(crate::desktop_preferences::keys::REMOTE_PROJECTS_V2)
            .map(|raw| {
                serde_json::from_str(raw)
                    .map_err(|e| format!("Cannot read desktop remote projects: {e}"))
            })
            .unwrap_or_else(|| Ok(BTreeMap::new()))?;
        if let Some(raw) = saved {
            projects.extend(
                serde_json::from_str::<BTreeMap<String, RemoteProject>>(&raw)
                    .map_err(|e| format!("Cannot read remote projects: {e}"))?,
            );
        }
        Ok(projects)
    }
    pub fn remember_remote_project(
        &self,
        environment_id: &str,
        project: &Value,
    ) -> Result<RemoteProject, String> {
        let cwd = project["cwd"]
            .as_str()
            .ok_or("Host project has no directory")?;
        let id = project["id"]
            .as_str()
            .ok_or("Host project has no identity")?;
        let remote = RemoteProject {
            key: crate::util::paths::remote_path(
                environment_id,
                cwd.replace('\\', "/").trim_end_matches('/'),
            ),
            environment_id: environment_id.into(),
            project_id: id.into(),
            cwd: cwd.into(),
        };
        self.update_setting(PROJECTS, |raw| {
            let mut projects = self.remote_projects_with(raw)?;
            projects.insert(remote.key.clone(), remote.clone());
            serde_json::to_string(&projects).map_err(|e| e.to_string())
        })?;
        Ok(remote)
    }
    fn decode_remote_sessions(raw: Option<String>) -> Result<BTreeMap<i64, RemoteSession>, String> {
        raw.map(|raw| {
            serde_json::from_str(&raw).map_err(|e| format!("Cannot read remote sessions: {e}"))
        })
        .unwrap_or_else(|| Ok(BTreeMap::new()))
    }
    /// What the two databases have seen of writes, by this store or another.
    fn remote_stamp(&self) -> Result<[i64; 4], String> {
        let version = |conn: &rusqlite::Connection| {
            conn.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                .map_err(|e| e.to_string())
        };
        let (main, sidecar) = (&self.conn, self.native_db());
        Ok([
            version(main)?,
            main.total_changes() as i64,
            version(sidecar)?,
            sidecar.total_changes() as i64,
        ])
    }
    /// The remote conversations as they stand, rebuilt only after a write to
    /// either database. Legacy tabs cost a scan of the desktop's preferences each.
    fn remote_index(&self) -> Result<Arc<RemoteIndex>, String> {
        let stamp = self.remote_stamp()?;
        if let Some(index) = self
            .shared
            .remote_index
            .borrow()
            .as_ref()
            .filter(|index| index.stamp == stamp)
        {
            return Ok(index.clone());
        }
        let stored = Self::decode_remote_sessions(self.setting(SESSIONS)?)?;
        let all = self.merge_remote_sessions(&stored)?;
        let ids = stored.keys().chain(all.keys()).copied().collect();
        self.shared
            .read_cache
            .set_remote_persisted(all.iter().map(|(&id, remote)| remote_persisted(id, remote)));
        let index = Arc::new(RemoteIndex {
            stamp,
            stored,
            all,
            ids,
        });
        *self.shared.remote_index.borrow_mut() = Some(index.clone());
        #[cfg(test)]
        self.shared
            .remote_index_builds
            .set(self.shared.remote_index_builds.get() + 1);
        Ok(index)
    }
    fn merge_remote_sessions(
        &self,
        stored: &BTreeMap<i64, RemoteSession>,
    ) -> Result<BTreeMap<i64, RemoteSession>, String> {
        let hidden = self.hidden_legacy_remote_sessions()?;
        let mut sessions = self.legacy_remote_sessions()?;
        sessions.retain(|id, _| !hidden.contains(id));
        for (id, saved) in stored {
            let mut saved = saved.clone();
            let canonical = saved
                .session_id
                .as_ref()
                .and_then(|host| {
                    sessions.values().find(|legacy| {
                        legacy.summary.id >= 0
                            && legacy.project.environment_id == saved.project.environment_id
                            && legacy.session_id.as_ref() == Some(host)
                    })
                })
                .map(|legacy| legacy.summary.id)
                .unwrap_or(*id);
            saved.summary.id = canonical;
            sessions.insert(canonical, saved);
        }
        Ok(sessions)
    }
    /// Runs `change` on the bindings as they stand inside one sidecar
    /// transaction, and saves them if it changed them, so a binding another
    /// process saved meanwhile is never overwritten.
    fn update_remote_sessions<T>(
        &self,
        change: impl FnOnce(&mut BTreeMap<i64, RemoteSession>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut result = None;
        self.update_setting(SESSIONS, |raw| {
            let stored = Self::decode_remote_sessions(raw.clone())?;
            let mut sessions = self.merge_remote_sessions(&stored)?;
            let before = sessions.clone();
            result = Some(change(&mut sessions)?);
            if sessions == before {
                return Ok(raw.unwrap_or_else(|| "{}".into()));
            }
            serde_json::to_string(&sessions).map_err(|e| e.to_string())
        })?;
        result.ok_or_else(|| "Remote sessions were not updated".into())
    }
    /// Whether `id` names a remote conversation, without reading it.
    pub(super) fn is_remote_id(&self, id: i64) -> Result<bool, String> {
        Ok(self.remote_index()?.ids.contains(&id))
    }
    /// Every remote conversation's summary.
    pub(super) fn remote_summaries(&self) -> Result<Vec<(i64, Session)>, String> {
        Ok(self
            .remote_index()?
            .all
            .iter()
            .map(|(id, remote)| (*id, remote.summary.clone()))
            .collect())
    }
    /// The ids of the conversations of one remote project.
    pub fn remote_session_ids(&self, project_key: &str) -> Result<HashSet<i64>, String> {
        Ok(self
            .remote_index()?
            .all
            .iter()
            .filter(|(_, remote)| remote.summary.cwd == project_key)
            .map(|(id, _)| *id)
            .collect())
    }
    pub(super) fn remote_sessions(&self) -> Result<BTreeMap<i64, RemoteSession>, String> {
        Ok(self.remote_index()?.all.clone())
    }
    pub(super) fn stored_remote_session_ids(&self) -> Result<Vec<i64>, String> {
        Ok(self.remote_index()?.stored.keys().copied().collect())
    }
    pub fn remote_session(&self, id: i64) -> Result<Option<RemoteSession>, String> {
        let index = self.remote_index()?;
        if !index.ids.contains(&id) {
            return Ok(None);
        }
        if let Some(remote) = index.stored.get(&id) {
            if remote
                .rejected
                .as_ref()
                .is_some_and(|recovery| recovery["legacyRecovery"] == true)
            {
                // Re-check immutable source preferences on a subsequent store
                // open after the original app has completed recovery.
                if let Some(legacy) = self.legacy_remote_session(id)? {
                    return Ok(Some(legacy));
                }
            }
            return Ok(Some(remote.clone()));
        }
        if let Some(legacy) = self.legacy_remote_session(id)?.filter(|_| id >= 0) {
            if let Some(mut saved) = legacy
                .session_id
                .as_ref()
                .and_then(|host| {
                    index.stored.values().find(|saved| {
                        saved.project.environment_id == legacy.project.environment_id
                            && saved.session_id.as_ref() == Some(host)
                    })
                })
                .cloned()
            {
                saved.summary.id = id;
                return Ok(Some(saved));
            }
            return Ok(Some(legacy));
        }
        Ok(None)
    }
    pub fn save_remote_session(&self, session: &RemoteSession) -> Result<(), String> {
        self.claim_legacy_remote_commands(session)?;
        self.update_setting(SESSIONS, |raw| {
            let mut sessions = Self::decode_remote_sessions(raw)?;
            if session.summary.id >= 0 && session.session_id.is_some() {
                sessions.retain(|id, existing| {
                    *id == session.summary.id
                        || existing.project.environment_id != session.project.environment_id
                        || existing.session_id != session.session_id
                });
            }
            sessions.insert(session.summary.id, session.clone());
            serde_json::to_string(&sessions).map_err(|e| e.to_string())
        })?;
        if session.summary.id < 0 {
            self.shared
                .read_cache
                .add_remote_persisted([remote_persisted(session.summary.id, session)]);
        }
        Ok(())
    }
    /// Reconcile only after a complete, successful host session listing. Draft
    /// desktop handles and commands awaiting receipts survive external deletion.
    pub fn prune_remote_sessions(
        &self,
        project: &RemoteProject,
        live_host_ids: &std::collections::HashSet<String>,
    ) -> Result<(), String> {
        let deleted = |sessions: &BTreeMap<i64, RemoteSession>| -> Vec<i64> {
            sessions
                .iter()
                .filter(|(_, remote)| {
                    remote.project.environment_id == project.environment_id
                        && remote.project.project_id == project.project_id
                        && remote
                            .session_id
                            .as_ref()
                            .is_some_and(|id| !live_host_ids.contains(id))
                        && remote.outbox.is_empty()
                        && remote.uploads.is_empty()
                })
                .map(|(id, _)| *id)
                .collect()
        };
        if deleted(&self.remote_index()?.all).is_empty() {
            return Ok(());
        }
        self.update_remote_sessions(|sessions| {
            let deleted = deleted(sessions);
            for id in &deleted {
                sessions.remove(id);
            }
            self.hide_legacy_remote_sessions(deleted)
        })
    }

    pub fn register_remote_summary(
        &self,
        project: &RemoteProject,
        value: &Value,
    ) -> Result<Session, String> {
        let mut registered =
            self.register_remote_summaries(project, std::slice::from_ref(value))?;
        registered
            .pop()
            .map(|registered| registered.summary)
            .ok_or_else(|| "Remote session identity is missing".into())
    }
    /// Registers what a host listed for `project`. The index is read once and
    /// written once, and only when something in it changed.
    pub fn register_remote_summaries(
        &self,
        project: &RemoteProject,
        values: &[Value],
    ) -> Result<Vec<Registered>, String> {
        let register = |sessions: &mut BTreeMap<i64, RemoteSession>| {
            let mut known = HashMap::new();
            for remote in sessions.values() {
                if let Some(host) = &remote.session_id {
                    known
                        .entry((remote.project.environment_id.clone(), host.clone()))
                        .or_insert(remote.summary.id);
                }
            }
            let mut adopted = Vec::new();
            let registered = values
                .iter()
                .map(|value| self.register_in(sessions, &mut known, &mut adopted, project, value))
                .collect::<Result<Vec<_>, String>>()?;
            Ok::<_, String>((registered, adopted))
        };
        let mut sessions = self.remote_sessions()?;
        let before = sessions.clone();
        let (registered, adopted) = register(&mut sessions)?;
        if sessions == before && adopted.is_empty() {
            return Ok(registered);
        }
        let mut names = Vec::new();
        let registered = self.update_remote_sessions(|sessions| {
            let (registered, adopted) = register(sessions)?;
            for (id, settings) in &adopted {
                self.save_agent_settings(*id, settings)?;
            }
            names = registered
                .iter()
                .filter_map(|entry| {
                    let id = entry.summary.id;
                    Some(remote_persisted(id, sessions.get(&id)?))
                })
                .collect();
            Ok(registered)
        })?;
        self.shared.read_cache.add_remote_persisted(names);
        Ok(registered)
    }
    /// Puts what the host listed in `value` into `sessions`, and the settings
    /// it brings that are the desktop's to take into `adopted`.
    fn register_in(
        &self,
        sessions: &mut BTreeMap<i64, RemoteSession>,
        known: &mut HashMap<(String, String), i64>,
        adopted: &mut Vec<(i64, Settings)>,
        project: &RemoteProject,
        value: &Value,
    ) -> Result<Registered, String> {
        let host = value.get("session").unwrap_or(value);
        let host_id = host["id"]
            .as_str()
            .ok_or("Host session identity is missing")?;
        let key = (project.environment_id.clone(), host_id.to_owned());
        let id = known.get(&key).copied().unwrap_or_else(|| {
            -shared::handle(&format!("remote:{}:{host_id}", project.environment_id))
        });
        known.insert(key, id);
        let prior = sessions.remove(&id);
        let summary = Session {
            id,
            title: host["title"].as_str().unwrap_or("Remote session").into(),
            provider: host["harness"]
                .as_str()
                .unwrap_or(Kind::Unknown.id())
                .into(),
            cwd: project.key.clone(),
            provider_id: host["providerSessionId"].as_str().map(str::to_owned),
            has_messages: host
                .get("blocks")
                .and_then(Value::as_array)
                .is_none_or(|b| !b.is_empty()),
            updated_at: value["updatedAt"].as_u64().unwrap_or(0),
            archived: value["archived"].as_bool().unwrap_or(false),
            pinned: value["pinned"].as_bool().unwrap_or(false),
            work_item: host
                .get("linkedWorkItem")
                .filter(|v| !v.is_null())
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
        };
        let imported = host_settings(project, host);
        let full_snapshot = value.get("session").is_some_and(Value::is_object);
        let configuration = if full_snapshot {
            Some(crate::remote::protocol::settings_configuration(
                &summary.provider,
                &imported,
            ))
        } else {
            prior
                .as_ref()
                .and_then(|remote| remote.configuration.clone())
        };
        let existing = self.agent_settings(id)?;
        let mut settings_to_save = None;
        match existing {
            None => settings_to_save = Some(imported),
            Some(mut settings) if full_snapshot => {
                let pending = prior
                    .as_ref()
                    .is_some_and(|remote| !remote.outbox.is_empty() || !remote.uploads.is_empty());
                let local =
                    crate::remote::protocol::settings_configuration(&summary.provider, &settings);
                let unchanged = prior
                    .as_ref()
                    .and_then(|remote| remote.configuration.as_ref())
                    .map_or(settings.revision == 0, |baseline| baseline == &local);
                if !pending
                    && unchanged
                    && (configuration.as_ref() != Some(&local)
                        || settings.worktree_cwd != imported.worktree_cwd)
                {
                    adopt_host_configuration(&mut settings, imported);
                    settings_to_save = Some(settings);
                }
            }
            _ => {}
        }
        adopted.extend(settings_to_save.map(|settings| (id, settings)));
        let remote = RemoteSession {
            summary: summary.clone(),
            project: project.clone(),
            session_id: Some(host_id.into()),
            outbox: prior.as_ref().map(|r| r.outbox.clone()).unwrap_or_default(),
            uploads: prior
                .as_ref()
                .map(|r| r.uploads.clone())
                .unwrap_or_default(),
            rejected: prior.as_ref().and_then(|remote| remote.rejected.clone()),
            launch: prior.as_ref().and_then(|remote| remote.launch.clone()),
            configuration,
            running: value["status"] == "running",
            needs_input: host["needsInput"] == true
                || host["pendingQuestion"].is_object()
                || host["blocks"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        b["approval"].is_object()
                            && b["approval"].get("decided").is_none_or(Value::is_null)
                    })
                }),
        };
        let (running, needs_input) = (remote.running, remote.needs_input);
        sessions.insert(id, remote);
        Ok(Registered {
            summary,
            running,
            needs_input,
        })
    }
    /// A host snapshot as the desktop shows it: attachments named by the
    /// machine they live on, blocks as transcript rows. The snapshot itself
    /// is left as the host sent it.
    pub fn project_remote_snapshot(
        snapshot: &Value,
        environment: &str,
        session_id: Option<&str>,
    ) -> Result<(Transcript, HashMap<usize, TurnInfo>), String> {
        let mut projected = snapshot.clone();
        if let Some(session_id) = session_id {
            crate::remote::attachments::qualify_snapshot(&mut projected, environment, session_id);
        }
        Self::project_remote_history(&projected)
    }
    pub fn project_remote_history(
        snapshot: &Value,
    ) -> Result<(Transcript, HashMap<usize, TurnInfo>), String> {
        let blocks = snapshot["session"]["blocks"]
            .as_array()
            .ok_or("Host transcript is missing")?;
        let blocks: Vec<_> = blocks
            .iter()
            .cloned()
            .map(|mut block| {
                if block["role"] == "plan" {
                    block["nativeRemotePlan"] = Value::Bool(true);
                }
                block
            })
            .collect();
        Ok((
            Transcript {
                rows: shared::blocks::project(&blocks)?,
            },
            shared::project_turns(&blocks)?,
        ))
    }
    /// The binding of a conversation that lives on a host, or `None` for a
    /// local one and for a remote draft the host has not heard of yet.
    pub fn host_binding(&self, id: i64) -> Result<Option<RemoteSession>, String> {
        Ok(self
            .remote_session(id)?
            .filter(|remote| remote.session_id.is_some()))
    }
    /// What the desktop keeps of a change to a host conversation. The host is
    /// told first, by `RemoteSessions`, so that no round trip holds the store.
    pub fn apply_remote_patch(&self, id: i64, patch: &Value) -> Result<(), String> {
        let mut remote = self
            .remote_session(id)?
            .ok_or("Remote session no longer exists")?;
        if let Some(title) = patch["title"].as_str() {
            remote.summary.title = title.into();
        }
        if let Some(archived) = patch["archived"].as_bool() {
            remote.summary.archived = archived;
        }
        if let Some(pinned) = patch["pinned"].as_bool() {
            remote.summary.pinned = pinned;
        }
        if let Some(item) = patch.get("linkedWorkItem") {
            remote.summary.work_item = serde_json::from_value(item.clone()).ok();
        }
        self.save_remote_session(&remote)
    }
    /// The store's side of a change to a remote conversation. Only one the host
    /// has not heard of is the store's to change; the rest go through
    /// `RemoteSessions`.
    pub(super) fn patch_unbound(&self, id: i64, patch: &Value) -> Result<(), String> {
        if self.host_binding(id)?.is_some() {
            return Err(HOST_OWNED.into());
        }
        self.apply_remote_patch(id, patch)
    }
    /// Forgets the desktop's side of a host conversation, once the host has
    /// deleted its own.
    pub(super) fn drop_remote_session(&self, id: i64) -> Result<(), String> {
        self.update_remote_sessions(|sessions| {
            sessions.remove(&id);
            self.hide_legacy_remote_sessions([id])
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn project(store: &Store, environment: &str) -> RemoteProject {
        store
            .remember_remote_project(environment, &json!({"id":"project","cwd":"/host/repo"}))
            .unwrap()
    }
    fn snapshot(id: &str) -> Value {
        json!({"projectId":"project","revision":4,"status":"idle","updatedAt":20,
            "session":{"id":id,"harness":"codex","title":"Host conversation","model":"codex:live-model",
                "runtimeMode":"auto","modelSettings":{"reasoningEffort":"high"},"cwd":"/host/repo/worktree",
                "blocks":[{"id":"prompt","role":"user","text":"hello"}]}})
    }

    #[test]
    fn a_host_session_without_a_harness_is_an_unknown_provider_not_codex() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        let both = json!({"effort":"low","reasoningEffort":"xhigh"});
        let unnamed = host_settings(&project, &json!({"modelSettings":both}));
        assert_eq!(unnamed.effort.as_deref(), Some("low"));
        let codex = host_settings(&project, &json!({"harness":"codex","modelSettings":both}));
        assert_eq!(codex.effort.as_deref(), Some("xhigh"));
        let summary = store
            .register_remote_summary(&project, &json!({"id":"a","title":"A","updatedAt":1}))
            .unwrap();
        assert_eq!(Kind::from_id(&summary.provider), Kind::Unknown);
        assert_eq!(
            Kind::from_id(&store.sessions().unwrap()[0].provider),
            Kind::Unknown
        );
    }

    #[test]
    fn remote_metadata_and_original_outbox_survive_restart_without_local_sessions_or_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native.db");
        let store = Store::open(&path).unwrap();
        let project = project(&store, "env");
        let summary = store.create("codex", &project.key).unwrap();
        assert!(summary.id < 0);
        let mut binding = store.remote_session(summary.id).unwrap().unwrap();
        binding.outbox = vec![
            json!({"type":"create","commandId":"original-create"}),
            json!({"type":"send","commandId":"original-send","text":"keep me"}),
        ];
        binding.uploads = vec![RemoteUpload {
            command_id: "original-send".into(),
            id: uuid::Uuid::new_v4().to_string(),
            path: dir.path().join("photo.png"),
            size: 3,
        }];
        store.save_remote_session(&binding).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let restored = store.remote_session(summary.id).unwrap().unwrap();
        assert_eq!(restored.outbox, binding.outbox);
        assert_eq!(restored.uploads[0].id, binding.uploads[0].id);
        assert_eq!(store.sessions().unwrap()[0].id, summary.id);
        let count: i64 = store
            .conn
            .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    fn listed(id: &str, title: &str) -> Value {
        json!({"id":id,"harness":"codex","title":title,"updatedAt":20})
    }

    #[test]
    fn the_remote_index_is_rebuilt_only_after_a_write() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        let summary = store
            .register_remote_summary(&project, &listed("a", "A"))
            .unwrap();
        let builds = |store: &Store| store.shared.remote_index_builds.get();
        store.remote_session(summary.id).unwrap().unwrap();
        let after_first = builds(&store);
        for _ in 0..5 {
            store.remote_session(summary.id).unwrap().unwrap();
            assert!(store.is_remote_id(summary.id).unwrap());
            store.sessions().unwrap();
        }
        assert_eq!(builds(&store), after_first);
        store
            .register_remote_summary(&project, &listed("b", "B"))
            .unwrap();
        store.sessions().unwrap();
        assert_eq!(builds(&store), after_first + 1);
    }

    #[test]
    fn a_registered_remote_session_resolves_from_the_read_cache_at_once() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        let cache = store.read_cache().clone();
        let [a, b] = ["a", "b"].map(|id| {
            store
                .register_remote_summary(&project, &listed(id, id))
                .unwrap()
                .id
        });
        assert_eq!(cache.persisted_session_id(a).unwrap(), "remote:env:a");
        assert_eq!(cache.persisted_session_id(b).unwrap(), "remote:env:b");
        assert_eq!(
            cache.persisted_session_id(a),
            Some(store.persisted_session_id(a).unwrap())
        );

        let draft = RemoteSession {
            summary: Session {
                id: -42,
                ..store.remote_session(a).unwrap().unwrap().summary
            },
            session_id: None,
            ..store.remote_session(a).unwrap().unwrap()
        };
        store.save_remote_session(&draft).unwrap();
        assert_eq!(cache.persisted_session_id(-42).unwrap(), "remote:env:-42");
    }

    #[test]
    fn an_unknown_session_is_refused_without_reading_anything_else() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        assert!(store.remote_session(-77).unwrap().is_none());
        assert!(!store.is_remote_id(-77).unwrap());
    }

    #[test]
    fn registering_what_the_store_already_holds_writes_nothing() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        let values = [listed("a", "A"), listed("b", "B")];
        let first = store.register_remote_summaries(&project, &values).unwrap();
        assert_eq!(first.len(), 2);
        let stamp = store.remote_stamp().unwrap();
        let again = store.register_remote_summaries(&project, &values).unwrap();
        assert_eq!(store.remote_stamp().unwrap(), stamp, "no write");
        assert_eq!(
            again.iter().map(|r| r.summary.id).collect::<Vec<_>>(),
            first.iter().map(|r| r.summary.id).collect::<Vec<_>>()
        );
        let renamed = [listed("a", "Renamed"), listed("b", "B")];
        let changed = store.register_remote_summaries(&project, &renamed).unwrap();
        assert_eq!(changed[0].summary.title, "Renamed");
        assert_ne!(store.remote_stamp().unwrap(), stamp);
    }

    #[test]
    fn pruning_with_nothing_to_remove_writes_nothing() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        store
            .register_remote_summary(&project, &listed("a", "A"))
            .unwrap();
        let stamp = store.remote_stamp().unwrap();
        store
            .prune_remote_sessions(&project, &["a".to_string()].into_iter().collect())
            .unwrap();
        assert_eq!(store.remote_stamp().unwrap(), stamp);
        store
            .prune_remote_sessions(&project, &std::collections::HashSet::new())
            .unwrap();
        assert!(store.remote_session_ids(&project.key).unwrap().is_empty());
    }

    #[test]
    fn a_projects_session_ids_leave_out_other_projects() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        let other = store
            .remember_remote_project("env", &json!({"id":"other","cwd":"/host/else"}))
            .unwrap();
        let a = store
            .register_remote_summary(&project, &listed("a", "A"))
            .unwrap();
        store
            .register_remote_summary(&other, &listed("z", "Z"))
            .unwrap();
        let ids = store.remote_session_ids(&project.key).unwrap();
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), vec![a.id]);
    }

    #[test]
    fn two_processes_binding_remote_sessions_keep_each_others_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native.db");
        let one = Store::open(&path).unwrap();
        let two = Store::open(&path).unwrap();
        let project = project(&one, "env");
        let first = one.create("codex", &project.key).unwrap();
        let second = two.create("codex", &project.key).unwrap();
        assert_ne!(first.id, second.id);
        let mut binding = one.remote_session(first.id).unwrap().unwrap();
        binding.session_id = Some("host-one".into());
        one.save_remote_session(&binding).unwrap();
        for store in [&one, &two] {
            assert!(store.remote_session(first.id).unwrap().is_some());
            assert!(store.remote_session(second.id).unwrap().is_some());
        }
    }

    #[test]
    fn two_processes_registering_and_pruning_at_once_keep_each_others_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native.db");
        let start = Arc::new(std::sync::Barrier::new(2));
        let writers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let store = Store::open(&path).unwrap();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    let project = store
                        .remember_remote_project(
                            "env",
                            &json!({"id":name,"cwd":format!("/{name}")}),
                        )
                        .unwrap();
                    for i in 0..30 {
                        let host = format!("{name}{i}");
                        store
                            .register_remote_summary(&project, &listed(&host, &host))
                            .unwrap();
                        store
                            .prune_remote_sessions(&project, &HashSet::from([host]))
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let store = Store::open(&path).unwrap();
        let hosts: HashSet<_> = store
            .remote_sessions()
            .unwrap()
            .into_values()
            .filter_map(|remote| remote.session_id)
            .collect();
        assert_eq!(hosts, HashSet::from(["a29".into(), "b29".into()]));
        assert_eq!(store.remote_projects().unwrap().len(), 2);
    }

    #[test]
    fn host_refresh_preserves_selected_handle_pending_commands_and_unsent_settings() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        let summary = store.create("codex", &project.key).unwrap();
        let mut binding = store.remote_session(summary.id).unwrap().unwrap();
        binding.session_id = Some("host-session".into());
        binding
            .outbox
            .push(json!({"type":"send","commandId":"pending","text":"unsent"}));
        store.save_remote_session(&binding).unwrap();
        let settings = Settings {
            model: Some("codex:unsent-choice".into()),
            revision: 7,
            ..Default::default()
        };
        store.save_agent_settings(summary.id, &settings).unwrap();
        let refreshed = store
            .register_remote_summary(&project, &snapshot("host-session"))
            .unwrap();
        assert_eq!(refreshed.id, summary.id);
        assert_eq!(
            store.remote_session(summary.id).unwrap().unwrap().outbox,
            binding.outbox
        );
        assert_eq!(
            store.agent_settings(summary.id).unwrap().unwrap().model,
            settings.model
        );
        assert_eq!(store.sessions().unwrap().len(), 1);
    }

    #[test]
    fn imported_host_handles_are_scoped_to_environment_and_use_remote_worktree_paths() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let one = project(&store, "one");
        let two = project(&store, "two");
        let first = store
            .register_remote_summary(&one, &snapshot("same-host-id"))
            .unwrap();
        let second = store
            .register_remote_summary(&two, &snapshot("same-host-id"))
            .unwrap();
        assert_ne!(first.id, second.id);
        let settings = store.agent_settings(first.id).unwrap().unwrap();
        assert_eq!(
            settings.worktree_cwd.as_deref(),
            Some("remote://one/host/repo/worktree")
        );
        assert_eq!(settings.access, crate::agent::AccessMode::Auto);
        assert_eq!(settings.model_settings["reasoningEffort"], "high");
    }

    #[test]
    fn resolved_approval_strings_do_not_keep_needs_input_set() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        for decision in [
            Value::Null,
            json!("allow"),
            json!("deny"),
            json!("cancelled"),
        ] {
            let mut value = snapshot("session");
            value["session"]["blocks"] =
                json!([{"id":"tool","role":"tool","approval":{"requestId":3,"decided":decision}}]);
            let summary = store.register_remote_summary(&project, &value).unwrap();
            assert_eq!(
                store
                    .remote_session(summary.id)
                    .unwrap()
                    .unwrap()
                    .needs_input,
                decision.is_null()
            );
        }
    }

    #[test]
    fn pruning_external_deletions_keeps_pending_and_unbound_sessions() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store, "env");
        let blank = store.create("codex", &project.key).unwrap();
        let gone = store
            .register_remote_summary(&project, &snapshot("gone"))
            .unwrap();
        let pending = store
            .register_remote_summary(&project, &snapshot("pending"))
            .unwrap();
        let mut binding = store.remote_session(pending.id).unwrap().unwrap();
        binding.outbox.push(json!({"commandId":"keep-original"}));
        store.save_remote_session(&binding).unwrap();
        let present = store
            .register_remote_summary(&project, &snapshot("present"))
            .unwrap();
        let other = self::project(&store, "other-env");
        let elsewhere = store
            .register_remote_summary(&other, &snapshot("gone"))
            .unwrap();
        store
            .prune_remote_sessions(
                &project,
                &std::collections::HashSet::from(["present".into()]),
            )
            .unwrap();
        assert!(store.remote_session(gone.id).unwrap().is_none());
        for id in [blank.id, pending.id, present.id, elsewhere.id] {
            assert!(store.remote_session(id).unwrap().is_some());
        }
    }

    #[test]
    fn windows_project_keys_normalize_trailing_separators_and_find_legacy_unc_keys() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = store
            .remember_remote_project("env", &json!({"id":"project","cwd":r"C:\repo\"}))
            .unwrap();
        assert_eq!(project.key, "remote://env/C:/repo");
        let legacy = RemoteProject {
            key: "remote://env/server/share/repo".into(),
            environment_id: "env".into(),
            project_id: "unc".into(),
            cwd: r"\\server\share\repo".into(),
        };
        store
            .save_setting(
                PROJECTS,
                &serde_json::to_string(&BTreeMap::from([(legacy.key.clone(), legacy)])).unwrap(),
            )
            .unwrap();
        assert!(store
            .create("codex", "remote://env//server/share/repo")
            .is_ok());
    }
}

#[cfg(test)]
mod configuration_tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    fn host(model: &str, settings: Value) -> Value {
        json!({"projectId":"project","revision":3,"status":"idle","updatedAt":1,"session":{
            "id":"host-session","harness":"claude","title":"Host","model":model,"runtimeMode":"auto",
            "modelSettings":settings,"cwd":"/host/repo","blocks":[]}})
    }
    fn project(store: &Store) -> RemoteProject {
        store
            .remember_remote_project("env", &json!({"id":"project","cwd":"/host/repo"}))
            .unwrap()
    }
    #[test]
    fn imported_common_controls_match_host_instead_of_overwriting_fast_and_effort() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store);
        let value = host(
            "claude:opus",
            json!({"fast":"true","effort":"max","thinking":"true","context":"1m"}),
        );
        let summary = store.register_remote_summary(&project, &value).unwrap();
        let settings = store.agent_settings(summary.id).unwrap().unwrap();
        assert!(settings.fast);
        assert_eq!(settings.effort.as_deref(), Some("max"));
        assert_eq!(settings.thinking, Some(true));
        let wire = crate::remote::protocol::wire_model_settings("claude", &settings);
        assert_eq!(wire["fast"], "true");
        assert_eq!(wire["effort"], "max");
        assert_eq!(wire["context"], "1m");
    }
    #[test]
    fn external_host_configuration_updates_unmodified_native_settings_and_revision() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store);
        let first = host("claude:sonnet", json!({}));
        let summary = store.register_remote_summary(&project, &first).unwrap();
        let revision = store.agent_settings(summary.id).unwrap().unwrap().revision;
        let mut next = host("claude:opus", json!({"fast":"true","effort":"high"}));
        next["session"]["runtimeMode"] = json!("full-access");
        store.register_remote_summary(&project, &next).unwrap();
        let settings = store.agent_settings(summary.id).unwrap().unwrap();
        assert_eq!(settings.model.as_deref(), Some("claude:opus"));
        assert!(settings.fast);
        assert_eq!(settings.access, crate::agent::AccessMode::FullAccess);
        assert!(settings.revision > revision);
        // Summary listings omit modelSettings and must not erase the baseline.
        let before = store
            .remote_session(summary.id)
            .unwrap()
            .unwrap()
            .configuration;
        store.register_remote_summary(&project,&json!({"id":"host-session","harness":"claude","title":"Listed","model":"claude:opus","runtimeMode":"full-access","updatedAt":10})).unwrap();
        assert_eq!(
            store
                .remote_session(summary.id)
                .unwrap()
                .unwrap()
                .configuration,
            before
        );
        assert!(store.agent_settings(summary.id).unwrap().unwrap().fast);
    }
    #[test]
    fn unsent_override_survives_host_changes_then_external_updates_resume_after_acceptance() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let project = project(&store);
        let summary = store
            .register_remote_summary(&project, &host("claude:sonnet", json!({})))
            .unwrap();
        let mut local = store.agent_settings(summary.id).unwrap().unwrap();
        local.model = Some("claude:local-choice".into());
        local.revision += 1;
        store.save_agent_settings(summary.id, &local).unwrap();
        store
            .register_remote_summary(
                &project,
                &host("claude:external-choice", json!({"effort":"high"})),
            )
            .unwrap();
        assert_eq!(
            store.agent_settings(summary.id).unwrap().unwrap().model,
            local.model
        );
        let accepted = crate::remote::protocol::wire_model_settings("claude", &local);
        store
            .register_remote_summary(&project, &host("claude:local-choice", json!(accepted)))
            .unwrap();
        store
            .register_remote_summary(
                &project,
                &host("claude:next-external", json!({"effort":"max"})),
            )
            .unwrap();
        assert_eq!(
            store
                .agent_settings(summary.id)
                .unwrap()
                .unwrap()
                .model
                .as_deref(),
            Some("claude:next-external")
        );
    }
}
