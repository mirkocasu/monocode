//! Listing and creating sessions: the one place that merges desktop rows with
//! remote bindings and applies the sidebar's visibility rules.
use super::{
    shared::{db_int, parse, sql},
    RemoteSession, Session, Store,
};
use rusqlite::params;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Desktop app CLI requests name children `app-<caller>-<request>`.
/// Both parts can contain hyphens, so the longest existing caller wins.
pub(super) fn started_caller<'a>(id: &'a str, ids: &HashSet<String>) -> Option<&'a str> {
    let rest = id.strip_prefix("app-")?;
    rest.match_indices('-')
        .rev()
        .map(|(index, _)| &rest[..index])
        .find(|candidate| ids.contains(*candidate))
}

impl Store {
    pub fn sessions(&self) -> Result<Vec<Session>, String> {
        let hidden = self.hidden_legacy_remote_sessions()?;
        let mut sessions: BTreeMap<_, _> = self
            .local_sessions()?
            .into_iter()
            .filter(|summary| !hidden.contains(&summary.id))
            .map(|summary| (summary.id, summary))
            .collect();
        sessions.extend(self.remote_summaries()?);
        let mut sessions: Vec<_> = sessions.into_values().collect();
        sessions.sort_by_key(|s| (std::cmp::Reverse(s.updated_at), std::cmp::Reverse(s.id)));
        Ok(sessions)
    }
    pub fn create(&self, provider: &str, cwd: &str) -> Result<Session, String> {
        if !cwd.starts_with("remote://") {
            return self.local_create(provider, cwd);
        }
        let kind = crate::provider::Kind::parse(provider).ok_or("Unknown remote provider")?;
        let project = self
            .remote_projects()?
            .into_values()
            .find(|project| {
                project.key.trim_end_matches('/') == cwd.trim_end_matches('/')
                    || crate::util::paths::remote_path(
                        &project.environment_id,
                        project.cwd.replace('\\', "/").trim_end_matches('/'),
                    )
                    .trim_end_matches('/')
                        == cwd.trim_end_matches('/')
            })
            .ok_or("Open this folder on its machine again to restore its project identity")?;
        let id = -super::shared::handle(&format!("remote:blank:{}", uuid::Uuid::new_v4()));
        let summary = Session {
            id,
            title: format!("New {} session", kind.label()),
            provider: provider.into(),
            cwd: project.key.clone(),
            provider_id: None,
            has_messages: false,
            updated_at: crate::time::now_ms(),
            archived: false,
            pinned: false,
            work_item: None,
        };
        self.save_remote_session(&RemoteSession {
            summary: summary.clone(),
            project,
            session_id: None,
            outbox: vec![],
            uploads: vec![],
            rejected: None,
            configuration: None,
            running: false,
            needs_input: false,
        })?;
        Ok(summary)
    }
    /// One session, as `sessions()` lists it, without listing the others.
    pub fn session(&self, id: i64) -> Result<Option<Session>, String> {
        if let Some(remote) = self.remote_session(id)? {
            return Ok(Some(remote.summary));
        }
        if id < 0 || self.hidden_legacy_remote_sessions()?.contains(&id) {
            return Ok(None);
        }
        let Ok(original) = self.persisted_session_id(id) else {
            return Ok(None);
        };
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT {} FROM sessions WHERE id=?1 AND {}",
            self.session_columns(),
            self.visibility_filter()?
        )))?;
        let mut rows = sql(query.query([&original]))?;
        let Some(row) = sql(rows.next())? else {
            return Ok(None);
        };
        let (summary, hidden) = self.session_row(row)?;
        // A hidden launch shows only beside its caller, which needs the listing.
        if hidden {
            return Ok(self.local_sessions()?.into_iter().find(|s| s.id == id));
        }
        Ok(Some(summary))
    }
    /// Checks whether `id` is still configured for `(provider, account)` without
    /// scanning the full session table or decoding settings JSON.
    pub fn context_owner_matches(
        &self,
        id: i64,
        provider: &str,
        account: &str,
    ) -> Result<bool, String> {
        if id < 0 || self.is_remote_id(id)? {
            return Ok(self
                .agent_settings(id)?
                .is_some_and(|settings| settings.account.id == account)
                && self
                    .remote_session(id)?
                    .is_some_and(|remote| remote.summary.provider == provider));
        }
        let Ok(original) = self.persisted_session_id(id) else {
            return Ok(false);
        };
        let account_col = self.column_or("provider_account_id", "NULL");
        let row: Option<(String, Option<String>)> =
            sql(rusqlite::OptionalExtension::optional(self.conn.query_row(
                &format!("SELECT harness,{account_col} FROM sessions WHERE id=?1"),
                [&original],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )))?;
        Ok(row.is_some_and(|(saved_provider, saved_account)| {
            saved_provider == provider
                && saved_account.as_deref().unwrap_or(crate::accounts::DEFAULT) == account
        }))
    }
    /// Whether any visible session (local or remote) uses `path` as its working
    /// copy or cwd, without loading and sorting every session.
    pub fn has_session_in_path(&self, path: &str) -> Result<bool, String> {
        let hidden = self.hidden_legacy_remote_sessions()?;
        let worktree_col = self.column_or("worktree_cwd", "NULL");
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT id,cwd,{worktree_col} FROM sessions WHERE {}",
            self.visibility_filter()?
        )))?;
        let mut rows = sql(query.query([]))?;
        while let Some(row) = sql(rows.next())? {
            let original: String = sql(row.get(0))?;
            let id = self.register(&original)?;
            if hidden.contains(&id) {
                continue;
            }
            let cwd: String = sql(row.get(1))?;
            let worktree: Option<String> = sql(row.get(2))?;
            if crate::util::paths::is_equal_or_inside(worktree.as_deref().unwrap_or(&cwd), path) {
                return Ok(true);
            }
        }
        Ok(self
            .remote_sessions()?
            .values()
            .any(|remote| crate::util::paths::is_equal_or_inside(&remote.summary.cwd, path)))
    }
    /// Sessions linked to a work item, without loading unlinked sessions.
    pub fn linked_sessions(
        &self,
    ) -> Result<Vec<(i64, String, crate::session_groups::WorkItem)>, String> {
        let mut out = Vec::new();
        if self.has_column("linked_work_item_json") {
            let hidden = self.hidden_legacy_remote_sessions()?;
            let mut query = sql(self.conn.prepare(&format!(
                "SELECT id,title,linked_work_item_json FROM sessions WHERE linked_work_item_json IS NOT NULL AND {}",
                self.visibility_filter()?
            )))?;
            let mut rows = sql(query.query([]))?;
            while let Some(row) = sql(rows.next())? {
                let original: String = sql(row.get(0))?;
                let id = self.register(&original)?;
                if hidden.contains(&id) {
                    continue;
                }
                let title: String = sql(row.get(1))?;
                let raw: Option<String> = sql(row.get(2))?;
                if let Some(work) = raw.and_then(|r| parse(&r).ok()) {
                    out.push((id, title, work));
                }
            }
        }
        for (&id, remote) in &self.remote_sessions()? {
            if let Some(work) = remote.summary.work_item.clone() {
                out.push((id, remote.summary.title.clone(), work));
            }
        }
        Ok(out)
    }
    fn session_columns(&self) -> String {
        [
            "id",
            "title",
            "harness",
            "cwd",
            "provider_session_id",
            "updated_at",
        ]
        .into_iter()
        .map(str::to_string)
        .chain(
            [
                (
                    "has_user_message",
                    "CASE WHEN blocks_json!='[]' THEN 1 ELSE 0 END",
                ),
                ("archived", "0"),
                ("pinned", "0"),
                ("linked_work_item_json", "NULL"),
                ("sidebar_hidden", "0"),
            ]
            .into_iter()
            .map(|(name, default)| self.column_or(name, default)),
        )
        .collect::<Vec<_>>()
        .join(",")
    }
    /// Sessions that belong to the sidebar rather than to the inbox or an orchestration.
    fn visibility_filter(&self) -> Result<String, String> {
        let mut filters = vec!["1=1".to_string()];
        if self.has_column("inbox_ask") {
            filters.push("id NOT IN (SELECT id FROM sessions WHERE inbox_ask IS NOT NULL)".into());
        }
        if self.has_table("orchestration_workers")? {
            filters.push("id NOT IN (SELECT session_id FROM orchestration_workers)".into());
        }
        Ok(filters.join(" AND "))
    }
    /// A row of `session_columns`, and whether the sidebar hides it.
    fn session_row(&self, row: &rusqlite::Row) -> Result<(Session, bool), String> {
        let original: String = sql(row.get(0))?;
        Ok((
            Session {
                id: self.register(&original)?,
                title: sql(row.get(1))?,
                provider: sql(row.get(2))?,
                cwd: sql(row.get(3))?,
                provider_id: sql(row.get(4))?,
                updated_at: sql(row.get::<_, i64>(5))?.max(0) as u64,
                has_messages: sql(row.get(6))?,
                archived: sql(row.get(7))?,
                pinned: sql(row.get(8))?,
                work_item: sql(row.get::<_, Option<String>>(9))?.and_then(|raw| parse(&raw).ok()),
            },
            sql(row.get(10))?,
        ))
    }
    pub(super) fn local_sessions(&self) -> Result<Vec<Session>, String> {
        let columns = self.session_columns();
        let index = if sql(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='sessions_cwd_cover_idx')",[],|r|r.get::<_,bool>(0)))? {
            " INDEXED BY sessions_cwd_cover_idx"
        } else { "" };
        let mut query = sql(self.conn.prepare(&format!(
            "SELECT {columns} FROM sessions{index} WHERE {} ORDER BY updated_at DESC,id",
            self.visibility_filter()?
        )))?;
        let mut rows = sql(query.query([]))?;
        let mut result = Vec::new();
        let mut hidden = HashSet::new();
        let mut originals = HashMap::new();
        while let Some(row) = sql(rows.next())? {
            let original: String = sql(row.get(0))?;
            let (summary, is_hidden) = self.session_row(row)?;
            if is_hidden {
                hidden.insert(summary.id);
            }
            originals.insert(summary.id, original);
            result.push(summary);
        }
        // Keep the source sidebar's compatibility exception for hidden
        // /operator launches. A Mono's own hidden conversation cannot be a
        // listed caller. The UI also checks project/worktree and Mono scope.
        let shown: HashMap<_, _> = result
            .iter()
            .filter(|s| !hidden.contains(&s.id) && s.has_messages)
            .map(|s| (originals[&s.id].clone(), s.cwd.clone()))
            .collect();
        let shown_ids = shown.keys().cloned().collect();
        result.retain(|s| {
            !hidden.contains(&s.id)
                || started_caller(&originals[&s.id], &shown_ids)
                    .is_some_and(|caller| shown[caller] == s.cwd)
        });
        Ok(result)
    }
    pub(super) fn local_create(&self, provider: &str, cwd: &str) -> Result<Session, String> {
        self.create_named(provider, cwd, &uuid::Uuid::new_v4().to_string())
            .map(|(session, _)| session)
    }
    pub(super) fn create_named(
        &self,
        provider: &str,
        cwd: &str,
        original: &str,
    ) -> Result<(Session, bool), String> {
        let conn = self.writer()?;
        let label = crate::provider::Kind::parse(provider)
            .ok_or_else(|| format!("Unknown provider: {provider}"))?
            .label();
        let id = self.register(original)?;
        let exists: bool = sql(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [original],
            |row| row.get(0),
        ))?;
        if exists {
            let existing = self
                .local_sessions()?
                .into_iter()
                .find(|s| s.id == id)
                .ok_or("The session created by this request was removed")?;
            if existing.provider != provider
                || crate::util::paths::path_key(&existing.cwd) != crate::util::paths::path_key(cwd)
            {
                return Err("Request ID was already used for another session".into());
            }
            return Ok((existing, false));
        }
        let now = db_int(crate::time::now_ms());
        let title = format!("New {label} session");
        sql(conn.execute("INSERT INTO sessions(id,cwd,harness,model,model_settings,runtime_mode,title,blocks_json,created_at,updated_at)
            VALUES(?1,?2,?3,?4,'{}','supervised',?5,'[]',?6,?6)",
            params![original,cwd,provider,format!("{provider}:default"),title,now]))?;
        Ok((
            Session {
                id,
                title,
                provider: provider.into(),
                cwd: cwd.into(),
                provider_id: None,
                has_messages: false,
                updated_at: now as u64,
                archived: false,
                pinned: false,
                work_item: None,
            },
            true,
        ))
    }
}
