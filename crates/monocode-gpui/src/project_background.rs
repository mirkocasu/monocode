//! Prepares the background's texture once. Cover cropping, corner clipping and
//! view-relative masks happen while painting, including during live resize.
use crate::ui::AnchorSlot;
#[cfg(any(target_os = "macos", test))]
use gpui::Corners;
use gpui::Pixels;
use gpui::{
    App, Asset, Bounds, Context, ObjectFit, RenderImage, Role, Window, canvas, div, img,
    prelude::*, px,
};
#[cfg(target_os = "macos")]
use monocode_core::project_appearance::background_texture;
use monocode_core::project_appearance::{Background, Effect, read_image};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const FADE: Duration = Duration::from_millis(240);

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    path: String,
    effect: Effect,
    #[cfg(not(target_os = "macos"))]
    empty: bool,
    #[cfg(not(target_os = "macos"))]
    preview: bool,
}

#[derive(Clone)]
struct TextureRequest {
    key: Key,
}
impl Hash for TextureRequest {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Imported images have content-addressed paths. Pixels and effects are
        // shared regardless of which tab asked first.
        self.key.hash(state);
    }
}
struct BackgroundTexture;
impl Asset for BackgroundTexture {
    type Source = TextureRequest;
    type Output = Result<Arc<RenderImage>, String>;

    fn load(
        request: TextureRequest,
        cx: &mut App,
    ) -> impl std::future::Future<Output = Self::Output> + Send + 'static {
        let screen = screen_pixels(
            cx.displays()
                .iter()
                .map(|display| (display.bounds().size, display_scale(display.id()))),
        );
        prepare_texture(request, screen)
    }
}
/// The widest and tallest display in device pixels, each at its own scale.
fn screen_pixels(displays: impl IntoIterator<Item = (gpui::Size<Pixels>, f32)>) -> (u32, u32) {
    displays
        .into_iter()
        .fold((0, 0), |(width, height), (size, scale)| {
            (
                width.max((size.width.as_f32() * scale).ceil() as u32),
                height.max((size.height.as_f32() * scale).ceil() as u32),
            )
        })
}
/// Device pixels per point of a display. GPUI does not report it per
/// display; Core Graphics does, through the display's current mode, whose
/// pixel width is twice its point width in HiDPI and scaled modes.
#[cfg(target_os = "macos")]
fn display_scale(display: gpui::DisplayId) -> f32 {
    use std::ffi::c_void;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
        fn CGDisplayModeGetWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeRelease(mode: *mut c_void);
    }
    let Ok(id) = u32::try_from(u64::from(display)) else {
        return 2.;
    };
    // SAFETY: the mode is checked for null and released once.
    unsafe {
        let mode = CGDisplayCopyDisplayMode(id);
        if mode.is_null() {
            return 2.;
        }
        let (points, pixels) = (
            CGDisplayModeGetWidth(mode),
            CGDisplayModeGetPixelWidth(mode),
        );
        CGDisplayModeRelease(mode);
        if points == 0 || pixels == 0 {
            return 2.;
        }
        pixels as f32 / points as f32
    }
}
/// Elsewhere display bounds come without a scale; assume Retina-like 2x, which
/// covers every scale up to it.
#[cfg(not(target_os = "macos"))]
fn display_scale(_: gpui::DisplayId) -> f32 {
    2.
}
/// The smallest size that still covers `screen` at full resolution, when the
/// artwork is larger. The view cover-crops it, so pixels past the screen are
/// never seen at native size; the GPU would only discard them while drawing.
fn covering_size(artwork: (u32, u32), screen: (u32, u32)) -> Option<(u32, u32)> {
    let (width, height) = artwork;
    if screen.0 == 0 || screen.1 == 0 || width == 0 || height == 0 {
        return None;
    }
    let scale = (screen.0 as f64 / width as f64).max(screen.1 as f64 / height as f64);
    (scale < 1.).then(|| {
        (
            ((width as f64 * scale).ceil() as u32).clamp(1, width),
            ((height as f64 * scale).ceil() as u32).clamp(1, height),
        )
    })
}
// Keep the UI-thread App out of the Send future run by the asset cache. The
// cache holds one finished sprite per effect: no decoded source, no PNG round
// trip, so each variant costs its pixels once in memory and once on the GPU.
async fn prepare_texture(
    request: TextureRequest,
    screen: (u32, u32),
) -> Result<Arc<RenderImage>, String> {
    let source = read_image(Path::new(&request.key.path))?;
    #[cfg(target_os = "macos")]
    let mut pixels = background_texture(source, request.key.effect);
    #[cfg(not(target_os = "macos"))]
    let mut pixels = monocode_core::project_appearance::software_background_texture(
        source,
        request.key.effect,
        request.key.empty,
        request.key.preview,
    );
    // Effects run at the artwork's resolution; only the finished texture is
    // resampled.
    if let Some((width, height)) = covering_size(pixels.dimensions(), screen) {
        pixels = image::imageops::resize(
            &pixels,
            width,
            height,
            image::imageops::FilterType::Triangle,
        );
    }
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}
/// How many views draw each texture, so the last one to leave frees it.
#[derive(Default)]
struct Users(HashMap<Key, usize>);
impl gpui::Global for Users {}
impl Users {
    fn join(&mut self, key: &Key) {
        *self.0.entry(key.clone()).or_default() += 1;
    }
    /// Whether `key` has no views left.
    fn leave(&mut self, key: &Key) -> bool {
        let Some(count) = self.0.get_mut(key) else {
            return true;
        };
        *count -= 1;
        if *count > 0 {
            return false;
        }
        self.0.remove(key);
        true
    }
}

#[derive(Default)]
pub(crate) struct ProjectBackground {
    preview: bool,
    settings: Option<Background>,
    empty: bool,
    clip: Option<AnchorSlot>,
    key: Option<Key>,
    image: Option<Arc<RenderImage>>,
    pub(crate) error: Option<String>,
    loading: bool,
    /// Set when the shell switches here from a tab drawing no background; the
    /// fade starts once the texture is ready, so a reload doesn't pop in.
    fade: Option<Instant>,
    _release: Option<gpui::Subscription>,
}
impl ProjectBackground {
    #[cfg(test)]
    pub(crate) fn prepared_image(&self) -> Option<Arc<RenderImage>> {
        self.image.clone()
    }
    pub(crate) fn preview() -> Self {
        Self {
            preview: true,
            ..Self::default()
        }
    }
    pub(crate) fn configure(
        &mut self,
        settings: Option<Background>,
        empty: bool,
        clip: Option<AnchorSlot>,
        cx: &mut Context<Self>,
    ) {
        let clip_changed = self.clip.is_some() != clip.is_some();
        self.clip = clip;
        if self.settings == settings && self.empty == empty && !clip_changed {
            return;
        }
        if self.settings.as_ref().map(|s| &s.path) != settings.as_ref().map(|s| &s.path) {
            self.loading = false;
            self.release(cx);
            self.error = None;
        }
        self.settings = settings;
        self.empty = empty;
        cx.notify();
    }
    /// Give back a texture no other view draws. The asset cache would otherwise
    /// keep every artwork and effect variant, in memory and on the GPU, for good.
    /// Hosts configure during their render, so the sprite is dropped afterwards.
    fn release(&mut self, cx: &mut App) {
        let (Some(key), image) = (self.key.take(), self.image.take()) else {
            return;
        };
        if !cx.default_global::<Users>().leave(&key) {
            return;
        }
        cx.remove_asset::<BackgroundTexture>(&TextureRequest { key });
        crate::image_memory::release(image, cx);
    }
    pub(crate) fn fade_in(&mut self, cx: &mut Context<Self>) {
        if !cx.reduce_motion() {
            self.fade = Some(Instant::now());
            cx.notify();
        }
    }
    /// The fade's share of the configured opacity, 0 to 1.
    fn faded(&mut self, window: &mut Window) -> f32 {
        let Some(start) = self.fade else {
            return 1.;
        };
        if self.image.is_none() {
            self.fade = Some(Instant::now());
            return 0.;
        }
        let t = (start.elapsed().as_secs_f32() / FADE.as_secs_f32()).min(1.);
        if t >= 1. {
            self.fade = None;
        } else {
            window.request_animation_frame();
        }
        crate::motion::quad_out(t)
    }
    fn prepare(&mut self, key: Key, window: &mut Window, cx: &mut Context<Self>) {
        if self._release.is_none() {
            self._release = Some(cx.on_release(|this, cx| this.release(cx)));
        }
        if self.key.as_ref() != Some(&key) {
            self.release(cx);
            cx.default_global::<Users>().join(&key);
            self.key = Some(key.clone());
        }
        self.error = None;
        // GPUI shares pending jobs and completed textures across views. A warm
        // hit returns in this render, with the same Image ID and decoded asset.
        // Closing the first tab cannot cancel a load another tab is waiting on.
        match window.use_asset::<BackgroundTexture>(&TextureRequest { key }, cx) {
            Some(Ok(prepared)) => {
                self.image = Some(prepared);
                self.loading = false;
            }
            Some(Err(error)) => {
                self.image = None;
                self.error = Some(error);
                self.loading = false;
            }
            None => self.loading = true,
        }
    }
    fn mask(&self, begin: bool, settings: &Background, opacity: f32) -> impl IntoElement {
        let clip = self.clip.clone();
        let preview = self.preview;
        let empty = self.empty;
        let haze = settings.effect == Effect::GradientBlur;
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                paint_mask(begin, bounds, empty, haze, preview, &clip, opacity, window)
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn paint_mask(
    begin: bool,
    bounds: Bounds<Pixels>,
    empty: bool,
    haze: bool,
    preview: bool,
    clip: &Option<AnchorSlot>,
    opacity: f32,
    window: &mut Window,
) {
    let marker = gpui_apple::metal_renderer::Marker::BackgroundMask {
        empty,
        haze,
        preview,
        opacity,
    };
    window.paint_quad(
        marker
            .quad(begin, bounds)
            .corner_radii(corners(
                bounds,
                preview,
                clip.as_ref().and_then(AnchorSlot::get),
            ))
            .border_widths(gpui::Edges {
                left: px(1.),
                ..Default::default()
            }),
    );
}

/// Other backends have an opaque chat surface. Reveal that surface with the
/// same view-relative stops while it resizes.
#[cfg(not(target_os = "macos"))]
#[allow(clippy::too_many_arguments)]
fn paint_mask(
    begin: bool,
    bounds: Bounds<Pixels>,
    empty: bool,
    haze: bool,
    _preview: bool,
    _clip: &Option<AnchorSlot>,
    _opacity: f32,
    window: &mut Window,
) {
    if begin {
        return;
    }
    use crate::theme::CHAT;
    use monocode_core::project_appearance::background_fade;
    let height = bounds.size.height.as_f32().ceil() as usize;
    for y in 0..height {
        let mut color: gpui::Hsla = gpui::rgb(CHAT).into();
        color.a = 1. - background_fade((y as f32 + 0.5) / height as f32, empty, haze);
        window.paint_quad(gpui::fill(
            Bounds::new(
                gpui::point(bounds.left(), bounds.top() + px(y as f32)),
                gpui::size(bounds.size.width, px(1.)),
            ),
            color,
        ));
    }
}

// Round only corners that meet the inset card's perimeter. Split headers,
// review panes and terminal docks retain their straight interior boundaries.
#[cfg(any(target_os = "macos", test))]
fn corners(bounds: Bounds<Pixels>, preview: bool, card: Option<Bounds<Pixels>>) -> Corners<Pixels> {
    if preview {
        return Corners::all(px(11.));
    }
    let Some(card) = card else {
        return Corners::default();
    };
    let near = |a: Pixels, b: Pixels| (a - b).abs() <= px(2.);
    let radius = px(9.)
        .min(bounds.size.width / 2.)
        .min(bounds.size.height / 2.);
    let left = near(bounds.left(), card.left());
    let right = near(bounds.right(), card.right());
    let top = near(bounds.top(), card.top());
    let bottom = near(bounds.bottom(), card.bottom());
    Corners {
        top_left: if top && left { radius } else { px(0.) },
        top_right: if top && right { radius } else { px(0.) },
        bottom_right: if bottom && right { radius } else { px(0.) },
        bottom_left: if bottom && left { radius } else { px(0.) },
    }
}
impl Render for ProjectBackground {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(settings) = self.settings.clone().filter(|s| s.opacity(self.empty) > 0.) else {
            return div().into_any_element();
        };
        let key = Key {
            path: settings.path.clone(),
            effect: settings.effect,
            #[cfg(not(target_os = "macos"))]
            empty: settings.effect != Effect::GradientBlur || self.empty,
            #[cfg(not(target_os = "macos"))]
            preview: settings.effect == Effect::GradientBlur && self.preview,
        };
        if self.key.as_ref() != Some(&key) || self.loading {
            self.prepare(key, window, cx);
        }
        let opacity = settings.opacity(self.empty) * self.faded(window);
        div()
            .id("project-chat-background")
            .debug_selector(|| "project-chat-background".into())
            .role(Role::Image)
            .aria_label("Project background")
            .absolute()
            .size_full()
            .overflow_hidden()
            .when_some(self.image.clone(), |d, image| {
                d.child(self.mask(true, &settings, opacity))
                    .child(img(image).size_full().object_fit(ObjectFit::Cover).when(
                        cfg!(not(target_os = "macos")),
                        |image| {
                            image.opacity(opacity).rounded(px(if self.preview {
                                11.
                            } else if self.clip.is_some() {
                                9.
                            } else {
                                0.
                            }))
                        },
                    ))
                    .child(self.mask(false, &settings, opacity))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, point, size};

    #[test]
    fn each_display_is_covered_at_its_own_scale() {
        let display = |width: f32, height: f32| gpui::size(px(width), px(height));
        // A 1x external display needs its points, not twice them.
        assert_eq!(screen_pixels([(display(1920., 1080.), 1.)]), (1920, 1080));
        assert_eq!(screen_pixels([(display(1440., 900.), 2.)]), (2880, 1800));
        assert_eq!(
            screen_pixels([(display(2560., 1440.), 1.), (display(1512., 982.), 2.)]),
            (3024, 1964)
        );
        assert_eq!(screen_pixels([]), (0, 0));
    }

    #[test]
    fn textures_shrink_only_to_still_cover_the_largest_screen() {
        // A 13" MacBook Pro's default scaled mode draws at 2880×1800.
        assert_eq!(
            covering_size((3360, 2038), (2880, 1800)),
            Some((2968, 1800))
        );
        assert_eq!(
            covering_size((3266, 2324), (2880, 1800)),
            Some((2880, 2050))
        );
        assert_eq!(covering_size((2048, 1242), (2880, 1800)), None);
        assert_eq!(covering_size((3360, 2038), (0, 0)), None);
    }
    #[test]
    fn artwork_rounds_only_the_corners_on_the_card_perimeter() {
        let card = Bounds::new(point(px(20.), px(40.)), size(px(800.), px(600.)));
        let inset = Bounds::new(point(px(21.), px(41.)), size(px(798.), px(598.)));
        assert_eq!(corners(inset, false, Some(card)), Corners::all(px(9.)));
        let beside_review = Bounds::new(inset.origin, size(px(400.), inset.size.height));
        let rounded = corners(beside_review, false, Some(card));
        assert_eq!(rounded.top_left, px(9.));
        assert_eq!(rounded.bottom_left, px(9.));
        assert_eq!(rounded.top_right, px(0.));
        let below_header = Bounds::new(point(px(21.), px(70.)), size(px(798.), px(569.)));
        assert_eq!(corners(below_header, false, Some(card)).top_left, px(0.));
        assert_eq!(corners(inset, false, None), Corners::default());
        assert_eq!(corners(inset, true, None), Corners::all(px(11.)));
    }

    #[gpui::test]
    fn new_views_share_pending_artwork_and_draw_warm_images_on_the_first_frame(
        cx: &mut TestAppContext,
    ) {
        struct Surface(Vec<gpui::Entity<ProjectBackground>>);
        impl Render for Surface {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .relative()
                    .size_full()
                    .children(self.0.iter().cloned())
            }
        }
        let settings = Background {
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/monocode.png").into(),
            effect: Effect::Dither,
            ..Default::default()
        };
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Surface(
                        (0..2)
                            .map(|_| {
                                cx.new(|_| ProjectBackground {
                                    settings: Some(settings.clone()),
                                    empty: true,
                                    ..Default::default()
                                })
                            })
                            .collect(),
                    )
                })
            })
            .unwrap()
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let image = window
            .update(cx, |surface, _, cx| {
                let first = surface.0[0].read(cx).image.as_ref().unwrap();
                let second = surface.0[1].read(cx).image.as_ref().unwrap();
                assert!(
                    Arc::ptr_eq(first, second),
                    "concurrent views must share a single preparation job"
                );
                first.clone()
            })
            .unwrap();
        let warm = window
            .update(cx, |surface, _, cx| {
                // Close one tab while another keeps drawing the artwork: its
                // prepared texture stays available for the tab opened next.
                surface.0.truncate(1);
                let warm = cx.new(|_| ProjectBackground {
                    preview: true,
                    settings: Some(Background {
                        empty_opacity: 0.24,
                        ..settings.clone()
                    }),
                    empty: true,
                    ..Default::default()
                });
                surface.0.push(warm.clone());
                cx.notify();
                warm
            })
            .unwrap();
        // Draw exactly once without giving a new worker a chance to finish.
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        warm.read_with(cx, |background, _| {
            assert!(!background.loading);
            assert!(Arc::ptr_eq(background.image.as_ref().unwrap(), &image));
        });
        warm.update(cx, |background, cx| {
            background.configure(
                Some(Background {
                    effect: Effect::None,
                    ..settings.clone()
                }),
                true,
                None,
                cx,
            );
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        warm.read_with(cx, |background, _| {
            assert!(
                !Arc::ptr_eq(background.image.as_ref().unwrap(), &image),
                "different effects need different textures"
            );
        });
        warm.update(cx, |background, cx| {
            background.configure(Some(settings), true, None, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        warm.read_with(cx, |background, _| {
            assert!(!background.loading);
            assert!(
                Arc::ptr_eq(background.image.as_ref().unwrap(), &image),
                "returning to an effect reuses its prepared texture immediately"
            );
        });
    }

    fn prepared(path: &str, image: &Arc<RenderImage>) -> ProjectBackground {
        ProjectBackground {
            settings: Some(Background {
                path: path.into(),
                effect: Effect::Dither,
                ..Default::default()
            }),
            empty: true,
            key: Some(Key {
                path: path.into(),
                effect: Effect::Dither,
                #[cfg(not(target_os = "macos"))]
                empty: true,
                #[cfg(not(target_os = "macos"))]
                preview: false,
            }),
            image: Some(image.clone()),
            ..Default::default()
        }
    }
    fn pixel() -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(2, 2),
        )]))
    }
    fn sprite_in_window(window: &mut gpui::VisualTestContext, image: &Arc<RenderImage>) -> bool {
        window.update(|window, _| window.has_image_atlas_entry(image))
    }
    fn draw_sprite(window: &mut gpui::VisualTestContext, image: &Arc<RenderImage>) {
        let image = image.clone();
        window.draw(
            point(px(0.), px(0.)),
            size(px(10.), px(10.)),
            move |_, _| img(image.clone()).into_any_element(),
        );
    }

    #[gpui::test]
    fn changing_the_artwork_during_a_draw_gives_the_old_sprite_back(cx: &mut TestAppContext) {
        let old = pixel();
        let background = cx.new(|_| prepared("old-artwork", &old));
        let window = cx.add_empty_window();
        draw_sprite(window, &old);
        assert!(sprite_in_window(window, &old));
        // Hosts configure during their render; the window is then busy, so a
        // direct drop would never reach its atlas.
        window.draw(point(px(0.), px(0.)), size(px(10.), px(10.)), {
            let background = background.clone();
            move |_, cx| {
                background.update(cx, |background, cx| {
                    let mut settings = background.settings.clone().unwrap();
                    settings.path = "new-artwork".into();
                    background.configure(Some(settings), true, None, cx);
                });
                div().into_any_element()
            }
        });
        let app: &TestAppContext = window;
        app.update(|_| {});
        assert!(!sprite_in_window(window, &old));
        background.read_with(cx, |background, _| assert!(background.image.is_none()));
    }

    #[gpui::test]
    fn a_texture_two_views_draw_is_freed_only_when_the_last_one_leaves(cx: &mut TestAppContext) {
        let shared = pixel();
        let first = cx.new(|_| prepared("shared-artwork", &shared));
        let second = cx.new(|_| prepared("shared-artwork", &shared));
        cx.update(|cx| {
            let key = first.read(cx).key.clone().unwrap();
            let users = cx.default_global::<Users>();
            users.join(&key);
            users.join(&key);
        });
        let window = cx.add_empty_window();
        draw_sprite(window, &shared);
        first.update(window, |background, cx| background.release(cx));
        assert!(
            sprite_in_window(window, &shared),
            "another view still draws it"
        );
        second.update(window, |background, cx| background.release(cx));
        assert!(!sprite_in_window(window, &shared));
    }

    #[gpui::test]
    fn live_resize_and_opacity_reuse_the_texture_without_a_background_job(cx: &mut TestAppContext) {
        struct Surface(gpui::Entity<ProjectBackground>);
        impl Render for Surface {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().relative().size_full().child(self.0.clone())
            }
        }
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(4, 4),
        )]));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Surface(cx.new(|_| ProjectBackground {
                        preview: true,
                        settings: Some(Background {
                            path: "prepared-artwork".into(),
                            effect: Effect::Dither,
                            ..Default::default()
                        }),
                        empty: true,
                        key: Some(Key {
                            path: "prepared-artwork".into(),
                            effect: Effect::Dither,
                            #[cfg(not(target_os = "macos"))]
                            empty: true,
                            #[cfg(not(target_os = "macos"))]
                            preview: false,
                        }),
                        image: Some(image.clone()),
                        ..Default::default()
                    }))
                })
            })
            .unwrap()
        });
        for dimensions in [size(px(640.), px(900.)), size(px(1400.), px(650.))] {
            cx.simulate_window_resize(window.into(), dimensions);
            cx.refresh().unwrap();
            window
                .update(cx, |surface, _window, cx| {
                    surface.0.update(cx, |background, cx| {
                        assert!(Arc::ptr_eq(background.image.as_ref().unwrap(), &image));
                        assert!(
                            !background.loading,
                            "resize must not schedule image processing"
                        );
                        #[cfg(target_os = "macos")]
                        {
                            let marker = gpui_apple::metal_renderer::Marker::BackgroundMask {
                                empty: true,
                                haze: false,
                                preview: true,
                                opacity: 0.24,
                            }
                            .color(false);
                            let quads = _window.painted_quads();
                            let mask = quads
                                .iter()
                                .find(|q| q.border_color == marker)
                                .unwrap_or_else(|| {
                                    panic!(
                                        "missing background mask in {} painted quads: {:?}",
                                        quads.len(),
                                        quads
                                            .iter()
                                            .map(|q| (q.bounds, q.border_color))
                                            .collect::<Vec<_>>()
                                    )
                                });
                            assert_eq!(
                                mask.bounds.origin,
                                gpui::point(gpui::ScaledPixels(0.), gpui::ScaledPixels(0.))
                            );
                            assert_eq!(
                                mask.bounds.size.width.0,
                                dimensions.width.as_f32() * _window.scale_factor()
                            );
                            assert_eq!(
                                mask.bounds.size.height.0,
                                dimensions.height.as_f32() * _window.scale_factor()
                            );
                            assert_eq!(mask.corner_radii.top_left.0, 11. * _window.scale_factor());
                        }
                        let mut settings = background.settings.clone().unwrap();
                        settings.empty_opacity = 0.24;
                        settings.session_opacity = 0.33;
                        background.configure(Some(settings), true, None, cx);
                    })
                })
                .unwrap();
        }
    }
}
