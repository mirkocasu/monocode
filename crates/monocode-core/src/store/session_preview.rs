//! Bounded hover-card metadata. Never read transcripts or discover agent state.
use super::Store;
use rusqlite::OptionalExtension;

#[derive(Clone, Debug, Default)]
pub struct SessionPreviewData {
    /// The provider's own model id.
    pub model: Option<String>,
    pub worktree_cwd: Option<String>,
}

impl Store {
    pub fn session_preview(&self, id: i64) -> Result<SessionPreviewData, String> {
        // Old desktop schemas may not have worktree metadata. Read just
        // these two scalar columns, never blocks_json/model_settings.
        let cwd = self.shared_field("worktree_cwd", "NULL");
        let result = self
            .conn
            .query_row(
                &format!(
                    "SELECT substr(model,1,512),substr({cwd},1,4096),harness FROM sessions WHERE id=?1"
                ),
                [self.persisted_session_id(id)?],
                |row| {
                    let model: Option<String> = row.get(0)?;
                    let provider: String = row.get(2)?;
                    Ok(SessionPreviewData {
                        model: model.and_then(|model| super::native_model(&model, &provider)),
                        worktree_cwd: row.get(1)?,
                    })
                },
            )
            .optional();
        result
            .map(|value| value.unwrap_or_default())
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn desktop_preview_never_decodes_blocks_or_model_controls() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let original = store.persisted_session_id(session.id).unwrap();
        store.conn.execute("UPDATE sessions SET model='codex:gpt-6-sol',model_settings='broken JSON',blocks_json='broken JSON',worktree_cwd='/linked' WHERE id=?1", [original]).unwrap();
        let preview = store.session_preview(session.id).unwrap();
        assert_eq!(preview.model.as_deref(), Some("gpt-6-sol"));
        assert_eq!(preview.worktree_cwd.as_deref(), Some("/linked"));
    }

    #[test]
    fn preview_bounds_the_model_and_worktree_it_reads() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let original = store.persisted_session_id(session.id).unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET model=?2,worktree_cwd=?3 WHERE id=?1",
                rusqlite::params![
                    original,
                    format!("codex:{}", "m".repeat(1000)),
                    "w".repeat(10_000)
                ],
            )
            .unwrap();
        let preview = store.session_preview(session.id).unwrap();
        assert!(preview.model.unwrap().len() <= 512);
        assert_eq!(preview.worktree_cwd.unwrap().len(), 4096);
    }

    #[test]
    fn a_new_session_previews_no_model_or_worktree() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let session = store.create("codex", "/project").unwrap();
        let preview = store.session_preview(session.id).unwrap();
        assert!(preview.model.is_none());
        assert!(preview.worktree_cwd.is_none());
    }
}
