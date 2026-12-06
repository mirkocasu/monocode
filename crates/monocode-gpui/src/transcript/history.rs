//! Compact interaction state survives an inactive transcript cache eviction.
use super::*;
use monocode_core::transcript::Role as RowRole;

use monocode_core::store::{HistoryPage, PAGE_TURNS};

/// Reads the page of turns before a store cursor, or with `true` all of them.
/// Called on the background executor.
pub(crate) type HistoryPager = Arc<dyn Fn(i64, bool) -> Result<HistoryPage, String> + Send + Sync>;

/// Keep source row indices intact for persistence, tools and live patches.
/// Only the displayed window needs Markdown and presentation objects.
pub(crate) struct PreparedHistory {
    rows: Vec<Row>,
    /// Where the newest page of turns starts: the first row to display.
    start: usize,
    parsers: HashMap<usize, MarkdownParser>,
}
impl PreparedHistory {
    /// Run on the history loader, before handing its result to the UI.
    pub(crate) fn new(rows: Vec<Row>, mono: bool) -> Self {
        let start = page_start(&rows, rows.len());
        let parsers = prepare_parsers(&rows[start..], start, mono);
        Self {
            rows,
            start,
            parsers,
        }
    }
}

pub(super) fn page_start(rows: &[Row], before: usize) -> usize {
    rows[..before.min(rows.len())]
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, row)| row.first && row.is_prompt())
        .nth(PAGE_TURNS - 1)
        .map_or(0, |(at, _)| at)
}

fn prepare_parsers(rows: &[Row], offset: usize, mono: bool) -> HashMap<usize, MarkdownParser> {
    let mut parsers = HashMap::new();
    let mut at = 0;
    while at < rows.len() {
        let end = (at + 1..rows.len())
            .find(|&ix| rows[ix].first)
            .unwrap_or(rows.len());
        if rows[at].role == RowRole::Assistant || (!mono && rows[at].role == RowRole::Reasoning) {
            let text: String = rows[at..end].iter().map(|row| row.text.as_str()).collect();
            let mut parser = MarkdownParser::default();
            parser.set_text(&text);
            parsers.insert(offset + at, parser);
        }
        at = end;
    }
    parsers
}

pub(super) struct HistoryPosition {
    key: Option<RowKey>,
    offset: ListOffset,
    following: bool,
}
impl TranscriptView {
    pub(crate) fn install_prepared_history(
        &mut self,
        history: PreparedHistory,
        cx: &mut Context<Self>,
    ) {
        // A view evicted while inactive restores where the reader left it.
        if self.history_position.is_some() {
            self.restore_prepared_history(history, cx);
            return;
        }
        // A snapshot shorter than the rows shown is a rewind or an edit, which
        // a patch from row 0 would leave the stale tail of.
        if self.source.len().saturating_sub(self.base) > history.rows.len() {
            self.replace_prepared_history(history, cx);
            return;
        }
        self.indexed.prepared_parsers = history.parsers;
        if self.source.is_empty() {
            self.history_start = history.start;
        }
        self.patch(0, history.rows, cx);
    }

    /// A Mono's first rows open on their newest turns; the older ones are read
    /// on the way up. A prepared history brings its start from the loader.
    pub(super) fn open_window(&mut self, known: usize) {
        if known == 0 && self.mode.is_mono() && !self.streaming {
            self.history_start = page_start(&self.source, self.source.len());
        }
    }

    /// Where turns above the loaded rows come from. A paged Mono loads only
    /// its newest turns; scrolling up reads the rest a page at a time.
    pub(crate) fn set_history_pager(&mut self, before: Option<i64>, pager: Option<HistoryPager>) {
        self.history_before = before;
        self.window_before = before;
        self.history_pager = pager;
        self.history_failed = false;
    }
    /// The store cursor for the turns just above the window, for a paired
    /// phone, which sees only the window's rows, to page in the rest itself.
    pub(crate) fn older_history_cursor(&self) -> Option<i64> {
        self.window_before
    }
    /// Saved turn receipts, keyed by store row, for the window's turns.
    pub(crate) fn set_turns(&mut self, turns: HashMap<usize, monocode_core::agent::TurnInfo>) {
        let base = self.base;
        self.turns.retain(|&turn, _| turn <= base);
        self.turns.extend(turns.into_iter().map(|(turn, mut info)| {
            info.joined_turn = info.joined_turn.map(|root| root + base);
            (turn + base, info)
        }));
        if let Some(mono) = self.mode.mono_mut() {
            mono.groups.get_mut().clear();
        }
    }
    /// The window's turn receipts, keyed by store row, as settings save them.
    pub(crate) fn window_turns(&self) -> HashMap<usize, monocode_core::agent::TurnInfo> {
        self.turns
            .iter()
            .filter(|(turn, _)| **turn > self.base)
            .map(|(turn, info)| {
                let mut info = info.clone();
                info.joined_turn = info
                    .joined_turn
                    .filter(|&root| root > self.base)
                    .map(|root| root - self.base);
                (turn - self.base, info)
            })
            .collect()
    }
    /// Reveal a saved search hit. Its row counts from the first turn, so read
    /// every older turn first; the loaded rows then number from it too.
    pub(crate) fn reveal_saved_search(&mut self, row: usize, query: &str, cx: &mut Context<Self>) {
        if self.history_before.is_some() {
            self.history_search = Some((row, query.into()));
            self.list.pause_following_tail();
            if !self.history_loading {
                self.load_older_page(true, cx);
            }
            return;
        }
        self.reveal_search(row, query, cx);
    }

    pub(super) fn load_older_history(&mut self, cx: &mut Context<Self>) {
        if self.history_loading {
            return;
        }
        if self.history_start == 0 {
            self.load_older_page(false, cx);
            return;
        }
        self.history_loading = true;
        self.list.pause_following_tail();
        let previous = self.history_start;
        // A search hit or an outline prompt further up is reached in one read.
        let before = self
            .history_search
            .as_ref()
            .map(|(row, _)| *row)
            .into_iter()
            .chain(self.history_jump)
            .min()
            .map_or(previous, |row| row.saturating_add(1).min(previous));
        let start = page_start(&self.source, before);
        // Snapshot only this page. A render/scroll callback must never copy
        // the long-lived conversation or parse its Markdown synchronously.
        let rows = self.source[start..previous].to_vec();
        let generation = self.history_generation;
        let mono = self.mode.is_mono();
        let work = cx
            .background_executor()
            .spawn(async move { prepare_parsers(&rows, start, mono) });
        cx.spawn(async move |this, cx| {
            let parsers = work.await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.history_generation || this.history_start != previous {
                    return;
                }
                this.history_loading = false;
                this.history_start = start;
                this.indexed.prepared_parsers.extend(parsers);
                this.rebuild(start, cx);
                if let Some((row, query)) = this.history_search.take() {
                    this.reveal_search(row, &query, cx);
                }
                if let Some(prompt) = this.history_jump.take() {
                    this.jump_to_prompt(prompt, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Read the turns above the loaded rows from the store, off the main thread.
    fn load_older_page(&mut self, all: bool, cx: &mut Context<Self>) {
        let (Some(before), Some(pager)) = (self.history_before, self.history_pager.clone()) else {
            return;
        };
        self.history_loading = true;
        self.list.pause_following_tail();
        let generation = self.history_generation;
        let mono = self.mode.is_mono();
        let work = cx.background_executor().spawn(async move {
            let page = pager(before, all)?;
            let parsers = prepare_parsers(&page.rows, 0, mono);
            Ok::<_, String>((page, parsers))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.history_generation || this.history_before != Some(before) {
                    return;
                }
                this.history_loading = false;
                // A failed read keeps the cursor; the next scroll retries.
                this.history_failed = result.is_err();
                if let Ok((page, parsers)) = result {
                    // A pending saved hit counts from the first turn, not from
                    // the loaded rows, so it must not move with them.
                    let search = this.history_search.take();
                    this.prepend_history(page, parsers, cx);
                    if let Some((row, query)) = search {
                        this.reveal_saved_search(row, &query, cx);
                    }
                }
            });
        })
        .detach();
    }
    /// Put an older page above the loaded rows. Every view row index moves
    /// down by the page; store rows keep their numbers through `base`.
    fn prepend_history(
        &mut self,
        page: HistoryPage,
        parsers: HashMap<usize, MarkdownParser>,
        cx: &mut Context<Self>,
    ) {
        self.history_before = page.before;
        let k = page.rows.len();
        if k == 0 {
            return;
        }
        self.shift_rows(&|row| Some(row + k));
        for message in &mut self.messages {
            message.start += k;
            message.turn += k;
        }
        for row in &mut self.rows {
            if let Some(key) = row.key.renumbered(|at| Some(at + k)) {
                row.key = key;
            }
        }
        self.base += k;
        self.source_bytes = page.rows.iter().fold(self.source_bytes, |bytes, row| {
            bytes.saturating_add(row.text.capacity())
        });
        let mut source = page.rows;
        source.append(&mut Arc::unwrap_or_clone(std::mem::take(&mut self.source)));
        self.source = Arc::new(source);
        self.work.shifted(k);
        for (turn, info) in page.turns {
            self.turns.entry(turn).or_insert(info);
        }
        self.indexed.prepared_parsers.extend(parsers);
        self.outline.prepended(&self.source, k);
        self.history_start = 0;
        self.rebuild(0, cx);
    }
    /// Renumber every source-indexed piece of state; `None` drops it.
    fn shift_rows(&mut self, f: &dyn Fn(usize) -> Option<usize>) {
        fn pair<T>(value: &mut Option<(usize, T)>, f: &dyn Fn(usize) -> Option<usize>) {
            *value = value.take().and_then(|(row, rest)| Some((f(row)?, rest)));
        }
        self.visuals.rekey(|&row| f(row));
        self.fence_highlights.shift(&|id| id.renumbered(f));
        self.indexed.renumber(f);
        self.tool_details.renumber(f);
        self.agent_panels.renumber(f);
        self.note_saved.rekey(|turn| f(*turn));
        indexed::map(&mut self.turns, f);
        for info in self.turns.values_mut() {
            info.joined_turn = info.joined_turn.and_then(f).filter(|&root| root > 0);
        }
        self.action_anchors = std::mem::take(&mut self.action_anchors)
            .into_iter()
            .filter_map(|((at, name), slot)| Some(((f(at)?, name), slot)))
            .collect();
        self.motions = std::mem::take(&mut self.motions)
            .into_iter()
            .filter_map(|(key, motion)| Some((key.renumbered(f)?, motion)))
            .collect();
        pair(&mut self.history_search, f);
        self.history_jump = self.history_jump.and_then(f);
        pair(&mut self.search_match, f);
        self.copied_response.rekey(|turn| f(*turn));
        pair(&mut self.hovered_action, f);
        self.copied.rekey(|copied| match *copied {
            Copied::Prompt(at) => f(at).map(Copied::Prompt),
            Copied::Fence(key) => key.renumbered(f).map(Copied::Fence),
        });
        self.phase_toggle = self.phase_toggle.and_then(f);
        self.live_start = f(self.live_start).unwrap_or(0);
        self.outline.renumber(f);
        match &mut self.mode {
            Mode::Chat(chat) => {
                pair(&mut chat.target_action, f);
                chat.prompt_rise = chat
                    .prompt_rise
                    .take()
                    .and_then(|(anchor, born)| Some((anchor.renumbered(f)?, born)));
                chat.anchor_turn = chat.anchor_turn.and_then(|anchor| anchor.renumbered(f));
                chat.introduced_prompt = chat.introduced_prompt.and_then(f);
                if let Some(burst) = &mut chat.burst {
                    match f(burst.prompt) {
                        Some(prompt) => burst.prompt = prompt,
                        None => chat.burst = None,
                    }
                }
            }
            Mode::Mono(mono) => {
                mono.groups.get_mut().clear();
            }
            Mode::Document(_) | Mode::Activity(_) => {}
        }
        self.hover_rows.clear();
        self.hovered_turn = None;
        self.hovered_prompt = None;
        self.hovered_prompt_actions = None;
        self.phase_layouts.clear();
        self.selection.clear();
    }
    /// Forget older pages; the next history numbers rows from the window again.
    fn drop_older_history(&mut self) {
        let base = std::mem::take(&mut self.base);
        self.history_before = None;
        self.window_before = None;
        if base > 0 {
            self.shift_rows(&|row| row.checked_sub(base));
        }
    }

    /// Drops the rows after the first `len` of the store's, which the host
    /// has removed.
    pub(crate) fn truncate_source(&mut self, len: usize, cx: &mut Context<Self>) {
        let keep = self.base + len;
        if self.source.len() > keep {
            let rows = self.source[self.base..keep].to_vec();
            self.replace_history(rows, cx);
        }
    }

    pub(crate) fn replace_history(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) {
        self.replace_prepared_history(PreparedHistory::new(rows, self.mode.is_mono()), cx);
    }
    fn replace_prepared_history(&mut self, history: PreparedHistory, cx: &mut Context<Self>) {
        let len = history.rows.len();
        self.drop_older_history();
        self.selection.clear();
        self.history_position = None;
        self.history_loading = false;
        self.history_requested = false;
        self.history_search = None;
        self.history_jump = None;
        self.active_provider_turn_id = None;
        self.search_match = None;
        self.outline = Default::default();
        match &mut self.mode {
            Mode::Chat(chat) => {
                chat.anchor_turn = None;
                chat.prompt_rise = None;
                chat.prompt_rise_pending = false;
                chat.introduced_prompt = None;
            }
            Mode::Mono(mono) => {
                mono.groups.get_mut().clear();
            }
            Mode::Document(_) | Mode::Activity(_) => {}
        }
        self.turns.retain(|&start, _| start < len);
        self.indexed.replaced(len);
        self.agent_panels
            .renumber(&|row| (row < len).then_some(row));
        self.tool_details.retain_sources(len);
        self.tool_cache.retain_sources(len);
        self.work_item_cards.retain_sources(len);
        self.phase_layouts.clear();
        self.attachment_images.clear();
        self.visuals.clear();
        self.visual_entrances.clear();
        self.markdown_cache = Default::default();
        self.measurements = Default::default();
        self.motions.clear();
        self.hover_rows.clear();
        self.hovered_turn = None;
        self.hovered_prompt = None;
        self.hovered_prompt_actions = None;
        self.reflow = Default::default();
        self.follow = Default::default();
        self.history_generation = self.history_generation.wrapping_add(1);
        self.highlight_epoch = self.highlight_epoch.wrapping_add(1);
        self.fence_highlights.clear();
        self.restore_prepared_history(history, cx);
    }
    /// A conservative payload estimate, including the source, parsed markdown
    /// and presentation copies. The inactive cache also has a session count cap.
    pub(crate) fn history_weight(&self) -> usize {
        self.source_bytes
            .saturating_mul(crate::memory_policy::HISTORY_COPIES)
            .saturating_add(
                self.source
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Row>()),
            )
            .saturating_add(self.fence_highlights.bytes())
            .saturating_add(self.markdown_cache.retained_bytes())
            // Charge each retained interpreter's cap to the inactive cache.
            .saturating_add(
                self.visuals
                    .len()
                    .saturating_mul(monocode_core::visual::MEMORY_LIMIT_BYTES),
            )
    }
    pub(crate) fn suspend_history(&mut self, cx: &mut Context<Self>) -> bool {
        let mode_busy = match &self.mode {
            Mode::Chat(chat) => chat.target_action.is_some(),
            Mode::Mono(mono) => !mono.pending.is_empty(),
            Mode::Document(_) | Mode::Activity(_) => false,
        };
        if self.visible
            || self.streaming
            || self.history_position.is_some()
            || mode_busy
            || self.saved_draft.is_some()
            || !self.indexed.note_pending.is_empty()
        {
            return false;
        }
        let offset = self.list.logical_scroll_top();
        let base = self.base;
        self.drop_older_history();
        self.selection.clear();
        self.history_position = Some(HistoryPosition {
            key: self
                .rows
                .get(offset.item_ix)
                .and_then(|row| row.key.renumbered(|at| at.checked_sub(base))),
            offset,
            following: self.list.is_following_tail(),
        });
        self.source = Default::default();
        self.work.changed(0);
        self.response_prose = HashMap::new();
        self.source_bytes = 0;
        self.history_start = 0;
        self.history_loading = false;
        self.history_requested = false;
        self.history_search = None;
        self.history_jump = None;
        self.indexed.release();
        self.outline = Default::default();
        match &mut self.mode {
            Mode::Chat(chat) => chat.commit_files.clear(),
            Mode::Mono(mono) => {
                mono.groups = Default::default();
                mono.taken = Vec::new();
            }
            Mode::Document(_) | Mode::Activity(_) => {}
        }
        self.attachment_images = Default::default();
        self.visuals.clear();
        self.visual_entrances = HashMap::new();
        self.messages = Vec::new();
        self.rows = Vec::new();
        self.tool_cache = Default::default();
        self.agent_panels.release_derived();
        self.markdown_cache = Default::default();
        self.measurements = Default::default();
        self.phase_layouts = HashMap::new();
        self.motions = HashMap::new();
        self.hover_rows = HashMap::new();
        self.hovered_turn = None;
        self.hovered_prompt = None;
        self.hovered_prompt_actions = None;
        self.action_anchors = HashMap::new();
        self.reflow = Default::default();
        self.follow = Default::default();
        self.history_generation = self.history_generation.wrapping_add(1);
        // A running syntax task owns its input until completion; its old epoch
        // cannot repopulate this cache after suspension or after a quick reopen.
        self.highlight_epoch = self.highlight_epoch.wrapping_add(1);
        self.fence_highlights.clear();
        self.list.reset(1);
        cx.notify();
        true
    }
    #[cfg(test)]
    pub(crate) fn restore_history(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) {
        self.restore_prepared_history(PreparedHistory::new(rows, self.mode.is_mono()), cx);
    }
    pub(crate) fn restore_prepared_history(
        &mut self,
        history: PreparedHistory,
        cx: &mut Context<Self>,
    ) {
        let position = self.history_position.take();
        self.drop_older_history();
        // Reopening also handles a source that became empty in another window.
        self.source = Default::default();
        self.work.changed(0);
        if let Some(mono) = self.mode.mono_mut() {
            mono.groups.get_mut().clear();
        }
        self.response_prose.clear();
        self.indexed.published.clear();
        self.source_bytes = 0;
        self.messages = Vec::new();
        self.rows = Vec::new();
        self.history_start = 0;
        self.history_loading = false;
        self.history_requested = false;
        self.list.reset(1);
        self.install_prepared_history(history, cx);
        if let Some(position) = position {
            // The reader may have left it above the newest page.
            if !position.following
                && let Some(RowKey { at: row, .. }) = position.key
                && row < self.history_start
            {
                self.history_start = page_start(&self.source, row + 1);
                self.rebuild(self.history_start, cx);
            }
            if position.following {
                self.list.set_follow_mode(FollowMode::Tail);
                self.list.scroll_to_end();
            } else {
                self.list.pause_following_tail();
                let item_ix = position
                    .key
                    .and_then(|key| self.rows.iter().position(|row| row.key == key))
                    .unwrap_or(position.offset.item_ix.min(self.rows.len()));
                self.list.scroll_to(ListOffset {
                    item_ix,
                    offset_in_item: position.offset.offset_in_item,
                });
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn long_mono(turns: usize) -> Vec<Row> {
        (0..turns).flat_map(|turn| [
            Row { role: RowRole::User, text: format!("Question {turn}"), first: true, sent_at: Some(turn as u64), action: None },
            Row { role: RowRole::Assistant, text: format!("Answer **{turn}**.\n\nA second paragraph with [a link](https://example.com)."), first: true, sent_at: None, action: None },
        ]).collect()
    }

    #[gpui::test]
    fn long_mono_initial_display_and_live_patches_keep_history_unmaterialized(
        cx: &mut TestAppContext,
    ) {
        let source = long_mono(5_000);
        let prepared = PreparedHistory::new(source, true);
        assert_eq!(prepared.parsers.len(), PAGE_TURNS);
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            view.install_prepared_history(prepared, cx);
            assert_eq!(view.source.len(), 10_000);
            assert_eq!(view.messages.len(), PAGE_TURNS * 2);
            assert!(
                view.rows.len() < 100,
                "initial layout must depend on the recent page"
            );
            assert_eq!(view.messages[0].start, 9_980);
            assert_eq!(
                view.source[0].text, "Question 0",
                "the archived source remains available"
            );
            view.streaming = true;
            let mut next = long_mono(1);
            next[0].text = "New question".into();
            next[1].text = "New answer".into();
            view.patch(10_000, next, cx);
            assert_eq!(view.source.len(), 10_002);
            assert!(view.messages.len() <= (PAGE_TURNS + 1) * 2);
            assert_eq!(view.messages.last().unwrap().start, 10_001);
            assert_eq!(view.source[0].text, "Question 0");
        });
    }

    #[gpui::test]
    fn internal_mono_reports_also_keep_the_initial_display_bounded(cx: &mut TestAppContext) {
        let mut rows = long_mono(1_000);
        for row in &mut rows {
            if row.is_prompt() {
                row.role = "mono-system".into();
            }
        }
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            view.install_prepared_history(PreparedHistory::new(rows, true), cx);
            assert_eq!(view.messages.len(), PAGE_TURNS * 2);
            assert_eq!(view.messages[0].start, 1_980);
            assert!(view.rows.len() < 100);
            assert!(
                view.rows
                    .iter()
                    .any(|row| matches!(row.body, Body::WorkLine { .. }))
            );
            assert_eq!(view.source.len(), 2_000);
        });
    }

    #[gpui::test]
    fn mono_group_cache_follows_changed_prompt_boundaries(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            let mut rows = long_mono(2);
            rows[2].role = "mono-system".into();
            view.patch(0, rows, cx);
            assert_eq!(view.mono_group_start(3), 1);
            let mut prompt = view.source[2].clone();
            prompt.role = "user".into();
            view.patch(2, vec![prompt], cx);
            assert_eq!(view.mono_group_start(3), 3);
        });
    }

    #[gpui::test]
    fn older_mono_pages_preserve_the_reading_anchor_and_search_reaches_archived_rows(
        cx: &mut TestAppContext,
    ) {
        let view = cx.new(|_| TranscriptView::new());
        let (key, offset) = view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            view.install_prepared_history(PreparedHistory::new(long_mono(35), true), cx);
            view.list.pause_following_tail();
            let offset = ListOffset {
                item_ix: 4,
                offset_in_item: px(7.),
            };
            view.list.scroll_to(offset);
            let key = view.rows[4].key;
            view.load_older_history(cx);
            view.load_older_history(cx);
            (key, offset.offset_in_item)
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert!(!view.history_loading);
            assert_eq!(
                view.messages[0].start, 30,
                "one request adds ten earlier turns"
            );
            let restored = view.list.logical_scroll_top();
            assert_eq!(view.rows[restored.item_ix].key, key);
            assert_eq!(restored.offset_in_item, offset);
            view.reveal_search(1, "Answer", cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, _| {
            assert_eq!(view.search_match, Some((1, "Answer".into())));
            assert!(view.messages.iter().any(|message| message.start == 1));
            assert_eq!(view.source.len(), 70);
        });
    }

    #[gpui::test]
    fn paged_mono_reads_older_turns_above_a_window_whose_rows_keep_their_numbers(
        cx: &mut TestAppContext,
    ) {
        use monocode_core::agent::TurnInfo;
        let full = long_mono(35);
        // A store whose window starts at row 50 and whose cursors are rows.
        let pager: HistoryPager = {
            let full = full.clone();
            Arc::new(move |before, all| {
                let before = before as usize;
                let start = if all || before <= 20 { 0 } else { before - 20 };
                let turns = HashMap::from([(
                    1,
                    TurnInfo {
                        model: format!("Model {}", start / 2),
                        ..Default::default()
                    },
                )]);
                Ok(HistoryPage {
                    rows: full[start..before].to_vec(),
                    turns,
                    before: (start > 0).then_some(start as i64),
                })
            })
        };
        let view = cx.new(|_| TranscriptView::new());
        let key = view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            view.install_prepared_history(PreparedHistory::new(full[50..].to_vec(), true), cx);
            view.set_history_pager(Some(50), Some(pager));
            view.set_turns(HashMap::from([(
                1,
                TurnInfo {
                    model: "Window".into(),
                    ..Default::default()
                },
            )]));
            assert!(!view.history_complete());
            view.list.pause_following_tail();
            view.list.scroll_to(ListOffset {
                item_ix: 2,
                offset_in_item: px(5.),
            });
            let key = view.rows[2].key;
            view.load_older_history(cx);
            key
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert!(!view.history_loading);
            assert_eq!(view.base, 20);
            assert_eq!(view.source_rows(), &full[50..]);
            assert_eq!(view.history_rows(), &full[30..]);
            assert_eq!(view.messages[0].start, 0, "the page is displayed");
            assert_eq!(view.turns[&1].model, "Model 15");
            assert_eq!(view.turns[&21].model, "Window");
            assert_eq!(view.window_turns()[&1].model, "Window");
            assert_eq!(view.window_turns().len(), 1);
            let restored = view.list.logical_scroll_top();
            assert_eq!(
                view.rows[restored.item_ix].key,
                RowKey::new(key.at + 20, key.slot)
            );
            assert_eq!(restored.offset_in_item, px(5.));

            // Live patches stay in the store's numbering.
            view.patch(20, long_mono(1)[..1].to_vec(), cx);
            assert_eq!(view.source_rows().len(), 21);
            assert_eq!(view.history_rows()[40].text, "Question 0");

            view.reveal_saved_search(1, "Answer", cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert!(view.history_complete());
            assert_eq!(view.base, 50);
            assert_eq!(view.history_rows()[..70], full[..]);
            assert_eq!(view.search_match, Some((1, "Answer".into())));
            assert_eq!(view.turns[&1].model, "Model 0");
            assert_eq!(view.turns[&31].model, "Model 15");
            assert_eq!(view.turns[&51].model, "Window");

            // Reopening numbers rows from the window again.
            view.restore_history(full[50..].to_vec(), cx);
            assert_eq!(view.base, 0);
            assert_eq!(view.history_rows(), &full[50..]);
            assert_eq!(view.turns.len(), 1);
            assert_eq!(view.turns[&1].model, "Window");
        });
    }

    #[gpui::test]
    fn steered_turn_joined_turn_follows_history_pages_and_window_conversion(
        cx: &mut TestAppContext,
    ) {
        use monocode_core::agent::TurnInfo;
        let older = vec![
            Row {
                role: RowRole::User,
                text: "Old first".into(),
                first: true,
                sent_at: Some(1),
                action: None,
            },
            Row {
                role: RowRole::Tool,
                text: "{}".into(),
                first: true,
                sent_at: None,
                action: None,
            },
            Row {
                role: RowRole::User,
                text: "Old steer".into(),
                first: true,
                sent_at: Some(2),
                action: None,
            },
            Row {
                role: RowRole::Assistant,
                text: "Old done".into(),
                first: true,
                sent_at: None,
                action: None,
            },
        ];
        let k = older.len();
        let window_rows = vec![
            Row {
                role: RowRole::User,
                text: "First".into(),
                first: true,
                sent_at: Some(10),
                action: None,
            },
            Row {
                role: RowRole::Tool,
                text: "{}".into(),
                first: true,
                sent_at: None,
                action: None,
            },
            Row {
                role: RowRole::User,
                text: "Steer".into(),
                first: true,
                sent_at: Some(11),
                action: None,
            },
            Row {
                role: RowRole::Assistant,
                text: "Done".into(),
                first: true,
                sent_at: None,
                action: None,
            },
        ];
        let page = older;
        let pager: HistoryPager = Arc::new(move |_, _| {
            Ok(HistoryPage {
                rows: page.clone(),
                turns: HashMap::from([
                    (
                        1,
                        TurnInfo {
                            model: "Old".into(),
                            ..Default::default()
                        },
                    ),
                    (
                        3,
                        TurnInfo {
                            joined_turn: Some(1),
                            model: "Old".into(),
                            ..Default::default()
                        },
                    ),
                ]),
                before: None,
            })
        });
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            view.install_prepared_history(PreparedHistory::new(window_rows, true), cx);
            view.set_history_pager(Some(k as i64), Some(pager));
            view.set_turns(HashMap::from([
                (
                    1,
                    TurnInfo {
                        model: "M".into(),
                        ..Default::default()
                    },
                ),
                (
                    3,
                    TurnInfo {
                        joined_turn: Some(1),
                        model: "M".into(),
                        ..Default::default()
                    },
                ),
            ]));
            assert_eq!(view.mono_group_start(3), 1);
            view.load_older_history(cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert_eq!(view.base, k);
            assert_eq!(view.turns[&3].joined_turn, Some(1));
            assert_eq!(view.mono_group_start(3), 1);
            assert_eq!(
                view.turns[&(k + 3)].joined_turn,
                Some(k + 1),
                "prepending older rows shifts joined_turn alongside turn keys"
            );
            assert_eq!(
                view.mono_group_start(k + 3),
                k + 1,
                "steered turn keeps its group after prepending older history"
            );
            assert_eq!(view.window_turns()[&3].joined_turn, Some(1));

            // Steer a live turn while older history is loaded (base > 0).
            view.streaming(true, cx);
            view.patch(
                4,
                vec![
                    Row {
                        role: RowRole::User,
                        text: "Second".into(),
                        first: true,
                        sent_at: Some(20),
                        action: None,
                    },
                    Row {
                        role: RowRole::Tool,
                        text: "{}".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                ],
                cx,
            );
            view.patch(
                6,
                vec![
                    Row {
                        role: RowRole::User,
                        text: "Live steer".into(),
                        first: true,
                        sent_at: Some(21),
                        action: None,
                    },
                    Row {
                        role: RowRole::Assistant,
                        text: "Reply".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                ],
                cx,
            );
            view.streaming(false, cx);
            assert_eq!(view.turns[&(k + 7)].joined_turn, Some(k + 5));
            assert_eq!(view.mono_group_start(k + 7), k + 5);

            let receipts = view.window_turns();
            assert_eq!(
                receipts[&7].joined_turn,
                Some(5),
                "window_turns converts joined_turn to store-relative numbering"
            );
            assert_eq!(
                projection::group_parent(view.source_rows(), &receipts, 7),
                Some(5),
                "mobile projection sees store-relative joined_turn"
            );

            // set_turns converts store-relative joined_turn back into view numbering.
            view.set_turns(receipts);
            assert_eq!(view.turns[&(k + 3)].joined_turn, Some(k + 1));
            assert_eq!(view.turns[&(k + 7)].joined_turn, Some(k + 5));
            assert_eq!(view.mono_group_start(k + 7), k + 5);

            // A joined_turn pointing into an older page (<= base) is dropped on window conversion.
            view.turns.get_mut(&(k + 3)).unwrap().joined_turn = Some(k);
            assert_eq!(view.window_turns()[&3].joined_turn, None);
            view.turns.get_mut(&(k + 3)).unwrap().joined_turn = Some(k + 1);

            // Dropping older history shifts joined_turn back into window numbering.
            view.drop_older_history();
            assert_eq!(view.turns[&3].joined_turn, Some(1));
            assert_eq!(view.turns[&7].joined_turn, Some(5));
        });
    }

    #[gpui::test]
    fn rows_a_host_removed_leave_the_transcript(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        let rows = long_chat(3);
        let all = rows.len();
        view.update(cx, |view, cx| {
            view.install_prepared_history(PreparedHistory::new(rows.clone(), false), cx);
            view.truncate_source(all, cx);
            assert_eq!(view.source_rows().len(), all, "nothing was removed");
            view.truncate_source(2, cx);
            assert_eq!(view.source_rows(), &rows[..2]);
        });
    }

    #[gpui::test]
    fn replacing_history_discards_an_in_flight_mono_page(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            view.install_prepared_history(PreparedHistory::new(long_mono(25), true), cx);
            view.load_older_history(cx);
            view.replace_history(long_mono(1), cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, _| {
            assert!(!view.history_loading);
            assert_eq!(view.source.len(), 2);
            assert_eq!(view.messages.len(), 2);
            assert_eq!(view.history_start, 0);
        });
        view.update(cx, |view, cx| view.replace_history(Vec::new(), cx));
        view.update(cx, |view, _| {
            assert!(view.source.is_empty() && view.messages.is_empty());
            assert_eq!(view.history_start, 0);
        });
    }

    fn long_chat(turns: usize) -> Vec<Row> {
        (0..turns)
            .flat_map(|turn| {
                let mut call = monocode_core::tool::ToolCall::new(&format!("t{turn}"), "Bash");
                call.input = format!(r#"{{"command":"rg needle-{turn} src"}}"#);
                call.output = "match\n".repeat(20).into();
                call.state = monocode_core::tool::ToolState::Completed;
                [
                    ("user", format!("Question {turn}")),
                    ("tool", serde_json::to_string(&call).unwrap()),
                    ("assistant", format!("Answer **{turn}**.\n\nMore of it.")),
                ]
            })
            .map(|(role, text)| Row {
                role: role.into(),
                text,
                first: true,
                sent_at: None,
                action: None,
            })
            .collect()
    }

    #[gpui::test]
    fn a_long_chat_shows_its_newest_turns_and_reads_older_ones_on_the_way_up(
        cx: &mut TestAppContext,
    ) {
        let prepared = PreparedHistory::new(long_chat(300), false);
        assert_eq!(
            prepared.parsers.len(),
            PAGE_TURNS,
            "only the shown replies are parsed"
        );
        let view = cx.new(|_| TranscriptView::new());
        let key = view.update(cx, |view, cx| {
            view.install_prepared_history(prepared, cx);
            assert_eq!(view.source.len(), 900, "every row stays in the source");
            assert_eq!(view.messages.len(), PAGE_TURNS * 3);
            assert_eq!(view.messages[0].start, 870);
            assert!(view.rows.len() < 100);
            assert!(matches!(view.rows[0].body, Body::Plain(_)));
            assert_eq!(view.outline_prompts_for_test().len(), 300);

            // A reply that streams afterwards leaves the older turns unshown.
            view.streaming(true, cx);
            view.patch(
                900,
                vec![
                    Row {
                        role: "user".into(),
                        text: "One more".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                    Row {
                        role: "assistant".into(),
                        text: "Sure.".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                ],
                cx,
            );
            view.streaming(false, cx);
            assert_eq!(view.messages[0].start, 870);

            view.list.pause_following_tail();
            view.list.scroll_to(ListOffset {
                item_ix: 3,
                offset_in_item: px(4.),
            });
            let key = view.rows[3].key;
            view.load_older_history(cx);
            key
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert_eq!(view.messages[0].start, 840, "ten more turns are shown");
            let top = view.list.logical_scroll_top();
            assert_eq!(view.rows[top.item_ix].key, key, "the row being read stays");
            assert_eq!(top.offset_in_item, px(4.));
            view.reveal_search(301, "needle-100", cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, _| {
            assert_eq!(view.search_match, Some((301, "needle-100".into())));
            assert!(view.messages.iter().any(|message| message.start == 301));
        });
    }

    #[gpui::test]
    fn an_outline_prompt_above_the_shown_turns_is_read_and_scrolled_to(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.install_prepared_history(PreparedHistory::new(long_chat(40), false), cx);
            assert_eq!(view.history_start, 90);
            view.jump_to_prompt(15, cx);
            assert!(view.history_loading);
        });
        cx.run_until_parked();
        view.update(cx, |view, _| {
            assert!(!view.history_loading && view.history_jump.is_none());
            assert_eq!(view.history_start, 0, "prompt 15 is in the first ten turns");
            let top = view.list.logical_scroll_top();
            assert_eq!(view.rows[top.item_ix].key.at, 15);
            assert_eq!(top.offset_in_item, px(0.));
            assert!(!view.list.is_following_tail());
        });
    }

    #[gpui::test]
    fn a_suspended_chat_reopens_on_the_older_turn_being_read(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        let key = view.update(cx, |view, cx| {
            view.visible(false, cx);
            view.install_prepared_history(PreparedHistory::new(long_chat(40), false), cx);
            view.jump_to_prompt(30, cx);
            view.history_start
        });
        assert_eq!(key, 90);
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            let top = view.list.logical_scroll_top();
            let key = view.rows[top.item_ix].key;
            assert_eq!(key.at, 30);
            assert!(view.suspend_history(cx));
            view.restore_prepared_history(PreparedHistory::new(long_chat(40), false), cx);
            assert!(view.history_start <= 30, "the turn being read is shown");
            assert!(
                view.history_start > 0,
                "turns above it stay unshown until they are scrolled to"
            );
            let top = view.list.logical_scroll_top();
            assert_eq!(view.rows[top.item_ix].key, key);
        });
    }

    #[gpui::test]
    fn renumbering_rows_moves_the_copied_message_and_code_block_with_their_rows(
        cx: &mut TestAppContext,
    ) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.copied.flash(
                Copied::Prompt(4),
                PROMPT_COPIED,
                |view| &mut view.copied,
                cx,
            );
            view.shift_rows(&|row| Some(row + 20));
            assert!(view.copied.is_shown(&Copied::Prompt(24)));
            assert!(!view.copied.is_shown(&Copied::Prompt(4)));
            view.copied.flash(
                Copied::Fence(RowKey::prose(24, 1)),
                CODE_COPIED,
                |view| &mut view.copied,
                cx,
            );
            view.shift_rows(&|row| Some(row + 20));
            assert!(view.copied.is_shown(&Copied::Fence(RowKey::prose(44, 1))));
            view.shift_rows(&|row| row.checked_sub(1_000));
            assert!(!view.copied.is_shown(&Copied::Fence(RowKey::prose(44, 1))));
            assert!(!view.copied.is_shown(&Copied::Prompt(44)));
        });
    }

    #[gpui::test]
    fn a_tool_the_reader_opened_stays_open_when_rows_are_renumbered(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, _| {
            view.tool_details.toggle(3, "call");
            view.shift_rows(&|row| Some(row + 20));
            assert!(view.tool_details.is_open(23, "call"));
            assert!(!view.tool_details.is_open(3, "call"));
            view.shift_rows(&|row| row.checked_sub(30));
            assert!(!view.tool_details.is_open(23, "call"));
        });
    }

    fn rows() -> Vec<Row> {
        vec![
            Row {
                role: RowRole::User,
                text: "Find the needle".into(),
                first: true,
                sent_at: Some(7),
                action: None,
            },
            Row {
                role: RowRole::Assistant,
                text: "needle answer\n\nsecond paragraph".into(),
                first: true,
                sent_at: Some(8),
                action: None,
            },
        ]
    }

    #[gpui::test]
    fn suspended_history_releases_payload_and_restores_search_folds_and_scroll(
        cx: &mut TestAppContext,
    ) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.visible(false, cx);
            let original = rows();
            view.patch(0, original.clone(), cx);
            view.reveal_search(1, "needle", cx);
            view.indexed.phases.insert(1, true);
            let offset = view.list.logical_scroll_top();
            let key = view.rows.get(offset.item_ix).unwrap().key;
            assert!(view.history_weight() > 0);
            let epoch = view.highlight_epoch;
            assert!(view.suspend_history(cx));
            assert!(view.source.is_empty() && view.rows.is_empty() && view.messages.is_empty());
            assert_eq!(view.history_weight(), 0);
            assert_ne!(view.highlight_epoch, epoch);
            assert!(!view.suspend_history(cx));
            view.restore_history(original.clone(), cx);
            assert_eq!(view.source.len(), original.len());
            assert_eq!(view.source[0].sent_at, Some(7));
            assert_eq!(view.search_match, Some((1, "needle".into())));
            assert!(view.indexed.expanded.contains(&1));
            assert_eq!(view.indexed.phases.get(&1), Some(&true));
            assert!(!view.list.is_following_tail());
            let restored = view.list.logical_scroll_top();
            assert_eq!(view.rows[restored.item_ix].key, key);
            assert_eq!(restored.offset_in_item, offset.offset_in_item);
        });
    }

    #[gpui::test]
    fn visible_running_and_unsaved_action_histories_are_pinned(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.patch(0, rows(), cx);
            assert!(!view.suspend_history(cx));
            view.visible(false, cx);
            view.streaming = true;
            assert!(!view.suspend_history(cx));
            view.streaming = false;
            view.indexed.note_pending.insert(1);
            assert!(!view.suspend_history(cx));
            view.indexed.note_pending.clear();
            assert!(view.suspend_history(cx));
            view.restore_history(Vec::new(), cx);
            assert!(view.source.is_empty());
            assert!(view.history_position.is_none());
        });
    }
    fn text_row(role: &str, text: &str) -> Row {
        Row {
            role: role.into(),
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        }
    }

    /// A Mono whose window holds a published visual, a placed copy of it and
    /// two prompts, with `older` rows in the store above.
    fn paged_window(older: Vec<Row>) -> (PreparedHistory, HistoryPager) {
        let visual = r#"{"id":"v1","title":"Chart","source":"return () => visual.text('Ready');"}"#;
        let window = vec![
            text_row("user", "Q2"),
            text_row("visual", visual),
            text_row("assistant", "Look: ![chart](visual:v1)"),
            text_row("user", "Q3"),
            text_row("assistant", "Done"),
        ];
        let page = older;
        let pager: HistoryPager = Arc::new(move |_, _| {
            Ok(HistoryPage {
                rows: page.clone(),
                turns: HashMap::new(),
                before: None,
            })
        });
        (PreparedHistory::new(window, true), pager)
    }

    #[gpui::test]
    fn an_older_page_moves_the_state_kept_by_row_down_with_the_rows(cx: &mut TestAppContext) {
        let older = long_mono(2);
        let k = older.len();
        let (window, pager) = paged_window(older);
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            view.install_prepared_history(window, cx);
            view.set_history_pager(Some(k as i64), Some(pager));
            assert_eq!(view.outline_prompts_for_test(), [0, 3]);
            let (at, document) = view.published("v1").unwrap();
            assert_eq!(at, 1);
            let _ = view.visual_view(at, document, cx);
            view.load_older_history(cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, _| {
            assert_eq!(view.base, k);
            assert_eq!(
                view.outline_prompts_for_test(),
                [0, 2, k, k + 3],
                "the page's prompts join the ones already listed, in order"
            );
            assert_eq!(
                view.indexed.published.cached("v1"),
                Some(k + 1),
                "the published visual is found where it now is, without a new look"
            );
            assert!(view.visuals.contains(&(k + 1)));
        });
    }

    #[gpui::test]
    fn dropping_older_pages_moves_the_state_back_and_drops_theirs(cx: &mut TestAppContext) {
        let older = long_mono(2);
        let k = older.len();
        let (window, pager) = paged_window(older);
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.mono_mode("mono", 0xffffff, "Mono", cards::stub());
            view.install_prepared_history(window, cx);
            view.set_history_pager(Some(k as i64), Some(pager));
            view.load_older_history(cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.indexed
                .phase_tiles
                .insert(1, cx.new(|_| crate::phase_tile::PhaseTile::new()));
            view.indexed
                .phase_tiles
                .insert(k + 2, cx.new(|_| crate::phase_tile::PhaseTile::new()));
            view.drop_older_history();
            assert_eq!(
                view.indexed.phase_tiles.keys().copied().collect::<Vec<_>>(),
                [2]
            );
            assert_eq!(view.outline_prompts_for_test(), [0, 3]);
        });
    }

    #[gpui::test]
    fn replacing_the_history_drops_the_state_kept_for_rows_that_are_gone(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.patch(0, long_chat(4), cx);
            for at in [1, 10] {
                view.indexed.seen_steps.insert(at);
                view.indexed.step_queue.insert(at, Instant::now());
                view.indexed.fold_targets.insert(at, Some(at + 1));
                view.indexed
                    .elapsed
                    .insert(at, std::time::Duration::from_secs(1));
                view.indexed.reactions.insert(at, ("x".into(), None));
                view.indexed.expanded_prompts.insert(at);
            }
            view.replace_history(long_chat(1), cx);
            assert!(view.indexed.seen_steps.contains(&1));
            assert!(!view.indexed.seen_steps.contains(&10));
            assert_eq!(
                view.indexed.step_queue.keys().copied().collect::<Vec<_>>(),
                [1]
            );
            assert_eq!(
                view.indexed
                    .fold_targets
                    .keys()
                    .copied()
                    .collect::<Vec<_>>(),
                [1]
            );
            assert_eq!(
                view.indexed.elapsed.keys().copied().collect::<Vec<_>>(),
                [1]
            );
            assert_eq!(
                view.indexed.reactions.keys().copied().collect::<Vec<_>>(),
                [1]
            );
            assert_eq!(
                view.indexed
                    .expanded_prompts
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                [1]
            );
        });
    }

    #[gpui::test]
    fn renumbering_the_rows_moves_their_tiles_with_them(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.indexed
                .phase_tiles
                .insert(2, cx.new(|_| crate::phase_tile::PhaseTile::new()));
            view.indexed
                .work_tiles
                .insert(3, cx.new(|_| crate::phase_tile::PhaseTile::new()));
            view.indexed.renumber(&|row| Some(row + 4));
            assert_eq!(
                view.indexed.phase_tiles.keys().copied().collect::<Vec<_>>(),
                [6]
            );
            assert_eq!(
                view.indexed.work_tiles.keys().copied().collect::<Vec<_>>(),
                [7]
            );
        });
    }

    #[gpui::test]
    fn a_rebuild_keeps_the_tiles_and_scrolls_of_the_rows_it_shows_and_drops_the_rest(
        cx: &mut TestAppContext,
    ) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.patch(0, long_chat(2), cx);
            view.indexed.work_folds.insert(1, true);
            view.rebuild(0, cx);
            let phase = view
                .rows
                .iter()
                .find_map(|row| match row.body {
                    Body::Phase { group, .. } => Some(group),
                    _ => None,
                })
                .expect("the tool call is a phase");
            let work = view
                .rows
                .iter()
                .find_map(|row| match row.body {
                    Body::WorkLine { turn, .. } => Some(turn),
                    _ => None,
                })
                .expect("the reply shows its work");
            let tile =
                |cx: &mut Context<TranscriptView>| cx.new(|_| crate::phase_tile::PhaseTile::new());
            for key in [phase, 99] {
                view.indexed.phase_tiles.insert(key, tile(cx));
                view.indexed
                    .phase_scrolls
                    .insert(key, super::live_phase::LiveScroll::default());
            }
            for key in [work, 99] {
                view.indexed.work_tiles.insert(key, tile(cx));
            }
            view.rebuild(0, cx);
            assert_eq!(
                view.indexed.phase_tiles.keys().copied().collect::<Vec<_>>(),
                [phase]
            );
            assert_eq!(
                view.indexed
                    .phase_scrolls
                    .keys()
                    .copied()
                    .collect::<Vec<_>>(),
                [phase]
            );
            assert_eq!(
                view.indexed.work_tiles.keys().copied().collect::<Vec<_>>(),
                [work]
            );
        });
    }

    #[gpui::test]
    fn suspending_gives_back_what_rows_rebuild_and_commit_lookups(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.visible(false, cx);
            view.patch(0, rows(), cx);
            view.indexed
                .phase_tiles
                .insert(1, cx.new(|_| crate::phase_tile::PhaseTile::new()));
            view.indexed.seen_steps.insert(1);
            view.mode
                .chat_mut()
                .unwrap()
                .commit_files
                .insert("abc".into(), super::git_turns::CommitFilesState::Loading);
            assert!(view.suspend_history(cx));
            assert!(view.indexed.phase_tiles.is_empty());
            assert!(view.mode.chat().unwrap().commit_files.is_empty());
            assert!(
                view.indexed.seen_steps.contains(&1),
                "what the reader set stays"
            );
        });
    }

    #[gpui::test]
    fn a_shorter_snapshot_removes_the_rows_it_no_longer_has(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            let long = long_chat(3);
            let short = long[..long.len() - 3].to_vec();
            view.install_prepared_history(PreparedHistory::new(long, false), cx);
            assert!(view.messages.iter().any(|m| m.start >= short.len()));
            view.install_prepared_history(PreparedHistory::new(short.clone(), false), cx);
            assert_eq!(view.source_rows(), &short[..]);
            assert!(
                view.messages.iter().all(|m| m.start < short.len()),
                "no message of the removed turn stays"
            );
            assert!(view.rows.iter().all(|row| row.key.at < short.len()));
        });
    }

    #[gpui::test]
    fn a_saved_draft_and_a_history_with_a_failed_agent_run_land_the_same_either_way(
        cx: &mut TestAppContext,
    ) {
        let mut call = monocode_core::tool::ToolCall::new("agent", "Agent");
        call.state = monocode_core::tool::ToolState::Failed;
        call.panel = Some(monocode_core::tool::tasks::Panel::Agent(Default::default()));
        let rows = vec![
            text_row("user", "Delegate it"),
            text_row("tool", &serde_json::to_string(&call).unwrap()),
            text_row("assistant", "The run failed."),
        ];
        let draft = monocode_core::follow_up::Message {
            id: "draft".into(),
            text: "Try again".into(),
            at: rows.len(),
            ..Default::default()
        };
        let layout = |view: &TranscriptView| {
            view.rows
                .iter()
                .map(|row| (row.key, row.message))
                .collect::<Vec<_>>()
        };
        let first = cx.new(|_| TranscriptView::new());
        let draft_first = first.update(cx, |view, cx| {
            view.set_saved_draft(Some(draft.clone()), cx);
            view.install_prepared_history(PreparedHistory::new(rows.clone(), false), cx);
            layout(view)
        });
        let second = cx.new(|_| TranscriptView::new());
        let history_first = second.update(cx, |view, cx| {
            view.install_prepared_history(PreparedHistory::new(rows, false), cx);
            view.set_saved_draft(Some(draft), cx);
            layout(view)
        });
        assert_eq!(draft_first, history_first);
        assert_eq!(draft_first.last().map(|(key, _)| *key), Some(RowKey::DRAFT));
    }
}
