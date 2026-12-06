//! Small public provider avatars. No provider credentials leave their adapter.
use std::{io::Read, sync::OnceLock, time::Duration};

use crate::util::image;

static AGENT: OnceLock<ureq::Agent> = OnceLock::new();

pub fn png(url: &str) -> Result<Vec<u8>, String> {
    let parsed = url::Url::parse(url).map_err(|_| "Invalid avatar URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Invalid avatar URL".into());
    }
    let response = AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(8))
                .build()
        })
        .get(url)
        .set("User-Agent", "MonoCode")
        .call()
        .map_err(|_| "Avatar unavailable".to_string())?;
    let mut bytes = vec![];
    response
        .into_reader()
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Avatar unavailable".to_string())?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("Avatar is too large".into());
    }
    let image =
        image::decode(&bytes, 2048, 32 * 1024 * 1024).map_err(|_| "Invalid avatar".to_string())?;
    image::png_bytes(image.thumbnail(64, 64).into_rgba8())
}
