//! Visuals are persistent transcript messages with lazily created native views.
use super::*;
use crate::visuals::VisualView;
use monocode_core::transcript::Role as RowRole;
use monocode_core::visual::VisualDocument;

/// The published visuals placed ids were looked up for, by id, with their
/// message's start. An id nothing published is remembered too: finding that
/// out walks the whole source, and a placed row asks on every render.
#[derive(Default)]
pub(super) struct Published {
    found: HashMap<String, (usize, Arc<VisualDocument>)>,
    missing: HashSet<String>,
}
impl Published {
    /// Source rows from `start` on changed; `visual` when one of them is a
    /// visual's, which can publish an id that was missing.
    pub(super) fn patched(&mut self, start: usize, visual: bool) {
        self.found.retain(|_, (at, _)| *at < start);
        if visual {
            self.missing.clear();
        }
    }
    /// The rows were renumbered. An id nothing published may be published in
    /// rows that now sit above.
    pub(super) fn renumber(&mut self, f: &dyn Fn(usize) -> Option<usize>) {
        self.found = std::mem::take(&mut self.found)
            .into_iter()
            .filter_map(|(id, (at, document))| Some((id, (f(at)?, document))))
            .collect();
        self.missing.clear();
    }
    #[cfg(test)]
    pub(super) fn cached(&self, id: &str) -> Option<usize> {
        self.found.get(id).map(|(at, _)| *at)
    }
    /// The source was replaced.
    pub(super) fn clear(&mut self) {
        self.found.clear();
        self.missing.clear();
    }
}

/// Collects the visual ids an answer places with `![caption](visual:id)`.
pub(crate) fn placements(text: &str, out: &mut HashSet<String>) {
    if !text.contains("visual:") {
        return;
    }
    let tree = crate::markdown_model::parse_full(text);
    out.extend(
        crate::markdown_model::placed_visuals(&tree)
            .into_iter()
            .map(str::to_owned),
    );
}

impl TranscriptView {
    pub(super) fn visual_view(
        &mut self,
        message: usize,
        document: Arc<VisualDocument>,
        cx: &mut Context<Self>,
    ) -> gpui::Entity<VisualView> {
        let unchanged = self.visuals.document(&message).is_some_and(|cached| {
            cached.id == document.id
                && cached.title == document.title
                && cached.source == document.source
        });
        if !unchanged {
            let motion = self
                .visual_entrances
                .entry(document.id.clone())
                .or_default()
                .clone();
            self.visuals.insert(
                message,
                document,
                motion,
                |this: &mut Self, cx| {
                    this.remeasure_visual_rows();
                    this.list
                        .remeasure_items(this.footer_ix()..this.footer_ix() + 1);
                    cx.notify();
                },
                cx,
            );
        }
        self.visuals.touch(&message).unwrap()
    }

    /// A visual's own row, for one no answer placed in its prose.
    pub(super) fn visual_row(
        &mut self,
        message: usize,
        document: Arc<VisualDocument>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let view = self.visual_view(message, document, cx);
        div()
            .w_full()
            .min_w_0()
            .py_3()
            .child(crate::visuals::titled(view, cx))
            .into_any_element()
    }

    /// The published visual `id`, by its message's start, from the source:
    /// placed visuals have no row of their own.
    pub(super) fn published(&mut self, id: &str) -> Option<(usize, Arc<VisualDocument>)> {
        if let Some(found) = self.indexed.published.found.get(id) {
            return Some(found.clone());
        }
        if self.indexed.published.missing.contains(id) {
            return None;
        }
        let mut at = self.source.len();
        while at > 0 {
            at -= 1;
            if self.source[at].role != RowRole::Visual || !self.source[at].first {
                continue;
            }
            let end = (at + 1..self.source.len())
                .find(|&i| self.source[i].first)
                .unwrap_or(self.source.len());
            let text: String = self.source[at..end]
                .iter()
                .map(|r| r.text.as_str())
                .collect();
            if !text.contains(id) {
                continue;
            }
            let Some(document) = serde_json::from_str::<VisualDocument>(&text)
                .ok()
                .filter(|d| d.id == id && d.validate().is_ok())
            else {
                continue;
            };
            let found = (at, Arc::new(document));
            self.indexed
                .published
                .found
                .insert(id.to_owned(), found.clone());
            return Some(found);
        }
        self.indexed.published.missing.insert(id.to_owned());
        None
    }

    /// `![caption](visual:id)` in an answer: the published visual, in place.
    pub(super) fn placed_visual(
        &mut self,
        id: &str,
        caption: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some((message, document)) = self.published(id) else {
            return div()
                .text_size(px(13.))
                .text_color(content(0.5))
                .child(
                    if caption.is_empty() {
                        "Visual"
                    } else {
                        caption
                    }
                    .to_owned(),
                )
                .into_any_element();
        };
        let view = self.visual_view(message, document, cx);
        div()
            .w_full()
            .min_w_0()
            .py_2()
            .child(crate::visuals::captioned(view, caption))
            .into_any_element()
    }

    /// Rows holding a visual, in its own row or placed in prose, change size
    /// when it does, when an answer places it and when the turn ends.
    pub(super) fn remeasure_visual_rows(&mut self) {
        for ix in 0..self.rows.len() {
            let visual = match &self.rows[ix].body {
                Body::Visual(_) => true,
                Body::Markdown(md) => matches!(md.part, markdown::Part::Visual { .. }),
                _ => false,
            };
            if visual {
                self.list.remeasure_items(ix..ix + 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visuals::{VisualChanged, pool::RETAINED};
    use gpui::TestAppContext;

    fn row(role: &str, text: String) -> Row {
        Row {
            role: role.into(),
            text,
            first: true,
            sent_at: None,
            action: None,
        }
    }

    fn document(id: &str) -> VisualDocument {
        VisualDocument {
            id: id.into(),
            title: "Interactive result".into(),
            source: "return () => visual.text('Ready');".into(),
        }
    }

    #[gpui::test]
    fn visuals_remain_visible_when_work_is_folded_and_history_is_reloaded(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        let doc = document("plot-1");
        let mut rows = vec![row("user", "Show the results".into())];
        let tool = ToolCall::new("read", "Read");
        rows.push(row("tool", serde_json::to_string(&tool).unwrap()));
        let mut visual = monocode_core::transcript::Transcript::default();
        visual.begin(RowRole::Visual);
        visual.append(&serde_json::to_string(&doc).unwrap());
        rows.extend(visual.rows);
        rows.push(row("assistant", "The results are ready.".into()));
        view.update(cx, |view, cx| {
            view.patch(0, rows.clone(), cx);
            for reveal in view.indexed.reveals.values_mut() {
                reveal.settle();
            }
            view.rebuild(0, cx);
            assert!(view.rows.iter().any(|row| {
                matches!(&row.body, Body::Visual(value) if value.id == doc.id) && !row.work
            }));
            view.replace_history(rows, cx);
            assert_eq!(
                view.rows
                    .iter()
                    .filter(|row| matches!(row.body, Body::Visual(_)))
                    .count(),
                1
            );
        });
    }

    #[gpui::test]
    fn placing_one_visual_twice_with_two_captions_leaves_it_unchanged(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        let doc = document("plot-1");
        let mut visual = monocode_core::transcript::Transcript::default();
        visual.begin(RowRole::Visual);
        visual.append(&serde_json::to_string(&doc).unwrap());
        let mut rows = vec![row("user", "Compare the runs".into())];
        rows.extend(visual.rows);
        rows.push(row(
            "assistant",
            "![Before](visual:plot-1)\n\nThen:\n\n![After](visual:plot-1)".into(),
        ));
        view.update(cx, |view, cx| view.patch(0, rows, cx));
        // What rendering both placements does to the shared view, frame by frame.
        let render_both = |cx: &mut TestAppContext| {
            view.update(cx, |view, cx| {
                let _ = view.placed_visual("plot-1", "Before", cx);
                let _ = view.placed_visual("plot-1", "After", cx);
            });
            cx.run_until_parked();
        };
        render_both(cx);
        let shared = view.read_with(cx, |view, _| {
            assert_eq!(view.visuals.len(), 1);
            view.visuals.views().remove(0)
        });
        let changes = std::rc::Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|cx| {
            let changes = changes.clone();
            cx.subscribe(&shared, move |_, _: &VisualChanged, _| {
                changes.set(changes.get() + 1)
            })
        });
        for _ in 0..3 {
            render_both(cx);
        }
        assert_eq!(
            changes.get(),
            0,
            "each frame would remeasure the transcript and ask for the next one"
        );
    }

    /// How many rows draw the visual `plot-1` when the answer says `answer`:
    /// its own row, and a placement in the prose.
    fn drawn_visual_rows(answer: &str, cx: &mut TestAppContext) -> (usize, usize) {
        let view = cx.new(|_| TranscriptView::new());
        let mut visual = monocode_core::transcript::Transcript::default();
        visual.begin(RowRole::Visual);
        visual.append(&serde_json::to_string(&document("plot-1")).unwrap());
        let mut rows = vec![row("user", "Show it".into())];
        rows.extend(visual.rows);
        rows.push(row("assistant", answer.into()));
        view.update(cx, |view, cx| {
            view.patch(0, rows, cx);
            for reveal in view.indexed.reveals.values_mut() {
                reveal.settle();
            }
            view.rebuild(0, cx);
            let own = view
                .rows
                .iter()
                .filter(|row| matches!(row.body, Body::Visual(_)))
                .count();
            let placed = view
                .rows
                .iter()
                .filter(|row| {
                    matches!(&row.body, Body::Markdown(md) if matches!(md.part, markdown::Part::Visual { .. }))
                })
                .count();
            (own, placed)
        })
    }

    #[gpui::test]
    fn a_visual_the_prose_cannot_draw_keeps_its_own_row(cx: &mut TestAppContext) {
        for answer in [
            "Here is the chart ![Revenue](visual:plot-1).",
            "[see the chart](visual:plot-1)",
            "Write `![x](visual:plot-1)` to place one.",
            "```md\n![x](visual:plot-1)\n```",
        ] {
            assert_eq!(drawn_visual_rows(answer, cx), (1, 0), "{answer}");
        }
    }

    #[gpui::test]
    fn a_visual_the_prose_draws_has_no_row_of_its_own(cx: &mut TestAppContext) {
        for answer in [
            "![Revenue](visual:plot-1)",
            "![Revenue](visual:plot-1 \"A title\")",
            "![Revenue](visual:plot-1) — revenue grew",
        ] {
            assert_eq!(drawn_visual_rows(answer, cx), (0, 1), "{answer}");
        }
    }

    #[gpui::test]
    fn malformed_visuals_show_a_readable_error_without_exposing_the_payload(
        cx: &mut TestAppContext,
    ) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.patch(0, vec![row("visual", "{malformed".into())], cx);
            assert!(view.rows.iter().any(|row| {
                matches!(&row.body, Body::Plain(text) if text.as_ref() == "This visual could not be loaded.")
            }));
        });
    }

    #[gpui::test]
    fn retained_script_heaps_are_bounded_and_charged_to_history_cache(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            let initial = view.history_weight();
            for index in 0..RETAINED + 2 {
                let document = Arc::new(document(&format!("visual-{index}")));
                let _ = view.visual_row(index, document, cx);
                assert!(view.visuals.len() <= RETAINED);
            }
            assert_eq!(view.visuals.len(), RETAINED);
            assert!(!view.visuals.contains(&0));
            let held = view.history_weight() - initial;
            assert!(
                held > 0 && held <= RETAINED * monocode_core::visual::MEMORY_LIMIT_BYTES,
                "retained heaps are charged within their limit: {held}"
            );
            view.replace_history(Vec::new(), cx);
            assert_eq!(view.visuals.len(), 0);
            assert_eq!(view.history_weight(), initial);
        });
    }

    #[gpui::test]
    fn replacing_history_drops_the_tiles_of_rows_that_are_gone(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            for key in [1, 7] {
                view.indexed
                    .phase_tiles
                    .insert(key, cx.new(|_| crate::phase_tile::PhaseTile::new()));
                view.indexed
                    .work_tiles
                    .insert(key, cx.new(|_| crate::phase_tile::PhaseTile::new()));
            }
            let rows = vec![row("user", "a".into()), row("assistant", "b".into())];
            view.replace_history(rows, cx);
            assert_eq!(
                view.indexed.phase_tiles.keys().copied().collect::<Vec<_>>(),
                [1]
            );
            assert_eq!(
                view.indexed.work_tiles.keys().copied().collect::<Vec<_>>(),
                [1]
            );
        });
    }

    #[gpui::test]
    fn an_evicted_visual_comes_back_without_replaying_its_entrance(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            let first = view.visual_view(0, Arc::new(document("visual-0")), cx);
            for index in 1..=RETAINED {
                let document = Arc::new(document(&format!("visual-{index}")));
                let _ = view.visual_view(index, document, cx);
            }
            assert!(!view.visuals.contains(&0));
            let again = view.visual_view(0, Arc::new(document("visual-0")), cx);
            assert_ne!(first, again);
            assert!(
                first
                    .read(cx)
                    .entrance()
                    .same_clock(again.read(cx).entrance())
            );
        });
    }

    #[gpui::test]
    fn an_unpublished_visual_is_looked_up_once_until_a_visual_arrives(cx: &mut TestAppContext) {
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            view.patch(
                0,
                vec![
                    row("user", "Plot it".into()),
                    row("assistant", "![Plot](visual:plot-9)".into()),
                ],
                cx,
            );
            assert!(view.published("plot-9").is_none());
            assert!(view.indexed.published.missing.contains("plot-9"));
            // More prose does not send the placed row back to the source.
            view.patch(2, vec![row("assistant", "More".into())], cx);
            assert!(view.indexed.published.missing.contains("plot-9"));

            let mut visual = monocode_core::transcript::Transcript::default();
            visual.begin(RowRole::Visual);
            visual.append(&serde_json::to_string(&document("plot-9")).unwrap());
            view.patch(3, visual.rows, cx);
            assert!(view.indexed.published.missing.is_empty());
            assert_eq!(view.published("plot-9").map(|(at, _)| at), Some(3));
        });
    }
}
