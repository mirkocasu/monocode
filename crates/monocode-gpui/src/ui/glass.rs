//! The frosted-glass quad every floating surface paints.
use crate::theme::{content, floating_fill, is_light, pane_fill};
use gpui::{Bounds, BoxShadow, Corners, Hsla, PaintQuad, Pixels, Window, px, rgba};

/// The glass backdrop's blur, in points.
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

/// Calibrated dark-mode glass scrim alpha so popovers (including the model
/// selector) stay legible over bright desktops and content while preserving
/// the 24 pt backdrop blur (`#864`).
pub(crate) const DARK_GLASS_ALPHA: f32 = 0.78;

/// The default popover glass tint. Light themes paint an opaque card in
/// [`paint_glass`]; dark themes back the blur with a tinted dark surface
/// instead of a nearly transparent white wash.
pub(crate) fn glass_tint() -> Hsla {
    if is_light() {
        content(0.02)
    } else {
        let mut fill = pane_fill();
        fill.a = DARK_GLASS_ALPHA;
        fill
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ThemeInput, ThemeMode, configure_project};

    fn configure_mode(theme: ThemeMode) {
        configure_project(
            &ThemeInput {
                theme,
                workspace_theme: "monocode",
                accent_color: None,
                hue: 0,
                saturation: 0,
                dark_lightness: 8,
                sidebar_opacity: 85,
                body_glass: true,
                diff_palette: crate::theme::DiffPalette::Default,
            },
            None,
            false,
            false,
        );
    }

    fn srgb_to_linear(channel: f32) -> f32 {
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(r: f32, g: f32, b: f32) -> f32 {
        0.2126 * srgb_to_linear(r) + 0.7152 * srgb_to_linear(g) + 0.0722 * srgb_to_linear(b)
    }

    fn composite_over(fg: gpui::Rgba, bg: (f32, f32, f32)) -> (f32, f32, f32) {
        let a = fg.a;
        (
            fg.r * a + bg.0 * (1. - a),
            fg.g * a + bg.1 * (1. - a),
            fg.b * a + bg.2 * (1. - a),
        )
    }

    fn contrast_ratio(a: (f32, f32, f32), b: (f32, f32, f32)) -> f32 {
        let la = relative_luminance(a.0, a.1, a.2);
        let lb = relative_luminance(b.0, b.1, b.2);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn dark_glass_tint_provides_readable_scrim_over_bright_backdrops() {
        configure_mode(ThemeMode::Dark);
        let tint = glass_tint();
        let pane = pane_fill();
        assert!(!is_light());
        assert_eq!(tint.a, DARK_GLASS_ALPHA);
        assert!(
            tint.a >= 0.70 && tint.a < 1.0,
            "calibrated translucent scrim"
        );
        assert!(
            (tint.l - pane.l).abs() < 1e-4 && tint.l < 0.35,
            "scrim follows dark pane surface instead of light content ink"
        );

        // Even with Inset glass (0% window backing) over a pure white desktop,
        // primary and muted dark-mode labels stay clearly legible.
        let white_desktop = (1., 1., 1.);
        let surface = composite_over(tint.to_rgb(), white_desktop);
        let primary = composite_over(content(1.).to_rgb(), surface);
        let muted = composite_over(content(0.6).to_rgb(), surface);
        assert!(
            contrast_ratio(primary, surface) >= 4.5,
            "primary text contrast over white desktop must meet WCAG AA"
        );
        assert!(
            contrast_ratio(muted, surface) >= 3.0,
            "muted picker text contrast over white desktop must remain legible"
        );
    }

    #[test]
    fn light_mode_keeps_opaque_floating_card_and_light_tint() {
        configure_mode(ThemeMode::Light);
        assert!(is_light());
        assert_eq!(glass_tint(), content(0.02));
        assert_eq!(floating_fill().a, 1.);
        configure_mode(ThemeMode::Dark);
    }
}
