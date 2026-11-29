//! Image decoding under explicit size limits, so a huge or hostile file fails
//! instead of exhausting memory, and PNG encoding for the native image cache.
use std::io::Cursor;

use image::{DynamicImage, ImageReader, ImageResult, RgbaImage};

/// Decode `bytes`, refusing images wider or taller than `max_side` pixels or
/// needing more than `max_alloc` bytes.
pub fn decode(bytes: &[u8], max_side: u32, max_alloc: u64) -> ImageResult<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);
    limits.max_alloc = Some(max_alloc);
    reader.limits(limits);
    reader.decode()
}

pub fn png_bytes(image: RgbaImage) -> Result<Vec<u8>, String> {
    let mut bytes = Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(bytes.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_within_the_limits_and_refuses_larger_images() {
        let png = png_bytes(RgbaImage::from_pixel(40, 10, image::Rgba([1, 2, 3, 255]))).unwrap();
        let image = decode(&png, 40, 1024 * 1024).unwrap();
        assert_eq!((image.width(), image.height()), (40, 10));
        assert!(decode(&png, 39, 1024 * 1024).is_err());
        assert!(decode(&png, 40, 100).is_err());
        assert!(decode(b"not an image", 40, 1024 * 1024).is_err());
    }
}
