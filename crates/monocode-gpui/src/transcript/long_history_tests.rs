use super::*;
use crate::input;
use gpui::{
    Bounds, Context, Entity, EntityInputHandler, ListOffset, Render, StyleRefinement,
    TestAppContext, Window, WindowBounds, WindowOptions, div, point, prelude::*, px, size,
};
use monocode_core::transcript::{Role as RowRole, Row, Transcript};

struct Surface {
    transcript: Entity<TranscriptView>,
    input: Entity<input::Input>,
}
impl Render for Surface {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                div().flex_1().min_h_0().child(
                    self.transcript
                        .clone()
                        .cached(StyleRefinement::default().size_full()),
                ),
            )
            .child(
                self.input
                    .clone()
                    .cached(StyleRefinement::default().w_full().h(px(76.))),
            )
    }
}
#[gpui::test]
fn long_history_virtualizes_and_typing_does_not_rebuild_it(cx: &mut TestAppContext) {
    let window = cx.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(900.), px(700.)),
                ))),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|cx| {
                    let transcript = cx.new(|_| TranscriptView::new());
                    let mut history = Transcript::default();
                    for _ in 0..10_000 {
                        history.begin(RowRole::Assistant);
                        history.append("A bounded block of text.\nA second line.");
                    }
                    transcript.update(cx, |v, cx| v.patch(0, history.rows, cx));
                    Surface {
                        transcript,
                        input: cx.new(input::Input::new),
                    }
                })
            },
        )
        .unwrap()
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    let root = window.root(cx).unwrap();
    let transcript = root.read_with(cx, |v, _| v.transcript.clone());
    let (passes, rendered) =
        transcript.read_with(cx, |t, _| (t.render_passes(), t.rendered_count()));
    assert!(
        rendered > 0 && rendered < 100,
        "expected viewport-sized work, rendered {rendered} rows"
    );
    window
        .update(cx, |v, w, cx| {
            v.input.update(cx, |i, cx| {
                i.replace_text_in_range(None, "Typing 🙂 stays local", w, cx)
            })
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        transcript.read_with(cx, |t, _| t.render_passes()),
        passes,
        "typing must not rerender the transcript entity"
    );
    window
        .update(cx, |v, _, cx| {
            v.transcript.update(cx, |t, cx| {
                t.pause_and_scroll_to_for_test(ListOffset {
                    item_ix: 5000,
                    offset_in_item: px(7.),
                });
                let anchor = t.logical_scroll_top_for_test();
                t.patch(
                    9999,
                    vec![Row {
                        role: RowRole::Assistant,
                        text: "Changed streaming tail".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    }],
                    cx,
                );
                assert_eq!(t.logical_scroll_top_for_test().item_ix, anchor.item_ix);
                assert_eq!(
                    t.logical_scroll_top_for_test().offset_in_item,
                    anchor.offset_in_item
                );
            });
        })
        .unwrap();
}
