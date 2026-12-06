//! The mask that fades a scrolling pane's content out at its top and bottom
//! edges.
use gpui::{Bounds, Pixels, Window};

/// Paints one boundary of the mask over `bounds`: `begin` before the content
/// it masks, then the end after it. Only the Metal backend can mask text; a
/// colour overlay would tint the pane and leave a seam, so the other
/// backends paint nothing.
pub(crate) fn paint_edge_fade(
    bounds: Bounds<Pixels>,
    begin: bool,
    top: f32,
    bottom: f32,
    window: &mut Window,
) {
    #[cfg(target_os = "macos")]
    window.paint_quad(
        gpui_apple::metal_renderer::Marker::EdgeFade {
            top: top * window.scale_factor(),
            bottom: bottom * window.scale_factor(),
        }
        .quad(begin, bounds),
    );
    #[cfg(not(target_os = "macos"))]
    let _ = (bounds, begin, top, bottom, window);
}
