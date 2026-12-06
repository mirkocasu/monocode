//! An indexed Mono is read like the desktop app pages it: the newest turns
//! first, older turns only on request. Row indices count from a sticky window
//! start, so saves, turn receipts and edits never read or rewrite older blocks.
use super::*;

/// Turns in the first window and in each older page, as desktop pages them.
pub const PAGE_TURNS: usize = 10;

/// Rows strictly before a window or an earlier page, oldest first.
#[derive(Debug, Default, Clone)]
pub struct HistoryPage {
    pub rows: Vec<Row>,
    /// Turn receipts keyed by row offset within `rows`.
    pub turns: crate::agent::TurnReceipts,
    /// The cursor for the page before this one, if any older blocks remain.
    pub before: Option<i64>,
}

impl Store {
    /// Whether `id`'s transcript is stored incrementally in `mono_blocks`
    /// rather than rewritten as a single `sessions.blocks_json` blob.
    pub fn is_indexed_session(&self, id: i64) -> Result<bool, String> {
        if self.is_remote(id)? {
            return Ok(false);
        }
        let original = self.persisted_session_id(id)?;
        self.is_indexed(&original)
    }
    pub(in crate::store) fn is_indexed(&self, original: &str) -> Result<bool, String> {
        Ok(self.has_table("mono_transcripts")?
            && sql(self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM mono_transcripts WHERE session_id=?1)",
                [original],
                |row| row.get::<_, bool>(0),
            ))?)
    }
    /// The first block sequence of an indexed Mono's window, chosen once per
    /// store so that every row index handed out for it shares one origin.
    /// None for a history stored as one blob, which is always read whole.
    pub(super) fn history_window(&self, id: i64, original: &str) -> Result<Option<i64>, String> {
        if !self.is_indexed(original)? {
            return Ok(None);
        }
        let from = self.window_start(id, original)?;
        self.shared.windows.borrow_mut().insert(id, from);
        Ok(Some(from))
    }
    /// Where an indexed Mono's window starts, or would start if it were read
    /// now, without choosing it.
    pub(in crate::store) fn window_start(&self, id: i64, original: &str) -> Result<i64, String> {
        if let Some(from) = self.shared.windows.borrow().get(&id) {
            return Ok(*from);
        }
        Ok(if self.has_table("mono_turns")? {
            sql(self
                .conn
                .query_row(
                    "SELECT seq FROM mono_turns WHERE session_id=?1 ORDER BY seq DESC LIMIT 1 OFFSET ?2",
                    params![original, PAGE_TURNS as i64 - 1],
                    |row| row.get::<_, i64>(0),
                )
                .optional())?
            .unwrap_or(0)
        } else {
            0
        })
    }
    pub(super) fn indexed_blocks(
        &self,
        original: &str,
        from: i64,
        before: i64,
    ) -> Result<Vec<Value>, String> {
        let mut query = sql(self.conn.prepare(
            "SELECT block_json FROM mono_blocks WHERE session_id=?1 AND seq>=?2 AND seq<?3 ORDER BY seq",
        ))?;
        let mut records = sql(query.query(params![original, from, before]))?;
        let mut result = Vec::new();
        while let Some(record) = sql(records.next())? {
            result.push(parse(&sql(record.get::<_, String>(0))?)?);
        }
        Ok(result)
    }
    /// Every block, numbered from the first. Only whole-history readers such as
    /// search use this; row indices it implies are not the window's.
    pub(super) fn all_blocks(&self, id: i64) -> Result<Vec<Value>, String> {
        let original = self.persisted_session_id(id)?;
        if self.is_indexed(&original)? {
            self.indexed_blocks(&original, 0, i64::MAX)
        } else {
            self.session_blocks(id)
        }
    }
    /// The cursor for the page before the window, if anything precedes it.
    pub(crate) fn history_cursor(&self, id: i64) -> Result<Option<i64>, String> {
        let original = self.persisted_session_id(id)?;
        let Some(from) = self.history_window(id, &original)? else {
            return Ok(None);
        };
        let older = sql(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM mono_blocks WHERE session_id=?1 AND seq<?2)",
            params![original, from],
            |row| row.get::<_, bool>(0),
        ))?;
        Ok(older.then_some(from))
    }
    /// The turns before `before`: one page, or with `all` everything older.
    /// Pages are read-only. Their rows precede the window and have no index in
    /// it, so nothing here records a revision or moves the window.
    pub fn load_before(&self, id: i64, before: i64, all: bool) -> Result<HistoryPage, String> {
        let original = self.persisted_session_id(id)?;
        if !self.is_indexed(&original)? {
            return Ok(HistoryPage::default());
        }
        let mut start = 0;
        let mut more = false;
        if !all && self.has_table("mono_turns")? {
            let mut query = sql(self.conn.prepare(
                "SELECT seq FROM mono_turns WHERE session_id=?1 AND seq<?2 ORDER BY seq DESC LIMIT ?3",
            ))?;
            let starts = sql(sql(query
                .query_map(params![original, before, PAGE_TURNS as i64 + 1], |row| {
                    row.get::<_, i64>(0)
                }))?
            .collect::<rusqlite::Result<Vec<_>>>())?;
            if starts.len() > PAGE_TURNS {
                start = starts[PAGE_TURNS - 1];
                more = true;
            }
        }
        let blocks = self.indexed_blocks(&original, start, before)?;
        Ok(HistoryPage {
            rows: blocks::project(&blocks)?,
            turns: project_turns(&blocks)?,
            before: more.then_some(start),
        })
    }
}
