use super::{
    shared::{blocks, parse, sql},
    Session, Store,
};
use crate::transcript::{Role, Row};
use rusqlite::OptionalExtension;

impl Store {
    fn pending_steers_db(&self) -> Result<&rusqlite::Connection, String> {
        self.writer()?;
        let db = self.native_db();
        self.ensure_once("pending_mono_steers", || {
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS pending_mono_steers(
                session_id INTEGER NOT NULL, message_id TEXT NOT NULL,
                PRIMARY KEY(session_id, message_id))",
            )
            .map_err(|e| e.to_string())
        })?;
        Ok(db)
    }

    /// Returns false for a recorded receipt. Claim a steer before handing its
    /// control to the worker, or hold a prior unconfirmed attempt for Retry.
    pub fn prepare_mono_dispatch(
        &self,
        session: i64,
        id: &str,
        steer: bool,
    ) -> Result<bool, String> {
        let db = self.pending_steers_db()?;
        let key = rusqlite::params![session, id];
        let pending = if steer {
            let inserted = db
                .execute(
                    "INSERT OR IGNORE INTO pending_mono_steers(session_id,message_id) VALUES(?1,?2)",
                    key,
                )
                .map_err(|e| e.to_string())?;
            inserted == 0
        } else {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_mono_steers WHERE session_id=?1 AND message_id=?2)",
                key,
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?
        };
        if !self.delivered_messages(session, &[id])?.is_empty()
            || self
                .setting(&format!("mono-delivered:{session}:{id}"))?
                .is_some()
        {
            self.release_mono_steer(session, id)?;
            return Ok(false);
        }
        if pending {
            return Err("The turn ended without confirming delivery of this message".into());
        }
        Ok(true)
    }

    pub fn release_mono_steer(&self, session: i64, id: &str) -> Result<(), String> {
        self.pending_steers_db()?
            .execute(
                "DELETE FROM pending_mono_steers WHERE session_id=?1 AND message_id=?2",
                rusqlite::params![session, id],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Counts a write of `blocks` only when its work blocks differ from the
    /// last one's. Called by every history write; a session that never had
    /// work blocks keeps no stamp.
    pub(super) fn stamp_work(&self, id: i64, blocks: &[serde_json::Value]) -> Result<(), String> {
        let work: String = blocks
            .iter()
            .filter(|block| crate::mono::work::is_candidate(block))
            .map(|block| block.to_string())
            .collect();
        let key = super::keys::work_stamp(id);
        let previous = self.setting(&key)?;
        if work.is_empty() && previous.is_none() {
            return Ok(());
        }
        self.stamp_work_from_raw(id, &key, previous.as_deref().unwrap_or(""), &work)
    }
    pub(super) fn stamp_work_from_raw(
        &self,
        _id: i64,
        key: &str,
        previous: &str,
        work: &str,
    ) -> Result<(), String> {
        let fingerprint = crate::util::ids::content_hash(work);
        let (count, last) = previous.split_once(':').unwrap_or(("0", ""));
        if last == fingerprint {
            return Ok(());
        }
        let count = count.parse::<u64>().unwrap_or(0) + 1;
        self.save_setting(key, &format!("{count}:{fingerprint}"))
    }
    pub fn save_mono_body(&self, mono: &str, id: &str, body: &str) -> Result<(), String> {
        self.save_setting(&super::keys::mono_document(mono, id), body)
    }
    pub fn mono_body(&self, mono: &str, id: &str) -> Result<Option<String>, String> {
        self.setting(&super::keys::mono_document(mono, id))
    }
    /// A visual a Mono published in its chat `session`, with its body. The
    /// roster keeps visuals without one until the Mono's work is next read.
    pub fn mono_visual(
        &self,
        session: i64,
        id: &str,
    ) -> Result<Option<crate::mono::Document>, String> {
        Ok(self.mono_work(session)?.and_then(|(documents, _)| {
            documents
                .into_iter()
                .find(|d| d.id == id && d.kind == "visual")
        }))
    }
    /// Removes every body a Mono wrote, when the Mono itself is deleted.
    pub fn forget_mono_bodies(&self, mono: &str) -> Result<(), String> {
        self.forget_settings(
            &format!("{}{mono}", super::keys::MONO_DOCUMENT),
            &format!("{}{mono}:", super::keys::MONO_DOCUMENT),
        )
    }
    /// Look up an existing Mono conversation independently of the sidebar.
    /// Hidden sessions are valid conversations and must never be replaced.
    pub fn mono_session(&self, id: i64) -> Result<Option<Session>, String> {
        let original = self.persisted_session_id(id)?;
        let columns = [
            "title".to_string(),
            "harness".into(),
            "cwd".into(),
            "provider_session_id".into(),
            "updated_at".into(),
            self.column_or(
                "has_user_message",
                "CASE WHEN blocks_json!='[]' THEN 1 ELSE 0 END",
            ),
            self.column_or("archived", "0"),
            self.column_or("pinned", "0"),
            self.column_or("linked_work_item_json", "NULL"),
        ]
        .join(",");
        self.conn
            .query_row(
                &format!("SELECT {columns} FROM sessions WHERE id=?1"),
                [original],
                |row| {
                    Ok(Session {
                        id,
                        title: row.get(0)?,
                        provider: row.get(1)?,
                        cwd: row.get(2)?,
                        provider_id: row.get(3)?,
                        updated_at: row.get::<_, i64>(4)?.max(0) as u64,
                        has_messages: row.get(5)?,
                        archived: row.get(6)?,
                        pinned: row.get(7)?,
                        work_item: row
                            .get::<_, Option<String>>(8)?
                            .and_then(|raw| serde_json::from_str(&raw).ok()),
                    })
                },
            )
            .optional()
            .map_err(|e| e.to_string())
    }
    /// The transcript from its `turns`-th last user prompt on, for a recap,
    /// within an indexed Mono's window as [`Store::load`] would read it.
    /// Blocks are read newest first until enough prompts were seen. Unlike
    /// [`Store::load`] this records nothing about the session: a recap must
    /// not vouch for a copy an open conversation is about to save.
    pub fn recent_turns(&self, session: i64, turns: usize) -> Result<Vec<Row>, String> {
        if let Some(remote) = self.remote_session(session)? {
            return match remote.session_id {
                Some(_) => Err(super::HOST_OWNED.into()),
                None => Ok(Vec::new()),
            };
        }
        let original = self.persisted_session_id(session)?;
        let indexed = self.is_indexed(&original)?;
        let mut query = sql(self.conn.prepare(if indexed {
            "SELECT block_json FROM mono_blocks WHERE session_id=?1 AND seq>=?2 ORDER BY seq DESC"
        } else {
            // Blocks that are not objects project to no rows.
            "SELECT each.value FROM sessions, json_each(sessions.blocks_json) AS each
             WHERE sessions.id=?1 AND each.type='object' ORDER BY each.key DESC"
        }))?;
        let mut records = if indexed {
            let from = self.window_start(session, &original)?;
            sql(query.query(rusqlite::params![original, from]))?
        } else {
            sql(query.query([&original]))?
        };
        let mut newest_first = Vec::new();
        let mut prompts = 0;
        while prompts < turns.max(1) {
            let Some(record) = sql(records.next())? else {
                break;
            };
            let block: serde_json::Value = parse(&sql(record.get::<_, String>(0))?)?;
            let rows = blocks::project(std::slice::from_ref(&block))?;
            prompts += rows
                .iter()
                .filter(|row| row.role == Role::User && row.first)
                .count();
            newest_first.push(rows);
        }
        let rows: Vec<Row> = newest_first.into_iter().rev().flatten().collect();
        let skip = rows.len() - crate::mono::recap::last_turns(&rows, turns).len();
        Ok(rows.into_iter().skip(skip).collect())
    }
    /// Cheap freshness token; the blocks themselves are loaded only on change.
    /// Streaming flushes bump `updated_at` constantly, so the first part is
    /// the stamp of the writes that touched cards, launches or visuals.
    pub fn mono_work_revision(&self, id: i64) -> Result<Option<(u64, u64, u64)>, String> {
        let original = self.persisted_session_id(id)?;
        let exists: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [original],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !exists {
            return Err("Session not found".into());
        }
        let updated = self
            .setting(&super::keys::work_stamp(id))?
            .and_then(|text| text.split(':').next()?.parse::<u64>().ok())
            .unwrap_or(0) as i64;
        let notes = if self.has_table("notes")? {
            self.conn
                .query_row(
                    "SELECT updated_at FROM notes ORDER BY updated_at DESC LIMIT 1",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(|e| e.to_string())?
                .unwrap_or(0)
        } else {
            0
        };
        let version = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
            .map_err(|e| e.to_string())?;
        Ok(Some((
            updated.max(0) as u64,
            notes.max(0) as u64,
            version.max(0) as u64,
        )))
    }
    /// Read the exact note/artifact referenced by a card, including its HTML body.
    pub fn mono_document(&self, id: &str) -> Result<Option<crate::mono::Document>, String> {
        self.read_mono_document(id, true)
    }
    fn read_mono_document(
        &self,
        id: &str,
        body: bool,
    ) -> Result<Option<crate::mono::Document>, String> {
        if !self.has_table("notes")? {
            return Ok(None);
        }
        let has_kind: bool = self.conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('notes') WHERE name='artifact_kind')", [], |r| r.get(0)).map_err(|e| e.to_string())?;
        let kind = if has_kind {
            "COALESCE(artifact_kind,'document')"
        } else {
            "'document'"
        };
        let body_column = if body { "body" } else { "''" };
        self.conn
            .query_row(
                &format!(
                    "SELECT id,{kind},title,{body_column},created_at,updated_at FROM notes WHERE id=?1"
                ),
                [id],
                |r| {
                    Ok(crate::mono::Document {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        title: r.get(2)?,
                        summary: String::new(),
                        body: r.get(3)?,
                        created_at: r.get::<_, i64>(4)?.max(0) as u64,
                        updated_at: r.get::<_, i64>(5)?.max(0) as u64,
                    })
                },
            )
            .optional()
            .map_err(|e| e.to_string())
    }
    /// Metadata comes from the saved conversation, in both indexed Mono history
    /// and older sessions.blocks_json. No provider rollout is opened here.
    pub fn mono_work(&self, id: i64) -> Result<Option<crate::mono::Work>, String> {
        let original = self.persisted_session_id(id)?;
        let indexed = self.has_table("mono_transcripts")?
            && self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM mono_transcripts WHERE session_id=?1)",
                    [&original],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|e| e.to_string())?;
        // Return only references and confirmed app receipts from SQLite. A Mono
        // can have megabytes of prose/tools; none of that crosses this boundary.
        let source = if indexed {
            "SELECT block_json AS block,seq FROM mono_blocks WHERE session_id=?1"
        } else {
            "SELECT value AS block,key AS seq FROM sessions,json_each(sessions.blocks_json) WHERE sessions.id=?1"
        };
        let query = crate::mono::work::candidates_query(source);
        let mut statement = self.conn.prepare(&query).map_err(|e| e.to_string())?;
        let values = statement
            .query_map([&original], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut blocks = Vec::new();
        for value in values {
            blocks.push(
                serde_json::from_str::<serde_json::Value>(&value.map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?,
            );
        }
        let mut documents: Vec<crate::mono::Document> = Vec::new();
        let mut launches = Vec::new();
        for block in &blocks {
            // Native visuals published in the Mono's chat are its visual documents.
            if let Some(document) = crate::mono::work::visual_document(block) {
                if let Some(old) = documents.iter_mut().find(|d| d.id == document.id) {
                    *old = crate::mono::Document {
                        created_at: old.created_at,
                        ..document
                    };
                } else {
                    documents.push(document);
                }
                continue;
            }
            for card in crate::mono::work::document_cards(block) {
                let id = card["documentId"].as_str().unwrap();
                let mut document =
                    self.read_mono_document(id, false)?
                        .unwrap_or(crate::mono::Document {
                            id: id.into(),
                            kind: card["kind"].as_str().unwrap().into(),
                            title: card["title"].as_str().unwrap().into(),
                            summary: String::new(),
                            body: String::new(),
                            created_at: 0,
                            updated_at: 0,
                        });
                document.summary = card["summary"].as_str().unwrap_or_default().into();
                if let Some(old) = documents
                    .iter_mut()
                    .find(|d: &&mut crate::mono::Document| d.id == id)
                {
                    *old = document;
                } else {
                    documents.push(document);
                }
            }
        }
        blocks.retain(|block| block["role"] != "visual");
        for (index, values) in crate::mono::work::block_launches(&blocks)
            .into_iter()
            .enumerate()
        {
            for value in values {
                let external = value["sessionId"].as_str().unwrap();
                // Retain deleted references too: unavailable filtering needs them.
                let session_id = self.register(external)?;
                if launches
                    .iter()
                    .any(|l: &crate::mono::Launch| l.session_id == session_id)
                {
                    continue;
                }
                launches.push(crate::mono::Launch {
                    session_id,
                    cwd: value["cwd"].as_str().unwrap().into(),
                    title: value["title"].as_str().unwrap().into(),
                    harness: value["harness"].as_str().unwrap().into(),
                    model: value["model"].as_str().map(str::to_owned),
                    origin: crate::mono::Origin {
                        session: 0,
                        turn: index as u64,
                    },
                    notify_on_complete: false,
                    completed: true,
                    dismissed: false,
                });
            }
        }
        Ok(Some((documents, launches)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn another_open_store_holds_a_pending_steer_until_its_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let writer = Store::open(&path).unwrap();
        let session = writer.create("opencode", "/project").unwrap().id;
        let reader = Store::open(&path).unwrap();
        assert!(writer.prepare_mono_dispatch(session, "one", true).unwrap());
        assert!(reader.prepare_mono_dispatch(session, "one", true).is_err());
        assert!(reader.prepare_mono_dispatch(session, "one", false).is_err());
        let prompt = Row {
            role: Role::User,
            text: "Keep once".into(),
            first: true,
            sent_at: None,
            action: None,
        };
        writer
            .deliver_follow_up(session, 0, &[prompt], "one")
            .unwrap();
        assert!(!reader.prepare_mono_dispatch(session, "one", false).unwrap());
    }

    #[test]
    fn recent_turns_keep_the_last_exchanges_of_a_session() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let row = |role: &str, text: &str, first: bool| Row {
            role: role.into(),
            text: text.into(),
            first,
            sent_at: None,
            action: None,
        };
        let tool = serde_json::to_string(&crate::tool::ToolCall::new("t", "Bash")).unwrap();
        let mut rows = Vec::new();
        for turn in 0..50 {
            rows.push(row("user", &format!("ask {turn}"), true));
            rows.push(row("tool", &tool, true));
            rows.push(row("assistant", &format!("reply {turn}"), true));
        }
        store.write_rows(session.id, 0, &rows).unwrap();
        let recent = store.recent_turns(session.id, 2).unwrap();
        assert_eq!(recent.len(), 6);
        assert_eq!(recent[0].text, "ask 48");
        let full = store.load(session.id).unwrap().rows;
        assert_eq!(
            crate::mono::heartbeat::brief(&recent),
            crate::mono::heartbeat::brief(&full)
        );
        assert_eq!(
            store.recent_turns(session.id, 99).unwrap().len(),
            rows.len()
        );
        let empty = store.create("codex", "/project").unwrap();
        assert!(store.recent_turns(empty.id, 2).unwrap().is_empty());
    }

    /// A long history with tool steps, drafts and internal notes between the
    /// prompts, as a blob or as an indexed Mono.
    fn long_session(store: &Store, indexed: bool) -> (i64, String) {
        use serde_json::json;
        let id = store.create("codex", "/project").unwrap().id;
        let original = store.persisted_session_id(id).unwrap();
        if indexed {
            super::super::desktop_contract::tests::create_mono_tables(&store.conn);
            store
                .conn
                .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
                .unwrap();
        }
        let blocks = (0..60)
            .flat_map(|turn| {
                [
                    json!({"id":format!("ask-{turn}"),"role":"user","text":format!("Ask {turn}"),"sentAt":turn}),
                    json!({"id":format!("note-{turn}"),"role":"assistant","internal":true,"text":"hidden"}),
                    json!({"id":format!("step-{turn}"),"role":"assistant","text":format!("Looking {turn}")}),
                    json!({"id":format!("reply-{turn}"),"role":"assistant","text":format!("Reply {turn} café")}),
                ]
            })
            .chain([json!({"id":"draft","role":"user","draft":true,"text":"unsent"})])
            .collect::<Vec<_>>();
        store.store_blocks(id, &blocks).unwrap();
        (id, original)
    }

    #[test]
    fn recent_turns_match_the_tail_of_a_full_load() {
        for indexed in [false, true] {
            let store = Store::open(Path::new(":memory:")).unwrap();
            let (id, _) = long_session(&store, indexed);
            let full = store.load(id).unwrap().rows;
            for turns in [0, 1, 2, 5, 59, 60, 200] {
                assert_eq!(
                    store.recent_turns(id, turns).unwrap(),
                    crate::mono::recap::last_turns(&full, turns),
                    "indexed: {indexed}, turns: {turns}"
                );
            }
        }
    }

    #[test]
    fn a_recap_of_a_stored_history_does_not_parse_all_of_it() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let (id, _) = long_session(&store, false);
        store.shared.full_block_parses.set(0);
        assert_eq!(store.recent_turns(id, 2).unwrap()[0].text, "Ask 58");
        assert_eq!(store.shared.full_block_parses.get(), 0);

        let store = Store::open(Path::new(":memory:")).unwrap();
        let (id, original) = long_session(&store, true);
        // Older blocks are never read: one that cannot be parsed is no matter.
        store
            .conn
            .execute(
                "UPDATE mono_blocks SET block_json='{' WHERE session_id=?1 AND seq=200",
                [&original],
            )
            .unwrap();
        assert!(store.load(id).is_err());
        assert_eq!(store.recent_turns(id, 2).unwrap()[0].text, "Ask 58");
    }

    #[test]
    fn a_recap_skips_stored_blocks_that_are_not_objects_as_a_load_does() {
        use serde_json::json;
        let store = Store::open(Path::new(":memory:")).unwrap();
        let id = store.create("codex", "/project").unwrap().id;
        let blocks = [
            json!({"id":"ask","role":"user","text":"Ask"}),
            json!("stray"),
            json!(7),
            json!({"id":"reply","role":"assistant","text":"Done"}),
        ];
        store.store_blocks(id, &blocks).unwrap();
        let full = store.load(id).unwrap().rows;
        assert_eq!(full.len(), 2);
        assert_eq!(store.recent_turns(id, 1).unwrap(), full);
    }

    #[test]
    fn a_recap_of_an_indexed_mono_stops_where_its_window_starts() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        let id = {
            let store = Store::open(&path).unwrap();
            let id = store.create("codex", "/project").unwrap().id;
            let original = store.persisted_session_id(id).unwrap();
            super::super::desktop_contract::tests::create_mono_tables(&store.conn);
            store
                .conn
                .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
                .unwrap();
            // Two prompts, then more habit reports than a window holds turns.
            let blocks = (0..2)
                .flat_map(|turn| {
                    [
                        json!({"id":format!("ask-{turn}"),"role":"user","text":format!("Ask {turn}")}),
                        json!({"id":format!("reply-{turn}"),"role":"assistant","text":"Done"}),
                    ]
                })
                .chain((0..super::super::PAGE_TURNS).map(|run| {
                    json!({"id":format!("habit-{run}"),"role":"assistant","text":format!("Report {run}"),"monoHabit":{"at":run}})
                }))
                .collect::<Vec<_>>();
            store.store_blocks(id, &blocks).unwrap();
            id
        };
        let store = Store::open(&path).unwrap();
        let recap = store.recent_turns(id, 2).unwrap();
        let window = store.load(id).unwrap().rows;
        assert_eq!(recap, crate::mono::recap::last_turns(&window, 2));
        assert_eq!(recap[0].text, "Report 0");
    }

    #[test]
    fn a_recap_does_not_hide_a_change_from_another_window() {
        for indexed in [false, true] {
            let store = Store::open(Path::new(":memory:")).unwrap();
            let (id, original) = long_session(&store, indexed);
            let mut open = store.load(id).unwrap();
            let edit = if indexed {
                "UPDATE mono_blocks SET block_json=json_set(block_json,'$.text','Edited') WHERE session_id=?1 AND seq=1"
            } else {
                "UPDATE sessions SET blocks_json=json_set(blocks_json,'$[0].text','Edited') WHERE id=?1"
            };
            store.conn.execute(edit, [&original]).unwrap();
            store.recent_turns(id, 2).unwrap();
            let from = open.begin(Role::User);
            open.append("Continue");
            let error = store.write_rows(id, from, &open.rows[from..]).unwrap_err();
            assert!(error.contains("changed in another window"), "{error}");
        }
    }
    #[test]
    fn hidden_mono_summary_preserves_original_session_and_provider() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("claude", "/project").unwrap();
        let original = store.persisted_session_id(session.id).unwrap();
        store.conn.execute(
            "UPDATE sessions SET sidebar_hidden=1,provider_session_id='existing-thread' WHERE id=?1",
            [&original],
        ).unwrap();
        assert!(store.sessions().unwrap().is_empty());
        let loaded = store.mono_session(session.id).unwrap().unwrap();
        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.provider, "claude");
        assert_eq!(loaded.provider_id.as_deref(), Some("existing-thread"));
        assert_eq!(store.persisted_session_id(loaded.id).unwrap(), original);
        assert_eq!(
            store
                .conn
                .query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    #[test]
    fn streaming_text_does_not_change_the_work_revision_but_a_visual_does() {
        use serde_json::json;
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mono = store.create("claude", "/mono").unwrap();
        let stamp = |store: &Store| store.mono_work_revision(mono.id).unwrap().unwrap().0;
        let visual = json!({"id":"v","title":"Chart","source":"x"}).to_string();
        let mut blocks = vec![json!({"id":"a","role":"assistant","text":"Working"})];
        store.store_blocks(mono.id, &blocks).unwrap();
        assert!(
            store
                .setting(&crate::store::keys::work_stamp(mono.id))
                .unwrap()
                .is_none(),
            "a session without work blocks keeps no stamp row"
        );
        let before = stamp(&store);
        blocks[0]["text"] = json!("Working on it, and more");
        store.store_blocks(mono.id, &blocks).unwrap();
        assert_eq!(stamp(&store), before);
        blocks.push(json!({"id":"b","role":"visual","text":visual,"sentAt":3}));
        store.store_blocks(mono.id, &blocks).unwrap();
        assert_ne!(stamp(&store), before);
    }
    #[test]
    fn published_visuals_become_mono_visual_documents() {
        use serde_json::json;
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mono = store.create("claude", "/mono").unwrap();
        let original = store.persisted_session_id(mono.id).unwrap();
        let visual = |title: &str| {
            json!({"id":"deploys","title":title,"source":"return () => visual.text('Ready');"})
                .to_string()
        };
        let blocks = json!([
            {"id":"a","role":"visual","text":visual("Deploys"),"sentAt":10},
            {"id":"b","role":"assistant","text":"Here it is"},
            {"id":"c","role":"visual","text":visual("Deploys per week"),"sentAt":20},
            {"id":"d","role":"visual","text":"not a visual"}
        ]);
        store
            .conn
            .execute(
                "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
                rusqlite::params![original, blocks.to_string()],
            )
            .unwrap();
        let (documents, launches) = store.mono_work(mono.id).unwrap().unwrap();
        assert!(launches.is_empty());
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].id, "visual:deploys");
        assert_eq!(documents[0].kind, "visual");
        assert_eq!(documents[0].title, "Deploys per week");
        assert_eq!((documents[0].created_at, documents[0].updated_at), (10, 20));
        let loaded: crate::visual::VisualDocument =
            serde_json::from_str(&documents[0].body).unwrap();
        assert_eq!(loaded.title, "Deploys per week");
        let one = store.mono_visual(mono.id, "visual:deploys").unwrap();
        assert_eq!(one.as_ref(), Some(&documents[0]));
        assert!(store.mono_visual(mono.id, "deploys").unwrap().is_none());
    }
    #[test]
    fn desktop_work_uses_saved_block_references_and_note_bodies_without_mutation() {
        use serde_json::json;
        for indexed in [false, true] {
            let store = Store::open(Path::new(":memory:")).unwrap();
            let mono = store.create("codex", "/mono").unwrap();
            let child = store.create("claude", "/moved-project").unwrap();
            let original = store.persisted_session_id(mono.id).unwrap();
            let child_id = store.persisted_session_id(child.id).unwrap();
            let blocks = json!([
                {"id":"user","role":"user","text":"Write it","artifactCards":[{"id":"existing-artifact","kind":"html","title":"Original title","summary":"Overview"}],"monoSpawnedSessions":[{"sessionId":child_id,"cwd":"/old-project","title":"Launch title","harness":"claude","model":"opus"}]},
                {"id":"assistant","role":"assistant","text":"Done"}
            ]);
            store.conn.execute("INSERT INTO notes(id,slug,title,body,tags_json,created_at,updated_at,content_kind,artifact_kind) VALUES('existing-artifact','existing-artifact','Saved title','<h1>Actual HTML</h1>','[]',10,20,'artifact','html')", []).unwrap();
            if indexed {
                store.conn.execute_batch("CREATE TABLE mono_transcripts(session_id TEXT PRIMARY KEY); CREATE TABLE mono_blocks(session_id TEXT,seq INTEGER,block_json TEXT);").unwrap();
                store
                    .conn
                    .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
                    .unwrap();
                for (seq, block) in blocks.as_array().unwrap().iter().enumerate() {
                    store
                        .conn
                        .execute(
                            "INSERT INTO mono_blocks VALUES(?1,?2,?3)",
                            rusqlite::params![
                                original,
                                i64::try_from(seq).unwrap(),
                                block.to_string()
                            ],
                        )
                        .unwrap();
                }
            } else {
                store
                    .conn
                    .execute(
                        "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
                        rusqlite::params![original, blocks.to_string()],
                    )
                    .unwrap();
            }
            let before = store.session_blocks(mono.id).unwrap();
            let (documents, launches) = store.mono_work(mono.id).unwrap().unwrap();
            assert_eq!(documents.len(), 1);
            assert_eq!(documents[0].title, "Saved title");
            assert_eq!(documents[0].kind, "html");
            assert!(documents[0].body.is_empty());
            assert_eq!(
                store
                    .mono_document("existing-artifact")
                    .unwrap()
                    .unwrap()
                    .body,
                "<h1>Actual HTML</h1>"
            );
            assert_eq!(documents[0].summary, "Overview");
            assert_eq!(launches.len(), 1);
            assert_eq!(launches[0].session_id, child.id);
            assert_eq!(
                store
                    .mono_session(launches[0].session_id)
                    .unwrap()
                    .unwrap()
                    .cwd,
                "/moved-project"
            );
            assert_eq!(store.session_blocks(mono.id).unwrap(), before);
            assert!(store.mono_work_revision(mono.id).unwrap().is_some());
        }
    }
}
