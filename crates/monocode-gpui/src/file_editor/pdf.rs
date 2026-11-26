//! CoreGraphics rasterises PDF pages off the UI thread; GPUI draws them like
//! any other image, so menus and popovers stay above the document and it
//! leaves the window with its pane. Documents are parsed from an in-memory
//! copy: a compiler rewriting the file in place cannot tear later pages.

/// A page raster is capped here, however far the reader zooms in.
pub(super) const MAX_RASTER_PIXELS: f32 = 16_000_000.;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) struct PdfDocument {
    /// Each page's displayed size in points, after its rotation.
    pages: Vec<(f32, f32)>,
    #[cfg(target_os = "macos")]
    native: cg::Document,
}
impl PdfDocument {
    /// None when the bytes are not a readable, unlocked PDF with pages.
    pub(super) fn open(bytes: &[u8]) -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            let native = cg::Document::open(bytes)?;
            let pages = native.page_sizes();
            (!pages.is_empty()).then_some(Self { pages, native })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = bytes;
            None
        }
    }
    pub(super) fn pages(&self) -> &[(f32, f32)] {
        &self.pages
    }
    /// Premultiplied BGRA rows, top first, on an opaque white page.
    pub(super) fn render(&self, page: usize, width: u32, height: u32) -> Option<Vec<u8>> {
        let &(page_width, page_height) = self.pages.get(page)?;
        if width == 0 || height == 0 {
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            self.native
                .render(page, (page_width, page_height), width, height)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (page_width, page_height);
            None
        }
    }
}

#[cfg(target_os = "macos")]
mod cg {
    use std::{ffi::c_void, sync::Mutex};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Transform {
        a: f64,
        b: f64,
        c: f64,
        d: f64,
        tx: f64,
        ty: f64,
    }
    const MEDIA_BOX: i32 = 0;
    const CROP_BOX: i32 = 1;
    /// kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little
    const BGRA: u32 = 2 | (2 << 12);
    const INTERPOLATION_HIGH: i32 = 3;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDataCreate(allocator: *const c_void, bytes: *const u8, length: isize)
        -> *const c_void;
        fn CFRelease(object: *const c_void);
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        static kCGColorSpaceSRGB: *const c_void;
        fn CGColorSpaceCreateWithName(name: *const c_void) -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
        fn CGDataProviderCreateWithCFData(data: *const c_void) -> *mut c_void;
        fn CGDataProviderRelease(provider: *mut c_void);
        fn CGPDFDocumentCreateWithProvider(provider: *mut c_void) -> *mut c_void;
        fn CGPDFDocumentRelease(document: *mut c_void);
        fn CGPDFDocumentIsUnlocked(document: *mut c_void) -> bool;
        fn CGPDFDocumentUnlockWithPassword(document: *mut c_void, password: *const u8) -> bool;
        fn CGPDFDocumentGetNumberOfPages(document: *mut c_void) -> usize;
        fn CGPDFDocumentGetPage(document: *mut c_void, number: usize) -> *mut c_void;
        fn CGPDFPageGetBoxRect(page: *mut c_void, pdf_box: i32) -> Rect;
        fn CGPDFPageGetRotationAngle(page: *mut c_void) -> i32;
        fn CGPDFPageGetDrawingTransform(
            page: *mut c_void,
            pdf_box: i32,
            rect: Rect,
            rotate: i32,
            preserve_aspect_ratio: bool,
        ) -> Transform;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextRelease(context: *mut c_void);
        fn CGContextSetRGBFillColor(context: *mut c_void, r: f64, g: f64, b: f64, a: f64);
        fn CGContextFillRect(context: *mut c_void, rect: Rect);
        fn CGContextSetInterpolationQuality(context: *mut c_void, quality: i32);
        fn CGContextScaleCTM(context: *mut c_void, sx: f64, sy: f64);
        fn CGContextConcatCTM(context: *mut c_void, transform: Transform);
        fn CGContextClipToRect(context: *mut c_void, rect: Rect);
        fn CGContextDrawPDFPage(context: *mut c_void, page: *mut c_void);
    }

    pub(super) struct Document {
        document: *mut c_void,
        /// One page is drawn at a time; a CGPDFDocument is not documented as
        /// safe to draw from several threads at once.
        drawing: Mutex<()>,
    }
    // The document owns a private copy of its bytes and is only read after
    // creation; drawing is serialised by `drawing`.
    unsafe impl Send for Document {}
    unsafe impl Sync for Document {}
    impl Drop for Document {
        fn drop(&mut self) {
            unsafe { CGPDFDocumentRelease(self.document) }
        }
    }
    /// The crop box is what readers show; a degenerate one falls back to the
    /// media box.
    unsafe fn page_box(page: *mut c_void) -> (i32, Rect) {
        unsafe {
            let crop = CGPDFPageGetBoxRect(page, CROP_BOX);
            if crop.width.is_finite()
                && crop.height.is_finite()
                && crop.width >= 1.
                && crop.height >= 1.
            {
                (CROP_BOX, crop)
            } else {
                (MEDIA_BOX, CGPDFPageGetBoxRect(page, MEDIA_BOX))
            }
        }
    }
    impl Document {
        pub(super) fn open(bytes: &[u8]) -> Option<Self> {
            if bytes.is_empty() {
                return None;
            }
            unsafe {
                let data = CFDataCreate(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize);
                if data.is_null() {
                    return None;
                }
                let provider = CGDataProviderCreateWithCFData(data);
                CFRelease(data);
                if provider.is_null() {
                    return None;
                }
                let document = CGPDFDocumentCreateWithProvider(provider);
                CGDataProviderRelease(provider);
                if document.is_null() {
                    return None;
                }
                let document = Self {
                    document,
                    drawing: Mutex::new(()),
                };
                // Owner-restricted PDFs open with the empty user password.
                if !CGPDFDocumentIsUnlocked(document.document)
                    && !CGPDFDocumentUnlockWithPassword(document.document, c"".as_ptr().cast())
                {
                    return None;
                }
                Some(document)
            }
        }
        pub(super) fn page_sizes(&self) -> Vec<(f32, f32)> {
            let _drawing = self.drawing.lock();
            unsafe {
                (1..=CGPDFDocumentGetNumberOfPages(self.document))
                    .map(|number| {
                        let page = CGPDFDocumentGetPage(self.document, number);
                        if page.is_null() {
                            return (612., 792.);
                        }
                        let (_, rect) = page_box(page);
                        let (width, height) = (rect.width as f32, rect.height as f32);
                        if !(width.is_finite() && height.is_finite() && width >= 1. && height >= 1.)
                        {
                            return (612., 792.);
                        }
                        if CGPDFPageGetRotationAngle(page).rem_euclid(180) == 90 {
                            (height, width)
                        } else {
                            (width, height)
                        }
                    })
                    .collect()
            }
        }
        pub(super) fn render(
            &self,
            page: usize,
            size: (f32, f32),
            width: u32,
            height: u32,
        ) -> Option<Vec<u8>> {
            let _drawing = self.drawing.lock();
            let (width, height) = (width as usize, height as usize);
            let mut pixels = vec![0u8; width.checked_mul(height)?.checked_mul(4)?];
            unsafe {
                let page = CGPDFDocumentGetPage(self.document, page + 1);
                if page.is_null() {
                    return None;
                }
                let space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
                if space.is_null() {
                    return None;
                }
                let context = CGBitmapContextCreate(
                    pixels.as_mut_ptr().cast(),
                    width,
                    height,
                    8,
                    width * 4,
                    space,
                    BGRA,
                );
                CGColorSpaceRelease(space);
                if context.is_null() {
                    return None;
                }
                CGContextSetRGBFillColor(context, 1., 1., 1., 1.);
                CGContextFillRect(
                    context,
                    Rect {
                        x: 0.,
                        y: 0.,
                        width: width as f64,
                        height: height as f64,
                    },
                );
                CGContextSetInterpolationQuality(context, INTERPOLATION_HIGH);
                let (page_width, page_height) = (size.0 as f64, size.1 as f64);
                CGContextScaleCTM(
                    context,
                    width as f64 / page_width,
                    height as f64 / page_height,
                );
                // Given a rectangle of the page's own displayed size this is
                // only its rotation and the box's offset: the function never
                // scales a page up, so the scale is applied above.
                let (pdf_box, rect) = page_box(page);
                CGContextConcatCTM(
                    context,
                    CGPDFPageGetDrawingTransform(
                        page,
                        pdf_box,
                        Rect {
                            x: 0.,
                            y: 0.,
                            width: page_width,
                            height: page_height,
                        },
                        0,
                        true,
                    ),
                );
                CGContextClipToRect(context, rect);
                CGContextDrawPDFPage(context, page);
                CGContextRelease(context);
            }
            Some(pixels)
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) mod tests {
    use super::*;

    /// A one-page document, twice as tall as wide, with a black square in
    /// the second quarter from the bottom of its left half.
    pub(in super::super) fn sample(size: u32, rotate: u32) -> Vec<u8> {
        let half = size / 2;
        let content = format!("0 0 0 rg 0 {half} {half} {half} re f");
        format!(
            "%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 {size} {}]/Rotate {rotate}/Contents 4 0 R>>endobj\n4 0 obj<</Length {}>>stream\n{content}\nendstream endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n",
            size * 2,
            content.len()
        )
        .into_bytes()
    }
    #[test]
    fn unreadable_bytes_are_not_documents() {
        assert!(PdfDocument::open(b"").is_none());
        assert!(PdfDocument::open(b"%PDF-1.7 truncated").is_none());
        assert!(PdfDocument::open(b"plain text").is_none());
    }
    #[test]
    fn pages_rasterise_upright_in_bgra_at_any_scale() {
        let document = PdfDocument::open(&sample(100, 0)).unwrap();
        assert_eq!(document.pages(), &[(100., 200.)]);
        // Larger than the page: the drawing transform alone would not scale up.
        let pixels = document.render(0, 300, 600).unwrap();
        assert_eq!(pixels.len(), 300 * 600 * 4);
        let at = |x: usize, y: usize| &pixels[(y * 300 + x) * 4..][..4];
        assert_eq!(at(75, 375), &[0, 0, 0, 255]);
        assert_eq!(at(225, 375), &[255, 255, 255, 255]);
        assert_eq!(at(75, 75), &[255, 255, 255, 255]);
        assert_eq!(at(75, 525), &[255, 255, 255, 255]);
        assert!(document.render(1, 10, 10).is_none());
        assert!(document.render(0, 0, 10).is_none());
    }
    #[test]
    fn rotated_pages_swap_their_displayed_size() {
        let document = PdfDocument::open(&sample(100, 90)).unwrap();
        assert_eq!(document.pages(), &[(200., 100.)]);
        let pixels = document.render(0, 200, 100).unwrap();
        let at = |x: usize, y: usize| &pixels[(y * 200 + x) * 4..][..4];
        // A quarter turn clockwise puts the page's bottom-left at top-left.
        assert_eq!(at(75, 25), &[0, 0, 0, 255]);
        assert_eq!(at(175, 75), &[255, 255, 255, 255]);
    }
}
