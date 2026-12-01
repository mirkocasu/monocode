//! The frosted-glass quad every floating surface paints.
use crate::theme::{content, floating_fill, is_light};
use gpui::{Bounds, BoxShadow, Corners, Hsla, PaintQuad, Pixels, Window, px, rgba};

/// GlassBackdrop's backdrop-blur-xl, in points.
pub(crate) const BLUR: f32 = 24.;

/// `fill` over a backdrop blur of `blur` points. The renderer reads the blur
/// from the quad's border colour, and the tint must stay on the same quad
/// because a fully transparent fill is culled before it reaches Metal.
/// Platforms without the blur paint `fallback`.
pub(crate) fn blurred(
    bounds: Bounds<Pixels>,
    fill: Hsla,
    blur: f32,
    fallback: Hsla,
    window: &Window,
) -> PaintQuad {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let _ = fallback;
        gpui::fill(bounds, fill)
            .border_color(gpui::backdrop_blur_marker(blur * window.scale_factor()))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (fill, blur, window);
        gpui::fill(bounds, fallback)
    }
}

/// A floating surface: `tint` over the blur, or the opaque card in light
/// themes and where there is no blur.
pub(crate) fn paint_glass(
    bounds: Bounds<Pixels>,
    corners: Corners<Pixels>,
    tint: Hsla,
    window: &mut Window,
) {
    let opaque = floating_fill();
    let quad = if is_light() {
        gpui::fill(bounds, opaque)
    } else {
        blurred(bounds, tint, BLUR, opaque, window)
    };
    window.paint_quad(quad.corner_radii(corners));
}

/// The corner radius of a popover card.
pub(crate) const CARD_RADIUS: f32 = 12.;

/// The default popover glass tint.
pub(crate) fn glass_tint() -> Hsla {
    content(0.02)
}

/// The popover's two-layer drop shadow.
pub(crate) fn card_shadow() -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(20.), rgba(0x0000001a).into())
            .blur_radius(px(25.))
            .spread_radius(px(-5.)),
        BoxShadow::new(px(0.), px(8.), rgba(0x0000001a).into())
            .blur_radius(px(10.))
            .spread_radius(px(-6.)),
    ]
}

/// A whole popover surface painted directly, for cards drawn inside a
/// canvas such as chart readouts: shadow, glass (or the light theme's opaque
/// card) and the 10% border, at the popover's radius.
pub(crate) fn paint_card(bounds: Bounds<Pixels>, window: &mut Window) {
    let corners = Corners::all(px(CARD_RADIUS));
    window.paint_drop_shadows(bounds, corners, &card_shadow());
    paint_glass(bounds, corners, glass_tint(), window);
    window.paint_quad(
        gpui::fill(bounds, gpui::transparent_black())
            .corner_radii(corners)
            .border_widths(px(1.))
            .border_color(content(0.1)),
    );
}
