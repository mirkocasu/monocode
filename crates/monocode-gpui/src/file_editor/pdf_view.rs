//! MediaPreview's PDF reader: a continuous column of pages. Only the pages
//! near the viewport are rasterised, at the pixel size they are shown, and a
//! rebuilt file replaces them in place without losing the reader's position.
use super::{
    pdf::{MAX_RASTER_PIXELS, PdfDocument},
    *,
};
use crate::motion::zoom;
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

const PAD: f32 = 16.;
const GAP: f32 = 12.;
/// A rebuild is picked up once the file has been quiet this long, so a
/// compiler that is still writing is not shown half-finished.
const SETTLE: Duration = Duration::from_millis(300);
const CLOSE_HIDDEN: Duration = Duration::from_secs(60);

/// Metal's largest texture side; a longer raster could never be uploaded.
const MAX_RASTER_SIDE: f32 = crate::image_memory::ATLAS_MAX_SIDE as f32;

/// The pixel size a page of this many GPUI pixels is drawn at: what the
/// display shows, within the memory and texture limits.
fn raster_size(width: f32, height: f32, device_scale: f32) -> (u32, u32) {
    let mut scale = device_scale;
    let area = width * height * scale * scale;
    if area > MAX_RASTER_PIXELS {
        scale *= (MAX_RASTER_PIXELS / area).sqrt();
    }
    let longest = width.max(height) * scale;
    if longest > MAX_RASTER_SIDE {
        scale *= MAX_RASTER_SIDE / longest;
    }
    (
        (width * scale).round().max(1.) as u32,
        (height * scale).round().max(1.) as u32,
    )
}

struct Raster {
    image: Arc<RenderImage>,
    width: u32,
    generation: u64,
}
pub(super) struct PdfState {
    /// Closed while the tab stays hidden; `pages` keeps the layout.
    document: Option<Arc<PdfDocument>>,
    /// Each page's displayed size in points.
    pages: Vec<(f32, f32)>,
    /// Counts loaded documents; rasters of an older one are stale but stay
    /// on screen until their page is drawn again.
    generation: u64,
    rasters: HashMap<usize, Raster>,
    unrenderable: HashSet<usize>,
    /// Pages to rasterise with their pixel sizes, nearest to the reader first.
    wanted: Vec<(usize, u32, u32)>,
    working: bool,
    loading: bool,
    /// One-based page under the reader's eye.
    page: usize,
    /// Device pixels per GPUI pixel, as of the last frame.
    device_scale: f32,
    /// The scale the last frame was laid out at; zero before the first.
    last_scale: f32,
}

/// Page rectangles in the scrolled content, in GPUI pixels.
pub(super) struct PdfLayout {
    pub(super) width: f32,
    pub(super) height: f32,
    /// x, y, width, height
    pub(super) pages: Vec<(f32, f32, f32, f32)>,
}
impl PdfLayout {
    /// Pages are snapped to device pixels, so a raster drawn at its page's
    /// pixel size is shown texel for texel.
    pub(super) fn new(sizes: &[(f32, f32)], scale: f32, view: (f32, f32), device: f32) -> Self {
        let device = if device.is_finite() && device > 0. {
            device
        } else {
            1.
        };
        let snap = |value: f32| (value * device).round() / device;
        let widest = snap(sizes.iter().map(|s| s.0).fold(0., f32::max) * scale);
        let width = (widest + PAD * 2.).max(view.0);
        let mut y = PAD;
        let pages = sizes
            .iter()
            .map(|&(w, h)| {
                let (w, h) = (
                    snap(w * scale).max(1. / device),
                    snap(h * scale).max(1. / device),
                );
                let page = (snap((width - w) / 2.), snap(y), w, h);
                y += h + GAP;
                page
            })
            .collect();
        Self {
            width,
            height: (y - GAP + PAD).max(view.1),
            pages,
        }
    }
    /// Pages touching the vertical span.
    pub(super) fn visible(&self, top: f32, bottom: f32) -> Range<usize> {
        let start = self.pages.partition_point(|p| p.1 + p.3 < top);
        let end = self.pages.partition_point(|p| p.1 <= bottom);
        start..end.max(start)
    }
    /// The page at a content offset; a gap belongs to the page above it.
    pub(super) fn page_at(&self, y: f32) -> usize {
        self.pages
            .partition_point(|p| p.1 <= y)
            .saturating_sub(1)
            .min(self.pages.len().saturating_sub(1))
    }
    /// A content offset as a page and a fraction of its height, which keeps
    /// its meaning when the scale changes.
    fn locate(&self, y: f32) -> (usize, f32) {
        let page = self.page_at(y);
        self.pages
            .get(page)
            .map_or((0, 0.), |p| (page, (y - p.1) / p.3.max(1.)))
    }
    fn resolve(&self, (page, fraction): (usize, f32)) -> f32 {
        self.pages
            .get(page.min(self.pages.len().saturating_sub(1)))
            .map_or(0., |p| p.1 + fraction * p.3)
    }
}

impl MediaPreview {
    pub(in crate::file_editor) fn pdf(
        path: String,
        bytes: u64,
        modified: Option<std::time::SystemTime>,
        source: Option<Arc<document::TemporaryMedia>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = PdfState {
            document: None,
            pages: Vec::new(),
            generation: 0,
            rasters: HashMap::new(),
            unrenderable: HashSet::new(),
            wanted: Vec::new(),
            working: false,
            loading: false,
            page: 1,
            device_scale: 2.,
            last_scale: 0.,
        };
        let mut this = Self::new(path.clone(), Kind::Pdf(state), bytes, "pdf".into(), cx);
        this.modified = modified;
        this._source = source;
        this.pdf_load(cx);
        this.pdf_shown(true, cx);
        this
    }
    /// A visible local PDF is watched; a hidden one closes its document
    /// after a while, and reopens it when shown again.
    pub(super) fn pdf_shown(&mut self, visible: bool, cx: &mut Context<Self>) {
        let Kind::Pdf(state) = &self.kind else { return };
        if !visible {
            if let Some(job) = self.pdf_watch.take() {
                schedule::cancel(job, cx);
            }
            self._poll = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(CLOSE_HIDDEN).await;
                let _ = this.update(cx, |this, _| {
                    if let Kind::Pdf(state) = &mut this.kind
                        && !this.visible
                        && !state.loading
                    {
                        state.document = None;
                    }
                });
            }));
            return;
        }
        let reopen = state.document.is_none() && !state.loading && !state.pages.is_empty();
        self._poll = None;
        if reopen {
            self.pdf_load(cx);
        }
        if self._source.is_some() || self.pdf_watch.is_some() {
            return;
        }
        // The editor re-reads every two seconds; a local PDF is also watched
        // here, more often, so a LaTeX rebuild shows up almost at once.
        self.pdf_watch = Some(schedule::every(
            cx,
            Duration::from_millis(500),
            schedule::Rule::Visible,
            Self::pdf_stat,
        ));
    }
    fn pdf_stat(&mut self, _: schedule::Tick, cx: &mut Context<Self>) -> schedule::Next {
        if !self.visible {
            return schedule::Next::Idle;
        }
        if self.stating {
            return schedule::Next::Every;
        }
        self.stating = true;
        let file = PathBuf::from(&self.path);
        let stamp = cx.background_executor().spawn(async move {
            std::fs::metadata(file)
                .ok()
                .map(|meta| (meta.len(), meta.modified().ok()))
        });
        cx.spawn(async move |this, cx| {
            let stamp = stamp.await;
            let _ = this.update(cx, |this, cx| {
                this.stating = false;
                if let Some((size, modified)) = stamp {
                    this.pdf_changed(size, modified, None, cx);
                }
            });
        })
        .detach();
        schedule::Next::Every
    }
    /// Reloads the document when its size or modification time moved and
    /// the writer has gone quiet; the previous pages stay up meanwhile.
    pub(in crate::file_editor) fn pdf_changed(
        &mut self,
        size: u64,
        modified: Option<std::time::SystemTime>,
        source: Option<Arc<document::TemporaryMedia>>,
        cx: &mut Context<Self>,
    ) {
        let Kind::Pdf(state) = &self.kind else { return };
        if state.loading || (self.size == size && self.modified == modified) {
            return;
        }
        if modified
            .and_then(|m| std::time::SystemTime::now().duration_since(m).ok())
            .is_some_and(|age| age < SETTLE)
        {
            return;
        }
        self.size = size;
        self.modified = modified;
        if source.is_some() {
            self._source = source;
        }
        self.pdf_load(cx);
    }
    fn pdf_load(&mut self, cx: &mut Context<Self>) {
        let Kind::Pdf(state) = &mut self.kind else {
            return;
        };
        state.loading = true;
        let file = self
            ._source
            .as_ref()
            .map(|source| source.path().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(&self.path));
        let work = cx.background_executor().spawn(async move {
            let bytes = std::fs::read(file).ok()?;
            PdfDocument::open(&bytes).map(Arc::new)
        });
        cx.spawn(async move |this, cx| {
            let document = work.await;
            let _ = this.update(cx, |this, cx| {
                let Kind::Pdf(state) = &mut this.kind else {
                    return;
                };
                state.loading = false;
                match document {
                    Some(document) => {
                        state.pages = document.pages().to_vec();
                        state.document = Some(document);
                        state.generation += 1;
                        state.unrenderable.clear();
                        this.failed = false;
                    }
                    // A half-written or broken rebuild: keep the last good one.
                    None => this.failed = state.document.is_none(),
                }
                cx.notify();
            });
        })
        .detach();
    }
    /// Gives every page raster and its GPU sprite back.
    pub(super) fn pdf_release(&mut self, cx: &mut App) {
        if let Kind::Pdf(state) = &mut self.kind {
            state.wanted.clear();
            let images: Vec<_> = state.rasters.drain().map(|(_, r)| r.image).collect();
            crate::image_memory::release(images, cx);
        }
    }
    fn pdf_sizes(&self) -> &[(f32, f32)] {
        self.pdf_state().map_or(&[][..], |state| &state.pages)
    }
    fn pdf_view(&self) -> (f32, f32) {
        self.bounds.get().map_or((800., 600.), |b| {
            (b.size.width.as_f32(), b.size.height.as_f32())
        })
    }
    /// GPUI pixels per PDF point: the reader's zoom, or the widest page
    /// fitted to the pane.
    pub(super) fn pdf_scale(&self) -> f32 {
        self.zoom.unwrap_or_else(|| {
            let widest = self.pdf_sizes().iter().map(|s| s.0).fold(1., f32::max);
            ((self.pdf_view().0 - PAD * 2.) / widest).clamp(zoom::PDF.min, zoom::PDF.max)
        })
    }
    fn pdf_layout(&self) -> PdfLayout {
        PdfLayout::new(
            self.pdf_sizes(),
            self.pdf_scale(),
            self.pdf_view(),
            self.pdf_state().map_or(1., |state| state.device_scale),
        )
    }
    /// Changes the zoom (None fits the width) around a window position,
    /// keeping the content under it in place.
    pub(super) fn pdf_zoom_at(
        &mut self,
        value: Option<f32>,
        anchor: Option<Point<gpui::Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let before = self.pdf_layout();
        let old_scale = self.pdf_scale();
        self.zoom = value.map(|v| v.clamp(zoom::PDF.min, zoom::PDF.max));
        let scale = self.pdf_scale();
        if let Some(bounds) = self.bounds.get() {
            let anchor = anchor
                .filter(|at| bounds.contains(at))
                .unwrap_or(bounds.center());
            let at = anchor - bounds.origin;
            let offset = self.scroll.offset();
            let place = before.locate((at.y - offset.y).as_f32());
            let after = self.pdf_layout();
            // Pages are centred, so the content scales about its midline.
            let x = after.width / 2.
                + ((at.x - offset.x).as_f32() - before.width / 2.) * (scale / old_scale);
            self.scroll.set_offset(point(
                (at.x - px(x)).min(px(0.)),
                (at.y - px(after.resolve(place))).min(px(0.)),
            ));
        }
        if let Kind::Pdf(state) = &mut self.kind {
            state.last_scale = scale;
        }
        if (scale - old_scale).abs() > f32::EPSILON {
            cx.notify();
        }
    }
    fn pdf_scroll_by(&mut self, delta: f32, cx: &mut Context<Self>) {
        let offset = self.scroll.offset();
        let limit = (self.pdf_layout().height - self.pdf_view().1).max(0.);
        self.scroll.set_offset(point(
            offset.x,
            px((offset.y.as_f32() - delta).clamp(-limit, 0.)),
        ));
        cx.notify();
    }
    pub(super) fn pdf_key(&mut self, e: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        let modifiers = e.keystroke.modifiers;
        let page = self.pdf_view().1 * 0.9;
        if modifiers.platform || modifiers.control {
            match e.keystroke.key.as_str() {
                "+" | "=" => {
                    self.pdf_zoom_at(Some(zoom::PDF.zoom_in(self.pdf_scale())), self.pointer, cx)
                }
                "-" => {
                    self.pdf_zoom_at(Some(zoom::PDF.zoom_out(self.pdf_scale())), self.pointer, cx)
                }
                "0" => self.pdf_zoom_at(None, None, cx),
                "up" => self.pdf_scroll_by(f32::NEG_INFINITY, cx),
                "down" => self.pdf_scroll_by(f32::INFINITY, cx),
                _ => return,
            }
        } else if modifiers.alt || modifiers.function {
            return;
        } else {
            match e.keystroke.key.as_str() {
                "pagedown" => self.pdf_scroll_by(page, cx),
                "pageup" => self.pdf_scroll_by(-page, cx),
                "space" if modifiers.shift => self.pdf_scroll_by(-page, cx),
                "space" => self.pdf_scroll_by(page, cx),
                "down" => self.pdf_scroll_by(48., cx),
                "up" => self.pdf_scroll_by(-48., cx),
                "home" => self.pdf_scroll_by(f32::NEG_INFINITY, cx),
                "end" => self.pdf_scroll_by(f32::INFINITY, cx),
                _ => return,
            }
        }
        cx.stop_propagation();
    }
    /// The next wanted page whose raster is missing, stale or the wrong size.
    fn pdf_next(&self) -> Option<(Arc<PdfDocument>, u64, usize, u32, u32)> {
        let state = self.pdf_state()?;
        let document = state.document.clone()?;
        state
            .wanted
            .iter()
            .find(|(page, width, _)| {
                !state.unrenderable.contains(page)
                    && state.rasters.get(page).is_none_or(|raster| {
                        raster.generation != state.generation || raster.width.abs_diff(*width) > 1
                    })
            })
            .map(|&(page, width, height)| (document, state.generation, page, width, height))
    }
    fn pdf_store(
        &mut self,
        generation: u64,
        page: usize,
        width: u32,
        height: u32,
        pixels: Option<Vec<u8>>,
        cx: &mut Context<Self>,
    ) {
        let Kind::Pdf(state) = &mut self.kind else {
            return;
        };
        // Drawn from a document that has been replaced since.
        if generation != state.generation {
            return;
        }
        // Hidden while this page was drawing: nothing may be kept.
        if !state.wanted.iter().any(|wanted| wanted.0 == page) {
            return;
        }
        match pixels.and_then(|pixels| image::RgbaImage::from_raw(width, height, pixels)) {
            Some(pixels) => {
                let raster = Raster {
                    image: Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])),
                    width,
                    generation,
                };
                if let Some(old) = state.rasters.insert(page, raster) {
                    crate::image_memory::release([old.image], cx);
                }
            }
            None => {
                state.unrenderable.insert(page);
            }
        }
        cx.notify();
    }
    /// Asks for the rasters of the pages near the viewport and gives back
    /// those the reader has left behind.
    fn pdf_request(
        &mut self,
        layout: &PdfLayout,
        draw: Range<usize>,
        keep: Range<usize>,
        focus: usize,
        device_scale: f32,
        cx: &mut Context<Self>,
    ) {
        let Kind::Pdf(state) = &mut self.kind else {
            return;
        };
        let gone: Vec<usize> = state
            .rasters
            .keys()
            .copied()
            .filter(|page| !keep.contains(page))
            .collect();
        let gone: Vec<_> = gone
            .into_iter()
            .filter_map(|page| state.rasters.remove(&page))
            .map(|raster| raster.image)
            .collect();
        crate::image_memory::release(gone, cx);
        let mut wanted: Vec<(usize, u32, u32)> = draw
            .filter_map(|page| {
                let &(_, _, width, height) = layout.pages.get(page)?;
                let (width, height) = raster_size(width, height, device_scale);
                Some((page, width, height))
            })
            .collect();
        wanted.sort_by_key(|wanted| wanted.0.abs_diff(focus));
        state.wanted = wanted;
        if state.working || self.pdf_next().is_none() {
            return;
        }
        if let Kind::Pdf(state) = &mut self.kind {
            state.working = true;
        }
        cx.spawn(async move |this, cx| {
            // A pinch or a fling asks for new sizes on every frame.
            cx.background_executor()
                .timer(Duration::from_millis(40))
                .await;
            loop {
                let Ok(Some((document, generation, page, width, height))) =
                    this.update(cx, |this, _| this.pdf_next())
                else {
                    break;
                };
                let pixels = cx
                    .background_executor()
                    .spawn(async move { document.render(page, width, height) })
                    .await;
                if this
                    .update(cx, |this, cx| {
                        this.pdf_store(generation, page, width, height, pixels, cx)
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update(cx, |this, _| {
                if let Kind::Pdf(state) = &mut this.kind {
                    state.working = false;
                }
            });
        })
        .detach();
    }
    pub(super) fn pdf_pages(&self) -> Option<String> {
        let state = self.pdf_state()?;
        let pages = state.pages.len();
        if pages == 0 {
            return None;
        }
        Some(format!("Page {} of {pages}", state.page.clamp(1, pages)))
    }
    pub(super) fn pdf_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.pdf_sizes().is_empty() {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(content(0.5))
                .child("Opening PDF…")
                .into_any_element();
        }
        let scale = self.pdf_scale();
        let last_scale = match &mut self.kind {
            Kind::Pdf(state) => {
                state.device_scale = window.scale_factor();
                std::mem::replace(&mut state.last_scale, scale)
            }
            _ => 0.,
        };
        let layout = self.pdf_layout();
        let view = self.pdf_view().1;
        // The wheel can leave the offset past either end until GPUI clamps
        // it while painting.
        let limit = (layout.height - view).max(0.);
        let offset = self.scroll.offset();
        let mut top = (-offset.y.as_f32()).clamp(0., limit);
        // A resized pane or a rebuilt document changes the fitted scale
        // without a zoom: stay on the same line of the same page.
        if last_scale > 0. && (scale - last_scale).abs() > 0.0005 {
            let before = PdfLayout::new(
                self.pdf_sizes(),
                last_scale,
                self.pdf_view(),
                window.scale_factor(),
            );
            top = layout.resolve(before.locate(top)).clamp(0., limit);
            self.scroll.set_offset(point(offset.x, px(-top)));
        }
        let focus = layout.page_at(top + view * 0.4);
        let draw = layout.visible(top - view * 0.5, top + view * 1.5);
        let keep = layout.visible(top - view * 1.5, top + view * 2.5);
        // Being laid out is the demand: some panes never mark their editors
        // visible, and a hidden reader is not rendered at all.
        self.pdf_request(
            &layout,
            draw.clone(),
            keep,
            focus,
            window.scale_factor(),
            cx,
        );
        let Kind::Pdf(state) = &mut self.kind else {
            return div().into_any_element();
        };
        state.page = focus + 1;
        let pages = draw.filter_map(|page| {
            let &(x, y, width, height) = layout.pages.get(page)?;
            Some(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(width))
                    .h(px(height))
                    .bg(gpui::white())
                    .when_some(state.rasters.get(&page), |d, raster| {
                        d.child(
                            img(ImageSource::Render(raster.image.clone()))
                                .w(px(width))
                                .h(px(height))
                                .object_fit(ObjectFit::Fill),
                        )
                    }),
            )
        });
        let pages: Vec<_> = pages.collect();
        let bounds = self.bounds.clone();
        let viewport = self.scroll.clone();
        let entity = cx.entity().downgrade();
        div()
            .id("media-pdf-viewport")
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_scroll()
            .track_scroll(&self.scroll)
            .on_scroll_wheel(cx.listener(Self::wheel))
            .on_pinch(cx.listener(|this, e: &gpui::PinchEvent, _, cx| {
                this.pdf_zoom_at(
                    Some(this.pdf_scale() * (1. + e.delta)),
                    Some(e.position),
                    cx,
                );
                cx.stop_propagation();
            }))
            .on_mouse_move(
                cx.listener(|this, e: &gpui::MouseMoveEvent, _, _| this.pointer = Some(e.position)),
            )
            .child(
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        let b = viewport.bounds();
                        if bounds.get() != Some(b) {
                            bounds.set(Some(b));
                            crate::frame::after_paint(&entity, window, |_, cx| cx.notify());
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .w(px(layout.width))
                    .h(px(layout.height))
                    .children(pages),
            )
            .into_any_element()
    }
    pub(super) fn pdf_controls(&self, footer: gpui::Div, cx: &mut Context<Self>) -> gpui::Div {
        footer
            .when(file_actions::is_local(&self.path), |d| {
                d.child(
                    icon_action(
                        "pdf-open-externally",
                        "Open in the default PDF app",
                        "external-link",
                        true,
                    )
                    .debug_selector(|| "pdf-open-externally".into())
                    .on_click(
                        cx.listener(|this, _, _, cx| file_actions::open_externally(&this.path, cx)),
                    ),
                )
            })
            .child(
                icon_action("pdf-zoom-out", "Zoom out", "minus", true).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.pdf_zoom_at(Some(zoom::PDF.zoom_out(this.pdf_scale())), None, cx)
                    },
                )),
            )
            .child(
                div()
                    .id("pdf-fit")
                    .role(Role::Button)
                    .aria_label("Fit to width")
                    .w(px(44.))
                    .text_center()
                    .child(
                        self.zoom
                            .map_or("Fit".into(), |z| format!("{:.0}%", z * 100.)),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.pdf_zoom_at(None, None, cx))),
            )
            .child(
                icon_action("pdf-zoom-in", "Zoom in", "plus", true).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.pdf_zoom_at(Some(zoom::PDF.zoom_in(this.pdf_scale())), None, cx)
                    },
                )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use gpui::{TestAppContext, WindowBounds, WindowOptions};

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn pages_follow_the_zoom_reload_in_place_and_leave_with_the_tab(cx: &mut TestAppContext) {
        let path = std::env::temp_dir().join(format!("monocode-pdf-{}.pdf", std::process::id()));
        std::fs::write(&path, pdf::tests::sample(100, 0)).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        let length = |path: &std::path::Path| std::fs::metadata(path).unwrap().len();
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(400.), px(300.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|cx| {
                        MediaPreview::pdf(
                            path.to_string_lossy().into_owned(),
                            length(&path),
                            Some(old),
                            None,
                            cx,
                        )
                    })
                },
            )
            .unwrap()
        });
        // Rasters are drawn a moment after they are asked for.
        let settle = |cx: &mut TestAppContext| {
            for _ in 0..3 {
                cx.run_until_parked();
                cx.executor().advance_clock(Duration::from_millis(60));
                cx.update(|cx| cx.refresh_windows());
            }
            cx.run_until_parked();
        };
        settle(cx);
        window
            .update(cx, |m, w, _| {
                let state = m.pdf_state().unwrap();
                assert!(!m.failed);
                assert_eq!(state.generation, 1);
                let fit = (m.bounds.get().unwrap().size.width.as_f32() - PAD * 2.) / 100.;
                assert!((m.pdf_scale() - fit).abs() < 0.001);
                let raster = &state.rasters[&0];
                assert_eq!(raster.width, (100. * fit * w.scale_factor()).round() as u32);
                assert_eq!(m.pdf_pages().unwrap(), "Page 1 of 1");
            })
            .unwrap();
        // Zooming redraws the page at its new size.
        window
            .update(cx, |m, _, cx| m.pdf_zoom_at(Some(1.5), None, cx))
            .unwrap();
        settle(cx);
        window
            .update(cx, |m, w, _| {
                let raster = &m.pdf_state().unwrap().rasters[&0];
                assert_eq!(raster.width, (150. * w.scale_factor()).round() as u32);
                assert_eq!(m.zoom, Some(1.5));
            })
            .unwrap();
        // A half-written rebuild fails to parse; the last good pages stay.
        std::fs::write(&path, b"%PDF-1.4\n1 0 obj").unwrap();
        window
            .update(cx, |m, _, cx| {
                m.pdf_changed(17, Some(old + Duration::from_secs(1)), None, cx)
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |m, _, _| {
                let state = m.pdf_state().unwrap();
                assert_eq!((m.failed, state.generation, m.size), (false, 1, 17));
                assert!(state.rasters.contains_key(&0));
            })
            .unwrap();
        // A write that is still fresh waits for the file to settle.
        std::fs::write(&path, pdf::tests::sample(200, 0)).unwrap();
        window
            .update(cx, |m, _, cx| {
                m.pdf_changed(length(&path), Some(std::time::SystemTime::now()), None, cx)
            })
            .unwrap();
        settle(cx);
        window.update(cx, |m, _, _| assert_eq!(m.size, 17)).unwrap();
        // The finished rebuild replaces the pages and keeps the zoom.
        window
            .update(cx, |m, _, cx| {
                m.pdf_changed(length(&path), Some(old + Duration::from_secs(2)), None, cx)
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |m, w, cx| {
                let state = m.pdf_state().unwrap();
                assert_eq!((state.generation, m.zoom), (2, Some(1.5)));
                let raster = &state.rasters[&0];
                assert_eq!(raster.generation, 2);
                assert_eq!(raster.width, (300. * w.scale_factor()).round() as u32);
                // A hidden tab holds no page pixels.
                m.set_visible(false, cx);
                assert!(m.pdf_state().unwrap().rasters.is_empty());
                m.set_visible(true, cx);
            })
            .unwrap();
        settle(cx);
        window
            .update(cx, |m, _, _| {
                assert!(m.pdf_state().unwrap().rasters.contains_key(&0))
            })
            .unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn a_hidden_pdf_stops_watching_and_closes_its_document(cx: &mut TestAppContext) {
        let path =
            std::env::temp_dir().join(format!("monocode-pdf-hidden-{}.pdf", std::process::id()));
        std::fs::write(&path, pdf::tests::sample(100, 0)).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        let size = std::fs::metadata(&path).unwrap().len();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    MediaPreview::pdf(
                        path.to_string_lossy().into_owned(),
                        size,
                        Some(old),
                        None,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        let state = |cx: &mut TestAppContext| {
            window
                .update(cx, |m, _, _| {
                    let state = m.pdf_state().unwrap();
                    (state.document.is_some(), state.pages.len(), m.size)
                })
                .unwrap()
        };
        assert_eq!(state(cx), (true, 1, size));
        window
            .update(cx, |m, _, cx| m.set_visible(false, cx))
            .unwrap();
        // A rebuild while hidden is not picked up until the tab is shown.
        std::fs::write(&path, pdf::tests::sample(200, 0)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old + Duration::from_secs(1))
            .unwrap();
        let rebuilt = std::fs::metadata(&path).unwrap().len();
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        assert_eq!(state(cx), (true, 1, size));
        cx.executor().advance_clock(CLOSE_HIDDEN);
        cx.run_until_parked();
        assert_eq!(
            state(cx),
            (false, 1, size),
            "the layout outlives the document"
        );
        window
            .update(cx, |m, _, cx| m.set_visible(true, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(state(cx).0);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(state(cx), (true, 1, rebuilt));
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn the_default_pdf_app_gets_an_encoded_file_url(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("monocode-pdf-naïve [{}]", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("draft #1.pdf");
        std::fs::write(&path, pdf::tests::sample(100, 0)).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    MediaPreview::pdf(path.to_string_lossy().into_owned(), size, None, None, cx)
                })
            })
            .unwrap()
        });
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let button = cx.debug_bounds("pdf-open-externally").unwrap();
        cx.simulate_click(button.center(), Default::default());
        let url = cx.opened_url().unwrap();
        assert!(url.starts_with("file:///"), "{url}");
        assert!(
            url.ends_with(&format!(
                "/monocode-pdf-na%C3%AFve%20%5B{}%5D/draft%20%231.pdf",
                std::process::id()
            )),
            "{url}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn layout_centres_pages_and_finds_the_ones_in_view() {
        let layout = PdfLayout::new(
            &[(100., 200.), (50., 100.), (100., 200.)],
            2.,
            (400., 300.),
            2.,
        );
        assert_eq!(layout.width, 400.);
        assert_eq!(layout.height, PAD * 2. + 1000. + GAP * 2.);
        assert_eq!(layout.pages[0], (100., PAD, 200., 400.));
        assert_eq!(layout.pages[1], (150., PAD + 400. + GAP, 100., 200.));
        assert_eq!(layout.visible(0., 300.), 0..1);
        assert_eq!(layout.visible(300., 500.), 0..2);
        assert_eq!(layout.visible(2000., 2500.), 3..3);
        assert_eq!(layout.page_at(0.), 0);
        assert_eq!(layout.page_at(PAD + 405.), 0);
        assert_eq!(layout.page_at(PAD + 400. + GAP), 1);
        assert_eq!(layout.page_at(9000.), 2);
        // A wide zoom scrolls sideways rather than shrinking the page.
        let wide = PdfLayout::new(&[(100., 200.)], 8., (400., 300.), 2.);
        assert_eq!(wide.width, 800. + PAD * 2.);
        assert_eq!(wide.pages[0].0, PAD);
        // A position survives a change of scale as the same place on its page.
        let place = layout.locate(PAD + 100.);
        assert_eq!(place, (0, 0.25));
        assert_eq!(wide.resolve(place), PAD + 400.);
        // Rasters match the display until memory or the texture side says no.
        assert_eq!(raster_size(400., 600., 2.), (800, 1200));
        let (width, height) = raster_size(4000., 6000., 2.);
        assert!(width as f32 * height as f32 <= MAX_RASTER_PIXELS * 1.01);
        assert!((width as f32 / height as f32 - 2. / 3.).abs() < 0.01);
        let (width, height) = raster_size(400., 9800., 2.);
        assert!(height as f32 <= MAX_RASTER_SIDE && width >= 1);
        // Odd sizes land on whole device pixels.
        let odd = PdfLayout::new(&[(595.276, 841.89)], 1.2345, (901., 700.), 2.);
        for value in [
            odd.pages[0].0,
            odd.pages[0].1,
            odd.pages[0].2,
            odd.pages[0].3,
        ] {
            assert_eq!((value * 2.).fract(), 0.);
        }
    }
}
