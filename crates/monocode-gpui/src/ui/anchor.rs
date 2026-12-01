use gpui::{Bounds, IntoElement, Pixels, canvas, prelude::*};
use std::{cell::Cell, rc::Rc};

/// Window bounds of a trigger, written while it is laid out so a popover can
/// open against it. Put [`AnchorSlot::probe`] inside the trigger.
#[derive(Clone, Default)]
pub(crate) struct AnchorSlot(Rc<Cell<Option<Bounds<Pixels>>>>);
impl AnchorSlot {
    pub(crate) fn get(&self) -> Option<Bounds<Pixels>> {
        self.0.get()
    }
    pub(crate) fn set(&self, bounds: Option<Bounds<Pixels>>) {
        self.0.set(bounds)
    }
    pub(crate) fn probe(&self) -> impl IntoElement {
        let slot = self.clone();
        // Pinned to the corner: an absolute child left at its static
        // position starts inside the trigger's padding, which would shift
        // every popover by it.
        canvas(move |bounds, _, _| slot.set(Some(bounds)), |_, _, _, _| {})
            .absolute()
            .top_0()
            .left_0()
            .size_full()
    }
    /// A probe for sizes the next render lays out from: a change of size
    /// renders the view holding the probe again, so nothing waits on
    /// unrelated input to catch up.
    ///
    /// Read the slot from that view, an ancestor or an uncached view inside
    /// it; a cached view inside it keeps its last render. Give each probe its
    /// own slot: two probes of different sizes sharing one would ask for a
    /// frame on every frame.
    pub(crate) fn layout_probe(&self) -> impl IntoElement {
        let slot = self.clone();
        canvas(
            move |bounds, window, _| {
                let changed = slot.get().is_none_or(|old| old.size != bounds.size);
                slot.set(Some(bounds));
                if changed {
                    crate::frame::rerender_after_paint(window);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}
