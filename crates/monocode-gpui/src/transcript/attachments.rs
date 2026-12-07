use super::*;
use crate::memory_policy::{ATTACHMENT_BYTES, ATTACHMENT_ITEMS};
use crate::ui::{attachment_thumbnail, icon};
use gpui::{AnyElement, ImageSource};
use monocode_core::transcript::Role as RowRole;
use std::path::PathBuf;

#[derive(Clone)]
pub(crate) struct Attachment {
    name: SharedString,
    path: Option<PathBuf>,
    mime: SharedString,
    image: bool,
    data: Option<Arc<str>>,
}

impl Attachment {
    fn from_value(mut value: serde_json::Value) -> Self {
        let path = value["path"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let name = value["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| path.as_ref()?.file_name()?.to_str().map(str::to_owned))
            .unwrap_or_else(|| "Image".into());
        let mime = value["mimeType"].as_str().unwrap_or("").to_owned();
        let image = value["kind"] == "image"
            || mime.starts_with("image/")
            || path
                .as_ref()
                .is_some_and(|path| monocode_core::composer::image_mime(path).is_some());
        let data = match value["data"].take() {
            serde_json::Value::String(data) if !data.is_empty() => Some(Arc::from(data)),
            _ => path
                .as_ref()
                .and_then(|path| path.to_str())
                .filter(|path| monocode_core::remote::attachments::is_attachment_source(path))
                .map(Arc::from),
        };
        Self {
            name: name.into(),
            path,
            mime: mime.into(),
            image,
            data,
        }
    }

    /// Stands for a message's files when their saved list cannot be read, so
    /// they do not vanish without a trace.
    fn unreadable() -> Self {
        Self {
            name: "Unreadable attachments".into(),
            path: None,
            mime: "".into(),
            image: false,
            data: None,
        }
    }

    /// Everything a chip's size depends on. Embedded image data is skipped:
    /// it can be large, and chips have a fixed size.
    pub(super) fn hash_layout(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        (&self.name, &self.path, &self.mime, self.image).hash(state);
    }

    pub(super) fn from_paths(paths: &[PathBuf]) -> Arc<[Self]> {
        let value = monocode_core::transcript::attachments::from_paths(paths);
        value
            .as_array()
            .into_iter()
            .flatten()
            .cloned()
            .map(Self::from_value)
            .collect()
    }
}

pub(crate) fn message(rows: &[Row], end: usize, text: &str) -> (Option<String>, Arc<[Attachment]>) {
    if let Some(manifest) = rows.get(end).filter(|row| row.role == RowRole::Attachments) {
        let files = match serde_json::from_str::<Vec<serde_json::Value>>(&manifest.text) {
            Ok(files) => files.into_iter().map(Attachment::from_value).collect(),
            Err(error) => {
                eprintln!("monocode: unreadable attachment list: {error}");
                Arc::from([Attachment::unreadable()])
            }
        };
        return (None, files);
    }
    let (body, paths) = monocode_core::transcript::attachments::legacy_tail(text);
    (
        (!paths.is_empty()).then(|| body.to_owned()),
        Attachment::from_paths(&paths),
    )
}

/// The decoded photos a transcript keeps by position, bounded in count and
/// bytes while scrolling long histories. The least recently drawn go first.
#[derive(Default)]
pub(super) struct PhotoCache {
    photos: HashMap<String, (gpui::Entity<Photo>, u64)>,
    clock: u64,
}

impl PhotoCache {
    pub(super) fn touch(&mut self, key: &str) -> Option<gpui::Entity<Photo>> {
        self.clock += 1;
        let (photo, used) = self.photos.get_mut(key)?;
        *used = self.clock;
        Some(photo.clone())
    }

    pub(super) fn insert(&mut self, key: String, photo: gpui::Entity<Photo>, cx: &gpui::App) {
        self.clock += 1;
        self.photos.insert(key.clone(), (photo, self.clock));
        while self.photos.len() > ATTACHMENT_ITEMS
            || self
                .photos
                .values()
                .map(|(photo, _)| photo.read(cx).bytes)
                .sum::<usize>()
                > ATTACHMENT_BYTES
        {
            let Some(oldest) = self
                .photos
                .iter()
                .filter(|(photo, _)| **photo != key)
                .min_by_key(|(_, (_, used))| *used)
                .map(|(photo, _)| photo.clone())
            else {
                break;
            };
            self.photos.remove(&oldest);
        }
    }

    pub(super) fn clear(&mut self) {
        self.photos.clear();
    }

    #[cfg(test)]
    pub(super) fn values(&self) -> impl Iterator<Item = &gpui::Entity<Photo>> {
        self.photos.values().map(|(photo, _)| photo)
    }
}

/// Where a chip's pixels come from: the transcript's embedded copy, or a file.
#[derive(Clone)]
pub(crate) enum Origin {
    Embedded(Arc<str>),
    Path(PathBuf),
}

impl Origin {
    fn of(file: &Attachment) -> Option<Self> {
        file.data
            .clone()
            .map(Self::Embedded)
            .or_else(|| file.path.clone().map(Self::Path))
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            // Every rebuild parses the saved list into new strings, so the
            // same picture arrives under another pointer.
            (Self::Embedded(a), Self::Embedded(b)) => Arc::ptr_eq(a, b) || a == b,
            (Self::Path(a), Self::Path(b)) => a == b,
            _ => false,
        }
    }

    fn read(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::Embedded(data) => monocode_core::composer::decode_image_data(data),
            Self::Path(path) => std::fs::read(path).map_err(|error| error.to_string()),
        }
    }
}

/// A chip covers 36px at up to 3x, so it keeps a sprite this tall, never the
/// full image. Opening the lightbox decodes the original separately.
const THUMBNAIL_SIDE: u32 = 108;
/// A Mono chat's sent photo fits a 240px square, kept at 2x.
pub(crate) const PHOTO_SIDE: f32 = 240.;
const PHOTO_PIXELS: u32 = 480;

/// Images are decoded off-thread when their chip is first built. Releasing the
/// entity frees the GPU sprite too; GPUI keeps atlas entries until told.
pub(crate) struct Photo {
    origin: Origin,
    bytes: usize,
    mime: SharedString,
    source: Option<ImageSource>,
    /// Shown whole at its own shape, like a photo in a messaging app, rather
    /// than cropped into a square chip.
    whole: bool,
    /// The decoded sprite's pixel size, which gives a whole photo its shape.
    shape: Option<(u32, u32)>,
    /// The file could not be read: the chip says so instead of waiting.
    failed: bool,
}

impl Photo {
    /// `whole` shows the picture at its own shape instead of a square chip.
    pub(crate) fn new(
        origin: Origin,
        mime: SharedString,
        whole: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let format = match mime.as_ref() {
            "image/jpeg" | "image/jpg" => gpui::ImageFormat::Jpeg,
            "image/gif" => gpui::ImageFormat::Gif,
            "image/webp" => gpui::ImageFormat::Webp,
            "image/svg+xml" => gpui::ImageFormat::Svg,
            "image/bmp" => gpui::ImageFormat::Bmp,
            "image/tiff" => gpui::ImageFormat::Tiff,
            _ => gpui::ImageFormat::Png,
        };
        let read = origin.clone();
        let work = cx.background_executor().spawn(async move {
            let bytes = read.read()?;
            let decoded = if whole {
                monocode_core::composer::fit_bgra(&bytes, PHOTO_PIXELS)
            } else {
                monocode_core::composer::thumbnail_bgra(&bytes, THUMBNAIL_SIDE)
            };
            Ok::<_, String>(match decoded {
                Ok(pixels) => Ok((
                    pixels.dimensions(),
                    Arc::new(gpui::RenderImage::new(vec![image::Frame::new(pixels)])),
                )),
                // SVG and formats the decoder lacks still go through GPUI.
                Err(_) => Err(Arc::new(gpui::Image::from_bytes(format, bytes))),
            })
        });
        cx.spawn(async move |this, cx| {
            let (shape, source) = match work.await {
                Ok(Ok((shape, sprite))) => (Some(shape), Some(ImageSource::Render(sprite))),
                Ok(Err(encoded)) => (None, Some(ImageSource::from(encoded))),
                Err(error) => {
                    eprintln!("monocode: attachment image unreadable: {error}");
                    (None, None)
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.failed = source.is_none();
                this.shape = shape;
                this.source = source;
                cx.notify();
            });
        })
        .detach();
        cx.on_release(|this, cx| {
            if let Some(source) = this.source.take() {
                source.evict(cx);
            }
        })
        .detach();
        Self {
            bytes: match &origin {
                Origin::Embedded(data) => {
                    monocode_core::remote::attachments::attachment_source_size(data)
                        .unwrap_or(data.len())
                }
                Origin::Path(_) => 0,
            },
            origin,
            mime,
            source: None,
            whole,
            shape: None,
            failed: false,
        }
    }

    /// Whether this photo shows `origin`. It then holds that copy of the
    /// data, so the next check is a pointer compare and the older copy can go.
    pub(crate) fn adopt(&mut self, origin: &Origin, mime: &SharedString) -> bool {
        let same = self.origin.same(origin) && &self.mime == mime;
        if same {
            self.origin = origin.clone();
        }
        same
    }
}

/// A whole photo's size: its own shape inside the photo square. Formats
/// decoded by GPUI, such as SVG, fill the square.
fn photo_size(shape: Option<(u32, u32)>) -> (f32, f32) {
    match shape {
        Some((w, h)) if w > 0 && h > 0 => {
            let scale = PHOTO_SIDE / w.max(h) as f32;
            ((w as f32 * scale).round(), (h as f32 * scale).round())
        }
        _ => (PHOTO_SIDE, PHOTO_SIDE),
    }
}

impl Render for Photo {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        if self.whole {
            let (width, height) = photo_size(self.shape);
            let frame = div()
                .w(px(width))
                .h(px(height))
                .flex_shrink_0()
                .rounded(px(16.))
                .overflow_hidden();
            return match &self.source {
                Some(source) => frame
                    .child(
                        gpui::img(source.clone())
                            .size_full()
                            .rounded(px(16.))
                            .object_fit(gpui::ObjectFit::Cover),
                    )
                    .into_any_element(),
                None if self.failed => frame
                    .bg(content(0.06))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("circle-alert", 16.).text_color(content(0.45)))
                    .into_any_element(),
                // Until it decodes, a quiet square holds the photo's place.
                None => frame.bg(content(0.06)).into_any_element(),
            };
        }
        if let Some(source) = &self.source {
            attachment_thumbnail(source.clone())
        } else {
            div()
                .size(px(36.))
                .flex_shrink_0()
                .rounded_lg()
                .bg(content(0.04))
                .flex()
                .items_center()
                .justify_center()
                .child(icon(if self.failed { "circle-alert" } else { "file" }, 14.))
                .into_any_element()
        }
    }
}

impl TranscriptView {
    pub(super) fn attachment_row(
        &mut self,
        files: &[Attachment],
        key: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .gap_1p5()
            .children(files.iter().enumerate().map(|(ix, file)| {
                if file.image {
                    self.image_tile(file, key, ix, false, cx)
                        .size(px(36.))
                        .into_any_element()
                } else {
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .px_1()
                        .py_1()
                        .rounded_md()
                        .bg(content(0.06))
                        .child(crate::file_icons::file_type_icon(
                            &file.name,
                            file.mime == monocode_core::transcript::attachments::FOLDER_MIME,
                            false,
                            16.,
                        ))
                        .child(
                            div()
                                .max_w(px(140.))
                                .truncate()
                                .text_size(px(11.))
                                .child(file.name.clone()),
                        )
                        .into_any_element()
                }
            }))
            .into_any_element()
    }

    /// A Mono chat's sent images, shown whole above the bubble like photos
    /// in a messaging app.
    pub(super) fn photo_row(
        &mut self,
        files: &[Attachment],
        key: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .max_w_full()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap_1p5()
            .children(files.iter().enumerate().map(|(ix, file)| {
                self.image_tile(file, &format!("photo-{key}"), ix, true, cx)
                    .rounded(px(16.))
                    .into_any_element()
            }))
            .into_any_element()
    }

    /// An image that opens full screen. Its decoded sprite is cached by `key`
    /// and position, within a bound on how many and how large.
    fn image_tile(
        &mut self,
        file: &Attachment,
        key: &str,
        ix: usize,
        whole: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let photo = if let Some(origin) = Origin::of(file) {
            let key = format!("{key}-{ix}");
            let cached = self
                .attachment_images
                .touch(&key)
                .filter(|photo| photo.update(cx, |photo, _| photo.adopt(&origin, &file.mime)));
            let photo = cached.unwrap_or_else(|| {
                let mime = file.mime.clone();
                let photo = cx.new(|cx| Photo::new(origin, mime, whole, cx));
                self.attachment_images.insert(key, photo.clone(), cx);
                photo
            });
            photo.into_any_element()
        } else {
            icon("file", 16.).into_any_element()
        };
        let source = file
            .data
            .as_ref()
            .map(|data| crate::image_lightbox::Source::Embedded {
                data: data.clone(),
                mime: file.mime.clone(),
            })
            .or_else(|| file.path.clone().map(crate::image_lightbox::Source::Path));
        let alt = file.name.clone();
        div()
            .id(SharedString::from(format!("attachment-{key}-{ix}")))
            .flex_shrink_0()
            .role(Role::Button)
            .focusable()
            .debug_selector(move || format!("transcript-image-{ix}"))
            .aria_label(format!("Open {} full screen", file.name))
            .when_some(source, |d, source| {
                d.cursor(gpui::CursorStyle::PointingHand)
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(
                            Box::new(crate::image_lightbox::Open {
                                source: source.clone(),
                                alt: alt.clone(),
                            }),
                            cx,
                        );
                    })
            })
            .child(photo)
    }
}

/// Splits a Mono chat message's files into the images shown whole above its
/// bubble and the files that stay inside it.
pub(super) fn split_photos(files: &[Attachment]) -> (Vec<Attachment>, Vec<Attachment>) {
    files
        .iter()
        .cloned()
        .partition(|file| file.image && Origin::of(file).is_some())
}

#[cfg(test)]
mod tests {
    #[test]
    fn photos_keep_their_shape_inside_the_photo_square() {
        assert_eq!(super::photo_size(Some((1920, 1080))), (240., 135.));
        assert_eq!(super::photo_size(Some((300, 900))), (80., 240.));
        assert_eq!(super::photo_size(None), (240., 240.));
    }

    #[test]
    fn only_images_with_pixels_leave_the_bubble() {
        let files = [
            serde_json::json!({"kind": "image", "name": "shot.png", "path": "/tmp/shot.png"}),
            serde_json::json!({"kind": "image", "name": "lost.png"}),
            serde_json::json!({"name": "notes.txt", "path": "/tmp/notes.txt"}),
        ]
        .map(super::Attachment::from_value);
        let (photos, rest) = super::split_photos(&files);
        let names = |files: &[super::Attachment]| {
            files.iter().map(|f| f.name.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(names(&photos), ["shot.png"]);
        assert_eq!(names(&rest), ["lost.png", "notes.txt"]);
    }

    use crate::shell::scratch_dir::ScratchDir;
    use gpui::{
        AppContext, Context, ImageSource, IntoElement, Render, Styled, TestAppContext, Window, img,
        px,
    };

    struct Viewer(ImageSource);

    impl Render for Viewer {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            img(self.0.clone()).size(px(2.))
        }
    }

    #[gpui::test]
    fn releasing_a_photo_frees_its_sprite(cx: &mut TestAppContext) {
        let dir = ScratchDir::new("photo-release");
        let path = dir.join("red.png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
            .save(&path)
            .unwrap();
        let photo = cx
            .new(|cx| super::Photo::new(super::Origin::Path(path), "image/png".into(), false, cx));
        cx.run_until_parked();
        let source = photo
            .read_with(cx, |photo, _| photo.source.clone())
            .expect("the photo should have decoded");
        let ImageSource::Render(sprite) = source.clone() else {
            panic!("a decoded photo keeps a render image");
        };
        let (_view, cx) = cx.add_window_view(|_, _| Viewer(source));
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&sprite)));

        drop(photo);
        cx.update(|_, _| {});
        cx.run_until_parked();
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&sprite)));
    }

    fn manifest_row(text: String) -> monocode_core::transcript::Row {
        monocode_core::transcript::Row {
            role: monocode_core::transcript::Role::Attachments,
            text,
            first: true,
            sent_at: None,
            action: None,
        }
    }

    #[gpui::test]
    fn a_rebuild_keeps_the_decoded_photo_of_an_embedded_image(cx: &mut TestAppContext) {
        use base64::Engine;
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(png);
        let manifest = serde_json::json!([
            {"kind": "image", "name": "shot.png", "mimeType": "image/png", "data": data}
        ])
        .to_string();
        let (view, cx) = cx.add_window_view(|_, _| crate::transcript::TranscriptView::new());
        view.update(cx, |view, cx| {
            let prompt = monocode_core::transcript::Row {
                role: "user".into(),
                text: "Look at this".into(),
                first: true,
                sent_at: None,
                action: None,
            };
            view.patch(0, vec![prompt, manifest_row(manifest)], cx);
        });
        cx.run_until_parked();
        let photos = |view: &crate::transcript::TranscriptView| {
            view.attachment_images
                .values()
                .map(|photo| photo.entity_id())
                .collect::<Vec<_>>()
        };
        let before = view.update(cx, |view, _| photos(view));
        assert_eq!(before.len(), 1);
        // Saving a draft, a fold toggle and a commit-files load all rebuild.
        view.update(cx, |view, cx| view.rebuild(0, cx));
        cx.run_until_parked();
        assert_eq!(view.update(cx, |view, _| photos(view)), before);
    }

    #[test]
    fn an_unreadable_attachment_list_leaves_a_chip() {
        let rows = [manifest_row("{not json".into())];
        let (_, files) = super::message(&rows, 0, "");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name.as_ref(), "Unreadable attachments");
        assert!(!files[0].image);
    }

    #[gpui::test]
    fn a_photo_whose_file_cannot_be_read_says_so(cx: &mut TestAppContext) {
        let missing =
            std::env::temp_dir().join(format!("photo-missing-{}.png", std::process::id()));
        let photo = cx.new(|cx| {
            super::Photo::new(super::Origin::Path(missing), "image/png".into(), false, cx)
        });
        assert!(!photo.read_with(cx, |photo, _| photo.failed));
        cx.run_until_parked();
        assert!(photo.read_with(cx, |photo, _| photo.failed));
    }

    #[gpui::test]
    fn past_its_bound_the_cache_drops_the_photo_drawn_longest_ago(cx: &mut TestAppContext) {
        let missing = std::env::temp_dir().join("photo-lru-missing.png");
        let mut cache = super::PhotoCache::default();
        let photo = |cx: &mut TestAppContext| {
            let missing = missing.clone();
            cx.new(|cx| {
                super::Photo::new(super::Origin::Path(missing), "image/png".into(), false, cx)
            })
        };
        for n in 0..super::ATTACHMENT_ITEMS {
            let entry = photo(cx);
            cx.update(|cx| cache.insert(format!("photo-{n}"), entry, cx));
        }
        // The oldest is drawn again, so the next oldest is the one to go.
        assert!(cache.touch("photo-0").is_some());
        let entry = photo(cx);
        cx.update(|cx| cache.insert("photo-new".into(), entry, cx));
        assert!(cache.touch("photo-0").is_some());
        assert!(cache.touch("photo-1").is_none());
        assert!(cache.touch("photo-new").is_some());
        assert_eq!(cache.values().count(), super::ATTACHMENT_ITEMS);
    }
}
