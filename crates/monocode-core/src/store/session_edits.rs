//! The files a session's edit tools changed, kept beside the session so that
//! opening it never reads its whole history to find them again.
use super::{keys, Store};

impl Store {
    /// The saved set, or `None` for a session that never saved one.
    pub fn session_edits(&self, session: i64) -> Result<Option<Vec<String>>, String> {
        self.setting(&keys::session_edits(session))?
            .map(|saved| serde_json::from_str(&saved).map_err(|e| e.to_string()))
            .transpose()
    }

    /// The files the session's edit tools changed, given the rows of its
    /// newest window: the saved set when it has one, else one read of the
    /// older pages that is saved for the next time.
    pub fn restored_session_edits(
        &self,
        session: i64,
        window: &[crate::transcript::Row],
    ) -> Result<Vec<String>, String> {
        let mut paths = crate::transcript::edited_paths(window);
        let mut known: std::collections::HashSet<String> = paths.iter().cloned().collect();
        let mut add = |more: Vec<String>| {
            for path in more {
                if known.insert(path.clone()) {
                    paths.push(path);
                }
            }
        };
        let saved = self
            .setting(&keys::session_edits(session))?
            .and_then(|saved| serde_json::from_str::<Vec<String>>(&saved).ok());
        match saved {
            Some(saved) => add(saved),
            None => {
                if let Some(before) = self.history_before(session)? {
                    add(crate::transcript::edited_paths(
                        &self.load_before(session, before, true)?.rows,
                    ));
                }
                if !self.is_read_only() {
                    let _ = self.add_session_edits(session, &paths);
                }
            }
        }
        Ok(paths)
    }

    /// Adds `paths` to the saved set. It only grows, so two writers racing
    /// each other cannot lose a path.
    pub fn add_session_edits(&self, session: i64, paths: &[String]) -> Result<(), String> {
        self.writer()?;
        let existing = self
            .setting(&keys::session_edits(session))?
            .and_then(|saved| serde_json::from_str::<Vec<String>>(&saved).ok());
        let existed = existing.is_some();
        let mut saved = existing.unwrap_or_default();
        let known = saved.len();
        for path in paths {
            if !saved.contains(path) {
                saved.push(path.clone());
            }
        }
        if existed && saved.len() == known {
            return Ok(());
        }
        let saved = serde_json::to_string(&saved).map_err(|e| e.to_string())?;
        self.save_setting(&keys::session_edits(session), &saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn edit(path: &str) -> crate::transcript::Row {
        let mut call = crate::tool::ToolCall::new("edit", "Edit");
        call.state = crate::tool::ToolState::Completed;
        call.input = serde_json::json!({ "file_path": path }).to_string();
        crate::transcript::Row {
            role: crate::transcript::Role::Tool,
            text: serde_json::to_string(&call).unwrap(),
            first: true,
            sent_at: None,
            action: None,
        }
    }

    #[test]
    fn a_saved_set_stands_in_for_the_older_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        let store = Store::open(&path).unwrap();
        super::super::desktop_contract::tests::create_mono_tables(&store.conn);
        let id = store.create("codex", "/project").unwrap().id;
        let mut transcript = crate::transcript::Transcript::default();
        transcript.rows.push(edit("/project/old.rs"));
        for turn in 0..25 {
            transcript.begin_prompt(crate::transcript::Role::User, Some(turn), "question");
            transcript.begin(crate::transcript::Role::Assistant);
            transcript.append("answer");
        }
        store.write_rows(id, 0, &transcript.rows).unwrap();
        let mut blocks = store.session_blocks(id).unwrap();
        for block in blocks.iter_mut().filter(|block| block["role"] == "user") {
            block["startedAt"] = block["sentAt"].clone();
        }
        let original = store.persisted_session_id(id).unwrap();
        store
            .conn
            .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
            .unwrap();
        store.store_blocks(id, &blocks).unwrap();
        // As a newly opened store would: no window chosen yet.
        drop(store);
        let store = Store::open(&path).unwrap();
        let window = store.load(id).unwrap().rows;
        assert!(store.history_before(id).unwrap().is_some(), "older pages");
        assert!(crate::transcript::edited_paths(&window).is_empty());

        assert_eq!(
            store.restored_session_edits(id, &window).unwrap(),
            ["/project/old.rs"],
            "a session without a saved set is read once"
        );
        assert_eq!(
            store.session_edits(id).unwrap(),
            Some(vec!["/project/old.rs".to_owned()])
        );

        store
            .save_setting(&keys::session_edits(id), r#"["/saved.rs"]"#)
            .unwrap();
        assert_eq!(
            store.restored_session_edits(id, &window).unwrap(),
            ["/saved.rs"],
            "the older pages are not read again"
        );
    }

    #[test]
    fn saved_edits_only_grow_and_start_unknown() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let id = store.create("codex", "/project").unwrap().id;
        assert_eq!(store.session_edits(id).unwrap(), None);
        store.add_session_edits(id, &["/p/a.rs".into()]).unwrap();
        store
            .add_session_edits(id, &["/p/b.rs".into(), "/p/a.rs".into()])
            .unwrap();
        assert_eq!(
            store.session_edits(id).unwrap(),
            Some(vec!["/p/a.rs".to_owned(), "/p/b.rs".to_owned()])
        );
        let other = store.create("codex", "/project").unwrap().id;
        assert_eq!(store.session_edits(other).unwrap(), None);
        store.add_session_edits(other, &[]).unwrap();
        assert_eq!(store.session_edits(other).unwrap(), Some(Vec::new()));
    }
}
