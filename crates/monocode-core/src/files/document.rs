//! Bounded file reads and atomic editor saves, extracted from Tauri's fs service.
use super::*;
use std::io::Read;

use crate::util::limits::{HOST_PREVIEW_FILE_BYTES, HOST_TEXT_FILE_BYTES};

pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineEnding {
    #[default]
    Lf,
    Crlf,
    Cr,
}
impl LineEnding {
    /// The ending a file is written back with: CRLF if it has any, else CR
    /// if it has any.
    pub fn of(raw: &str) -> Self {
        if raw.contains("\r\n") {
            Self::Crlf
        } else if raw.contains('\r') {
            Self::Cr
        } else {
            Self::Lf
        }
    }
    /// `raw` with every line ending as `\n`, and the ending to save it with.
    pub fn split(raw: &str) -> (String, Self) {
        (raw.replace("\r\n", "\n").replace('\r', "\n"), Self::of(raw))
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
            Self::Cr => "\r",
        }
    }
    /// `text`, whose lines end in `\n`, with this ending instead.
    pub fn apply(self, text: &str) -> String {
        match self {
            Self::Lf => text.to_owned(),
            ending => text.replace('\n', ending.as_str()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TextDocument {
    pub text: String,
    pub line_ending: LineEnding,
    pub bom: bool,
    /// Original bytes are retained to detect an external edit before saving.
    pub disk: Vec<u8>,
}
#[derive(Debug)]
pub enum Document {
    Text(TextDocument),
    Image {
        bytes: Vec<u8>,
        format: &'static str,
        width: u32,
        height: u32,
        original_size: usize,
    },
    Video {
        size: u64,
        modified: Option<std::time::SystemTime>,
        /// Remote videos are downloaded within the host preview limit and
        /// kept alive only while the native player needs their local bytes.
        source: Option<std::sync::Arc<TemporaryMedia>>,
    },
    /// PDFs are rendered by the platform from disk, so only the stamp used
    /// to notice a rebuild is read here.
    Pdf {
        size: u64,
        modified: Option<std::time::SystemTime>,
        /// Remote PDFs are copied locally within the host preview limit.
        source: Option<std::sync::Arc<TemporaryMedia>>,
    },
    Unsupported(String),
}

#[derive(Debug)]
pub struct TemporaryMedia {
    path: PathBuf,
}
impl TemporaryMedia {
    pub fn path(&self) -> &Path {
        &self.path
    }
}
impl Drop for TemporaryMedia {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Resolve an editor link against its workspace without touching disk.
pub fn resolve_path(path: &Path, cwd: &Path) -> PathBuf {
    if super::remote::is_remote(path) {
        return path.to_path_buf();
    }
    if super::remote::is_remote(cwd) {
        if let Some(remote) = crate::util::paths::parse_remote_path(&cwd.to_string_lossy()) {
            let path = path.to_string_lossy();
            let host = if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
                path.into_owned()
            } else {
                crate::util::paths::join_path(&remote.host_path, &path)
            };
            return PathBuf::from(crate::util::paths::remote_path(
                &remote.environment_id,
                &host,
            ));
        }
    }
    let path = expand_home(path);
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    let mut clean = PathBuf::new();
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            clean.pop();
        } else if component != std::path::Component::CurDir {
            clean.push(component);
        }
    }
    clean
}

pub fn read_document(path: &Path) -> Result<Document, String> {
    if super::remote::is_remote(path) {
        return read_remote_document(path, None, &super::remote::run_remote_command)
            .map(|document| document.expect("a document with nothing shown"));
    }
    read_local_document(path)
}

/// Reads `path` again for a poll, given the modification time of the version
/// on screen. A remote PDF or video the host still reports at that time is
/// not downloaded again (`None`). Local media are only stat'ed anyway, and
/// any other file has to be read to be compared.
pub fn read_document_if_changed(
    path: &Path,
    shown: Option<SystemTime>,
) -> Result<Option<Document>, String> {
    if super::remote::is_remote(path) {
        return read_remote_document(path, shown, &super::remote::run_remote_command);
    }
    read_local_document(path).map(Some)
}

type RemoteRunner<'a> = dyn Fn(&str, serde_json::Value) -> Result<serde_json::Value, String> + 'a;

fn remote<T: serde::de::DeserializeOwned>(
    run: &RemoteRunner<'_>,
    command: &str,
    args: serde_json::Value,
) -> Result<T, String> {
    serde_json::from_value(run(command, args)?)
        .map_err(|error| format!("Invalid remote workspace response: {error}"))
}

fn read_remote_document(
    path: &Path,
    shown: Option<SystemTime>,
    run: &RemoteRunner<'_>,
) -> Result<Option<Document>, String> {
    let media = is_video_path(path) || is_pdf_path(path);
    let modified = if media {
        let modified = remote_modified(path, run)?;
        if shown.is_some() && modified == shown {
            return Ok(None);
        }
        Some(modified)
    } else {
        None
    };
    let bytes = read_remote_bytes(path, run)?;
    let pdf = is_pdf_path(path) || bytes.starts_with(PDF_MAGIC);
    if !media && !pdf {
        return document_from_bytes(path, bytes, HOST_TEXT_FILE_BYTES).map(Some);
    }
    let modified = match modified {
        Some(modified) => modified,
        None => remote_modified(path, run)?,
    };
    let source = std::sync::Arc::new(temporary_media(&bytes, pdf, path)?);
    let size = bytes.len() as u64;
    Ok(Some(if pdf {
        Document::Pdf {
            size,
            modified,
            source: Some(source),
        }
    } else {
        Document::Video {
            size,
            modified,
            source: Some(source),
        }
    }))
}

fn remote_modified(path: &Path, run: &RemoteRunner<'_>) -> Result<Option<SystemTime>, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Modified {
        mtime_ms: Option<u64>,
    }
    let stats: Vec<Modified> = remote(run, "stat_files", serde_json::json!({"paths":[path]}))?;
    Ok(stats
        .first()
        .and_then(|info| info.mtime_ms)
        .and_then(|millis| UNIX_EPOCH.checked_add(std::time::Duration::from_millis(millis))))
}

/// A private local copy of downloaded media, for the platform player.
fn temporary_media(bytes: &[u8], pdf: bool, path: &Path) -> Result<TemporaryMedia, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let extension = if pdf {
        "pdf"
    } else {
        path.extension()
            .and_then(|value| value.to_str())
            .unwrap_or("video")
    };
    let temporary = std::env::temp_dir().join(format!(
        "monocode-{}-{}-{stamp}.{extension}",
        if pdf { "pdf" } else { "video" },
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| error.to_string())?;
    let source = TemporaryMedia { path: temporary };
    file.write_all(bytes).map_err(|error| error.to_string())?;
    Ok(source)
}

fn read_local_document(path: &Path) -> Result<Document, String> {
    let path = expand_home(path);
    let file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("Not a regular file".into());
    }
    if is_video_path(&path) {
        return Ok(Document::Video {
            size: meta.len(),
            modified: meta.modified().ok(),
            source: None,
        });
    }
    if is_pdf_path(&path) {
        return Ok(Document::Pdf {
            size: meta.len(),
            modified: meta.modified().ok(),
            source: None,
        });
    }
    if meta.len() > MAX_PREVIEW_BYTES {
        return Ok(Document::Unsupported(
            "File is too large to preview (maximum 32 MB).".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PREVIEW_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_PREVIEW_BYTES {
        return Ok(Document::Unsupported(
            "File is too large to preview (maximum 32 MB).".into(),
        ));
    }
    if bytes.starts_with(PDF_MAGIC) {
        return Ok(Document::Pdf {
            size: meta.len(),
            modified: meta.modified().ok(),
            source: None,
        });
    }
    document_from_bytes(&path, bytes, MAX_TEXT_BYTES)
}

fn read_remote_bytes(path: &Path, run: &RemoteRunner<'_>) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let encoded: String = remote(run, "read_binary_file", serde_json::json!({"path":path}))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| format!("Invalid remote file content: {error}"))?;
    if bytes.len() > HOST_PREVIEW_FILE_BYTES {
        return Err(format!(
            "File is too large to preview (maximum {} MB).",
            HOST_PREVIEW_FILE_BYTES / 1024 / 1024
        ));
    }
    Ok(bytes)
}

fn document_from_bytes(
    path: &Path,
    bytes: Vec<u8>,
    max_text_bytes: usize,
) -> Result<Document, String> {
    let format = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("webp")
    } else if bytes.starts_with(b"\x00\x00\x01\x00") {
        Some("ico")
    } else if bytes.get(4..8) == Some(b"ftyp")
        && matches!(bytes.get(8..12), Some(b"avif" | b"avis"))
    {
        Some("avif")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else {
        None
    };
    if let Some(format) = format {
        let (width, height) = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()
            .and_then(|r| r.into_dimensions().ok())
            .unwrap_or((0, 0));
        if (width == 0 || height == 0) && format != "avif" {
            return Ok(Document::Unsupported("Not a readable image.".into()));
        }
        return Ok(Document::Image {
            original_size: bytes.len(),
            bytes,
            format,
            width,
            height,
        });
    }
    if path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp" | "ico"
            )
        })
    {
        return Ok(Document::Unsupported("Not a readable image.".into()));
    }
    if bytes.len() > max_text_bytes {
        return Ok(Document::Unsupported(format!(
            "File is too large to edit (maximum {} MB).",
            max_text_bytes / 1024 / 1024
        )));
    }
    if bytes.contains(&0) {
        return Ok(Document::Unsupported(
            "Binary files cannot be edited.".into(),
        ));
    }
    let bom = bytes.starts_with(b"\xef\xbb\xbf");
    let Ok(raw) = std::str::from_utf8(if bom { &bytes[3..] } else { &bytes }) else {
        return Ok(Document::Unsupported("This file is not UTF-8 text.".into()));
    };
    let (text, line_ending) = LineEnding::split(raw);
    if text.lines().any(|line| line.len() > MAX_LINE_BYTES) {
        return Ok(Document::Unsupported(
            "This file contains lines too long to edit (maximum 16 KB per line).".into(),
        ));
    }
    Ok(Document::Text(TextDocument {
        text,
        line_ending,
        bom,
        disk: bytes,
    }))
}

const PDF_MAGIC: &[u8] = b"%PDF-";

pub fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4"
                    | "m4v"
                    | "mov"
                    | "webm"
                    | "ogv"
                    | "avi"
                    | "mkv"
                    | "mpg"
                    | "mpeg"
                    | "3gp"
                    | "3g2"
            )
        })
}

impl TextDocument {
    pub fn encode(&self, text: &str) -> Vec<u8> {
        let mut out = if self.bom {
            vec![0xef, 0xbb, 0xbf]
        } else {
            Vec::new()
        };
        out.extend_from_slice(self.line_ending.apply(text).as_bytes());
        out
    }
}

/// Preserve permissions and symlinks, and refuse to overwrite a changed file.
pub fn save_document(path: &Path, document: &TextDocument, text: &str) -> Result<Vec<u8>, String> {
    if text.len() > MAX_TEXT_BYTES || text.split('\n').any(|line| line.len() > MAX_LINE_BYTES) {
        return Err("Text exceeds the editor size limit.".into());
    }
    if super::remote::is_remote(path) {
        if read_remote_bytes(path, &super::remote::run_remote_command)? != document.disk {
            return Err("The file changed on disk. Reload it before saving your edits.".into());
        }
        let bytes = document.encode(text);
        let content = std::str::from_utf8(&bytes).map_err(|_| "File is not valid UTF-8.")?;
        super::remote::command::<()>(
            "write_text_file",
            serde_json::json!({"path":path,"content":content}),
        )?;
        return Ok(bytes);
    }
    let destination = std::fs::canonicalize(expand_home(path)).map_err(|e| e.to_string())?;
    if !matches_disk(&destination, &document.disk)? {
        return Err("The file changed on disk. Reload it before saving your edits.".into());
    }
    let bytes = document.encode(text);
    let mut staged = crate::util::fsx::Staged::beside(&destination).map_err(|e| e.to_string())?;
    staged.file().write_all(&bytes).map_err(|e| e.to_string())?;
    let permissions = std::fs::metadata(&destination)
        .map_err(|e| e.to_string())?
        .permissions();
    std::fs::set_permissions(staged.path(), permissions).map_err(|e| e.to_string())?;
    // Check again after writing, so an edit during the save is also caught.
    if !matches_disk(&destination, &document.disk)? {
        return Err("The file changed on disk. Reload it before saving your edits.".into());
    }
    staged.commit().map_err(|e| e.to_string())?;
    Ok(bytes)
}

fn matches_disk(path: &Path, expected: &[u8]) -> Result<bool, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if file.metadata().map_err(|e| e.to_string())?.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut bytes = Vec::with_capacity(expected.len());
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes == expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_links_resolve_inside_the_host_and_text_keeps_host_limits() {
        let cwd = Path::new("remote://linux/home/code");
        assert_eq!(
            resolve_path(Path::new("../file.rs"), cwd),
            Path::new("remote://linux/home/file.rs")
        );
        assert_eq!(
            resolve_path(Path::new("/etc/file.rs"), cwd),
            Path::new("remote://linux/etc/file.rs")
        );
        assert_eq!(
            resolve_path(Path::new("remote://other/code/file.rs"), cwd),
            Path::new("remote://other/code/file.rs")
        );
        assert!(matches!(
            document_from_bytes(cwd, vec![b'a'; 1024 * 1024 + 1], 1024 * 1024).unwrap(),
            Document::Unsupported(_)
        ));
        let Document::Text(document) = document_from_bytes(
            Path::new("remote://linux/home/code/a.txt"),
            b"\xef\xbb\xbfa\r\n".to_vec(),
            1024 * 1024,
        )
        .unwrap() else {
            panic!("expected text")
        };
        assert_eq!(document.encode("changed\n"), b"\xef\xbb\xbfchanged\r\n");
    }
    #[test]
    fn atomic_saves_preserve_crlf_bom_permissions_and_reject_external_changes() {
        let root = std::env::temp_dir().join(format!("monocode-document-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("source.rs");
        std::fs::write(&path, b"\xef\xbb\xbffn main() {}\r\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let Document::Text(mut doc) = read_document(&path).unwrap() else {
            panic!()
        };
        assert_eq!(doc.text, "fn main() {}\n");
        doc.disk = save_document(&path, &doc, "// 🙂\n").unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "\u{feff}// 🙂\r\n".as_bytes()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        std::fs::write(&path, "external").unwrap();
        assert!(save_document(&path, &doc, "draft")
            .unwrap_err()
            .contains("changed on disk"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn editor_saves_keep_each_line_ending_convention() {
        let path =
            std::env::temp_dir().join(format!("monocode-line-endings-{}.txt", std::process::id()));
        for eol in ["\n", "\r\n", "\r"] {
            std::fs::write(&path, format!("first{eol}second{eol}")).unwrap();
            let Document::Text(doc) = read_document(&path).unwrap() else {
                panic!("text document")
            };
            assert_eq!(doc.text, "first\nsecond\n");
            save_document(&path, &doc, "🙂\nchanged\n").unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("🙂{eol}changed{eol}")
            );
        }
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn pdfs_are_previewed_by_extension_or_signature() {
        let root = std::env::temp_dir().join(format!("monocode-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let named = root.join("paper.PDF");
        std::fs::write(&named, b"not even a pdf yet").unwrap();
        let Document::Pdf { size, source, .. } = read_document(&named).unwrap() else {
            panic!("expected a PDF by extension")
        };
        assert_eq!(size, 18);
        assert!(source.is_none());
        let unnamed = root.join("output");
        std::fs::write(&unnamed, b"%PDF-1.7\n\0binary").unwrap();
        assert!(matches!(
            read_document(&unnamed).unwrap(),
            Document::Pdf { .. }
        ));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn a_remote_pdf_or_video_is_downloaded_again_only_when_the_host_reports_a_new_time() {
        use base64::Engine;
        use std::cell::{Cell, RefCell};
        let mtime = Cell::new(1_000u64);
        let commands = RefCell::new(Vec::new());
        let run = |command: &str, args: serde_json::Value| {
            commands.borrow_mut().push(command.to_owned());
            let text = args["path"].as_str().is_some_and(|p| p.ends_with(".txt"));
            let bytes: &[u8] = if text { b"notes\n" } else { b"%PDF-1.4\n" };
            Ok(match command {
                "stat_files" => serde_json::json!([{"path": "", "mtimeMs": mtime.get()}]),
                "read_binary_file" => {
                    serde_json::json!(base64::engine::general_purpose::STANDARD.encode(bytes))
                }
                _ => unreachable!("{command}"),
            })
        };
        let path = Path::new("remote://linux/home/paper.pdf");
        let Some(Document::Pdf {
            modified, source, ..
        }) = read_remote_document(path, None, &run).unwrap()
        else {
            panic!("expected a PDF")
        };
        let shown = modified.unwrap();
        assert!(source.unwrap().path().exists());
        assert_eq!(*commands.borrow(), ["stat_files", "read_binary_file"]);
        commands.borrow_mut().clear();
        assert!(read_remote_document(path, Some(shown), &run)
            .unwrap()
            .is_none());
        assert_eq!(*commands.borrow(), ["stat_files"]);
        commands.borrow_mut().clear();
        mtime.set(2_000);
        assert!(matches!(
            read_remote_document(path, Some(shown), &run).unwrap(),
            Some(Document::Pdf { .. })
        ));
        assert_eq!(*commands.borrow(), ["stat_files", "read_binary_file"]);
        commands.borrow_mut().clear();
        let text = Path::new("remote://linux/home/notes.txt");
        assert!(matches!(
            read_remote_document(text, Some(shown), &run).unwrap(),
            Some(Document::Text(_))
        ));
        assert_eq!(*commands.borrow(), ["read_binary_file"]);
    }
    #[test]
    fn one_line_ending_is_detected_and_written_back() {
        assert_eq!(
            LineEnding::split("a\r\nb\rc\n"),
            ("a\nb\nc\n".to_owned(), LineEnding::Crlf)
        );
        assert_eq!(LineEnding::of("a\rb"), LineEnding::Cr);
        assert_eq!(LineEnding::of("a\nb"), LineEnding::Lf);
        assert_eq!(LineEnding::Cr.apply("a\nb\n"), "a\rb\r");
    }
    #[test]
    fn binary_invalid_utf8_and_long_lines_are_explicit() {
        let path =
            std::env::temp_dir().join(format!("monocode-document-types-{}", std::process::id()));
        for bytes in [
            vec![0],
            vec![0xff],
            vec![b'x'; MAX_LINE_BYTES + 1],
            vec![b'x'; MAX_TEXT_BYTES + 1],
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert!(matches!(
                read_document(&path).unwrap(),
                Document::Unsupported(_)
            ));
        }
        std::fs::write(&path, b"").unwrap();
        assert!(matches!(read_document(&path).unwrap(), Document::Text(_)));
        std::fs::remove_file(path).unwrap();
    }
}
