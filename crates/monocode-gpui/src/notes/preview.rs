//! Notes use shared Markdown rendering with their desktop image asset paths.
use crate::{
    markdown::{self, MarkdownRow, Segment},
    runtime::{Database, locked},
    theme::*,
};
use gpui::{Context, ImageSource, Render, Role, Window, div, prelude::*, px};
use std::path::Path;

enum Row {
    Markdown(MarkdownRow),
    Image { source: ImageSource, alt: String },
    Missing(String),
}
pub(super) struct Preview {
    rows: Vec<Row>,
}
impl Preview {
    pub(super) fn new(text: &str, cwd: &str, store: &Database) -> Self {
        let mut rows = Vec::new();
        for segment in markdown::segments(text) {
            match segment {
                Segment::Markdown(text) => rows.extend(
                    markdown::document_rows(text, Some(cwd), true)
                        .into_iter()
                        .map(Row::Markdown),
                ),
                Segment::Image { url, alt } => {
                    let source = if url.starts_with("/note-assets/") {
                        locked(store)
                            .and_then(|store| store.note_image_path(&url))
                            .map(ImageSource::from)
                    } else if url.starts_with("https://")
                        || url.starts_with("http://")
                        || url.starts_with("data:image/")
                    {
                        Ok(ImageSource::from(url))
                    } else {
                        let path = Path::new(&url);
                        Ok(ImageSource::from(if path.is_absolute() {
                            path.to_path_buf()
                        } else {
                            Path::new(cwd).join(path)
                        }))
                    };
                    rows.push(match source {
                        Ok(source) => Row::Image { source, alt },
                        Err(error) => Row::Missing(error),
                    });
                }
            }
        }
        Self { rows }
    }
}
impl Render for Preview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .when(self.rows.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(px(13.))
                        .text_color(content(0.45))
                        .child("No description"),
                )
            })
            .children(self.rows.iter().enumerate().map(|(ix, row)| {
                match row {
                    Row::Image { source, alt } => div()
                        .mt_3()
                        .mb_3()
                        .w_full()
                        .min_w_0()
                        .child(
                            crate::image_memory::image(source.clone())
                                .id(("note-image", ix))
                                .role(Role::Image)
                                .aria_label(alt.clone())
                                .max_w_full()
                                .max_h(px(640.))
                                .rounded_md()
                                .object_fit(gpui::ObjectFit::Contain),
                        )
                        .into_any_element(),
                    Row::Missing(error) => div()
                        .py_2()
                        .text_size(px(12.))
                        .text_color(content(0.45))
                        .child(error.clone())
                        .into_any_element(),
                    Row::Markdown(row) => {
                        markdown::document_row(row, format!("note-markdown-{ix}").into(), None)
                    }
                }
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use markdown::Part;

    fn preview(text: &str) -> Preview {
        let store = monocode_core::store::Store::open(Path::new(":memory:")).unwrap();
        Preview::new(
            text,
            "/project",
            &std::sync::Arc::new(std::sync::Mutex::new(store)),
        )
    }

    #[test]
    fn a_long_fence_is_one_box_and_an_image_splits_the_text_around_it() {
        let code: String = (0..60).map(|ix| format!("line {ix}\n")).collect();
        let preview = preview(&format!(
            "```rust\n{code}```\n\n![chart](https://example.com/a.png)\n\nafter"
        ));
        let codes: Vec<_> = preview
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Markdown(row) => match &row.part {
                    Part::Code { lines, .. } => Some(lines.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(codes.len(), 1);
        assert_eq!((codes[0].start, codes[0].end), (0, 60));
        assert!(matches!(preview.rows[1], Row::Image { .. }));
        assert_eq!(preview.rows.len(), 3);
    }
}
