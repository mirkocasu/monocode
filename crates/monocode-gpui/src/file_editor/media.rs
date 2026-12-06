//! The binary file view: an image canvas, a PDF reader and a native video
//! player. No file is executed as HTML; playback is paused when its tab leaves
//! the visible workspace.
use super::file_actions;
use super::*;
use crate::motion::zoom;
use crate::popover::{Anchor, Menu, MenuAction, MenuEvent, menu_popover};
use crate::schedule;
use crate::ui::{AnchorSlot, Feedback};
use gpui::{
    Bounds, ClipboardEntry, ClipboardItem, ExternalPaths, ImageSource, MouseButton, Point,
    RenderImage, ScrollHandle, ScrollWheelEvent, canvas, point, size,
};

#[path = "pdf.rs"]
mod pdf;
#[path = "pdf_view.rs"]
mod pdf_view;
#[cfg(target_os = "macos")]
#[path = "video.rs"]
mod video;

/// A file read for the editor, with an image already encoded for GPUI.
pub(super) enum Loaded {
    Document(Document),
    Image(ImageFile),
}
pub(super) struct ImageFile {
    pub(super) image: Arc<Image>,
    width: u32,
    height: u32,
    size: u64,
    /// The file's own format: an AVIF is decoded from a TIFF but still
    /// labelled AVIF.
    format: &'static str,
}

/// Runs off the UI thread, since encoding an image hashes all its bytes.
pub(super) fn prepare(document: Document) -> Result<Loaded, String> {
    let Document::Image {
        bytes,
        format,
        width,
        height,
        original_size,
    } = document
    else {
        return Ok(Loaded::Document(document));
    };
    let (decode, bytes, width, height) = match format {
        #[cfg(target_os = "macos")]
        "avif" => {
            let (tiff, width, height) = native_tiff(&bytes)?;
            (ImageFormat::Tiff, tiff, width, height)
        }
        "jpeg" => (ImageFormat::Jpeg, bytes, width, height),
        "webp" => (ImageFormat::Webp, bytes, width, height),
        "gif" => (ImageFormat::Gif, bytes, width, height),
        "bmp" => (ImageFormat::Bmp, bytes, width, height),
        "ico" => (ImageFormat::Ico, bytes, width, height),
        _ => (ImageFormat::Png, bytes, width, height),
    };
    Ok(Loaded::Image(ImageFile {
        image: Arc::new(Image::from_bytes(decode, bytes)),
        width,
        height,
        size: original_size as u64,
        format,
    }))
}

/// GPUI cannot decode AVIF, so AppKit converts it. `NSImage.size` is in
/// points, which differ from pixels when the file records a resolution, so
/// the size comes from the TIFF that is decoded.
#[cfg(target_os = "macos")]
fn native_tiff(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    use objc2::AnyThread;
    use objc2_app_kit::NSImage;
    let data = objc2_foundation::NSData::with_bytes(bytes);
    let image =
        NSImage::initWithData(NSImage::alloc(), &data).ok_or("Couldn’t decode this image")?;
    let tiff = image
        .TIFFRepresentation()
        .ok_or("Couldn’t decode this image")?
        .to_vec();
    let (width, height) = ::image::ImageReader::new(std::io::Cursor::new(&tiff))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .ok_or("Couldn’t decode this image")?;
    Ok((tiff, width, height))
}

/// The checkerboard behind images is this sprite repeated, rather than one
/// quad per square.
const CHECKER: f32 = 256.;
const CHECKER_SQUARE: f32 = 8.;
/// Alternate squares of #808080 at 10% opacity. GPUI blends image pixels as
/// straight-alpha BGRA, so they are not premultiplied.
fn checkerboard(device_scale: f32) -> Arc<RenderImage> {
    let side = (CHECKER * device_scale).round().max(1.) as u32;
    let square = CHECKER_SQUARE * device_scale;
    let mut pixels = vec![0u8; (side * side * 4) as usize];
    for (at, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (at as u32 % side, at as u32 / side);
        if ((x as f32 / square) as u32 + (y as f32 / square) as u32).is_multiple_of(2) {
            *pixel = [0x80, 0x80, 0x80, 0x1a];
        }
    }
    let frame = ::image::RgbaImage::from_raw(side, side, pixels).expect("a square of pixels");
    Arc::new(RenderImage::new(vec![::image::Frame::new(frame)]))
}
fn checker_tiles(viewport: Bounds<gpui::Pixels>) -> impl Iterator<Item = Bounds<gpui::Pixels>> {
    let rows = (viewport.size.height.as_f32() / CHECKER).ceil() as usize;
    let columns = (viewport.size.width.as_f32() / CHECKER).ceil() as usize;
    (0..rows * columns).map(move |at| {
        let origin = point(
            px((at % columns) as f32 * CHECKER),
            px((at / columns) as f32 * CHECKER),
        );
        Bounds::new(viewport.origin + origin, size(px(CHECKER), px(CHECKER)))
    })
}

/// How long the zoom or the pane size must hold still before an image is
/// decoded again for its new size on screen.
const RESIZE_SETTLE: Duration = Duration::from_millis(250);

/// The longest side to decode an image at: the device pixels it covers on
/// screen, never more than the file holds or the atlas can place.
fn decode_side(width: u32, height: u32, scale: f32, device_scale: f32) -> u32 {
    let longest = width.max(height);
    let limit = crate::image_memory::ATLAS_MAX_SIDE;
    if longest == 0 {
        return limit;
    }
    let shown = (longest as f64 * scale as f64 * device_scale as f64).round() as u32;
    shown.clamp(1, longest).min(limit)
}
/// Whether a decode made `decoded` pixels long shows `wanted` badly enough to
/// decode again: blurred when too small, wasteful past twice the size.
fn needs_redecode(decoded: u32, wanted: u32) -> bool {
    wanted > decoded || wanted.saturating_mul(2) < decoded
}

/// Whether an overlay is drawn over the workspace. Native players sit above
/// everything GPUI draws, so they step aside while it is set.
#[derive(Default)]
struct Covered(bool);
impl gpui::Global for Covered {}

pub(crate) fn set_covered(covered: bool, cx: &mut App) {
    if is_covered(cx) != covered {
        cx.set_global(Covered(covered));
    }
}
pub(crate) fn is_covered(cx: &App) -> bool {
    cx.try_global::<Covered>().is_some_and(|state| state.0)
}

pub(super) enum MediaEvent {
    Retry,
    /// Revealing the file failed.
    Failed(String),
}
pub(super) struct MediaPreview {
    path: String,
    kind: Kind,
    width: u32,
    height: u32,
    size: u64,
    format: String,
    modified: Option<std::time::SystemTime>,
    zoom: Option<f32>,
    copied: Feedback<()>,
    copied_path: Feedback<()>,
    bounds: AnchorSlot,
    scroll: ScrollHandle,
    pointer: Option<Point<gpui::Pixels>>,
    /// Device pixels per GPUI pixel, as of the last frame that drew the image.
    device_scale: Option<f32>,
    visible: bool,
    failed: bool,
    /// Closes a hidden PDF's document after a while.
    _poll: Option<Task<()>>,
    /// The job watching a local PDF's file, while it is shown.
    pdf_watch: Option<schedule::JobId>,
    stating: bool,
    /// The job waiting for a video's metadata.
    metadata: Option<schedule::JobId>,
    covered: bool,
    _covered: Option<Subscription>,
    _source: Option<Arc<document::TemporaryMedia>>,
}
enum Kind {
    Image {
        image: Arc<Image>,
        /// Decoded here rather than by `img(Image)`: GPUI keeps those decodes
        /// and sprites for the life of the app, and closing a tab must give
        /// them back.
        decoded: Option<Arc<RenderImage>>,
        /// Bumped per image so a slow decode cannot replace a newer one.
        decode: u64,
        /// The longest side the shown or pending decode was made for; zero
        /// while there is neither.
        side: u32,
        /// Decodes again once a zoom or resize has settled.
        resize: Option<Task<()>>,
        menu: Option<(Point<gpui::Pixels>, Entity<Menu>, Subscription)>,
        /// The checkerboard behind the image, at the scale it was drawn for.
        checker: Option<(f32, Arc<RenderImage>)>,
    },
    Video {
        #[cfg(target_os = "macos")]
        player: video::Video,
        duration: Option<f64>,
    },
    Pdf(pdf_view::PdfState),
}
impl EventEmitter<MediaEvent> for MediaPreview {}
fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.;
    let mut unit = 0;
    let units = ["KB", "MB", "GB"];
    while value >= 1024. && unit < 2 {
        value /= 1024.;
        unit += 1;
    }
    if value < 10. {
        format!("{value:.1} {}", units[unit])
    } else {
        format!("{value:.0} {}", units[unit])
    }
}
impl MediaPreview {
    fn new(path: String, kind: Kind, size: u64, format: String, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            if let Kind::Image {
                decoded, checker, ..
            } = &mut this.kind
            {
                let sprites = decoded.take().into_iter();
                crate::image_memory::release(sprites.chain(checker.take().map(|c| c.1)), cx);
            }
            this.pdf_release(cx);
        })
        .detach();
        Self {
            path,
            kind,
            width: 0,
            height: 0,
            size,
            format,
            modified: None,
            zoom: None,
            copied: Feedback::default(),
            copied_path: Feedback::default(),
            bounds: Default::default(),
            scroll: Default::default(),
            pointer: None,
            device_scale: None,
            visible: true,
            failed: false,
            _poll: None,
            pdf_watch: None,
            stating: false,
            metadata: None,
            covered: false,
            _covered: None,
            _source: None,
        }
    }
    pub(super) fn image(path: String, file: ImageFile, cx: &mut Context<Self>) -> Self {
        let kind = Kind::Image {
            image: file.image.clone(),
            decoded: None,
            decode: 0,
            side: 0,
            resize: None,
            menu: None,
            checker: None,
        };
        let mut this = Self::new(path, kind, file.size, String::new(), cx);
        this.replace_image(file, cx);
        this
    }
    /// Shows a rewritten image in place: the reader's zoom and position
    /// survive, and the previous pixels stay up until the new ones decode.
    pub(super) fn replace_image(&mut self, file: ImageFile, cx: &mut Context<Self>) {
        let Kind::Image { image, side, .. } = &mut self.kind else {
            return;
        };
        *image = file.image.clone();
        *side = 0;
        self.width = file.width;
        self.height = file.height;
        self.size = file.size;
        self.format = file.format.into();
        self.fit_decode(cx);
    }
    /// The longest side the image covers on screen, once a frame has
    /// measured the pane.
    fn wanted_side(&self) -> Option<u32> {
        let device_scale = self.device_scale?;
        self.bounds.get()?;
        Some(decode_side(
            self.width,
            self.height,
            self.scale(),
            device_scale,
        ))
    }
    /// Keeps the decode at the size on screen: at once when nothing is
    /// decoded, once the zoom or the pane has settled when the shown pixels
    /// no longer match.
    fn fit_decode(&mut self, cx: &mut Context<Self>) {
        let Some(wanted) = self.wanted_side() else {
            return;
        };
        let Kind::Image { side, resize, .. } = &mut self.kind else {
            return;
        };
        if *side == 0 {
            *resize = None;
            self.decode_image(wanted, cx);
        } else if !needs_redecode(*side, wanted) {
            *resize = None;
        } else {
            *resize = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(RESIZE_SETTLE).await;
                let _ = this.update(cx, |this, cx| {
                    if let Kind::Image { resize, .. } = &mut this.kind {
                        *resize = None;
                    }
                    if let Some(wanted) = this.wanted_side() {
                        this.decode_image(wanted, cx);
                    }
                });
            }));
        }
    }
    /// Decodes the image no longer than `max_side` on its longest side.
    fn decode_image(&mut self, max_side: u32, cx: &mut Context<Self>) {
        let Kind::Image {
            image,
            decode,
            side,
            ..
        } = &mut self.kind
        else {
            return;
        };
        *decode += 1;
        *side = max_side;
        let decode = *decode;
        let image = image.clone();
        let renderer = cx.svg_renderer();
        let work = cx
            .background_executor()
            .spawn(async move { crate::image_memory::decode(&image, renderer, max_side) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Kind::Image {
                    decoded,
                    decode: current,
                    ..
                } = &mut this.kind
                else {
                    return;
                };
                if *current != decode {
                    return;
                }
                this.failed = result.is_none();
                if let Some(old) = std::mem::replace(decoded, result) {
                    crate::image_memory::release([old], cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    /// Whether `image` has the same bytes as the one on screen.
    pub(super) fn shows_image(&self, image: &Image) -> bool {
        matches!(&self.kind, Kind::Image { image: shown, .. } if shown.id() == image.id())
    }
    pub(super) fn is_image(&self) -> bool {
        matches!(self.kind, Kind::Image { .. })
    }
    pub(super) fn is_pdf(&self) -> bool {
        matches!(self.kind, Kind::Pdf(_))
    }
    fn pdf_state(&self) -> Option<&pdf_view::PdfState> {
        match &self.kind {
            Kind::Pdf(state) => Some(state),
            _ => None,
        }
    }
    /// The modification time of the video or PDF on screen.
    pub(super) fn modified(&self) -> Option<std::time::SystemTime> {
        self.modified
    }
    pub(super) fn video(
        path: String,
        bytes: u64,
        modified: Option<std::time::SystemTime>,
        source: Option<Arc<document::TemporaryMedia>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let kind = Kind::Video {
            #[cfg(target_os = "macos")]
            player: video::Video::new(
                source
                    .as_ref()
                    .map(|source| source.path().to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.clone()),
            ),
            duration: None,
        };
        let format = PathBuf::from(&path)
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut this = Self::new(path, kind, bytes, format, cx);
        this.modified = modified;
        this._source = source;
        this.covered = is_covered(cx);
        #[cfg(target_os = "macos")]
        if let Kind::Video { player, .. } = &this.kind {
            player.set_covered(this.covered);
        }
        this._covered = Some(cx.observe_global::<Covered>(Self::follow_covered));
        #[cfg(target_os = "macos")]
        {
            this.metadata = Some(schedule::every(
                cx,
                Duration::from_millis(250),
                schedule::Rule::Visible,
                Self::poll_metadata,
            ));
        }
        this
    }
    fn follow_covered(&mut self, cx: &mut Context<Self>) {
        let covered = is_covered(cx);
        if self.covered == covered {
            return;
        }
        self.covered = covered;
        #[cfg(target_os = "macos")]
        if let Kind::Video { player, .. } = &self.kind {
            player.set_covered(covered);
        }
        cx.notify();
    }
    #[cfg(test)]
    pub(super) fn covered(&self) -> bool {
        self.covered
    }
    /// The player's size, length and whether it failed, until it knows them.
    #[cfg(target_os = "macos")]
    fn poll_metadata(&mut self, _: schedule::Tick, cx: &mut Context<Self>) -> schedule::Next {
        if !self.visible {
            return schedule::Next::Idle;
        }
        let Kind::Video { player, duration } = &mut self.kind else {
            return schedule::Next::Done;
        };
        let Some((width, height, length, failed)) = player.metadata() else {
            return schedule::Next::Every;
        };
        if self.width != width
            || self.height != height
            || *duration != Some(length)
            || self.failed != failed
        {
            self.width = width;
            self.height = height;
            *duration = Some(length);
            self.failed = failed;
            cx.notify();
        }
        self.metadata = None;
        schedule::Next::Done
    }
    /// A local PDF is watched by its own reader.
    pub(super) fn watches_itself(&self) -> bool {
        self.pdf_watch.is_some()
    }
    /// Whether `document` is the video or PDF on screen, by size and time.
    pub(super) fn shows(&self, document: &Document) -> bool {
        match (document, &self.kind) {
            (Document::Video { size, modified, .. }, Kind::Video { .. })
            | (Document::Pdf { size, modified, .. }, Kind::Pdf(_)) => {
                self.size == *size && self.modified == *modified
            }
            _ => false,
        }
    }
    pub(super) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            // Native players are placed while painting, and page rasters are
            // only held for a visible reader.
            cx.notify();
        }
        let changed = self.visible != visible;
        self.visible = visible;
        if !visible {
            self.pdf_release(cx);
            self.release_decode(cx);
        }
        if changed {
            self.pdf_shown(visible, cx);
            if visible {
                self.restore_decode(cx);
                if let Some(job) = self.metadata {
                    schedule::wake(job, cx);
                }
            }
        }
        #[cfg(target_os = "macos")]
        if !visible && let Kind::Video { player, .. } = &self.kind {
            player.hide();
        }
    }
    /// A hidden tab gives back its decoded pixels and sprite; the encoded
    /// image stays to decode again when the tab returns.
    fn release_decode(&mut self, cx: &mut Context<Self>) {
        if let Kind::Image {
            decoded,
            decode,
            side,
            resize,
            ..
        } = &mut self.kind
        {
            // A decode still running must not bring the pixels back.
            *decode += 1;
            *side = 0;
            *resize = None;
            if let Some(old) = decoded.take() {
                crate::image_memory::release([old], cx);
            }
        }
    }
    fn restore_decode(&mut self, cx: &mut Context<Self>) {
        if matches!(&self.kind, Kind::Image { decoded: None, .. }) {
            self.fit_decode(cx);
        }
    }
    fn scale(&self) -> f32 {
        self.zoom.unwrap_or_else(|| {
            self.bounds.get().map_or(1., |b| {
                ((b.size.width.as_f32() - 32.) / self.width.max(1) as f32)
                    .min((b.size.height.as_f32() - 32.) / self.height.max(1) as f32)
                    .clamp(0.001, 1.)
            })
        })
    }
    fn zoom_at(
        &mut self,
        value: Option<f32>,
        anchor: Option<Point<gpui::Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let old_scale = self.scale();
        let old_offset = self.scroll.offset();
        let previous = self.zoom;
        self.zoom = value.map(|v| zoom::IMAGE.clamp(v));
        if let Some(bounds) = self.bounds.get() {
            let pointer = anchor.unwrap_or(bounds.center());
            let position = |scale: f32| {
                point(
                    bounds.left()
                        + px(16.
                            + ((bounds.size.width.as_f32() - 32. - self.width as f32 * scale)
                                / 2.)
                                .max(0.)),
                    bounds.top()
                        + px(16.
                            + ((bounds.size.height.as_f32() - 32. - self.height as f32 * scale)
                                / 2.)
                                .max(0.)),
                )
            };
            let local = pointer - position(old_scale) - old_offset;
            let new_scale = self.scale();
            let offset = pointer - position(new_scale) - local * (new_scale / old_scale);
            self.scroll.set_offset(if value.is_none() {
                point(px(0.), px(0.))
            } else {
                point(offset.x.min(px(0.)), offset.y.min(px(0.)))
            });
        }
        if previous != self.zoom {
            self.fit_decode(cx);
            cx.notify();
        }
    }
    fn copy_original(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![PathBuf::from(&self.path)].into(),
            ))],
        });
        if let Kind::Image { menu, .. } = &mut self.kind {
            *menu = None;
        }
        self.copied
            .flash((), Duration::from_millis(1500), |this| &mut this.copied, cx);
    }
    fn image_menu(&mut self, at: Point<gpui::Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let menu = cx.new(|cx| {
            Menu::new(
                "Image actions",
                vec![MenuAction::new("copy", "Copy Original File").into()],
                window,
                cx,
            )
        });
        let sub = cx.subscribe(&menu, |this, _, event: &MenuEvent, cx| {
            if matches!(event, MenuEvent::Picked(..)) {
                this.copy_original(cx);
            }
            if let Kind::Image { menu, .. } = &mut this.kind {
                *menu = None;
            }
            cx.notify();
        });
        if let Kind::Image { menu: slot, .. } = &mut self.kind {
            *slot = Some((at, menu, sub));
        }
    }
    pub(super) fn zoom_key(&mut self, e: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        if self.is_pdf() {
            self.pdf_key(e, cx);
            return;
        }
        if !self.is_image() || (!e.keystroke.modifiers.platform && !e.keystroke.modifiers.control) {
            return;
        }
        match e.keystroke.key.as_str() {
            "+" | "=" => self.zoom_at(Some(zoom::IMAGE.zoom_in(self.scale())), self.pointer, cx),
            "-" => self.zoom_at(Some(zoom::IMAGE.zoom_out(self.scale())), self.pointer, cx),
            "0" => self.zoom_at(None, None, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
    fn wheel(&mut self, e: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        if e.modifiers.control || e.modifiers.platform {
            let delta = e.delta.pixel_delta(px(16.)).y.as_f32();
            if self.is_pdf() {
                self.pdf_zoom_at(
                    Some(self.pdf_scale() * zoom::wheel_factor(delta)),
                    Some(e.position),
                    cx,
                );
            } else {
                self.zoom_at(
                    Some(self.scale() * zoom::wheel_factor(delta)),
                    Some(e.position),
                    cx,
                );
            }
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    }
}
impl MediaPreview {
    fn image_body(
        &mut self,
        decoded: Option<Arc<RenderImage>>,
        device_scale: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let checker = match &mut self.kind {
            Kind::Image {
                checker: Some((scale, sprite)),
                ..
            } if *scale == device_scale => sprite.clone(),
            Kind::Image { checker, .. } => {
                let sprite = checkerboard(device_scale);
                if let Some((_, old)) = checker.replace((device_scale, sprite.clone())) {
                    crate::image_memory::release([old], cx);
                }
                sprite
            }
            _ => return div().into_any_element(),
        };
        let source = match decoded {
            Some(decoded) => ImageSource::Render(decoded),
            None => ImageSource::Custom(Arc::new(|_, _| None)),
        };
        let bounds = self.bounds.clone();
        let viewport_scroll = self.scroll.clone();
        let entity = cx.entity().downgrade();
        let drawn_scale = self.device_scale;
        let scale = self.scale();
        let view_size = self
            .bounds
            .get()
            .map(|b| b.size)
            .unwrap_or(size(px(400.), px(300.)));
        div()
            .id("media-image-viewport")
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_scroll()
            .track_scroll(&self.scroll)
            .on_scroll_wheel(cx.listener(Self::wheel))
            .on_pinch(cx.listener(|this, e: &gpui::PinchEvent, _, cx| {
                this.zoom_at(Some(this.scale() * (1. + e.delta)), Some(e.position), cx);
                cx.stop_propagation();
            }))
            .on_mouse_move(
                cx.listener(|this, e: &gpui::MouseMoveEvent, _, _| this.pointer = Some(e.position)),
            )
            .child(
                canvas(
                    |_, _, _| {},
                    move |_, _, w, _| {
                        let b = viewport_scroll.bounds();
                        let device_scale = w.scale_factor();
                        if bounds.get() != Some(b) || drawn_scale != Some(device_scale) {
                            bounds.set(Some(b));
                            crate::frame::after_paint(&entity, w, move |this, cx| {
                                this.device_scale = Some(device_scale);
                                this.fit_decode(cx);
                                cx.notify();
                            });
                        }
                        for tile in checker_tiles(b) {
                            let _ = w.paint_image(
                                tile,
                                tile,
                                Default::default(),
                                checker.clone(),
                                0,
                                false,
                            );
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .p_4()
                    .w(px(
                        (self.width as f32 * scale + 32.).max(view_size.width.as_f32())
                    ))
                    .h(px(
                        (self.height as f32 * scale + 32.).max(view_size.height.as_f32())
                    ))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        img(source)
                            .w(px(self.width.max(1) as f32 * scale))
                            .h(px(self.height.max(1) as f32 * scale))
                            .object_fit(ObjectFit::Contain)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, e: &gpui::MouseDownEvent, _, cx| {
                                    this.zoom_at(
                                        if this.zoom.is_none() { Some(1.) } else { None },
                                        Some(e.position),
                                        cx,
                                    );
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, e: &gpui::MouseDownEvent, w, cx| {
                                    this.image_menu(e.position, w, cx)
                                }),
                            ),
                    ),
            )
            .into_any_element()
    }
    fn failed_body(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .p_6()
            .text_size(px(12.))
            .text_color(content(0.5))
            .child(if self.is_pdf() {
                "Couldn’t open this PDF"
            } else if self.is_image() {
                "Couldn’t decode this image"
            } else {
                "Couldn’t play this video"
            })
            .child(if self.is_image() {
                "The file is damaged or in a format that can’t be decoded."
            } else if !self.is_pdf() {
                "This video’s format or codec is unsupported, or the file is damaged."
            } else if cfg!(target_os = "macos") {
                "The file is damaged, password-protected, or isn’t a PDF."
            } else {
                "PDF previews are unavailable on this platform."
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        file_actions::button("retry-video", "Retry")
                            .bg(content(0.1))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(MediaEvent::Retry))),
                    )
                    .when(file_actions::is_local(&self.path), |d| {
                        d.child(
                            file_actions::button("open-video-externally", "Open externally")
                                .bg(content(0.1))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    file_actions::open_externally(&this.path, cx)
                                })),
                        )
                        .child(
                            file_actions::button("reveal-video", "Reveal")
                                .bg(content(0.1))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let reveal =
                                        file_actions::reveal(std::path::Path::new(&this.path), cx);
                                    cx.spawn(async move |this, cx| {
                                        if let Err(error) = reveal.await {
                                            let _ = this.update(cx, |_, cx| {
                                                cx.emit(MediaEvent::Failed(error))
                                            });
                                        }
                                    })
                                    .detach();
                                })),
                        )
                    })
                    .child(
                        file_actions::copy_path_button(
                            "copy-video-path",
                            self.copied_path.is_shown(&()),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(this.path.clone()));
                            this.copied_path.flash(
                                (),
                                Duration::from_millis(1500),
                                |this| &mut this.copied_path,
                                cx,
                            );
                        })),
                    ),
            )
            .into_any_element()
    }
}
impl gpui::Render for MediaPreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(target_os = "macos")]
        if let Kind::Video { player, .. } = &self.kind {
            if self.failed {
                player.hide();
            }
            if !window.is_window_active() {
                player.pause();
            }
        }
        let body = match &self.kind {
            Kind::Image { .. } if self.failed => self.failed_body(cx),
            Kind::Image { decoded, .. } => {
                let decoded = decoded.clone();
                self.image_body(decoded, window.scale_factor(), cx)
            }
            _ if self.failed => self.failed_body(cx),
            Kind::Pdf(_) => self.pdf_body(window, cx),
            #[cfg(target_os = "macos")]
            Kind::Video { player, .. } => player.element(),
            #[cfg(not(target_os = "macos"))]
            Kind::Video { .. } => div()
                .flex_1()
                .child("Video playback is unavailable on this platform")
                .into_any_element(),
        };
        let (is_image, copied, menu) = match &self.kind {
            Kind::Image { menu, .. } => (true, self.copied.is_shown(&()), menu.as_ref()),
            _ => (false, false, None),
        };
        let duration = match &self.kind {
            Kind::Video { duration, .. } => *duration,
            _ => None,
        };
        let footer = div()
            .h(px(32.))
            .px_3()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_3()
            .border_t_1()
            .border_color(stroke())
            .text_size(px(11.))
            .text_color(content(0.5))
            .child(if let Some(pages) = self.pdf_pages() {
                pages
            } else if self.width > 0 {
                format!("{} × {}", self.width, self.height)
            } else {
                "—".into()
            })
            .when_some(
                duration.filter(|d| d.is_finite() && *d >= 0.),
                |d, duration| {
                    d.child(format!(
                        "{}:{:02}",
                        duration as u64 / 60,
                        duration as u64 % 60
                    ))
                },
            )
            .child(file_size(self.size))
            .child(self.format.to_uppercase())
            .child(div().flex_1())
            .when(self.is_pdf() && !self.failed, |d| self.pdf_controls(d, cx))
            .when(is_image, |d| {
                d.when(cfg!(target_os = "macos"), |d| {
                    d.child(
                        icon_action(
                            "copy-original-image",
                            if copied {
                                "Copied"
                            } else {
                                "Copy original file"
                            },
                            if copied { "check" } else { "copy" },
                            true,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.copy_original(cx))),
                    )
                })
                .child(
                    icon_action("image-zoom-out", "Zoom out", "minus", true).on_click(cx.listener(
                        |this, _, _, cx| this.zoom_at(Some(this.scale() / 1.5), None, cx),
                    )),
                )
                .child(
                    div()
                        .id("image-fit")
                        .role(Role::Button)
                        .aria_label("Fit to window")
                        .w(px(44.))
                        .text_center()
                        .child(
                            self.zoom
                                .map_or("Fit".into(), |z| format!("{:.0}%", z * 100.)),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.zoom_at(None, None, cx))),
                )
                .child(
                    icon_action("image-zoom-in", "Zoom in", "plus", true).on_click(cx.listener(
                        |this, _, _, cx| this.zoom_at(Some(this.scale() * 1.5), None, cx),
                    )),
                )
            });
        div()
            .relative()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(body)
            .child(footer)
            .children(menu.map(|(at, menu, _)| menu_popover(menu, Anchor::Point(*at), cx).gap(0.)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowBounds, WindowOptions};
    fn png(bytes: &[u8], width: u32, height: u32, size: u64) -> ImageFile {
        ImageFile {
            image: Arc::new(Image::from_bytes(ImageFormat::Png, bytes.to_vec())),
            width,
            height,
            size,
            format: "png",
        }
    }
    fn encoded_png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        ::image::RgbaImage::new(width, height)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }
    fn decoded_size(preview: &MediaPreview) -> Option<(u32, u32)> {
        let Kind::Image { decoded, .. } = &preview.kind else {
            return None;
        };
        let size = decoded.as_ref()?.size(0);
        Some((size.width.0 as u32, size.height.0 as u32))
    }
    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn a_video_follows_whether_an_overlay_covers_it(cx: &mut TestAppContext) {
        let video = |cx: &mut TestAppContext| {
            cx.new(|cx| MediaPreview::video("/tmp/clip.mp4".into(), 1, None, None, cx))
        };
        let preview = video(cx);
        preview.read_with(cx, |m, _| assert!(!m.covered()));
        cx.update(|cx| set_covered(true, cx));
        cx.run_until_parked();
        preview.read_with(cx, |m, _| assert!(m.covered()));
        let late = video(cx);
        late.read_with(cx, |m, _| assert!(m.covered(), "starts covered"));
        cx.update(|cx| set_covered(false, cx));
        cx.run_until_parked();
        preview.read_with(cx, |m, _| assert!(!m.covered()));
        late.read_with(cx, |m, _| assert!(!m.covered()));
    }
    /// A preview drawn in a 400 × 300 window, at the test platform's 2x.
    fn shown(file: ImageFile, cx: &mut TestAppContext) -> gpui::WindowHandle<MediaPreview> {
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(400.), px(300.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| cx.new(|cx| MediaPreview::image("/tmp/shown.png".into(), file, cx)),
            )
            .unwrap()
        });
        next_frame(window, cx);
        window
    }
    /// Delivers the frame after the last draw, which tests have no loop for.
    fn next_frame(window: gpui::WindowHandle<MediaPreview>, cx: &mut TestAppContext) {
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx)
        })
        .unwrap();
        cx.run_until_parked();
    }
    fn decodes(preview: &MediaPreview) -> u64 {
        match &preview.kind {
            Kind::Image { decode, .. } => *decode,
            _ => 0,
        }
    }
    #[test]
    fn images_decode_at_the_device_pixels_they_cover_on_screen() {
        // Fitted small, on a Retina display.
        assert_eq!(decode_side(6000, 4000, 0.2, 2.), 2400);
        // The same on a 1x display needs half the pixels.
        assert_eq!(decode_side(6000, 4000, 0.2, 1.), 1200);
        // Zoomed past the file's own pixels: never upscaled.
        assert_eq!(decode_side(6000, 4000, 1., 2.), 6000);
        assert_eq!(decode_side(800, 400, 4., 2.), 800);
        // Never past what the atlas can place.
        let limit = crate::image_memory::ATLAS_MAX_SIDE;
        assert_eq!(decode_side(40, limit + 600, 16., 2.), limit);
        assert_eq!(decode_side(0, 0, 1., 2.), limit);
        assert_eq!(decode_side(4000, 3000, 0.0001, 1.), 1);
        assert!(needs_redecode(1000, 1001), "zoomed in: too few pixels");
        assert!(!needs_redecode(1000, 500), "zoomed out a step: kept");
        assert!(needs_redecode(1000, 499), "zoomed far out: given back");
    }
    #[gpui::test]
    fn a_large_photo_is_decoded_for_the_pane_not_at_full_resolution(cx: &mut TestAppContext) {
        let bytes = encoded_png(2000, 1000);
        let window = shown(png(&bytes, 2000, 1000, 1), cx);
        let (width, height) = window
            .read_with(cx, |m, _| decoded_size(m))
            .unwrap()
            .unwrap();
        // The pane is 400 points wide, drawn at 2x.
        assert!(
            width <= 800,
            "decoded {width} pixels wide for an 800 px pane"
        );
        assert_eq!(width, height * 2, "the aspect ratio is kept");
    }
    #[gpui::test]
    fn a_zoom_decodes_again_once_it_settles(cx: &mut TestAppContext) {
        let bytes = encoded_png(2000, 1000);
        let window = shown(png(&bytes, 2000, 1000, 1), cx);
        let (fitted, before) = window
            .read_with(cx, |m, _| (decoded_size(m).unwrap().0, decodes(m)))
            .unwrap();
        // Three steps in quick succession, as a wheel or a pinch gives them.
        for zoom in [0.5, 0.75, 1.] {
            window
                .update(cx, |m, _, cx| m.zoom_at(Some(zoom), None, cx))
                .unwrap();
            cx.executor().advance_clock(RESIZE_SETTLE / 2);
            cx.run_until_parked();
        }
        window
            .read_with(cx, |m, _| {
                assert_eq!(decoded_size(m).unwrap().0, fitted, "still settling");
            })
            .unwrap();
        cx.executor().advance_clock(RESIZE_SETTLE);
        cx.run_until_parked();
        window
            .read_with(cx, |m, _| {
                assert_eq!(decoded_size(m), Some((2000, 1000)));
                assert_eq!(decodes(m), before + 1, "one decode for the whole gesture");
            })
            .unwrap();
        // Back to fit: the full-size decode is given back for a small one.
        window
            .update(cx, |m, _, cx| m.zoom_at(None, None, cx))
            .unwrap();
        cx.executor().advance_clock(RESIZE_SETTLE);
        cx.run_until_parked();
        window
            .read_with(cx, |m, _| assert_eq!(decoded_size(m).unwrap().0, fitted))
            .unwrap();
    }
    #[gpui::test]
    fn a_full_page_screenshot_is_decoded_within_the_atlas_limit(cx: &mut TestAppContext) {
        let limit = crate::image_memory::ATLAS_MAX_SIDE;
        let tall = encoded_png(40, limit + 600);
        let window = shown(png(&tall, 40, limit + 600, 1), cx);
        window
            .update(cx, |m, _, cx| m.zoom_at(Some(zoom::IMAGE.max), None, cx))
            .unwrap();
        cx.executor().advance_clock(RESIZE_SETTLE);
        cx.run_until_parked();
        let (width, height) = window
            .read_with(cx, |m, _| decoded_size(m))
            .unwrap()
            .unwrap();
        assert_eq!(height, limit);
        assert!((1..40).contains(&width), "the aspect ratio is kept");
    }
    #[gpui::test]
    fn an_image_that_cannot_be_decoded_shows_the_failure_and_a_rewrite_clears_it(
        cx: &mut TestAppContext,
    ) {
        let good = encoded_png(8, 8);
        let truncated = &good[..good.len() / 2];
        let window = shown(png(truncated, 8, 8, 1), cx);
        window
            .read_with(cx, |m, _| {
                assert!(m.failed && decoded_size(m).is_none());
            })
            .unwrap();
        window
            .update(cx, |m, _, cx| m.replace_image(png(&good, 8, 8, 2), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .read_with(cx, |m, _| {
                assert!(!m.failed);
                assert_eq!(decoded_size(m), Some((8, 8)));
            })
            .unwrap();
    }
    #[gpui::test]
    fn a_hidden_image_gives_back_its_pixels_and_decodes_again_when_shown(cx: &mut TestAppContext) {
        let bytes = encoded_png(16, 16);
        let window = shown(png(&bytes, 16, 16, 1), cx);
        window
            .read_with(cx, |m, _| assert!(decoded_size(m).is_some()))
            .unwrap();
        window
            .update(cx, |m, _, cx| m.set_visible(false, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .read_with(cx, |m, _| assert!(decoded_size(m).is_none() && !m.failed))
            .unwrap();
        window
            .update(cx, |m, _, cx| m.set_visible(true, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .read_with(cx, |m, _| assert_eq!(decoded_size(m), Some((16, 16))))
            .unwrap();
    }
    #[test]
    fn the_checkerboard_is_a_few_sprites_of_alternating_squares() {
        let viewport = Bounds::new(point(px(10.), px(20.)), size(px(1600.), px(1000.)));
        let tiles: Vec<_> = checker_tiles(viewport).collect();
        assert_eq!(
            tiles.len(),
            7 * 4,
            "one sprite per 256 px instead of 12,500 quads"
        );
        assert_eq!(tiles[0].origin, viewport.origin);
        assert_eq!(tiles[8].origin, point(px(10. + 256.), px(20. + 256.)));
        let sprite = checkerboard(2.);
        let frame = sprite.as_bytes(0).unwrap();
        let pixel = |x: usize, y: usize| &frame[(y * 512 + x) * 4..][..4];
        // The squares keep the ink of the quads they replace, which GPUI
        // blends the same way as image pixels.
        let ink = gpui::rgba(0x8080801a);
        let byte = |channel: f32| (channel * 255.).round() as u8;
        let square = [byte(ink.b), byte(ink.g), byte(ink.r), byte(ink.a)];
        assert_eq!(pixel(0, 0), square);
        assert_eq!(pixel(16, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(16, 16), square);
        assert_eq!(pixel(511, 511), square);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_converted_image_has_its_pixel_size_at_any_resolution() {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &byte in bytes {
                crc ^= byte as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        let mut png = Vec::new();
        ::image::RgbaImage::new(40, 20)
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        // 144 dpi, as pixels per metre: AppKit sizes this at 20 × 10 points.
        let mut chunk = b"pHYs".to_vec();
        chunk.extend(5669u32.to_be_bytes());
        chunk.extend(5669u32.to_be_bytes());
        chunk.push(1);
        let mut phys = 9u32.to_be_bytes().to_vec();
        phys.extend(&chunk);
        phys.extend(crc32(&chunk).to_be_bytes());
        png.splice(33..33, phys);
        let (_, width, height) = native_tiff(&png).unwrap();
        assert_eq!((width, height), (40, 20));
    }
    #[gpui::test]
    fn image_zoom_clamps_preserves_the_pointer_and_fits_after_panning(cx: &mut TestAppContext) {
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
                        MediaPreview::image(
                            "/tmp/image.png".into(),
                            png(include_bytes!("../../assets/monocode.png"), 800, 400, 1024),
                            cx,
                        )
                    })
                },
            )
            .unwrap()
        });
        cx.run_until_parked();
        window
            .update(cx, |m, _, cx| {
                let bounds = m.bounds.get().unwrap();
                let old_scale = m.scale();
                let anchor = bounds.center();
                m.zoom_at(Some(old_scale * 2.), Some(anchor), cx);
                assert!(m.scroll.offset().x < px(0.));
                m.zoom_at(Some(100.), None, cx);
                assert_eq!(m.zoom, Some(16.));
                m.zoom_at(Some(0.001), None, cx);
                assert_eq!(m.zoom, Some(0.1));
                m.zoom_at(None, None, cx);
                assert_eq!(m.zoom, None);
                assert_eq!(m.scroll.offset(), point(px(0.), px(0.)));
                assert!((m.scale() - old_scale).abs() < 0.001);
            })
            .unwrap();
    }
    #[test]
    fn file_sizes_keep_one_decimal_only_below_ten_units() {
        assert_eq!(file_size(1024), "1.0 KB");
        assert_eq!(file_size(24 * 1024), "24 KB");
    }
    #[gpui::test]
    fn the_wheel_zooms_an_image_the_way_the_lightbox_does(cx: &mut TestAppContext) {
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
                        MediaPreview::image(
                            "/tmp/image.png".into(),
                            png(include_bytes!("../../assets/monocode.png"), 800, 400, 1024),
                            cx,
                        )
                    })
                },
            )
            .unwrap()
        });
        cx.run_until_parked();
        let wheel = |lines: f32| ScrollWheelEvent {
            position: point(px(200.), px(150.)),
            delta: gpui::ScrollDelta::Lines(point(0., lines)),
            modifiers: gpui::Modifiers {
                control: true,
                ..Default::default()
            },
            touch_phase: gpui::TouchPhase::Moved,
        };
        window
            .update(cx, |m, window, cx| {
                let fitted = m.scale();
                m.wheel(&wheel(1.), window, cx);
                assert!((m.scale() - fitted * zoom::wheel_factor(16.)).abs() < 1e-4);
                assert!(m.scale() > fitted, "scrolling up zooms in");
                m.wheel(&wheel(-1.), window, cx);
                assert!(
                    (m.scale() - fitted).abs() < 1e-4,
                    "scrolling down zooms out"
                );
                m.zoom_at(Some(2.), None, cx);
                m.zoom_at(Some(zoom::IMAGE.zoom_in(m.scale())), None, cx);
                assert_eq!(m.zoom, Some(3.), "a key press steps by half again");
            })
            .unwrap();
    }
    #[gpui::test]
    fn a_rewritten_image_keeps_the_readers_zoom_and_fits_without_another_frame(
        cx: &mut TestAppContext,
    ) {
        let bytes = include_bytes!("../../assets/monocode.png");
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
                        MediaPreview::image("/tmp/image.png".into(), png(bytes, 800, 400, 1024), cx)
                    })
                },
            )
            .unwrap()
        });
        next_frame(window, cx);
        let fit = window.update(cx, |m, _, _| m.scale()).unwrap();
        assert!(fit < 1.);
        // Fitted: a larger rewrite is fitted again, not shown at full size.
        window
            .update(cx, |m, _, cx| {
                m.replace_image(png(bytes, 1600, 800, 2048), cx);
                assert_eq!(m.zoom, None);
                assert!((m.scale() - fit / 2.).abs() < 0.001);
                assert_eq!((m.width, m.size), (1600, 2048));
                m.zoom_at(Some(2.), None, cx);
            })
            .unwrap();
        cx.run_until_parked();
        // Zoomed: the rewrite keeps the zoom and the scroll position.
        window
            .update(cx, |m, _, cx| {
                let offset = m.scroll.offset();
                m.replace_image(png(bytes, 1600, 800, 4096), cx);
                assert_eq!(m.zoom, Some(2.));
                assert_eq!(m.scroll.offset(), offset);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert!(matches!(
                    m.kind,
                    Kind::Image {
                        decoded: Some(_),
                        ..
                    }
                ))
            })
            .unwrap();
    }
}
