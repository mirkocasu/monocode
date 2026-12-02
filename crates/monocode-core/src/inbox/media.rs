//! Inbox attachment fetching. Only allowed media hosts are fetched, redirects
//! included, and the credential goes only to the host first asked.
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const MAX_PREVIEW_BYTES: u64 = 25 * 1024 * 1024;

const MAX_REDIRECTS: usize = 5;
const MAX_URL_BYTES: usize = 8192;
const USER_AGENT: &str = "MonoCode";
static AGENT: OnceLock<ureq::Agent> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
struct MediaUrl {
    host: String,
    path: String,
    url: String,
}

/// The credential a host's attachments need: the GitHub CLI's token for
/// github.com, and the Linear API key for Linear uploads, which are private.
fn authorization(data_dir: &Path, host: &str) -> Option<String> {
    if github_auth_host(host) {
        return cached(&GH_TOKEN, github_auth_token).map(|token| format!("Bearer {token}"));
    }
    if is_linear_uploads(host) {
        return super::linear::authorization(data_dir);
    }
    None
}

fn fetch(data_dir: &Path, url: &str) -> Result<Vec<u8>, String> {
    let mut current = parse_allowed_media_url(url)?;
    let origin = current.host.clone();
    let token = authorization(data_dir, &origin);
    let agent = super::adapter::shared_agent(&AGENT, false);

    for _ in 0..MAX_REDIRECTS {
        if !is_allowed_media_target(&current) {
            return Err("That media host is not allowed".into());
        }
        let mut request = agent
            .get(&current.url)
            .set("Accept", "image/*,video/*,*/*;q=0.1")
            .set("User-Agent", USER_AGENT);
        // Redirects lead to signed storage URLs, which must not get the key.
        if let Some(token) = token.as_ref().filter(|_| current.host == origin) {
            request = request.set("Authorization", token);
        }
        // ureq with redirects(0) returns 3xx as Ok, not Err(Status).
        let response = match request.call() {
            Ok(response) => response,
            Err(ureq::Error::Status(status, response)) if is_redirect(status) => response,
            Err(ureq::Error::Status(status, _)) => {
                return Err(format!("Media request failed ({status})"));
            }
            Err(_) => return Err("Could not fetch media".into()),
        };
        if is_redirect(response.status()) {
            let location = response
                .header("Location")
                .ok_or_else(|| "Media redirect is missing a Location header".to_string())?
                .to_string();
            current = redirect_target(&current.url, &location)?;
            continue;
        }
        return read_media_body(response);
    }
    Err("Too many media redirects".into())
}

fn read_media_body(response: ureq::Response) -> Result<Vec<u8>, String> {
    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("Media request failed ({status})"));
    }
    if let Some(content_type) = response.header("Content-Type") {
        let mime = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if mime.starts_with("text/html")
            || mime.starts_with("text/javascript")
            || mime == "application/javascript"
            || mime == "application/xhtml+xml"
        {
            return Err("That URL is not image or video media".into());
        }
    }
    if let Some(length) = response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok())
    {
        if length > MAX_PREVIEW_BYTES {
            return Err(too_large());
        }
    }
    let mut reader = response.into_reader();
    let mut bytes = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|_| "Could not read media".to_string())?;
        if n == 0 {
            break;
        }
        if bytes.len() + n > MAX_PREVIEW_BYTES as usize {
            return Err(too_large());
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    if bytes.is_empty() {
        return Err("Media response was empty".into());
    }
    Ok(bytes)
}

fn too_large() -> String {
    format!(
        "Media is too large to preview (maximum {} MB).",
        MAX_PREVIEW_BYTES / 1024 / 1024
    )
}

fn parse_allowed_media_url(raw: &str) -> Result<MediaUrl, String> {
    let parsed = parse_https_url(raw)?;
    if !is_allowed_media_target(&parsed) {
        return Err("That media host is not allowed".into());
    }
    Ok(parsed)
}

fn parse_https_url(raw: &str) -> Result<MediaUrl, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_URL_BYTES {
        return Err("Media URL is invalid".into());
    }
    let rest = raw
        .strip_prefix("https://")
        .ok_or_else(|| "Only HTTPS media URLs are allowed".to_string())?;
    if rest.is_empty() || rest.starts_with('/') {
        return Err("Media URL is invalid".into());
    }
    let (authority, path_query) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return Err("Media URL is invalid".into());
    }
    if authority.starts_with('[') {
        return Err("Media URL is invalid".into());
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host.parse::<std::net::IpAddr>().is_ok() {
        return Err("Media URL is invalid".into());
    }
    let without_hash = path_query.split('#').next().unwrap_or(path_query);
    let path = without_hash.split('?').next().unwrap_or(without_hash);
    if path_has_dotdot(path) {
        return Err("Media URL is invalid".into());
    }
    let url = raw.split('#').next().unwrap_or(raw).to_string();
    Ok(MediaUrl {
        host,
        path: path.to_string(),
        url,
    })
}

fn redirect_target(base: &str, location: &str) -> Result<MediaUrl, String> {
    let location = location.trim();
    if location.is_empty() {
        return Err("Media redirect is missing a Location header".into());
    }
    if location.starts_with("https://") {
        return parse_https_url(location);
    }
    if location.starts_with("http://") {
        return Err("Insecure media redirect".into());
    }
    let base = parse_https_url(base)?;
    let joined = if let Some(rest) = location.strip_prefix("//") {
        format!("https://{rest}")
    } else if location.starts_with('/') {
        format!("https://{}{}", base.host, location)
    } else {
        let dir = base
            .path
            .rsplit_once('/')
            .map(|(head, _)| head)
            .unwrap_or("");
        format!("https://{}{dir}/{location}", base.host)
    };
    parse_https_url(&joined)
}

fn is_allowed_media_target(url: &MediaUrl) -> bool {
    if is_github_site(&url.host) {
        return is_github_attachment_path(&url.path);
    }
    is_github_media_cdn(&url.host) || is_linear_uploads(&url.host) || is_github_asset_s3(&url.host)
}

fn is_github_attachment_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    if path.starts_with("/user-attachments/") {
        return true;
    }
    // /owner/repo/assets/<user-id>/<uuid>
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    parts.len() >= 4 && parts[2] == "assets" && parts[3].bytes().all(|byte| byte.is_ascii_digit())
}

fn is_github_site(host: &str) -> bool {
    host == "github.com" || host == "www.github.com"
}

fn is_github_media_cdn(host: &str) -> bool {
    host == "githubusercontent.com" || host.ends_with(".githubusercontent.com")
}

fn is_linear_uploads(host: &str) -> bool {
    host == "uploads.linear.app" || host.ends_with(".uploads.linear.app")
}

fn is_github_asset_s3(host: &str) -> bool {
    let s3 = host.ends_with(".s3.amazonaws.com")
        || (host.contains(".s3.") && host.ends_with(".amazonaws.com"));
    s3 && (host.starts_with("github-production-user-asset-")
        || host.starts_with("github-production-media.")
        || host.starts_with("github-production-media-"))
}

fn github_auth_host(host: &str) -> bool {
    // JWT-signed githubusercontent URLs reject an extra Authorization header.
    is_github_site(host)
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn path_has_dotdot(path: &str) -> bool {
    path.split('/').any(|segment| {
        let lower = segment.to_ascii_lowercase();
        lower == ".." || lower == "%2e%2e" || lower == "%2e." || lower == ".%2e"
    })
}

/// The GitHub CLI's token, read once per process: each attachment would
/// otherwise start `gh`.
static GH_TOKEN: Mutex<Option<String>> = Mutex::new(None);

fn github_auth_token() -> Option<String> {
    let home = crate::util::env::home()?;
    super::run_gh(&home, &["auth", "token"], false).ok()
}

/// The cached value, or a fresh one that is kept once it is found. A missing
/// one is asked for again next time: the user may sign in meanwhile.
fn cached(cache: &Mutex<Option<String>>, read: impl FnOnce() -> Option<String>) -> Option<String> {
    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.is_none() {
        *cache = read();
    }
    cache.clone()
}

/// An attachment image, decoded within bounds and scaled to what a document
/// shows. `data_dir` holds the inbox credentials.
pub fn thumbnail(data_dir: &Path, url: &str) -> Result<image::RgbaImage, String> {
    let bytes = fetch(data_dir, url)?;
    let image = crate::util::image::decode(&bytes, 16_384, 128 * 1024 * 1024)
        .map_err(|_| "Unsupported image".to_string())?;
    // Keep document images clear at 2x display scale without retaining huge bitmaps.
    Ok(image.thumbnail(2304, 1792).into_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_found_token_is_read_once_and_a_missing_one_is_asked_again() {
        let cache = Mutex::new(None);
        let mut reads = 0;
        assert_eq!(
            cached(&cache, || {
                reads += 1;
                None
            }),
            None
        );
        assert_eq!(
            cached(&cache, || {
                reads += 1;
                Some("t".into())
            }),
            Some("t".into())
        );
        assert_eq!(
            cached(&cache, || {
                reads += 1;
                Some("other".into())
            }),
            Some("t".into())
        );
        assert_eq!(reads, 2);
    }

    #[test]
    fn linear_uploads_carry_the_linear_key_and_other_hosts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(authorization(dir.path(), "uploads.linear.app"), None);
        std::fs::write(dir.path().join("linear-token"), "lin_api_key\n").unwrap();
        assert_eq!(
            authorization(dir.path(), "uploads.linear.app").as_deref(),
            Some("lin_api_key")
        );
        assert_eq!(
            authorization(dir.path(), "user-images.githubusercontent.com"),
            None
        );
    }

    #[test]
    fn github_and_linear_attachments_are_allowed() {
        assert!(parse_allowed_media_url(
            "https://github.com/user-attachments/assets/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
        )
        .is_ok());
        assert!(
            parse_allowed_media_url("https://user-images.githubusercontent.com/1/shot.png").is_ok()
        );
        assert!(parse_allowed_media_url("https://uploads.linear.app/org/uuid/file.png").is_ok());
        assert!(parse_allowed_media_url(
            "https://github-production-user-asset-6210df.s3.amazonaws.com/1/shot.png"
        )
        .is_ok());
        assert!(parse_allowed_media_url(
            "https://github.com/acme/web/assets/12/aaaaaaaa-bbbb-cccc"
        )
        .is_ok());
    }

    #[test]
    fn github_pages_other_hosts_and_traversal_are_rejected() {
        assert!(parse_allowed_media_url("https://github.com/acme/web/issues/1").is_err());
        assert!(parse_allowed_media_url("https://github.com/acme/web/assets").is_err());
        assert!(parse_allowed_media_url("https://github.com/user-attachments/../login").is_err());
        assert!(parse_allowed_media_url("http://github.com/user-attachments/assets/x").is_err());
        assert!(parse_allowed_media_url("https://evil.example/shot.png").is_err());
        assert!(parse_allowed_media_url(
            "https://github.com@evil.example/user-attachments/assets/x"
        )
        .is_err());
        assert!(parse_allowed_media_url("https://127.0.0.1/shot.png").is_err());
    }

    #[test]
    fn redirects_stay_on_allowed_hosts() {
        let next = redirect_target(
            "https://github.com/user-attachments/assets/abcd",
            "https://objects.githubusercontent.com/github-production-user-asset/1",
        )
        .unwrap();
        assert_eq!(next.host, "objects.githubusercontent.com");
        assert!(redirect_target(
            "https://github.com/user-attachments/assets/abcd",
            "https://evil.example/shot.png"
        )
        .is_ok());
        assert!(!is_allowed_media_target(
            &redirect_target(
                "https://github.com/user-attachments/assets/abcd",
                "https://evil.example/shot.png"
            )
            .unwrap()
        ));
        assert!(redirect_target(
            "https://github.com/user-attachments/assets/abcd",
            "http://objects.githubusercontent.com/x"
        )
        .is_err());
    }
}
