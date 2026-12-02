//! What the renderer needs of a host's text selection, so the host owns it.
use gpui::{AnyElement, CursorStyle, SharedString, TextLayout};
use std::rc::Rc;

pub(crate) trait SelectionHost {
    fn with_text(&self, text: SharedString) -> Selection;
    fn with_cursor(&self, cursor: CursorStyle) -> Selection;
    fn offset(&self, offset: usize) -> Selection;
    fn has_selection(&self) -> bool;
    fn wrap(&self, text: SharedString, layout: TextLayout, child: AnyElement) -> AnyElement;
}

/// A selectable fragment of a row: the text its bytes are numbered in, and
/// how a drawn run is made selectable.
#[derive(Clone)]
pub(crate) struct Selection(Rc<dyn SelectionHost>);

impl Selection {
    pub(crate) fn new(host: impl SelectionHost + 'static) -> Self {
        Self(Rc::new(host))
    }
    pub(crate) fn with_text(&self, text: SharedString) -> Self {
        self.0.with_text(text)
    }
    pub(crate) fn with_cursor(&self, cursor: CursorStyle) -> Self {
        self.0.with_cursor(cursor)
    }
    pub(crate) fn offset(&self, offset: usize) -> Self {
        self.0.offset(offset)
    }
    pub(crate) fn has_selection(&self) -> bool {
        self.0.has_selection()
    }
    pub(crate) fn wrap(
        &self,
        text: SharedString,
        layout: TextLayout,
        child: AnyElement,
    ) -> AnyElement {
        self.0.wrap(text, layout, child)
    }
}
