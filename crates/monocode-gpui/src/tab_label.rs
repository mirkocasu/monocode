//! TabLabel.tsx: leave short labels clear and fade the last 40px only on overflow.
use gpui::{
    App, Bounds, ContentMask, Pixels, ShapedLine, SharedString, TextAlign, TextRun, Window, canvas,
    prelude::*, px,
};

const FADE: f32 = 40.;

pub(crate) fn tab_label(text: impl Into<SharedString>) -> impl IntoElement {
    let text = text.into();
    canvas(
        move |bounds, window, _| {
            let style = window.text_style();
            let font_size = style.font_size.to_pixels(window.rem_size());
            let run = TextRun {
                len: text.len(),
                font: style.font(),
                color: style.color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let line = window.text_system().shape_line(
                text.clone(),
                font_size,
                std::slice::from_ref(&run),
                None,
            );
            let overflow = line.width() > bounds.size.width && bounds.size.width > px(0.);
            let line = if overflow {
                fade_glyphs(line, &text, &run, font_size, bounds, window)
            } else {
                line
            };
            (line, overflow)
        },
        |bounds, (line, overflow), window, cx| {
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                paint_label(&line, overflow, bounds, window, cx)
            });
        },
    )
    .size_full()
}

fn paint_line(line: &ShapedLine, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let _ = line.paint(
        bounds.origin,
        bounds.size.height,
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

#[cfg(target_os = "macos")]
fn fade_glyphs(
    line: ShapedLine,
    _: &SharedString,
    _: &TextRun,
    _: Pixels,
    _: Bounds<Pixels>,
    _: &mut Window,
) -> ShapedLine {
    line
}

#[cfg(target_os = "macos")]
fn paint_label(
    line: &ShapedLine,
    overflow: bool,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    if overflow {
        gpui_apple::metal_renderer::Marker::SideFade {
            left: 0.,
            right: FADE * window.scale_factor(),
        }
        .bracket(bounds, window, |window| {
            paint_line(line, bounds, window, cx)
        });
    } else {
        window.paint_layer(bounds, |window| paint_line(line, bounds, window, cx));
    }
}

/// Other backends use the measured ramp at glyph centres, since only Metal
/// masks a painted group.
#[cfg(not(target_os = "macos"))]
fn fade_glyphs(
    line: ShapedLine,
    text: &SharedString,
    run: &TextRun,
    font_size: Pixels,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) -> ShapedLine {
    let runs = text
        .char_indices()
        .map(|(ix, ch)| {
            let mut run = run.clone();
            let x = (line.x_for_index(ix) + line.x_for_index(ix + ch.len_utf8())) / 2.;
            run.len = ch.len_utf8();
            run.color.a *= ((bounds.size.width - x) / px(FADE)).clamp(0., 1.);
            run
        })
        .collect::<Vec<_>>();
    window
        .text_system()
        .shape_line(text.clone(), font_size, &runs, None)
}

#[cfg(not(target_os = "macos"))]
fn paint_label(
    line: &ShapedLine,
    _: bool,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_layer(bounds, |window| paint_line(line, bounds, window, cx));
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use gpui::{App, Context, Render, TestAppContext, Window, div};
    use gpui_apple::metal_renderer::Marker;

    struct Label {
        width: f32,
        text: &'static str,
    }
    impl Render for Label {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(self.width))
                .h(px(20.))
                .text_size(px(13.))
                .child(tab_label(self.text))
        }
    }
    #[gpui::test]
    fn short_labels_stay_clear_and_overflow_is_remeasured_after_resize(cx: &mut TestAppContext) {
        let window = cx.update(|cx: &mut App| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|_| Label {
                    width: 100.,
                    text: "Short",
                })
            })
            .unwrap()
        });
        let masked = |cx: &mut TestAppContext| {
            cx.refresh().unwrap();
            window
                .update(cx, |_, window, _| {
                    let quads = window.painted_quads();
                    let marker = Marker::SideFade {
                        left: 0.,
                        right: 40. * window.scale_factor(),
                    };
                    let begin = quads
                        .iter()
                        .find(|quad| quad.border_color == marker.color(true));
                    if let Some(begin) = begin {
                        let end = quads
                            .iter()
                            .find(|quad| quad.border_color == marker.color(false))
                            .unwrap();
                        assert!(
                            begin.order < end.order,
                            "the mask must bracket the glyph layer"
                        );
                    }
                    usize::from(begin.is_some())
                })
                .unwrap()
        };
        assert_eq!(masked(cx), 0);
        window
            .update(cx, |label, _, cx| {
                label.text = "A long session title that cannot fit in this tab";
                cx.notify();
            })
            .unwrap();
        assert_eq!(masked(cx), 1);
        window
            .update(cx, |label, _, cx| {
                label.width = 700.;
                cx.notify();
            })
            .unwrap();
        assert_eq!(masked(cx), 0);
    }
}
