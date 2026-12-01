//! Opening a file in another app, revealing it and copying its path, as the
//! editor offers them for a file it cannot show. Only a local file can be
//! opened or revealed.
use super::*;
use gpui::{ClipboardItem, Div, Stateful};

pub(super) fn button(id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(|| id.into())
        .role(Role::Button)
        .aria_label(label)
        .px_3()
        .py_1()
        .rounded_md()
        .child(label)
}

pub(super) fn is_local(path: &str) -> bool {
    !monocode_core::files::remote::is_remote(std::path::Path::new(path))
}

/// Every byte outside the unreserved set and `/` is percent-encoded, so
/// non-ASCII names and `#`, `?` or `%` in them survive as part of the path.
fn file_url(path: &str) -> Option<String> {
    if !is_local(path) {
        return None;
    }
    let mut url = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(url)
}

pub(super) fn open_externally(path: &str, cx: &App) {
    if let Some(url) = file_url(path) {
        cx.open_url(&url);
    }
}

/// Shows `path` in the platform's file manager. Every reveal in the app
/// goes through here, so each gets the same checks and the same behaviour.
pub(crate) fn reveal(path: &std::path::Path, cx: &App) -> Task<Result<(), String>> {
    let path = path.to_path_buf();
    cx.background_executor()
        .spawn(async move { monocode_core::files::reveal_path(&path) })
}

pub(super) fn copy_path_button(id: &'static str, path: String) -> Stateful<Div> {
    button(id, "Copy path")
        .bg(content(0.1))
        .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(path.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_urls_encode_every_reserved_or_non_ascii_byte() {
        assert_eq!(
            file_url("/tmp/é #1/a?b%c[d].txt").as_deref(),
            Some("file:///tmp/%C3%A9%20%231/a%3Fb%25c%5Bd%5D.txt")
        );
        assert_eq!(file_url("remote://env-1/home/a.txt"), None);
    }

    #[gpui::test]
    fn open_externally_passes_the_encoded_url(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| open_externally("/tmp/naïve #draft.pdf", cx));
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("file:///tmp/na%C3%AFve%20%23draft.pdf")
        );
        cx.update(|cx| open_externally("remote://env-1/home/a.pdf", cx));
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("file:///tmp/na%C3%AFve%20%23draft.pdf")
        );
    }
}
