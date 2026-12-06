//! A Markdown file read as a page: virtualized rows in the transcript's
//! reading column, from the top.
use super::*;
use crate::ui::Feedback;
use gpui::{Context, ListAlignment, ListState, Render, Window, canvas, list};

const CODE_COPIED: std::time::Duration = std::time::Duration::from_millis(1500);
const TOP_INSET: f32 = 20.;
const BOTTOM_INSET: f32 = 32.;
/// How far content fades out at the pane's top and bottom edges.
const FADE_TOP: f32 = 24.;
const FADE_BOTTOM: f32 = 40.;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Slot(usize);
impl CacheKey for Slot {
    fn message(self) -> usize {
        0
    }
    fn block_start(self, chunk: usize) -> Self {
        Self(self.0.saturating_sub(chunk))
    }
}

pub(crate) struct Page {
    rows: Vec<Arc<MarkdownRow>>,
    base: String,
    list: ListState,
    cache: RenderCache<Slot>,
    highlights: FenceHighlights<Slot>,
    copied: Feedback<usize>,
    diagrams: u64,
}

impl Page {
    /// `base` is the folder relative links in `text` are read against.
    pub(crate) fn new(text: &str, base: Option<&str>) -> Self {
        let rows: Vec<_> = text_rows(text, base, false)
            .into_iter()
            .map(Arc::new)
            .collect();
        Self {
            list: ListState::new(rows.len(), ListAlignment::Top, px(320.)),
            rows,
            base: base.unwrap_or_default().to_owned(),
            cache: RenderCache::default(),
            highlights: FenceHighlights::default(),
            copied: Feedback::default(),
            diagrams: 0,
        }
    }

    /// Scrolls to the heading named by a `#anchor` link.
    pub(crate) fn scroll_to_anchor(&mut self, anchor: &str, cx: &mut Context<Self>) -> bool {
        let Some(ix) = heading_anchor_index(self.rows.iter().map(Arc::as_ref).map(Some), anchor)
        else {
            return false;
        };
        self.list.scroll_to(gpui::ListOffset {
            item_ix: ix,
            offset_in_item: px(0.),
        });
        cx.notify();
        true
    }

    fn pump_highlights(&mut self, cx: &mut Context<Self>) {
        let Some(fence) = self.highlights.start() else {
            return;
        };
        let task = highlight_task(cx, &fence);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.highlights.finish(result);
                this.pump_highlights(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn row(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let prepared = self.cache.get(Slot(ix), &self.rows[ix]);
        let row = &prepared.row;
        let body = match &row.part {
            Part::Code { fence, lines } => {
                let id = Slot(ix).block_start(lines.start / PART_LINES);
                self.highlights.want(id, fence);
                self.pump_highlights(cx);
                let code = fence.code.clone();
                code_card(CodeCard {
                    id: ix,
                    fence,
                    lines: lines.clone(),
                    highlighted: self.highlights.get(id, fence),
                    search: None,
                    selection: None,
                    scroll: prepared.scroll.as_ref(),
                    file_link: fence
                        .path
                        .as_ref()
                        .map(|raw| file_target(raw, &self.base, Some(fence.start_line))),
                    copied: self.copied.is_shown(&ix),
                    on_copy: Box::new(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copyable(&code)));
                        this.copied
                            .flash(ix, CODE_COPIED, |this| &mut this.copied, cx);
                    })),
                })
            }
            _ => body(
                row,
                format!("page-{ix}").into(),
                Tone::Normal,
                None,
                None,
                Some(&prepared),
            ),
        };
        let gap = if ix == 0 { 12. } else { row.gap };
        div()
            .id(("row", ix))
            .w_full()
            .flex()
            .justify_center()
            .when(ix + 1 == self.rows.len(), |d| d.pb(px(BOTTOM_INSET)))
            .child(
                div()
                    .w_full()
                    .max_w(px(COLUMN))
                    .min_w_0()
                    .px(px(COLUMN_PAD))
                    .text_size(px(14.))
                    .line_height(px(24.))
                    .child(frame(row, Frame::Chat, gap, body)),
            )
            .into_any_element()
    }
}

/// One boundary of the mask that fades the rows out at the pane's edges.
fn fade(begin: bool) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            crate::ui::paint_edge_fade(bounds, begin, FADE_TOP, FADE_BOTTOM, window)
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let diagrams = mermaid::generation(cx);
        if diagrams != self.diagrams {
            self.diagrams = diagrams;
            self.list.remeasure_items(0..self.rows.len());
        }
        self.cache.begin_frame(&None, &None);
        self.highlights.begin_frame();
        div()
            .id("markdown-page")
            .role(Role::Document)
            .aria_label("Markdown preview")
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .on_action(cx.listener(|this, anchor: &OpenAnchor, _, cx| {
                if this.scroll_to_anchor(&anchor.0, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    set_link_menu_base(&this.base, window, cx);
                }),
            )
            .child(fade(true))
            .child(
                list(
                    self.list.clone(),
                    cx.processor(|this, ix: usize, _, cx| this.row(ix, cx)),
                )
                .pt(px(TOP_INSET))
                .size_full(),
            )
            .child(fade(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    #[gpui::test]
    fn a_page_draws_its_fences_with_colours_and_a_copy_button(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|_| {
                    Page::new(
                        "# Title\n\nSome prose.\n\n```rust\nfn main() {}\n```\n\n- one\n- two\n",
                        Some("/project"),
                    )
                })
            })
            .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(600.)));
        visual.run_until_parked();
        assert!(visual.debug_bounds("code-line-0").is_some());
        assert!(visual.debug_bounds("copy-code-2").is_some());
        window
            .read_with(visual, |page, _| assert_eq!(page.highlights.asked(), 1))
            .unwrap();
    }

    #[gpui::test]
    fn a_page_of_many_fences_highlights_a_few_at_a_time(cx: &mut TestAppContext) {
        let text: String = (0..30)
            .map(|n| format!("```rust\nfn f{n}() {{}}\n```\n\n"))
            .collect();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|_| Page::new(&text, None))
            })
            .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(6000.)));
        window
            .read_with(visual, |page, _| {
                assert_eq!(page.highlights.asked(), 9, "one running and eight waiting");
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |page, _| {
                assert_eq!(page.highlights.asked(), 30, "every fence got its turn");
            })
            .unwrap();
    }

    #[gpui::test]
    fn identical_code_blocks_on_a_page_track_copy_feedback_independently(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|_| {
                    Page::new(
                        "```rs\nlet x = 1;\n```\n\n```rs\nlet x = 1;\n```\n",
                        Some("/project"),
                    )
                })
            })
            .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(600.)));
        visual.run_until_parked();
        let copy = visual.debug_bounds("copy-code-0").unwrap();
        assert!(visual.debug_bounds("copy-code-1").is_some());
        visual.simulate_click(copy.center(), Default::default());
        visual.run_until_parked();
        window
            .read_with(visual, |page, _| {
                assert!(page.copied.is_shown(&0));
                assert!(!page.copied.is_shown(&1));
            })
            .unwrap();
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn a_page_fades_its_rows_out_at_both_edges(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|_| Page::new("# Title\n\nSome prose.", None))
            })
            .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(600.)));
        visual.run_until_parked();
        let fade = gpui_apple::metal_renderer::Marker::EdgeFade {
            top: FADE_TOP * visual.update(|window, _| window.scale_factor()),
            bottom: FADE_BOTTOM * visual.update(|window, _| window.scale_factor()),
        };
        let markers = visual.update(|window, _| {
            window
                .painted_quads()
                .into_iter()
                .filter(|quad| {
                    quad.border_color == fade.color(true) || quad.border_color == fade.color(false)
                })
                .count()
        });
        assert_eq!(markers, 2);
    }

    #[gpui::test]
    fn two_large_visible_fences_highlight_once_without_looping(cx: &mut TestAppContext) {
        let line = "a".repeat(crate::memory_policy::FENCE_BYTES / 2 + 10_000);
        let text = format!("```\n{line}\n```\n\n```\n{line}\n```\n");
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|_| Page::new(&text, None))
            })
            .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(600.)));
        visual.run_until_parked();
        window
            .read_with(visual, |page, _| {
                assert_eq!(page.highlights.asked(), 2, "both fences stay cached");
                assert_eq!(
                    page.highlights.started(),
                    2,
                    "each fence is highlighted once without thrashing"
                );
                assert!(page.highlights.bytes() > crate::memory_policy::FENCE_BYTES);
            })
            .unwrap();
    }

    #[gpui::test]
    fn heading_links_scroll_a_page_to_their_section(cx: &mut TestAppContext) {
        let filler = "Filler paragraph that pushes the section below the fold.\n\n".repeat(40);
        let text = format!(
            "[Jump](#second-part)\n\n## Notes\n\n{filler}## Notes\n\n{filler}## Second part\n\nTarget.\n\n{filler}"
        );
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|_| Page::new(&text, None))
            })
            .unwrap()
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(500.), px(500.)));
        visual.run_until_parked();
        let scroll_top = |visual: &mut VisualTestContext| {
            window
                .read_with(visual, |page, _| page.list.logical_scroll_top().item_ix)
                .unwrap()
        };
        let second = window
            .read_with(visual, |page, _| {
                heading_anchor_index(page.rows.iter().map(Arc::as_ref).map(Some), "second-part")
                    .unwrap()
            })
            .unwrap();
        let notes_second = window
            .read_with(visual, |page, _| {
                heading_anchor_index(page.rows.iter().map(Arc::as_ref).map(Some), "notes-1")
                    .unwrap()
            })
            .unwrap();
        assert_eq!(scroll_top(visual), 0);
        window
            .update(visual, |page, _, cx| {
                assert!(page.scroll_to_anchor("second-part", cx));
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(scroll_top(visual), second);
        window
            .update(visual, |page, _, cx| {
                assert!(page.scroll_to_anchor("notes-1", cx));
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(scroll_top(visual), notes_second);
        window
            .update(visual, |page, _, cx| {
                assert!(!page.scroll_to_anchor("missing", cx));
            })
            .unwrap();
        assert_eq!(scroll_top(visual), notes_second);
    }
}
