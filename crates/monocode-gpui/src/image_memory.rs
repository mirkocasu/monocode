//! Bounded image memory. GPUI keeps every `img(path)` decode and its atlas
//! sprite for the life of the app; these caches cap both. Least recently drawn
//! images are evicted past a byte budget, giving their GPU sprites back too.
//! Every image site decodes through [`decode`] or [`fit`] so no image is larger
//! than the sprite atlas can hold, and frees sprites through [`release`].
use crate::memory_policy::{
    CONTENT_BYTES, CONTENT_SIDE, PREVIEW_BYTES, PREVIEW_SIDE, THUMBNAIL_BYTES, THUMBNAIL_SIDE,
};
use gpui::{
    App, AppContext, Asset, Context, Entity, EntityId, Global, Image, ImageAssetLoader, ImageCache,
    ImageCacheError, ImageSource, Img, RenderImage, Resource, SvgRenderer, SvgSize, Task,
    WeakEntity, Window, img,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

/// The longest side the sprite atlas can place. A bigger image never gets a
/// sprite: the atlas would grow a texture it cannot use.
pub(crate) const ATLAS_MAX_SIDE: u32 = 16384;
/// A failed load is shown for this long, then tried again by the next draw.
const ERROR_TTL: Duration = Duration::from_secs(10);
/// Images asked for this recently stay, even past the budget: they are most
/// likely on screen, and evicting one only makes its view load it again.
const KEEP_RECENT: Duration = Duration::from_secs(2);

/// The bounded caches every image site draws through, in the app and in tests
/// alike. Installed once by [`init`]; there is no other image policy to fall
/// back to.
struct Caches {
    thumbnails: Entity<BoundedImages>,
    previews: Entity<BoundedImages>,
    images: Entity<BoundedImages>,
}
impl Global for Caches {}

pub(crate) fn init(cx: &mut App) {
    let caches = Caches {
        thumbnails: BoundedImages::new(THUMBNAIL_SIDE, THUMBNAIL_BYTES, cx),
        previews: BoundedImages::new(PREVIEW_SIDE, PREVIEW_BYTES, cx),
        images: BoundedImages::new(CONTENT_SIDE, CONTENT_BYTES, cx),
    };
    cx.set_global(caches);
}

/// `img` whose file or URL loads through the cache `pick` names. The cache is
/// looked up when the image is laid out, where the app is at hand.
fn cached(source: impl Into<ImageSource>, pick: fn(&Caches) -> &Entity<BoundedImages>) -> Img {
    match source.into() {
        ImageSource::Resource(resource) => img(move |window: &mut Window, cx: &mut App| {
            let cache = pick(cx.global::<Caches>()).clone();
            cache.update(cx, |cache, cx| cache.load(&resource, window, cx))
        }),
        source => img(source),
    }
}
/// `img` for icon-sized artwork; the decode is shrunk to 128px.
pub(crate) fn thumbnail(source: impl Into<ImageSource>) -> Img {
    cached(source, |c| &c.thumbnails)
}
/// `img` for previews a few hundred points across; the decode is shrunk to 1024px.
pub(crate) fn preview(source: impl Into<ImageSource>) -> Img {
    cached(source, |c| &c.previews)
}
/// `img` for content images, kept within the shared budget.
pub(crate) fn image(source: impl Into<ImageSource>) -> Img {
    cached(source, |c| &c.images)
}
/// The content cache, for images whose bytes come from somewhere GPUI cannot load.
pub(crate) fn images(cx: &App) -> Entity<BoundedImages> {
    cx.global::<Caches>().images.clone()
}
/// The icon-sized cache, for artwork whose bytes come from somewhere GPUI cannot load.
pub(crate) fn thumbnails(cx: &App) -> Entity<BoundedImages> {
    cx.global::<Caches>().thumbnails.clone()
}

type Loaded = Result<Arc<RenderImage>, ImageCacheError>;

enum Entry {
    Loading {
        views: HashSet<EntityId>,
        /// Whether a trim took this image before, so its view asked again.
        reload: bool,
        _task: Task<()>,
    },
    Ready {
        result: Loaded,
        bytes: usize,
        used: Instant,
        loaded: Instant,
        /// The views that drew it, told when it is evicted so each asks again.
        views: HashSet<EntityId>,
    },
}
impl Entry {
    fn expired_error(&self, now: Instant) -> bool {
        matches!(self, Entry::Ready { result: Err(_), loaded, .. }
            if now.saturating_duration_since(*loaded) >= ERROR_TTL)
    }
}

pub(crate) struct BoundedImages {
    max_side: u32,
    budget: usize,
    bytes: usize,
    entries: HashMap<u64, Entry>,
    trimming: bool,
    /// A trim once the newest loads are no longer recent, so a burst does not
    /// stay over the budget until the next load.
    follow_up: Option<Task<()>>,
    /// Keys a trim evicted since the last follow-up.
    evicted: HashSet<u64>,
    this: WeakEntity<Self>,
}

impl BoundedImages {
    fn new(max_side: u32, budget: usize, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self {
            max_side: max_side.min(ATLAS_MAX_SIDE),
            budget,
            bytes: 0,
            entries: HashMap::new(),
            trimming: false,
            follow_up: None,
            evicted: HashSet::new(),
            this: cx.weak_entity(),
        })
    }

    /// The image for `key` if it is ready; otherwise starts `load` once and
    /// notifies `view` when it finishes. A failure is returned until
    /// [`ERROR_TTL`] has passed, then loaded again.
    pub(crate) fn request<F>(
        &mut self,
        key: u64,
        view: EntityId,
        load: impl FnOnce(&mut App) -> F,
        cx: &mut App,
    ) -> Option<Loaded>
    where
        F: Future<Output = Loaded> + Send + 'static,
    {
        let now = cx.background_executor().now();
        match self.entries.get_mut(&key) {
            Some(entry) if entry.expired_error(now) => {
                self.entries.remove(&key);
            }
            Some(Entry::Ready {
                result,
                used,
                views,
                ..
            }) => {
                *used = now;
                views.insert(view);
                return Some(result.clone());
            }
            Some(Entry::Loading { views, .. }) => {
                views.insert(view);
                return None;
            }
            None => {}
        }
        let max_side = self.max_side;
        let load = load(cx);
        let work = cx
            .background_executor()
            .spawn(async move { load.await.map(|image| fit(image, max_side)) });
        let this = self.this.clone();
        let task = cx.spawn(async move |cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.finish(key, result, cx));
        });
        self.entries.insert(
            key,
            Entry::Loading {
                views: HashSet::from([view]),
                reload: self.evicted.remove(&key),
                _task: task,
            },
        );
        None
    }

    fn finish(&mut self, key: u64, result: Loaded, cx: &mut Context<Self>) {
        let Some(Entry::Loading { views, reload, .. }) = self.entries.remove(&key) else {
            return;
        };
        let bytes = result.as_deref().map_or(0, decoded_bytes);
        self.bytes += bytes;
        let now = cx.background_executor().now();
        self.entries.insert(
            key,
            Entry::Ready {
                result,
                bytes,
                used: now,
                loaded: now,
                views: views.clone(),
            },
        );
        self.entries.retain(|_, entry| !entry.expired_error(now));
        let app: &mut App = cx;
        for view in views {
            app.notify(view);
        }
        if self.bytes <= self.budget {
            return;
        }
        if !self.trimming {
            self.trimming = true;
            // Evict after this frame, never while a window is mid-draw.
            let this = self.this.clone();
            cx.defer(move |cx| {
                let _ = this.update(cx, |this, cx| this.trim_to(this.budget, cx));
            });
        }
        // A view that only asks again for an image a trim took must not start
        // another round: when more is on screen than the budget holds, the
        // trims would keep evicting and reloading what is shown.
        if !reload && self.follow_up.is_none() {
            self.follow_up = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(2 * KEEP_RECENT).await;
                let _ = this.update(cx, |this, cx| {
                    this.follow_up = None;
                    this.evicted.clear();
                    this.trim_to(this.budget, cx);
                });
            }));
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Evict the least recently drawn images until at most `target` bytes are
    /// left, but none asked for within [`KEEP_RECENT`]. Each view that drew an
    /// evicted image is notified, so it paints again instead of replaying the
    /// dropped sprite.
    fn trim_to(&mut self, target: usize, cx: &mut Context<Self>) {
        self.trimming = false;
        let now = cx.background_executor().now();
        let mut by_use: Vec<(Instant, u64)> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry {
                Entry::Ready {
                    result: Ok(_),
                    used,
                    ..
                } if now.saturating_duration_since(*used) >= KEEP_RECENT => Some((*used, key)),
                _ => None,
            })
            .collect();
        by_use.sort_unstable();
        let mut affected = HashSet::new();
        for (_, key) in by_use {
            if self.bytes <= target {
                break;
            }
            if let Some(Entry::Ready {
                result: Ok(image),
                bytes,
                views,
                ..
            }) = self.entries.remove(&key)
            {
                self.bytes -= bytes;
                cx.drop_image(image, None);
                self.evicted.insert(key);
                affected.extend(views);
            }
        }
        let app: &mut App = cx;
        for view in affected {
            app.notify(view);
        }
    }
}

/// Make room under pressure: every cache gives back down to half its budget.
pub(crate) fn relieve(cx: &mut App) {
    let caches = cx.global::<Caches>();
    let caches = [
        caches.thumbnails.clone(),
        caches.previews.clone(),
        caches.images.clone(),
    ];
    for cache in caches {
        cache.update(cx, |cache, cx| cache.trim_to(cache.budget / 2, cx));
    }
}

/// Frees sprites once the window being updated is back in the app:
/// `drop_image` cannot reach a window while it is drawing or handling input.
pub(crate) fn release(images: impl IntoIterator<Item = Arc<RenderImage>>, cx: &mut App) {
    let images: Vec<_> = images.into_iter().collect();
    if images.is_empty() {
        return;
    }
    cx.defer(move |cx| {
        for image in images {
            cx.drop_image(image, None);
        }
    });
}

impl ImageCache for BoundedImages {
    fn load(&mut self, resource: &Resource, window: &mut Window, cx: &mut App) -> Option<Loaded> {
        let source = resource.clone();
        self.request(
            gpui::hash(resource),
            window.current_view(),
            // Boxed: the loader's future borrows `cx` in its type, though not in fact.
            move |cx| -> Pin<Box<dyn Future<Output = Loaded> + Send>> {
                Box::pin(ImageAssetLoader::load(source, cx))
            },
            cx,
        )
    }
}

fn decoded_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .map(|frame| {
            let size = image.size(frame);
            size.width.0.max(0) as usize * size.height.0.max(0) as usize * 4
        })
        .sum()
}

/// Decode `image` for the atlas, no longer on its longest side than `max_side`
/// (and never than the atlas limit). Runs off the UI thread.
pub(crate) fn decode(
    image: &Image,
    renderer: SvgRenderer,
    max_side: u32,
) -> Option<Arc<RenderImage>> {
    image
        .to_image_data(renderer)
        .ok()
        .map(|decoded| fit(decoded, max_side))
}

/// Rasterise SVG source `width` device pixels wide, keeping its aspect ratio,
/// or at twice its own size when no width is known yet. Runs off the UI thread.
pub(crate) fn decode_svg(
    bytes: &[u8],
    renderer: &SvgRenderer,
    width: Option<u32>,
) -> Option<Arc<RenderImage>> {
    let svg = renderer.parse_svg(bytes).ok()?;
    let size = match width {
        Some(width) => SvgSize::Size(gpui::size(
            gpui::DevicePixels(width.clamp(1, ATLAS_MAX_SIDE) as i32),
            gpui::DevicePixels(0),
        )),
        None => SvgSize::ScaleFactor(1.),
    };
    let image = renderer.render_parsed(&svg, size).ok()?;
    Some(fit(image, ATLAS_MAX_SIDE))
}

/// Shrink a still image whose longer side exceeds `max_side`, or the atlas
/// limit when that is lower. Animations keep their frames as decoded.
pub(crate) fn fit(image: Arc<RenderImage>, max_side: u32) -> Arc<RenderImage> {
    let max_side = max_side.min(ATLAS_MAX_SIDE);
    if image.frame_count() != 1 {
        return image;
    }
    let size = image.size(0);
    let (width, height) = (size.width.0 as u32, size.height.0 as u32);
    let longest = width.max(height);
    if longest <= max_side {
        return image;
    }
    let Some(pixels) = image
        .as_bytes(0)
        .and_then(|bytes| image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, bytes))
    else {
        return image;
    };
    let scale = max_side as f64 / longest as f64;
    let target = |side: u32| ((side as f64 * scale).round() as u32).max(1);
    // BGRA is resampled channel by channel, so the order is kept.
    let resized = image::imageops::resize(
        &pixels,
        target(width),
        target(height),
        image::imageops::FilterType::Triangle,
    );
    Arc::new(RenderImage::new(vec![image::Frame::new(resized)]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{IntoElement, Styled, TestAppContext, point, px};
    use std::{cell::Cell, rc::Rc};

    fn solid(width: u32, height: u32) -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255])),
        )]))
    }

    #[test]
    fn fit_shrinks_only_oversized_stills_and_keeps_the_aspect_ratio() {
        let small = solid(100, 50);
        assert!(Arc::ptr_eq(&fit(small.clone(), 128), &small));
        let large = fit(solid(1254, 627), 128);
        let size = large.size(0);
        assert_eq!((size.width.0, size.height.0), (128, 64));
        assert_eq!(&large.as_bytes(0).unwrap()[..4], &[1, 2, 3, 255]);
        assert_eq!(decoded_bytes(&large), 128 * 64 * 4);
    }

    #[test]
    fn nothing_decodes_larger_than_the_atlas_can_place() {
        let tall = fit(solid(40, ATLAS_MAX_SIDE + 1000), u32::MAX);
        let size = tall.size(0);
        assert_eq!(size.height.0 as u32, ATLAS_MAX_SIDE);
        assert!(size.width.0 >= 1 && (size.width.0 as u32) < 40);
        let flat = fit(solid(ATLAS_MAX_SIDE, 8), u32::MAX);
        assert_eq!(flat.size(0).width.0 as u32, ATLAS_MAX_SIDE);
    }

    fn cache(max_side: u32, budget: usize, cx: &mut TestAppContext) -> Entity<BoundedImages> {
        cx.update(|cx| BoundedImages::new(max_side, budget, cx))
    }
    fn request(
        cache: &Entity<BoundedImages>,
        key: u64,
        view: EntityId,
        load: impl FnOnce() -> Loaded + Send + 'static,
        cx: &mut TestAppContext,
    ) -> Option<Loaded> {
        cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                cache.request(key, view, |_| async move { load() }, cx)
            })
        })
    }
    fn view_id(cx: &mut TestAppContext) -> EntityId {
        cx.update(|cx| cx.new(|_| ()).entity_id())
    }

    #[gpui::test]
    fn eviction_past_the_budget_frees_the_least_recently_drawn(cx: &mut TestAppContext) {
        let image = 64 * 64 * 4;
        let cache = cache(4096, 2 * image, cx);
        let view = view_id(cx);
        for key in 0..2 {
            assert!(request(&cache, key, view, || Ok(solid(64, 64)), cx).is_none());
            cx.run_until_parked();
            assert!(
                request(&cache, key, view, || Ok(solid(64, 64)), cx).is_some_and(|r| r.is_ok())
            );
            cx.executor().advance_clock(KEEP_RECENT);
        }
        assert!(request(&cache, 2, view, || Ok(solid(64, 64)), cx).is_none());
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert_eq!(cache.bytes, 2 * image);
            assert!(!cache.entries.contains_key(&0));
            assert!(cache.entries.contains_key(&1) && cache.entries.contains_key(&2));
        });
    }

    #[gpui::test]
    fn a_burst_of_loads_is_trimmed_once_it_is_no_longer_recent(cx: &mut TestAppContext) {
        let image = 32 * 32 * 4;
        let cache = cache(4096, 2 * image, cx);
        let view = view_id(cx);
        for key in 0..6 {
            request(&cache, key, view, || Ok(solid(32, 32)), cx);
        }
        cx.run_until_parked();
        // Nothing else loads, and nobody draws the burst again.
        cx.executor().advance_clock(2 * KEEP_RECENT);
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert!(cache.bytes <= 2 * image, "{} bytes kept", cache.bytes);
            assert!(!cache.entries.is_empty());
        });
    }

    #[gpui::test]
    fn images_shown_past_the_budget_are_not_reloaded_over_and_over(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Probe;
        let image = 32 * 32 * 4;
        let cache = cache(4096, 2 * image, cx);
        let shown = cx.update(|cx| cx.new(|_| Probe));
        let notified = Rc::new(Cell::new(true));
        cx.update(|cx| {
            let notified = notified.clone();
            cx.observe(&shown, move |_, _| notified.set(true)).detach()
        });
        let loads = Arc::new(AtomicUsize::new(0));
        // A cached view: it asks for its four images only when told to paint.
        for _ in 0..20 {
            if notified.replace(false) {
                for key in 0..4 {
                    let loads = loads.clone();
                    request(
                        &cache,
                        key,
                        shown.entity_id(),
                        move || {
                            loads.fetch_add(1, Ordering::Relaxed);
                            Ok(solid(32, 32))
                        },
                        cx,
                    );
                }
            }
            cx.run_until_parked();
            cx.executor().advance_clock(2 * KEEP_RECENT);
            cx.run_until_parked();
        }
        let loads = loads.load(Ordering::Relaxed);
        assert!(loads <= 8, "{loads} loads for four images");
    }

    #[gpui::test]
    fn evicting_notifies_only_the_views_that_drew_the_image(cx: &mut TestAppContext) {
        struct Probe;
        let image = 32 * 32 * 4;
        let cache = cache(4096, image, cx);
        let drew = cx.update(|cx| cx.new(|_| Probe));
        let other = cx.update(|cx| cx.new(|_| Probe));
        let mut seen = Vec::new();
        for probe in [&drew, &other] {
            let count = Rc::new(Cell::new(0));
            let counter = count.clone();
            seen.push(count);
            cx.update(|cx| {
                cx.observe(probe, move |_, _| counter.set(counter.get() + 1))
                    .detach()
            });
        }
        let first = drew.entity_id();
        request(&cache, 1, first, || Ok(solid(32, 32)), cx);
        cx.run_until_parked();
        cx.executor().advance_clock(KEEP_RECENT);
        let before = seen[0].get();
        request(&cache, 2, other.entity_id(), || Ok(solid(32, 32)), cx);
        cx.run_until_parked();
        assert!(seen[0].get() > before, "the evicted image's view is told");
    }

    #[gpui::test]
    fn a_failed_load_is_retried_once_its_ttl_has_passed(cx: &mut TestAppContext) {
        let cache = cache(4096, 1 << 20, cx);
        let view = view_id(cx);
        let fail = || Err(ImageCacheError::Asset("not written yet".into()));
        assert!(request(&cache, 7, view, fail, cx).is_none());
        cx.run_until_parked();
        assert!(request(&cache, 7, view, fail, cx).is_some_and(|r| r.is_err()));
        // Within the TTL the failure is kept and nothing reloads.
        assert!(request(&cache, 7, view, || Ok(solid(8, 8)), cx).is_some_and(|r| r.is_err()));
        cache.update(cx, |cache, _| {
            let Some(Entry::Ready { loaded, .. }) = cache.entries.get_mut(&7) else {
                panic!("the failure is cached");
            };
            *loaded -= ERROR_TTL;
        });
        assert!(request(&cache, 7, view, || Ok(solid(8, 8)), cx).is_none());
        cx.run_until_parked();
        assert!(request(&cache, 7, view, fail, cx).is_some_and(|r| r.is_ok()));
    }

    #[gpui::test]
    fn expired_failures_are_dropped_when_the_next_load_lands(cx: &mut TestAppContext) {
        let cache = cache(4096, 1 << 20, cx);
        let view = view_id(cx);
        for key in 0..3 {
            request(
                &cache,
                key,
                view,
                || Err(ImageCacheError::Asset("x".into())),
                cx,
            );
        }
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            for entry in cache.entries.values_mut() {
                if let Entry::Ready { loaded, .. } = entry {
                    *loaded -= ERROR_TTL;
                }
            }
        });
        request(&cache, 9, view, || Ok(solid(8, 8)), cx);
        cx.run_until_parked();
        cache.update(cx, |cache, _| assert_eq!(cache.entries.len(), 1));
    }

    fn png_file(dir: &std::path::Path, width: u32, height: u32) -> std::path::PathBuf {
        let path = dir.join(format!("{width}x{height}.png"));
        image::RgbaImage::from_pixel(width, height, image::Rgba([9, 9, 9, 255]))
            .save(&path)
            .unwrap();
        path
    }

    /// A view drawing one image file the way the app's views do.
    struct Shows(std::path::PathBuf, fn(std::path::PathBuf) -> Img);
    impl gpui::Render for Shows {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            (self.1)(self.0.clone()).size(px(32.))
        }
    }
    fn show(
        path: &std::path::Path,
        pick: fn(std::path::PathBuf) -> Img,
        cx: &mut TestAppContext,
    ) -> gpui::WindowHandle<Shows> {
        let path = path.to_owned();
        cx.update(|cx| cx.open_window(Default::default(), |_, cx| cx.new(|_| Shows(path, pick))))
            .unwrap()
    }

    #[gpui::test]
    fn a_drawn_thumbnail_decodes_into_the_bounded_cache_not_gpuis(cx: &mut TestAppContext) {
        let scratch = crate::shell::scratch_dir::ScratchDir::new("image-memory");
        let path = png_file(&scratch, 600, 300);
        cx.update(init);
        show(&path, thumbnail, cx);
        cx.run_until_parked();
        cx.update(|cx| {
            let cache = thumbnails(cx);
            let cache = cache.read(cx);
            assert_eq!(cache.len(), 1);
            let Some(Entry::Ready {
                result: Ok(image), ..
            }) = cache.entries.values().next()
            else {
                panic!("the thumbnail is loaded");
            };
            let size = image.size(0);
            assert_eq!((size.width.0, size.height.0), (128, 64));
            assert!(!ImageSource::from(path.clone()).is_asset_cached(cx));
        });
    }

    #[gpui::test]
    #[should_panic(expected = "image_memory::Caches")]
    fn an_image_drawn_before_the_caches_are_installed_is_a_setup_error(cx: &mut TestAppContext) {
        let scratch = crate::shell::scratch_dir::ScratchDir::new("image-memory");
        let path = png_file(&scratch, 8, 8);
        show(&path, image, cx);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_release_during_a_draw_still_reaches_that_window(cx: &mut TestAppContext) {
        let image = solid(4, 4);
        let window = cx.add_empty_window();
        window.draw(
            point(px(0.), px(0.)),
            gpui::size(px(10.), px(10.)),
            |_, _| img(ImageSource::Render(image.clone())).into_any_element(),
        );
        assert!(window.update(|window, _| window.has_image_atlas_entry(&image)));
        // Inside the draw the window is leased, so a direct drop would skip it.
        window.draw(point(px(0.), px(0.)), gpui::size(px(10.), px(10.)), {
            let image = image.clone();
            move |_, cx| {
                release([image.clone()], cx);
                gpui::div().into_any_element()
            }
        });
        let app: &TestAppContext = window;
        app.update(|_| {});
        assert!(!window.update(|window, _| window.has_image_atlas_entry(&image)));
    }
}
