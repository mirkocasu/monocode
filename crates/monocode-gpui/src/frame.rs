//! Acting on bounds a frame measured.
//!
//! While a window draws, GPUI drops `cx.notify()` and `Window::refresh()`:
//! the frame that would honour them is the one being drawn. Prepaint and
//! paint only measure; whatever depends on the measurement runs once the
//! frame is done, through these helpers.
use gpui::{Context, WeakEntity, Window};

/// Runs `f` on `entity` once the frame being drawn is done.
pub(crate) fn after_paint<V: 'static>(
    entity: &WeakEntity<V>,
    window: &Window,
    f: impl FnOnce(&mut V, &mut Context<V>) + 'static,
) {
    let entity = entity.clone();
    window.on_next_frame(move |_, cx| {
        let _ = entity.update(cx, f);
    });
}

/// Renders the view being drawn again once its frame is done, for a layout
/// that depends on bounds this frame measured.
pub(crate) fn rerender_after_paint(window: &Window) {
    let view = window.current_view();
    window.on_next_frame(move |_, cx| cx.notify(view));
}
