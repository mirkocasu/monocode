//! Session storage. Desktop launches use Monocode's existing schema directly.
mod app_access;
mod composer_draft;
pub use composer_draft::{sent_from as composer_sent_from, ComposerText, ComposerWrite};
mod contributions;
mod desktop_contract;
mod managed_sessions;
mod monos;
mod notes;
pub use notes::{copy_note_image, note_image_path};
mod read_cache;
pub use read_cache::ReadCache;
mod remote;
mod remote_legacy;
pub use app_access::{AppConversation, REMOTE_READ_TIMEOUT};
pub use remote::{
    Registered, RemoteLaunch, RemoteProject, RemoteSession, RemoteUpload, HOST_OWNED,
};
pub(crate) use shared::handle as desktop_session_handle;
mod session_edits;
mod session_metadata;
mod sessions;
pub use session_metadata::{MobileSessionMetadata, SessionSidebarMetadata};
mod session_preview;
pub use session_preview::SessionPreviewData;
mod edit;
mod follow_ups;
mod in_flight;
pub use in_flight::{InFlight, Interrupted, TURN_INTERRUPTED};
pub mod keys;
mod shared;
mod side_threads;
mod thread_files;
pub use crate::catalog::native_model;
pub use crate::desktop_preferences::monocode_database;
use crate::transcript::{Row, Transcript};
pub use edit::EditSnapshot;
use rusqlite::Connection;
pub use shared::{HistoryPage, OpenedConversation, PAGE_TURNS};
pub use side_threads::DesktopSideThread;
use std::path::Path;
pub use thread_files::{thread_folder_session_id, threads_root_for};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Session {
    pub id: i64,
    pub title: String,
    pub provider: String,
    pub cwd: String,
    pub provider_id: Option<String>,
    pub has_messages: bool,
    /// Unix milliseconds; zero means an older session has no recorded time.
    pub updated_at: u64,
    pub archived: bool,
    pub pinned: bool,
    pub work_item: Option<crate::session_groups::WorkItem>,
}

impl Session {
    /// Takes what `host` changed since `before` and keeps every field the
    /// host has not touched, so an edit made here that the host has not yet
    /// echoed is not undone by its next listing.
    pub fn take_host_changes(&mut self, before: &Session, host: &Session) {
        macro_rules! take {
            ($($field:ident),*) => {
                $(if host.$field != before.$field {
                    self.$field = host.$field.clone();
                })*
            };
        }
        take!(
            title,
            provider,
            cwd,
            provider_id,
            has_messages,
            updated_at,
            archived,
            pinned,
            work_item
        );
    }
}

/// A session's pending or delivered reminder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reminder {
    pub session_id: i64,
    /// Unix milliseconds.
    pub due_at: u64,
    pub fired_at: Option<u64>,
}

/// The checkpoint recordings of a deleted session. Forgetting them runs Git
/// and waits for any turn that is capturing in the same repository, so the
/// store's lock must be released first.
#[must_use = "forget the recordings after releasing the store"]
pub struct Recordings(Vec<String>);

impl Recordings {
    pub fn forget(self) {
        if let Some(checkpoints) = crate::checkpoint::store() {
            self.forget_in(checkpoints);
        }
    }
    pub(crate) fn forget_in(self, checkpoints: &crate::checkpoint::Store) {
        for name in &self.0 {
            if let Err(error) = checkpoints.forget(name) {
                eprintln!("Could not forget the checkpoints of session {name}: {error}");
            }
        }
    }
}

static NEXT_STORE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct Store {
    conn: Connection,
    contribution_cache_id: u64,
    path: std::path::PathBuf,
    shared: shared::Shared,
    composer_draft_signal: composer_draft::Signal,
}
impl Store {
    pub fn database_path(&self) -> &Path {
        &self.path
    }
    pub fn automations(&mut self) -> Result<crate::automations::Service<'_>, String> {
        let _ = self.writer()?;
        self.ensure_once("automations", || {
            crate::automations::ensure_tables(&self.conn).map_err(|e| e.to_string())
        })?;
        Ok(crate::automations::Service::on(&mut self.conn))
    }
    pub fn data_dir(&self) -> Option<&Path> {
        (self.path != Path::new(":memory:"))
            .then(|| self.path.parent())
            .flatten()
    }
    pub fn agent_settings(&self, id: i64) -> Result<Option<crate::agent::Settings>, String> {
        let remote = id < 0 || self.is_remote_id(id)?;
        if remote {
            if let Some(raw) = self.setting(&keys::remote_agent(id))? {
                return serde_json::from_str(&raw)
                    .map(Some)
                    .map_err(|e| format!("Cannot read remote settings: {e}"));
            }
            if id < 0 {
                return Ok(None);
            }
        }
        let mut settings = self.read_agent(id)?;
        if remote {
            if let Some(settings) = settings.as_mut() {
                if settings.worktree_cwd.is_none() {
                    settings.worktree_cwd = self.legacy_remote_worktree(id)?;
                }
            }
        }
        Ok(settings)
    }
    /// What each finished turn of a local conversation recorded about itself.
    /// A remote host keeps its own, so there is none to read here.
    pub fn turn_receipts(&self, id: i64) -> Result<crate::agent::TurnReceipts, String> {
        if id < 0 || self.is_remote_id(id)? {
            return Ok(Default::default());
        }
        self.read_turn_receipts(id)
    }
    /// Adds receipts to the history they describe, without touching the
    /// session's settings.
    pub fn save_turn_receipts(
        &self,
        id: i64,
        receipts: &crate::agent::TurnReceipts,
    ) -> Result<(), String> {
        if id < 0 || self.is_remote_id(id)? {
            return Ok(());
        }
        self.save_turns(id, receipts)
    }
    /// The receipts of a local conversation, and whether its history opened
    /// Operator access, which only imported desktop conversations record
    /// nowhere else. Both come from one read of the history.
    pub fn history_record(&self, id: i64) -> Result<(crate::agent::TurnReceipts, bool), String> {
        if id < 0 || self.is_remote_id(id)? {
            return Ok(Default::default());
        }
        self.read_history_record(id)
    }
    pub fn save_context_usage(&self, id: i64, usage: &crate::context::Usage) -> Result<(), String> {
        // Usage is advisory; a schema without its columns must not fail a turn.
        self.patch_available(
            id,
            &[
                ("context_used", serde_json::json!(usage.used)),
                ("context_window", serde_json::json!(usage.window)),
            ],
        )?;
        // The desktop schema has no column for the cache lifetime; keep it
        // in native metadata so a reopened chat keeps its countdown.
        if !self.is_remote_id(id)? {
            if let Some(ttl) = usage.cache_ttl_ms {
                let key = format!("cache-ttl:{id}");
                let value = ttl.to_string();
                if self.setting(&key)?.as_deref() != Some(value.as_str()) {
                    self.save_setting(&key, &value)?;
                }
            }
        }
        Ok(())
    }
    pub fn notes(&self) -> Result<Vec<crate::response::Note>, String> {
        Ok(self
            .list_notes()?
            .into_iter()
            .map(|note| {
                let source_session = self.note_source_session(&note).unwrap_or(0);
                crate::response::Note {
                    id: crate::response::Note::number_of(&note.id),
                    title: note.title,
                    body: note.body,
                    tags: note.tags,
                    source_session,
                    source_cwd: note.source_cwd.unwrap_or_default(),
                }
            })
            .collect())
    }
    pub fn save_agent_settings(
        &self,
        id: i64,
        settings: &crate::agent::Settings,
    ) -> Result<(), String> {
        if id < 0 || self.is_remote_id(id)? {
            return self.save_setting(
                &keys::remote_agent(id),
                &serde_json::to_string(settings).map_err(|e| e.to_string())?,
            );
        }
        self.save_agent(id, settings)
    }
    pub fn configure_agent(
        &self,
        id: i64,
        provider: &str,
        settings: &crate::agent::Settings,
    ) -> Result<(), String> {
        if self
            .agent_settings(id)?
            .is_some_and(|saved| saved.revision > settings.revision)
        {
            return Ok(());
        }
        self.change_provider(id, provider)?;
        self.save_agent_settings(id, settings)
    }
    pub fn change_provider(&self, id: i64, provider: &str) -> Result<(), String> {
        if let Some(mut remote) = self.remote_session(id)? {
            if remote.summary.provider != provider {
                // The host fixes the harness at creation.
                if remote.session_id.is_some() {
                    return Err("Start a new remote conversation to change provider".into());
                }
                remote.summary.provider = provider.into();
                self.save_remote_session(&remote)?;
            }
            return Ok(());
        }
        self.change_local_provider(id, provider)
    }
    pub fn save_ui_state(&self, state: &str) -> Result<(), String> {
        self.save_setting("workspace", state)
    }
    /// What was left unsent in a thread's composer, restored when it reopens.
    pub fn composer_draft(
        &self,
        session: i64,
    ) -> Result<Option<crate::follow_up::Message>, String> {
        self.setting(&keys::composer_draft(session))?
            .filter(|raw| !raw.is_empty())
            .map(|raw| serde_json::from_str(&raw).map_err(|e| e.to_string()))
            .transpose()
    }
    /// `None` clears it once the composer is empty again. Returns the draft's
    /// new revision, which a paired phone writes against (0 once cleared).
    pub fn save_composer_draft(
        &self,
        session: i64,
        draft: Option<&crate::follow_up::Message>,
    ) -> Result<u64, String> {
        let rev = match draft {
            Some(_) => composer_draft::next_rev(self.composer_text(session)?.rev),
            None => 0,
        };
        let value = draft
            .map(|draft| composer_draft::row(draft, rev))
            .transpose()?
            .unwrap_or_default();
        self.save_setting(&keys::composer_draft(session), &value)?;
        self.composer_draft_signal.notify(session);
        Ok(rev)
    }
    /// Sessions with unsent composer text, for the sidebar's Draft mark.
    pub fn composer_draft_sessions(&self) -> Result<std::collections::HashSet<i64>, String> {
        Ok(self
            .settings_with_prefix(keys::COMPOSER_DRAFT)?
            .into_iter()
            .filter(|(_, raw)| !raw.is_empty())
            .map(|(id, _)| id)
            .collect())
    }
    /// Each session another one started through the app CLI, and its caller.
    pub fn started_links(&self) -> Result<std::collections::HashMap<i64, i64>, String> {
        let mut links = self.derived_started_links()?;
        let saved: std::collections::HashMap<_, _> = self
            .settings_with_prefix(keys::STARTED_BY)?
            .into_iter()
            .map(|(child, value)| Ok((child, value.trim().parse().map_err(|_| "Invalid caller")?)))
            .collect::<Result<_, String>>()?;
        links.extend(saved);
        Ok(links)
    }
    pub fn save_started_link(&self, child: i64, caller: i64) -> Result<(), String> {
        self.save_setting(&keys::started_by(child), &caller.to_string())
    }
    pub fn orchestration_summaries(
        &self,
    ) -> Result<std::collections::HashMap<i64, crate::orchestration::Summary>, String> {
        Ok(self
            .settings_with_prefix(keys::ORCHESTRATION)?
            .into_iter()
            .filter_map(|(lead, value)| Some((lead, serde_json::from_str(&value).ok()?)))
            .collect())
    }
    pub fn save_orchestration_summary(
        &self,
        lead: i64,
        summary: &crate::orchestration::Summary,
    ) -> Result<(), String> {
        let value = serde_json::to_string(summary).map_err(|e| e.to_string())?;
        self.save_setting(&keys::orchestration(lead), &value)
    }
    /// The cursor for the turns before `load`'s rows, when a Mono's history
    /// is paged rather than loaded whole.
    pub fn history_before(&self, session: i64) -> Result<Option<i64>, String> {
        if self.is_remote_id(session)? {
            return Ok(None);
        }
        self.history_cursor(session)
    }
    pub fn open_conversation(
        &self,
        id: i64,
        include_edits: bool,
    ) -> Result<OpenedConversation, String> {
        if let Some(remote) = self.remote_session(id)? {
            return match remote.session_id {
                Some(_) => Err(HOST_OWNED.into()),
                None => {
                    let mut settings = self.agent_settings(id)?;
                    if let Some(settings) = settings.as_mut() {
                        settings.operator_enabled = false;
                    }
                    Ok(OpenedConversation {
                        transcript: Transcript::default(),
                        settings,
                        receipts: Default::default(),
                        context: None,
                        follow_ups: self.follow_ups(id)?,
                        before: None,
                        edits: Vec::new(),
                    })
                }
            };
        }
        self.open_conversation_local(id, include_edits)
    }
    pub fn load(&self, session: i64) -> Result<Transcript, String> {
        if let Some(remote) = self.remote_session(session)? {
            return match remote.session_id {
                Some(_) => Err(HOST_OWNED.into()),
                None => Ok(Transcript::default()),
            };
        }
        self.load_local(session)
    }
    pub fn write_rows(&self, session: i64, start: usize, rows: &[Row]) -> Result<(), String> {
        if self.is_remote_id(session)? {
            return Err("Remote transcripts are owned by the host".into());
        }
        self.write_local_rows(session, start, rows)
    }
    /// Archiving preserves the transcript, provider context and configuration.
    pub fn set_archived(&self, id: i64, archived: bool) -> Result<(), String> {
        if self.is_remote_id(id)? {
            return self.patch_unbound(id, &serde_json::json!({"archived": archived}));
        }
        self.patch(id, &[("archived", serde_json::json!(archived))])
    }
    pub fn set_pinned(&self, ids: &[i64], pinned: bool) -> Result<(), String> {
        let any_remote = ids
            .iter()
            .map(|id| self.remote_session(*id).map(|remote| remote.is_some()))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .any(|remote| remote);
        if any_remote {
            for id in ids {
                if self.is_remote_id(*id)? {
                    self.patch_unbound(*id, &serde_json::json!({"pinned": pinned}))?;
                } else {
                    self.set_pinned(&[*id], pinned)?;
                }
            }
            return Ok(());
        }
        self.pin_sessions(ids, pinned)
    }
    pub fn set_work_item(
        &self,
        id: i64,
        item: Option<&crate::session_groups::WorkItem>,
    ) -> Result<(), String> {
        if self.is_remote_id(id)? {
            return self.patch_unbound(id, &serde_json::json!({"linkedWorkItem": item}));
        }
        self.patch(
            id,
            &[(
                "linked_work_item_json",
                item.map(shared::encode)
                    .transpose()?
                    .map(serde_json::Value::String)
                    .unwrap_or(serde_json::Value::Null),
            )],
        )
    }
    pub fn save_groups(
        &self,
        cwd: &str,
        groups: &crate::session_groups::Groups,
    ) -> Result<(), String> {
        self.save_setting(&format!("groups:{cwd}"), &shared::encode(groups)?)
    }
    /// Marks due, undelivered reminders delivered and returns them, once.
    pub fn take_due_reminders(&self, now: u64) -> Result<Vec<Reminder>, String> {
        let due: Vec<_> = self
            .reminders()?
            .into_iter()
            .filter(|r| r.due_at <= now && r.fired_at.is_none())
            .collect();
        self.fire_reminders(&due, now)
    }
    /// Every name under which a stored session's checkpoints are recorded.
    pub fn recording_names(&self) -> Result<std::collections::HashSet<String>, String> {
        let mut query = shared::sql(self.conn.prepare("SELECT id FROM sessions"))?;
        let mut names = std::collections::HashSet::new();
        for id in shared::sql(query.query_map([], |r| r.get::<_, String>(0)))? {
            let id = shared::sql(id)?;
            names.insert(shared::handle(&id).to_string());
            names.insert(id);
        }
        Ok(names)
    }
    /// Deletes the conversation for good, with everything it owns: its
    /// settings, reminder, queued-message copies and folder. Its recorded
    /// checkpoints are returned, to be forgotten once the store is released.
    pub fn delete(&self, id: i64) -> Result<Recordings, String> {
        self.delete_after(id, false)
    }
    /// `delete` for a conversation whose host has already deleted its own.
    pub fn delete_host_released(&self, id: i64) -> Result<Recordings, String> {
        self.delete_after(id, true)
    }
    fn delete_after(&self, id: i64, host_released: bool) -> Result<Recordings, String> {
        // Resolve the names first; the persisted id is gone after deletion.
        let persisted = self.persisted_session_id(id).ok();
        let dir = self.thread_dir(id).ok().flatten();
        self.delete_rows(id, host_released)?;
        self.forget_session_keys(id)?;
        thread_files::remove_dir(dir);
        if let Some(data_dir) = self.data_dir() {
            let _ = std::fs::remove_dir_all(crate::follow_up::composer_messages_dir(data_dir, id));
        }
        // A recording is named by the UI handle or by the desktop id.
        Ok(Recordings(
            [Some(id.to_string()), persisted]
                .into_iter()
                .flatten()
                .collect(),
        ))
    }
    fn delete_rows(&self, id: i64, host_released: bool) -> Result<(), String> {
        if self.is_remote_id(id)? {
            if !host_released && self.host_binding(id)?.is_some() {
                return Err(HOST_OWNED.into());
            }
            return self.drop_remote_session(id);
        }
        self.delete_local(id)
    }
    pub fn provider_id(&self, id: i64, provider_id: &str) -> Result<(), String> {
        self.patch(
            id,
            &[("provider_session_id", serde_json::json!(provider_id))],
        )
    }
    pub fn reset_provider_id(&self, id: i64) -> Result<(), String> {
        self.patch(id, &[("provider_session_id", serde_json::Value::Null)])
    }
    pub fn title(&self, id: i64, title: &str) -> Result<(), String> {
        if self.is_remote_id(id)? {
            return self.patch_unbound(id, &serde_json::json!({"title": title}));
        }
        self.patch(id, &[("title", serde_json::json!(title))])
    }
}

#[cfg(test)]
mod tests {
    use crate::transcript::Role;
    #[test]
    fn a_host_listing_changes_only_what_the_host_changed() {
        let store = super::Store::open(std::path::Path::new(":memory:")).unwrap();
        let before = store.create("codex", "/project").unwrap();
        let mut local = before.clone();
        local.pinned = true;
        local.title = "Named here".into();
        let mut host = before.clone();
        host.updated_at = 900;
        host.title = "Named by the host".into();
        local.take_host_changes(&before, &host);
        assert!(local.pinned, "the host never said anything about the pin");
        assert_eq!(local.title, "Named by the host");
        assert_eq!(local.updated_at, 900);
        let again = host.clone();
        local.title = "Renamed again here".into();
        local.take_host_changes(&host, &again);
        assert_eq!(local.title, "Renamed again here");
    }
    #[test]
    fn removed_worktree_keeps_history_and_requires_reattachment() {
        let store = super::Store::open(std::path::Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project-worktrees/feature").unwrap();
        let settings = crate::agent::Settings {
            worktree_cwd: Some("/project-worktrees/feature".into()),
            ..Default::default()
        };
        store.save_agent_settings(session.id, &settings).unwrap();
        store
            .provider_id(session.id, "old-provider-thread")
            .unwrap();
        store
            .write_rows(
                session.id,
                0,
                &[crate::transcript::Row {
                    role: Role::User,
                    text: "Keep my conversation".into(),
                    first: true,
                    sent_at: None,
                    action: None,
                }],
            )
            .unwrap();
        let detached = store
            .detach_worktree("/project-worktrees/feature", "/project")
            .unwrap();
        assert_eq!(detached.len(), 1);
        assert_eq!(detached[0].0.cwd, "/project");
        assert!(detached[0].0.provider_id.is_none());
        assert!(detached[0].1.worktree_removed);
        assert_eq!(
            store.load(session.id).unwrap().rows[0].text,
            "Keep my conversation"
        );
        assert!(
            store
                .agent_settings(session.id)
                .unwrap()
                .unwrap()
                .worktree_removed
        );
    }

    #[test]
    fn workspace_membership_reads_main_and_worktree_sessions_without_loading_history() {
        let store = super::Store::open(std::path::Path::new(":memory:")).unwrap();
        let main = store.create("codex", "/project").unwrap();
        let feature = store.create("claude", "/project").unwrap();
        let corrupt = store.create("codex", "/project").unwrap();
        store
            .save_agent_settings(
                feature.id,
                &crate::agent::Settings {
                    worktree_cwd: Some("/project-feature".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .save_setting(&keys::agent(corrupt.id), "invalid json")
            .unwrap();
        let scopes = store.session_worktrees().unwrap();
        assert_eq!(scopes.len(), 3);
        assert_eq!(scopes[&main.id], None);
        assert_eq!(scopes[&feature.id].as_deref(), Some("/project-feature"));
        assert_eq!(scopes[&corrupt.id], None);
    }

    use super::*;
    #[test]
    fn archive_and_activity_time_survive_restart_without_changing_history() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("native.db");
        let store = Store::open(&path).unwrap();
        let session = store.create("codex", "/project").unwrap();
        assert!(session.updated_at > 0);
        store
            .conn
            .execute(
                "UPDATE sessions SET updated_at=1 WHERE id=?1",
                [store.persisted_session_id(session.id).unwrap()],
            )
            .unwrap();
        let rows = vec![Row {
            role: Role::User,
            text: "Keep this conversation".into(),
            first: true,
            sent_at: None,
            action: None,
        }];
        store.write_rows(session.id, 0, &rows).unwrap();
        store.provider_id(session.id, "resume-this-thread").unwrap();
        let updated_at = store.sessions().unwrap()[0].updated_at;
        assert!(updated_at > 1);
        store.set_archived(session.id, true).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let saved = &store.sessions().unwrap()[0];
        assert!(saved.archived);
        assert_eq!(
            saved.updated_at, updated_at,
            "archiving does not make an old session look new"
        );
        assert_eq!(saved.provider_id.as_deref(), Some("resume-this-thread"));
        assert_eq!(store.load(session.id).unwrap().rows, rows);
        store.set_archived(session.id, false).unwrap();
        assert!(!store.sessions().unwrap()[0].archived);
    }
    #[test]
    fn started_links_and_orchestration_summaries_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sqlite3");
        let store = Store::open(&path).unwrap();
        let lead = store.create("codex", "/p").unwrap().id;
        let child = store.create("codex", "/p").unwrap().id;
        store.save_started_link(child, lead).unwrap();
        let summary = crate::orchestration::Summary {
            tasks: vec![crate::orchestration::SummaryTask {
                session: Some(child),
                title: "Tests".into(),
                provider: "codex".into(),
                model: None,
                status: "running".into(),
            }],
            live: true,
        };
        store.save_orchestration_summary(lead, &summary).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.started_links().unwrap()[&child], lead);
        assert_eq!(store.orchestration_summaries().unwrap()[&lead], summary);
        assert_eq!(summary.tasks[0].label(&summary, false), "Working");
    }
    #[test]
    fn pins_links_groups_and_reminders_survive_restart_and_delete_clears_them() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("native.db");
        let store = Store::open(&path).unwrap();
        let keep = store.create("codex", "/project").unwrap();
        let gone = store.create("claude", "/project").unwrap();
        store.set_pinned(&[keep.id], true).unwrap();
        let item =
            crate::session_groups::parse_github_work_item("https://github.com/acme/app/pull/9")
                .unwrap();
        store.set_work_item(keep.id, Some(&item)).unwrap();
        let mut groups = crate::session_groups::Groups::default();
        groups.create_folder(&[keep.id, gone.id], "f".into());
        groups.pinned_collapsed = true;
        store.save_groups("/project", &groups).unwrap();
        store.set_reminders(&[keep.id, gone.id], 100).unwrap();
        store.set_reminders(&[keep.id], 200).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let saved = store
            .sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == keep.id)
            .unwrap();
        assert!(saved.pinned);
        assert_eq!(saved.work_item, Some(item));
        assert_eq!(store.groups("/project").unwrap(), groups);
        assert_eq!(store.groups("/other").unwrap(), Default::default());
        let due = store.take_due_reminders(150).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].session_id, gone.id);
        assert!(
            store.take_due_reminders(150).unwrap().is_empty(),
            "delivered once"
        );
        store.clear_reminders(&[keep.id], Some(100)).unwrap();
        assert_eq!(
            store.reminders().unwrap().len(),
            2,
            "a stale time clears nothing"
        );
        store.delete(gone.id).unwrap().forget();
        assert_eq!(store.reminders().unwrap().len(), 1);
        assert!(store.sessions().unwrap().iter().all(|s| s.id != gone.id));
        assert!(store.load(gone.id).is_err());
        store.clear_reminders(&[keep.id], None).unwrap();
        assert!(store.reminders().unwrap().is_empty());
        store.set_work_item(keep.id, None).unwrap();
        store.set_pinned(&[keep.id], false).unwrap();
        let saved = &store.sessions().unwrap()[0];
        assert!(!saved.pinned && saved.work_item.is_none());
    }
    #[test]
    fn send_times_survive_streaming_restart_and_queued_delivery() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("native.db");
        let store = Store::open(&path).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let sent_at = Some(1_700_000_000_000);
        let mut transcript = Transcript::default();
        transcript.begin(Role::User);
        transcript.rows[0].sent_at = sent_at;
        transcript.append(&"A long queued prompt. ".repeat(300));
        assert!(transcript.rows.len() > 1);
        assert!(transcript.rows[1..].iter().all(|r| r.sent_at.is_none()));
        let answer = transcript.begin(Role::Assistant);
        transcript.append("Starting");
        store.write_rows(session.id, 0, &transcript.rows).unwrap();
        let answer_time = transcript.rows[answer].sent_at;
        transcript.append(" and finished");
        store
            .write_rows(session.id, answer, &transcript.rows[answer..])
            .unwrap();
        let mut roster = crate::mono::Roster::default();
        let mono = roster.create(Vec::new()).id.clone();
        roster
            .get_mut(&mono)
            .unwrap()
            .outbox
            .push(crate::mono::Message {
                id: "queued".into(),
                text: "Tomorrow".into(),
                sent_at,
                internal: false,
                error: None,
                attachments: Vec::new(),
            });
        roster.save(&store).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let saved = store.load(session.id).unwrap();
        assert_eq!(saved.rows, transcript.rows);
        assert_eq!(saved.rows[answer].sent_at, answer_time);
        assert_eq!(
            crate::mono::Roster::load(&store).unwrap().monos[0].outbox[0].sent_at,
            sent_at
        );
        let legacy: Row =
            serde_json::from_str(r#"{"role":"user","text":"Old","first":true}"#).unwrap();
        assert_eq!(legacy.sent_at, None);
    }
    #[test]
    fn delayed_configuration_cannot_restore_an_old_model_or_provider() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/tmp").unwrap();
        let old = crate::agent::Settings {
            revision: 1,
            model: Some("first-model".into()),
            ..Default::default()
        };
        let current = crate::agent::Settings {
            revision: 2,
            model: Some("selected-model".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        store
            .configure_agent(session.id, "claude", &current)
            .unwrap();
        store.provider_id(session.id, "new-thread").unwrap();
        store.configure_agent(session.id, "codex", &old).unwrap();
        let saved = store.agent_settings(session.id).unwrap().unwrap();
        assert_eq!(saved.model, current.model);
        assert_eq!(saved.effort, current.effort);
        let session = store.sessions().unwrap().remove(0);
        assert_eq!(session.provider, "claude");
        assert_eq!(session.provider_id.as_deref(), Some("new-thread"));
    }
    #[test]
    fn wal_restart_preserves_partial_output_and_provider_context() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("native.db");
        let store = Store::open(&path).unwrap();
        let s = store.create("codex", "/tmp").unwrap();
        assert!(!s.has_messages);
        assert!(!store.sessions().unwrap()[0].has_messages);
        let mut t = Transcript::default();
        t.begin(Role::User);
        t.append("hello");
        t.begin(Role::Assistant);
        t.append("partial 🙂");
        store.write_rows(s.id, 0, &t.rows).unwrap();
        store.provider_id(s.id, "thread-1").unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert!(store.sessions().unwrap()[0].has_messages);
        assert_eq!(store.load(s.id).unwrap().rows, t.rows);
        assert_eq!(
            store.sessions().unwrap()[0].provider_id.as_deref(),
            Some("thread-1")
        );
    }
}
