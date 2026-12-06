//! Syntax colours of the code fences in a transcript or a page. A fence is known by
//! where it sits, not by its code, so a fence that streams in keeps one slot
//! while its code grows: its old colours stay on screen until newer ones are
//! ready, and a result that is out of date never pushes settled fences out.
use super::Fence;
use crate::syntax::{HighlightRequest, HighlightedDocument, Syntax};
use gpui::{App, SharedString, Task};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::Hash,
    sync::Arc,
};

const MAX_ENTRIES: usize = crate::memory_policy::FENCE_ITEMS;
const MAX_BYTES: usize = crate::memory_policy::FENCE_BYTES;
const MAX_QUEUED: usize = 8;

struct Ready {
    key: u64,
    language: String,
    code: SharedString,
    doc: Option<Arc<HighlightedDocument>>,
    bytes: usize,
}

/// `Id` is a fence's row key, less the chunk it is shown in.
pub(crate) struct FenceHighlights<Id> {
    ready: HashMap<Id, Ready>,
    order: VecDeque<Id>,
    bytes: usize,
    /// Fences requested during the current render frame; never evicted while visible.
    active: HashSet<Id>,
    /// The latest version of each fence waiting for its turn.
    wanted: HashMap<Id, Arc<Fence>>,
    queue: VecDeque<Id>,
    /// The fence being highlighted; its id is gone when its row was dropped.
    running: Option<(Option<Id>, Arc<Fence>)>,
    #[cfg(test)]
    started: usize,
}

impl Ready {
    /// Whether these colours are right for `fence`, as far as its code goes.
    fn fits(&self, fence: &Fence) -> bool {
        self.key == fence.key
            || (self.language == fence.language && fence.code.starts_with(self.code.as_ref()))
    }
}

impl<Id> Default for FenceHighlights<Id> {
    fn default() -> Self {
        Self {
            ready: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            active: HashSet::new(),
            wanted: HashMap::new(),
            queue: VecDeque::new(),
            running: None,
            #[cfg(test)]
            started: 0,
        }
    }
}

impl<Id: Copy + Eq + Hash> FenceHighlights<Id> {
    #[cfg(test)]
    pub(crate) fn asked(&self) -> usize {
        self.queue.len() + usize::from(self.running.is_some()) + self.ready.len()
    }

    #[cfg(test)]
    pub(crate) fn started(&self) -> usize {
        self.started
    }

    /// Starts a render frame: trims offscreen entries back to the budget, then
    /// clears the set of visible fences so this frame can repopulate it.
    pub(crate) fn begin_frame(&mut self) {
        self.evict();
        self.active.clear();
    }

    /// The colours for `fence`: the ones made for exactly its code, or for an
    /// earlier part of it while its latest code is being highlighted.
    pub(crate) fn get(&self, id: Id, fence: &Fence) -> Option<&HighlightedDocument> {
        let ready = self.ready.get(&id)?;
        ready.fits(fence).then_some(ready.doc.as_deref()).flatten()
    }

    /// Asks for `fence` to be highlighted unless it already is, or is being.
    /// A newer version of a fence that is waiting replaces the older one.
    pub(crate) fn want(&mut self, id: Id, fence: &Arc<Fence>) {
        self.active.insert(id);
        if self
            .ready
            .get(&id)
            .is_some_and(|ready| ready.key == fence.key)
            || self
                .running
                .as_ref()
                .is_some_and(|(running, job)| *running == Some(id) && job.key == fence.key)
        {
            return;
        }
        if let Some(waiting) = self.wanted.get_mut(&id) {
            *waiting = fence.clone();
        } else if self.queue.len() < MAX_QUEUED {
            self.wanted.insert(id, fence.clone());
            self.queue.push_back(id);
        }
    }

    /// The next fence to highlight, once the previous one has finished.
    pub(crate) fn start(&mut self) -> Option<Arc<Fence>> {
        if self.running.is_some() {
            return None;
        }
        let id = self.queue.pop_front()?;
        let fence = self.wanted.remove(&id)?;
        self.running = Some((Some(id), fence.clone()));
        #[cfg(test)]
        {
            self.started += 1;
        }
        Some(fence)
    }

    /// Takes the result of the fence that `start` returned. It is kept unless
    /// the fence has since changed in a way that makes it wrong.
    pub(crate) fn finish(&mut self, doc: Option<Arc<HighlightedDocument>>) {
        let Some((Some(id), fence)) = self.running.take() else {
            return;
        };
        let current = self.wanted.get(&id).map_or(&fence, |newer| newer);
        if current.language != fence.language || !current.code.starts_with(fence.code.as_ref()) {
            return;
        }
        let bytes = if doc.is_some() { fence.code.len() } else { 0 };
        if let Some(old) = self.ready.remove(&id) {
            self.order.retain(|queued| *queued != id);
            self.bytes -= old.bytes;
        }
        self.order.push_back(id);
        self.bytes += bytes;
        self.ready.insert(
            id,
            Ready {
                key: fence.key,
                language: fence.language.clone(),
                code: fence.code.clone(),
                doc,
                bytes,
            },
        );
        self.evict();
    }

    fn evict(&mut self) {
        while self.order.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            let Some(ix) = self.order.iter().position(|id| !self.active.contains(id)) else {
                break;
            };
            let oldest = self.order.remove(ix).unwrap();
            if let Some(evicted) = self.ready.remove(&oldest) {
                self.bytes -= evicted.bytes;
            }
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Follows the rows to their new ids; `None` drops a row's fences.
    pub(crate) fn shift(&mut self, id: &dyn Fn(Id) -> Option<Id>) {
        let mut dropped = 0;
        self.ready = std::mem::take(&mut self.ready)
            .into_iter()
            .filter_map(|(fence, ready)| match id(fence) {
                Some(fence) => Some((fence, ready)),
                None => {
                    dropped += ready.bytes;
                    None
                }
            })
            .collect();
        self.bytes -= dropped;
        self.order = std::mem::take(&mut self.order)
            .into_iter()
            .filter_map(id)
            .collect();
        self.wanted = std::mem::take(&mut self.wanted)
            .into_iter()
            .filter_map(|(fence, wanted)| Some((id(fence)?, wanted)))
            .collect();
        self.queue = std::mem::take(&mut self.queue)
            .into_iter()
            .filter_map(id)
            .collect();
        self.active = std::mem::take(&mut self.active)
            .into_iter()
            .filter_map(id)
            .collect();
        if let Some((running, _)) = &mut self.running {
            *running = running.and_then(id);
        }
    }
}

/// Highlights `fence` on the background executor.
pub(crate) fn highlight_task(cx: &App, fence: &Fence) -> Task<Option<Arc<HighlightedDocument>>> {
    let code = fence.code.to_string();
    let syntax = Syntax::for_fence(&fence.language);
    cx.background_executor().spawn(async move {
        crate::syntax::highlight(HighlightRequest {
            source: &code,
            syntax: &syntax,
        })
        .ok()
        .map(Arc::new)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::highlight;

    fn prose(row: usize, n: usize) -> (usize, usize) {
        (row, n)
    }

    fn fence(code: &str) -> Arc<Fence> {
        Arc::new(Fence::new("rust", code))
    }

    fn highlighted(fence: &Fence) -> Option<Arc<HighlightedDocument>> {
        highlight(HighlightRequest {
            source: &fence.code,
            syntax: &Syntax::for_fence(&fence.language),
        })
        .ok()
        .map(Arc::new)
    }

    fn run(highlights: &mut FenceHighlights<(usize, usize)>) -> Option<Arc<Fence>> {
        let job = highlights.start()?;
        highlights.finish(highlighted(&job));
        Some(job)
    }

    #[test]
    fn a_growing_fence_is_highlighted_once_per_burst_of_deltas() {
        let id = prose(1, 0);
        let mut highlights = FenceHighlights::default();
        highlights.want(id, &fence("fn a() {}\n"));
        let first = highlights.start().unwrap();
        for tail in 1..=20 {
            highlights.want(id, &fence(&format!("fn a() {{}}\n{}", "x\n".repeat(tail))));
        }
        highlights.finish(highlighted(&first));
        let latest = fence(&format!("fn a() {{}}\n{}", "x\n".repeat(20)));
        assert!(
            highlights.get(id, &latest).is_some(),
            "the colours of the earlier code stay while the latest is made"
        );
        let job = run(&mut highlights).unwrap();
        assert_eq!(job.code, latest.code, "only the latest version is run");
        assert!(
            run(&mut highlights).is_none(),
            "no job for the deltas in between"
        );
        assert!(highlights.get(id, &latest).is_some());
        assert_eq!(highlights.ready.len(), 1);
    }

    #[test]
    fn results_of_a_growing_fence_do_not_evict_settled_fences() {
        let mut highlights = FenceHighlights::default();
        let settled: Vec<_> = (0..MAX_ENTRIES - 1)
            .map(|n| (prose(0, n), fence(&format!("let n = {n};\n"))))
            .collect();
        for (id, fence) in &settled {
            highlights.want(*id, fence);
            run(&mut highlights);
        }
        let growing = prose(9, 0);
        for tail in 0..40 {
            highlights.want(
                growing,
                &fence(&format!("let s = {};\n", "1".repeat(tail + 1))),
            );
            run(&mut highlights);
        }
        for (id, fence) in &settled {
            assert!(highlights.get(*id, fence).is_some(), "{id:?} was evicted");
        }
    }

    #[test]
    fn a_result_for_code_that_was_replaced_is_dropped() {
        let id = prose(2, 0);
        let mut highlights = FenceHighlights::default();
        highlights.want(id, &fence("let a = 1;\n"));
        let job = highlights.start().unwrap();
        highlights.want(id, &fence("let b = 2;\n"));
        highlights.finish(highlighted(&job));
        assert!(highlights.ready.is_empty());
        let replaced = run(&mut highlights).unwrap();
        assert!(highlights.get(id, &replaced).is_some());
        assert!(highlights.get(id, &fence("let a = 1;\n")).is_none());
    }

    #[test]
    fn fences_keep_their_colours_when_older_rows_are_put_above_them() {
        let mut highlights = FenceHighlights::default();
        let settled = fence("let a = 1;\n");
        highlights.want(prose(5, 0), &settled);
        run(&mut highlights);
        let streaming = fence("let b = 2;\n");
        highlights.want(prose(5, 1), &streaming);
        let job = highlights.start().unwrap();
        highlights.want(prose(6, 0), &fence("let c = 3;\n"));

        highlights.shift(&|(row, n)| Some((row + 3, n)));
        highlights.finish(highlighted(&job));
        assert!(highlights.get(prose(8, 0), &settled).is_some());
        assert!(highlights.get(prose(8, 1), &streaming).is_some());
        assert!(highlights.get(prose(5, 0), &settled).is_none());
        let job = highlights.start().unwrap();
        assert_eq!(job.code.as_ref(), "let c = 3;\n", "the queue moved too");

        highlights.shift(&|(row, n)| Some((row.checked_sub(10)?, n)));
        highlights.finish(highlighted(&job));
        assert!(highlights.ready.is_empty() && highlights.order.is_empty());
        assert_eq!(highlights.bytes(), 0);
    }

    #[test]
    fn colours_of_another_language_are_not_borrowed() {
        let id = prose(7, 0);
        let mut highlights = FenceHighlights::default();
        highlights.want(id, &fence("x = 1\n"));
        run(&mut highlights);
        let python = Arc::new(Fence::new("python", "x = 1\ny = 2\n"));
        assert!(highlights.get(id, &python).is_none());
        highlights.want(id, &python);
        let job = highlights.start().unwrap();
        highlights.want(id, &Arc::new(Fence::new("rust", "x = 1\ny = 2\nz\n")));
        highlights.finish(highlighted(&job));
        assert!(
            highlights.get(id, &python).is_none(),
            "a result for a fence that changed language is dropped"
        );
    }

    #[test]
    fn settled_colours_stay_within_the_byte_budget() {
        let mut highlights = FenceHighlights::default();
        let code = "let a = 1;\n".repeat(3_000);
        assert!(code.len() * 30 > MAX_BYTES);
        for n in 0..30 {
            highlights.begin_frame();
            highlights.want(prose(10, n), &fence(&format!("{code}let n = {n};\n")));
            run(&mut highlights);
            assert!(highlights.bytes() <= MAX_BYTES);
        }
        assert!(
            highlights.ready.len() < 30,
            "the oldest colours were evicted"
        );
    }

    #[test]
    fn the_queue_is_bounded_and_oversized_fences_keep_no_colours() {
        let mut highlights = FenceHighlights::default();
        for n in 0..MAX_QUEUED + 4 {
            highlights.want(prose(3, n), &fence(&format!("let n = {n};\n")));
        }
        assert_eq!(highlights.queue.len(), MAX_QUEUED);
        let big = fence(&"let a = 1;\n".repeat(60_000));
        let mut highlights = FenceHighlights::default();
        highlights.want(prose(4, 0), &big);
        run(&mut highlights);
        assert_eq!(highlights.bytes(), 0);
        assert!(highlights.get(prose(4, 0), &big).is_none());
    }

    #[test]
    fn visible_fences_exceeding_byte_budget_reach_a_fixed_point() {
        let mut highlights = FenceHighlights::default();
        let big = format!("{}\n", "a".repeat(MAX_BYTES / 2 + 10_000));
        let a = prose(1, 0);
        let b = prose(2, 0);
        let fence_a = Arc::new(Fence::new("", &big));
        let fence_b = Arc::new(Fence::new("", &big));
        assert!(fence_a.code.len() <= MAX_BYTES);
        assert!(fence_a.code.len() + fence_b.code.len() > MAX_BYTES);

        highlights.begin_frame();
        highlights.want(a, &fence_a);
        highlights.want(b, &fence_b);
        assert!(run(&mut highlights).is_some());

        highlights.begin_frame();
        highlights.want(a, &fence_a);
        highlights.want(b, &fence_b);
        assert!(run(&mut highlights).is_some());

        highlights.begin_frame();
        highlights.want(a, &fence_a);
        highlights.want(b, &fence_b);
        assert!(
            highlights.get(a, &fence_a).is_some(),
            "first visible fence must not be evicted by the second"
        );
        assert!(highlights.get(b, &fence_b).is_some());
        assert!(
            highlights.start().is_none(),
            "both visible fences are ready so nothing is re-queued"
        );
        assert_eq!(highlights.started(), 2);

        // Prepending older rows keeps active protection on the shifted ids.
        let shifted_a = prose(6, 0);
        let shifted_b = prose(7, 0);
        highlights.shift(&|(row, n)| Some((row + 5, n)));
        let offscreen = fence("let c = 3;\n");
        highlights.want(prose(0, 0), &offscreen);
        highlights.active.remove(&prose(0, 0));
        assert!(run(&mut highlights).is_some());
        assert!(highlights.get(shifted_a, &fence_a).is_some());
        assert!(highlights.get(shifted_b, &fence_b).is_some());
        assert!(highlights.get(prose(0, 0), &offscreen).is_none());

        // Once the viewport moves on, the oversized working set trims back within budget.
        highlights.begin_frame();
        let small = fence("let d = 4;\n");
        highlights.want(prose(9, 0), &small);
        assert!(run(&mut highlights).is_some());
        assert!(highlights.bytes() <= MAX_BYTES);
        assert!(highlights.get(prose(9, 0), &small).is_some());
    }
}
