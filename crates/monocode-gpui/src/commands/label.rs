//! How shortcuts and platform-specific command names read.
use gpui::Keystroke;

pub(crate) const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else if cfg!(target_os = "windows") {
    "Reveal in File Explorer"
} else {
    "Open Containing Folder"
};

/// `"secondary-shift-p"` as `⌘⇧P`, or `Ctrl+Shift+P` off macOS. Chords are
/// separated by a space.
pub(crate) fn keys_label(keys: &str) -> String {
    keys.split_whitespace()
        .map(|chord| match Keystroke::parse(chord) {
            Ok(keystroke) => keystroke_label(&keystroke),
            Err(_) => chord.to_uppercase(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn keystroke_label(keystroke: &Keystroke) -> String {
    render(keystroke, cfg!(target_os = "macos"))
}

/// How a keystroke reads off macOS.
#[cfg(test)]
pub(super) fn words(keystroke: &Keystroke) -> String {
    render(keystroke, false)
}

fn render(keystroke: &Keystroke, mac: bool) -> String {
    let modifiers = keystroke.modifiers;
    let mut label = String::new();
    for (on, glyph, word) in [
        (modifiers.platform, "⌘", "⌘"),
        (modifiers.control, "⌃", "Ctrl+"),
        (modifiers.alt, "⌥", "Alt+"),
        (modifiers.shift, "⇧", "Shift+"),
    ] {
        if on {
            label.push_str(if mac { glyph } else { word });
        }
    }
    label.push_str(&match keystroke.key.as_str() {
        "space" => "Space".into(),
        "tab" => "Tab".into(),
        "escape" => "Esc".into(),
        "backspace" => "⌫".into(),
        "enter" => "↩".into(),
        "up" => "↑".into(),
        "down" => "↓".into(),
        "left" => "←".into(),
        "right" => "→".into(),
        key => key.to_uppercase(),
    });
    label
}
