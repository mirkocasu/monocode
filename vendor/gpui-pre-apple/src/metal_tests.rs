//! Real Metal regressions for the marker effects and the translucent shell. No
//! window is opened, and each test is skipped where there is no Metal device.
use crate::metal_renderer::{InstanceBufferPool, Marker, MetalRenderer, edge_fade_kind};
use gpui::{
    Bounds, ContentMask, Corners, DevicePixels, Hsla, Quad, ScaledPixels, Scene, point, size,
};
use std::sync::Arc;

/// The shell and pane fills and the content ink of the app's dark theme.
fn shell_fill() -> Hsla {
    gpui::rgba(0x1b1b1bcf).into()
}
fn pane_fill() -> Hsla {
    gpui::rgba(0x06060666).into()
}
fn content(alpha: f32) -> Hsla {
    let mut ink: Hsla = gpui::rgb(0xebebeb).into();
    ink.a = alpha;
    ink
}

#[test]
fn every_marker_begins_and_ends_with_a_quad_the_renderer_recognises() {
    let markers = [
        Marker::CornerClip { corner: 3 },
        Marker::EdgeFade {
            top: 16.,
            bottom: 24.,
        },
        Marker::SideFade {
            left: 0.,
            right: 40.,
        },
        Marker::TextReveal {
            start: -8.,
            end: 18.,
        },
        Marker::BackgroundMask {
            empty: true,
            haze: false,
            preview: false,
            opacity: 0.5,
        },
    ];
    let bounds = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(8.), ScaledPixels(8.)),
    );
    for marker in markers {
        let quad = |begin| Quad {
            order: 0,
            border_style: Default::default(),
            bounds,
            content_mask: ContentMask { bounds },
            background: gpui::black().into(),
            border_color: marker.color(begin),
            corner_radii: Default::default(),
            border_widths: Default::default(),
        };
        assert_eq!(edge_fade_kind(&quad(true)), Some(true), "{marker:?}");
        assert_eq!(edge_fade_kind(&quad(false)), Some(false), "{marker:?}");
    }
}

/// The React worker's vertical fade for a plain empty chat, as stops.
fn react_fade(y: f32) -> f32 {
    const STOPS: [(f32, f32); 7] = [
        (0., 1.),
        (0.19, 1.),
        (0.30, 0.79),
        (0.42, 0.50),
        (0.54, 0.20),
        (0.64, 0.05),
        (0.72, 0.),
    ];
    for pair in STOPS.windows(2) {
        if y <= pair[1].0 {
            let t = ((y - pair[0].0) / (pair[1].0 - pair[0].0)).clamp(0., 1.);
            return pair[0].1 + (pair[1].1 - pair[0].1) * t;
        }
    }
    0.
}

fn headless() -> Option<MetalRenderer> {
    metal::Device::system_default()?;
    Some(MetalRenderer::new_headless(Arc::new(
        parking_lot::Mutex::new(InstanceBufferPool::default()),
    )))
}

#[test]
fn rounded_children_restore_each_translucent_corner_without_touching_the_footer() {
    use gpui::{black, white};
    let Some(mut renderer) = headless() else {
        return;
    };
    renderer.update_transparency(true);
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(64.), ScaledPixels(48.)),
    );
    let pane = Bounds::new(
        point(ScaledPixels(8.), ScaledPixels(8.)),
        size(ScaledPixels(48.), ScaledPixels(32.)),
    );
    let corners = [(8., 8.), (48., 8.), (48., 32.), (8., 32.)];
    let quad = |bounds, color: Hsla, marker: Hsla| Quad {
        order: 0,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background: color.into(),
        border_color: marker,
        corner_radii: Default::default(),
        border_widths: Default::default(),
    };
    let render = |renderer: &mut MetalRenderer, children: bool| {
        let mut scene = Scene::default();
        for x in 0..64u32 {
            scene.insert_primitive(quad(
                Bounds::new(
                    point(ScaledPixels(x as f32), ScaledPixels(0.)),
                    size(ScaledPixels(1.), ScaledPixels(48.)),
                ),
                gpui::rgba(((x * 3) << 24) | 0x00305080).into(),
                Default::default(),
            ));
        }
        if children {
            let outside = Bounds::new(
                point(ScaledPixels(-12.), ScaledPixels(-12.)),
                size(ScaledPixels(8.), ScaledPixels(8.)),
            );
            // Fully clipped corners do not occupy an unallocated scratch slot.
            scene.insert_primitive(quad(
                outside,
                black(),
                Marker::CornerClip { corner: 0 }.color(true),
            ));
            let marker = |begin, corner: usize| {
                let (x, y) = corners[corner];
                quad(
                    Bounds::new(
                        point(ScaledPixels(x), ScaledPixels(y)),
                        size(ScaledPixels(8.), ScaledPixels(8.)),
                    ),
                    black(),
                    Marker::CornerClip {
                        corner: corner as u8,
                    }
                    .color(begin),
                )
            };
            for corner in 0..4 {
                scene.insert_primitive(marker(true, corner));
            }
            scene.insert_primitive(quad(pane, white(), Default::default()));
            for corner in 0..4 {
                scene.insert_primitive(marker(false, corner));
            }
            scene.insert_primitive(quad(
                outside,
                black(),
                Marker::CornerClip { corner: 0 }.color(false),
            ));
        }
        scene.finish();
        renderer
            .render_scene_to_image(&scene, size(DevicePixels(64), DevicePixels(48)))
            .unwrap()
    };
    let background = render(&mut renderer, false);
    let clipped = render(&mut renderer, true);
    for (x, y) in [(8, 8), (55, 8), (55, 39), (8, 39), (32, 44)] {
        assert_eq!(clipped.get_pixel(x, y), background.get_pixel(x, y));
    }
    for (x, y) in [(15, 15), (48, 15), (48, 32), (15, 32), (32, 24)] {
        assert_eq!(clipped.get_pixel(x, y)[3], 255);
    }
}

#[test]
fn title_particle_reveal_matches_opposed_css_masks_over_a_translucent_backdrop() {
    use gpui::{black, white};
    let Some(mut renderer) = headless() else {
        return;
    };
    renderer.update_transparency(true);
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(120.), ScaledPixels(40.)),
    );
    let quad = |bounds, color: Hsla, marker: Hsla| Quad {
        order: 0,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background: color.into(),
        border_color: marker,
        corner_radii: Default::default(),
        border_widths: Default::default(),
    };
    for (start, end) in [(-36., -18.), (32., 50.), (59., 41.), (100., 118.)] {
        let label = Bounds::new(
            point(ScaledPixels(10.), ScaledPixels(5.)),
            size(ScaledPixels(100.), ScaledPixels(30.)),
        );
        let mut scene = Scene::default();
        scene.insert_primitive(quad(
            full,
            gpui::rgba(0x20408080).into(),
            Default::default(),
        ));
        scene.insert_primitive(quad(
            label,
            black(),
            Marker::TextReveal { start, end }.color(true),
        ));
        scene.insert_primitive(quad(label, white(), Default::default()));
        scene.insert_primitive(quad(
            label,
            black(),
            Marker::TextReveal { start, end }.color(false),
        ));
        scene.finish();
        let image = renderer
            .render_scene_to_image(&scene, size(DevicePixels(120), DevicePixels(40)))
            .unwrap();
        assert_eq!(
            image.get_pixel(4, 20)[3],
            128,
            "mask leaves the backdrop outside the label alone"
        );
        for x in 10..110 {
            let alpha = ((end - (x as f32 + 0.5 - 10.)) / (end - start)).clamp(0., 1.);
            let expected = 128. + 127. * alpha;
            assert!(
                (f32::from(image.get_pixel(x, 20)[3]) - expected).abs() < 2.,
                "CSS mask at {x}, stops {start}..{end}"
            );
        }
        assert_eq!(image.get_pixel(50, 0)[3], 128);
    }
}

#[test]
fn background_artwork_mask_rounds_fades_and_blurs_without_touching_the_backdrop() {
    use gpui::{Edges, black, white};
    let Some(mut renderer) = headless() else {
        return;
    };
    renderer.update_transparency(true);
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(128.), ScaledPixels(200.)),
    );
    let layer = Bounds::new(
        point(ScaledPixels(8.), ScaledPixels(8.)),
        size(ScaledPixels(112.), ScaledPixels(184.)),
    );
    let quad = |bounds, color: Hsla| Quad {
        order: 0,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background: color.into(),
        border_color: Default::default(),
        corner_radii: Default::default(),
        border_widths: Default::default(),
    };
    let render = |renderer: &mut MetalRenderer, haze, empty, alpha| {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(full, gpui::rgba(0x20408080).into()));
        let marker = |begin| {
            let mut q = quad(layer, black());
            q.border_color = Marker::BackgroundMask {
                empty,
                haze,
                preview: false,
                opacity: 0.65,
            }
            .color(begin);
            q.border_widths = Edges {
                left: ScaledPixels(1.),
                ..Default::default()
            };
            q.corner_radii = Corners::all(ScaledPixels(12.));
            q
        };
        scene.insert_primitive(marker(true));
        for x in 8..120 {
            let stripe = Bounds::new(
                point(ScaledPixels(x as f32), ScaledPixels(8.)),
                size(ScaledPixels(1.), ScaledPixels(184.)),
            );
            scene.insert_primitive(quad(
                stripe,
                if x % 2 == 0 {
                    black().opacity(alpha)
                } else {
                    white().opacity(alpha)
                },
            ));
        }
        scene.insert_primitive(marker(false));
        scene.finish();
        renderer
            .render_scene_to_image(&scene, size(DevicePixels(128), DevicePixels(200)))
            .unwrap()
    };
    let plain = render(&mut renderer, false, true, 1.);
    let base = plain.get_pixel(0, 0);
    assert_eq!(
        plain.get_pixel(8, 8),
        base,
        "the rounded top corner reveals the original backdrop"
    );
    assert_eq!(
        plain.get_pixel(119, 8),
        base,
        "both top corners are clipped"
    );
    assert!(
        (208..=213).contains(&plain.get_pixel(35, 30)[3]),
        "65% opacity over the translucent native backdrop"
    );
    for percent in [30., 42., 54., 64., 72., 90.] {
        let y = (8. + 184. * percent / 100.) as u32;
        let fraction = (y as f32 + 0.5 - 8.) / 184.;
        let fade = react_fade(fraction);
        let expected = 128. + 127. * 0.65 * fade;
        assert!(
            (plain.get_pixel(35, y)[3] as f32 - expected).abs() < 3.,
            "React fade at {percent}%"
        );
    }
    let translucent = render(&mut renderer, false, true, 0.5);
    assert!(
        (167..=173).contains(&translucent.get_pixel(35, 30)[3]),
        "the artwork's alpha survives isolation and masking"
    );
    let haze = render(&mut renderer, true, true, 1.);
    assert_eq!(haze.get_pixel(8, 8), base);
    assert_eq!(
        haze.get_pixel(35, 30),
        plain.get_pixel(35, 30),
        "Haze keeps the top of the artwork sharp"
    );
    let plain_contrast =
        (plain.get_pixel(35, 100)[0] as i32 - plain.get_pixel(34, 100)[0] as i32).abs();
    let haze_contrast =
        (haze.get_pixel(35, 100)[0] as i32 - haze.get_pixel(34, 100)[0] as i32).abs();
    assert!(
        haze_contrast < plain_contrast / 2,
        "Haze blends real Gaussian layers below the sharp top"
    );
    assert_eq!(
        haze.get_pixel(35, 190),
        base,
        "the fade preserves the actual native backdrop"
    );
    let session = render(&mut renderer, false, false, 1.);
    assert!(session.get_pixel(35, 70)[3] < plain.get_pixel(35, 70)[3]);
}

#[test]
fn tab_title_fade_preserves_the_background_and_only_fades_the_right_edge() {
    use gpui::{black, white};
    let Some(mut renderer) = headless() else {
        return;
    };
    renderer.update_transparency(true);
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(192.), ScaledPixels(32.)),
    );
    let label = Bounds::new(
        point(ScaledPixels(8.), ScaledPixels(4.)),
        size(ScaledPixels(80.), ScaledPixels(24.)),
    );
    let quad = |bounds, color: Hsla, marker: Hsla| Quad {
        order: 0,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background: color.into(),
        border_color: marker,
        corner_radii: Default::default(),
        border_widths: Default::default(),
    };
    let mut scene = Scene::default();
    scene.insert_primitive(quad(
        full,
        gpui::rgba(0x20408080).into(),
        Default::default(),
    ));
    // Disjoint labels share draw orders. The renderer must pair their masks
    // even when GPUI batches both begins before both ends.
    for label in [
        label,
        Bounds::new(point(ScaledPixels(104.), ScaledPixels(4.)), label.size),
    ] {
        scene.insert_primitive(quad(
            label,
            black(),
            Marker::SideFade {
                left: 0.,
                right: 40.,
            }
            .color(true),
        ));
        scene.insert_primitive(quad(label, white(), Default::default()));
        scene.insert_primitive(quad(
            label,
            black(),
            Marker::SideFade {
                left: 0.,
                right: 40.,
            }
            .color(false),
        ));
    }
    scene.finish();
    let image = renderer
        .render_scene_to_image(&scene, size(DevicePixels(192), DevicePixels(32)))
        .unwrap();
    assert_eq!(
        image.get_pixel(12, 5)[3],
        255,
        "the top and left edges stay clear"
    );
    assert_eq!(
        image.get_pixel(47, 16)[3],
        255,
        "text before the last 40px stays opaque"
    );
    assert!(
        (188..=194).contains(&image.get_pixel(68, 16)[3]),
        "the ramp is halfway faded at 20px"
    );
    assert!(
        (128..=132).contains(&image.get_pixel(87, 16)[3]),
        "the right edge reveals the translucent background"
    );
    assert_eq!(
        image.get_pixel(90, 16)[3],
        128,
        "the mask stays inside the label"
    );
    assert_eq!(
        image.get_pixel(108, 5)[3],
        255,
        "the next tab keeps its own text"
    );
    assert!(
        (188..=194).contains(&image.get_pixel(164, 16)[3]),
        "the next tab has an independent ramp"
    );
    assert!((128..=132).contains(&image.get_pixel(183, 16)[3]));
}

#[test]
fn tab_strip_fade_ramps_each_requested_side() {
    use gpui::{black, white};
    let Some(mut renderer) = headless() else {
        return;
    };
    renderer.update_transparency(true);
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(200.), ScaledPixels(16.)),
    );
    let quad = |bounds, color: Hsla, marker: Hsla| Quad {
        order: 0,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background: color.into(),
        border_color: marker,
        corner_radii: Default::default(),
        border_widths: Default::default(),
    };
    let mut render = |left: f32, right: f32| {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(
            full,
            black(),
            Marker::SideFade { left, right }.color(true),
        ));
        scene.insert_primitive(quad(full, white(), Default::default()));
        scene.insert_primitive(quad(
            full,
            black(),
            Marker::SideFade { left, right }.color(false),
        ));
        scene.finish();
        renderer
            .render_scene_to_image(&scene, size(DevicePixels(200), DevicePixels(16)))
            .unwrap()
    };
    let both = render(40., 40.);
    assert!(both.get_pixel(0, 8)[3] < 8, "the left edge is transparent");
    assert!((120..=136).contains(&both.get_pixel(20, 8)[3]));
    assert_eq!(both.get_pixel(100, 8)[3], 255, "the middle stays opaque");
    assert!((120..=136).contains(&both.get_pixel(179, 8)[3]));
    assert!(
        both.get_pixel(199, 8)[3] < 8,
        "the right edge is transparent"
    );
    let left = render(40., 0.);
    assert!(left.get_pixel(0, 8)[3] < 8);
    assert_eq!(
        left.get_pixel(199, 8)[3],
        255,
        "no right ramp without a width"
    );
}

#[test]
fn transcript_fades_mask_the_group_and_preserve_the_native_background() {
    use gpui::{black, white};
    let Some(mut renderer) = headless() else {
        return;
    };
    renderer.update_transparency(true);
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(32.), ScaledPixels(96.)),
    );
    let mask = Bounds::new(
        point(ScaledPixels(4.), ScaledPixels(8.)),
        size(ScaledPixels(24.), ScaledPixels(80.)),
    );
    let quad = |bounds, color: Hsla, marker: Hsla| Quad {
        order: 0,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background: color.into(),
        border_color: marker,
        corner_radii: Default::default(),
        border_widths: Default::default(),
    };
    let mut scene = Scene::default();
    scene.insert_primitive(quad(
        full,
        gpui::rgba(0x20408080).into(),
        Default::default(),
    ));
    scene.insert_primitive(quad(
        mask,
        black(),
        Marker::EdgeFade {
            top: 16.,
            bottom: 24.,
        }
        .color(true),
    ));
    // Overlapping fills must fade as one group, rather than accumulate alpha.
    scene.insert_primitive(quad(mask, white().opacity(0.6), Default::default()));
    scene.insert_primitive(quad(mask, white().opacity(0.6), Default::default()));
    scene.insert_primitive(quad(
        mask,
        black(),
        Marker::EdgeFade {
            top: 16.,
            bottom: 24.,
        }
        .color(false),
    ));
    // A control drawn after the mask must remain fully visible.
    let control = Bounds::new(
        point(ScaledPixels(18.), ScaledPixels(82.)),
        size(ScaledPixels(6.), ScaledPixels(4.)),
    );
    scene.insert_primitive(quad(control, white(), Default::default()));
    scene.finish();
    let image = renderer
        .render_scene_to_image(&scene, size(DevicePixels(32), DevicePixels(96)))
        .unwrap();
    let alpha = |y| image.get_pixel(8, y)[3] as i32;
    assert_eq!(
        image.get_pixel(0, 48)[3],
        128,
        "outside the transcript retains native transparency"
    );
    assert!(
        alpha(8) < 135 && alpha(87) < 135,
        "both edges reveal the original background"
    );
    assert!(
        (232..=237).contains(&alpha(48)),
        "center retains both overlapping fills"
    );
    assert!(
        (alpha(16) - ((128 + alpha(48)) / 2)).abs() < 7,
        "top midpoint fades the composite once"
    );
    assert!(
        (alpha(76) - ((128 + alpha(48)) / 2)).abs() < 7,
        "bottom midpoint uses its own fade height"
    );
    assert_eq!(
        image.get_pixel(20, 83)[3],
        255,
        "floating controls sit above the mask"
    );
}

#[test]
fn overlapping_shell_pane_and_hover_preserve_source_over_alpha() {
    let Some(mut renderer) = headless() else {
        return;
    };
    renderer.update_transparency(true);
    let bounds = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(16.), ScaledPixels(16.)),
    );
    let quad = |background: gpui::Hsla, radius| Quad {
        order: 0,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds },
        background: background.into(),
        border_color: Default::default(),
        corner_radii: Corners::all(ScaledPixels(radius)),
        border_widths: Default::default(),
    };
    let mut scene = Scene::default();
    scene.insert_primitive(quad(shell_fill(), 0.));
    scene.insert_primitive(quad(pane_fill(), 6.));
    scene.finish();
    let pixels = renderer
        .render_scene_to_image(&scene, size(DevicePixels(16), DevicePixels(16)))
        .unwrap();
    let center = pixels.get_pixel(8, 8)[3];
    let corner = pixels.get_pixel(0, 0)[3];
    assert!(
        (225..=228).contains(&center),
        "pane must retain transparency, alpha={center}"
    );
    assert!(
        (205..=209).contains(&corner),
        "rounded corner must expose the shell, alpha={corner}"
    );

    let mut scene = Scene::default();
    scene.insert_primitive(quad(shell_fill(), 0.));
    scene.insert_primitive(quad(content(0.1), 0.));
    scene.finish();
    let pixels = renderer
        .render_scene_to_image(&scene, size(DevicePixels(16), DevicePixels(16)))
        .unwrap();
    assert!(
        (210..=213).contains(&pixels.get_pixel(8, 8)[3]),
        "hover fill must not accumulate alpha additively"
    );
}
#[test]
fn backdrop_marker_blurs_only_inside_its_rounded_bounds() {
    use gpui::{Edges, black, white};
    let Some(mut renderer) = headless() else {
        return;
    };
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(64.), ScaledPixels(32.)),
    );
    let quad = |order, bounds: Bounds<ScaledPixels>, background: Hsla, border_color| Quad {
        order,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background: background.into(),
        border_color,
        corner_radii: Corners::all(ScaledPixels(0.)),
        border_widths: Edges::default(),
    };
    let mut scene = Scene::default();
    // A hard black|white edge down the middle.
    scene.insert_primitive(quad(0, full, black(), Default::default()));
    scene.insert_primitive(quad(
        1,
        Bounds::new(
            full.center() - point(ScaledPixels(0.), ScaledPixels(16.)),
            size(ScaledPixels(32.), ScaledPixels(32.)),
        ),
        white(),
        Default::default(),
    ));
    // Frosted glass over the left half's right side, with no tint of its own.
    let glass = Bounds::new(
        point(ScaledPixels(16.), ScaledPixels(0.)),
        size(ScaledPixels(32.), ScaledPixels(32.)),
    );
    scene.insert_primitive(quad(
        2,
        glass,
        gpui::transparent_black(),
        crate::metal_renderer::backdrop_blur_marker(6.),
    ));
    scene.finish();
    let pixels = renderer
        .render_scene_to_image(&scene, size(DevicePixels(64), DevicePixels(32)))
        .unwrap();
    let red = |x| pixels.get_pixel(x, 16)[0];
    // Outside the glass the edge stays hard.
    assert_eq!((red(4), red(60)), (0, 255));
    // Inside, both sides of the edge soften toward each other.
    assert!(
        (20..120).contains(&red(30)),
        "left of edge, red={}",
        red(30)
    );
    assert!(
        (135..236).contains(&red(33)),
        "right of edge, red={}",
        red(33)
    );
}

#[test]
fn drop_shadows_paint_only_outside_their_element() {
    let Some(mut renderer) = headless() else {
        return;
    };
    renderer.update_transparency(true);
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(48.), ScaledPixels(48.)),
    );
    let element = Bounds::new(
        point(ScaledPixels(12.), ScaledPixels(12.)),
        size(ScaledPixels(24.), ScaledPixels(24.)),
    );
    let mut scene = Scene::default();
    // An unfilled box with a dark shadow-sm-like drop beneath it.
    scene.insert_primitive(gpui::Shadow {
        order: 0,
        blur_radius: ScaledPixels(3.),
        bounds: element + point(ScaledPixels(0.), ScaledPixels(2.)),
        corner_radii: Corners::all(ScaledPixels(6.)),
        content_mask: ContentMask { bounds: full },
        color: gpui::black(),
        element_bounds: element,
        element_corner_radii: Corners::all(ScaledPixels(6.)),
        inset: 0,
        pad: 0,
    });
    scene.finish();
    let pixels = renderer
        .render_scene_to_image(&scene, size(DevicePixels(48), DevicePixels(48)))
        .unwrap();
    let alpha = |x, y| pixels.get_pixel(x, y)[3];
    assert_eq!(alpha(24, 24), 0, "the box's own interior stays clear");
    assert!(alpha(24, 37) > 0, "the drop still shows below the box");
}

#[test]
fn glass_of_different_sizes_in_one_frame_keeps_its_scratch_textures() {
    let Some(mut renderer) = headless() else {
        return;
    };
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(96.), ScaledPixels(64.)),
    );
    let glass = |order, x, width| Quad {
        order,
        border_style: Default::default(),
        bounds: Bounds::new(
            point(ScaledPixels(x), ScaledPixels(8.)),
            size(ScaledPixels(width), ScaledPixels(24.)),
        ),
        content_mask: ContentMask { bounds: full },
        background: gpui::transparent_black().into(),
        border_color: crate::metal_renderer::backdrop_blur_marker(2.),
        corner_radii: Corners::all(ScaledPixels(0.)),
        border_widths: Default::default(),
    };
    let mut scene = Scene::default();
    scene.insert_primitive(glass(0, 4., 30.));
    scene.insert_primitive(glass(1, 40., 46.));
    scene.finish();
    let render = |renderer: &mut MetalRenderer| {
        renderer
            .render_scene_to_image(&scene, size(DevicePixels(96), DevicePixels(64)))
            .unwrap();
        renderer.backdrop_scratch_textures()
    };
    let first = render(&mut renderer);
    assert_eq!(first.len(), 2, "one pair per region size");
    assert_eq!(render(&mut renderer), first, "the next frame reuses both");
}
