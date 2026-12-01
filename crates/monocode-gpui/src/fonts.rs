use gpui::{App, Font, FontFallbacks};
use std::sync::OnceLock;

/// GPUI resolves this family to the platform system UI font.
pub(crate) const UI: &str = ".SystemUIFont";

/// Nerd Font patched monospaces: code faces that also carry icon glyphs.
const NERD_FONTS: &[&str] = &[
    "MesloLGS NF",
    "MesloLGS Nerd Font Mono",
    "FiraCode Nerd Font Mono",
    "Hack Nerd Font Mono",
    "CaskaydiaCove Nerd Font Mono",
];
const PLAIN_MONOS: &[&str] = &[
    "JetBrains Mono",
    "Cascadia Mono",
    "Consolas",
    "DejaVu Sans Mono",
    "Ubuntu Mono",
    "Noto Sans Mono",
    "Liberation Mono",
    "Courier New",
];

/// GPUI matches family names literally outside macOS, so the CSS generic
/// `monospace` resolves to nothing there and text falls back to a
/// proportional sans. Mirror the web build's terminal stack instead.
fn mono_candidates() -> impl Iterator<Item = &'static str> {
    TERMINAL_PRIMARY
        .iter()
        .chain(NERD_FONTS)
        .chain(PLAIN_MONOS)
        .copied()
}

static MONO: OnceLock<String> = OnceLock::new();

/// The monospace family for code and the terminal.
pub(crate) fn mono() -> &'static str {
    MONO.get().map_or(
        if cfg!(target_os = "macos") {
            "Menlo"
        } else {
            "monospace"
        },
        String::as_str,
    )
}

/// The terminal's lead faces, as the web build's `--font-terminal`: a Nerd
/// Font patched JetBrains Mono keeps prompt text and icons in one face.
const TERMINAL_PRIMARY: &[&str] = &[
    "JetBrainsMono NFM",
    "JetBrainsMono Nerd Font Mono",
    "JetBrainsMono NF",
];
/// Fill the Private Use Area glyphs (powerline arrows, git and folder icons)
/// a plain monospace lacks; the system cascade never reaches them.
fn terminal_icons() -> impl Iterator<Item = &'static str> {
    ["Symbols Nerd Font Mono", "Symbols Nerd Font"]
        .iter()
        .chain(NERD_FONTS)
        .copied()
}

static TERMINAL: OnceLock<Font> = OnceLock::new();

/// The terminal's font: a Nerd Font when installed, else the code monospace,
/// with any installed Nerd Font as the fallback for icon glyphs.
pub(crate) fn terminal(cx: &App) -> Font {
    terminal_in(&TERMINAL, || cx.text_system().all_font_names())
}

fn terminal_in(cell: &OnceLock<Font>, installed: impl FnOnce() -> Vec<String>) -> Font {
    cell.get_or_init(|| terminal_font(&installed(), mono()))
        .clone()
}

fn terminal_font(installed: &[String], mono: &str) -> Font {
    let has = |name: &str| installed.iter().any(|font| font == name);
    let family = TERMINAL_PRIMARY
        .iter()
        .copied()
        .find(|name| has(name))
        .unwrap_or(mono);
    let icons: Vec<String> = terminal_icons()
        .filter(|name| has(name) && *name != family)
        .map(str::to_owned)
        .collect();
    let mut font = gpui::font(family.to_owned());
    font.fallbacks = (!icons.is_empty()).then(|| FontFallbacks::from_fonts(icons));
    font
}

/// Picks the code monospace and the terminal font. Listing the installed
/// fonts is slow, so it happens once, and off the main thread where the
/// code font does not need it first.
pub(crate) fn init(cx: &App) {
    if cfg!(target_os = "macos") {
        let text = cx.text_system().clone();
        cx.background_executor()
            .spawn(async move { terminal_in(&TERMINAL, || text.all_font_names()) })
            .detach();
        return;
    }
    let installed = cx.text_system().all_font_names();
    if let Some(family) = pick_mono(&installed, system_mono) {
        let _ = MONO.set(family);
    }
    terminal_in(&TERMINAL, || installed);
}

fn pick_mono(installed: &[String], system: impl FnOnce() -> Option<String>) -> Option<String> {
    let has = |name: &str| installed.iter().any(|font| font == name);
    mono_candidates()
        .find(|name| has(name))
        .map(str::to_owned)
        .or_else(|| system().filter(|name| has(name)))
}

/// What fontconfig maps the `monospace` alias to, as WebKitGTK does.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn system_mono() -> Option<String> {
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{family[0]}", "monospace"])
        .output()
        .ok()?;
    let name = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !name.is_empty()).then_some(name)
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn system_mono() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::{pick_mono, terminal_font, terminal_in};
    use std::sync::OnceLock;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn prefers_the_web_stack_order() {
        let installed = names(&["Ubuntu", "DejaVu Sans Mono", "JetBrainsMono Nerd Font Mono"]);
        assert_eq!(
            pick_mono(&installed, || None).as_deref(),
            Some("JetBrainsMono Nerd Font Mono")
        );
    }

    #[test]
    fn falls_back_to_the_installed_system_alias() {
        let installed = names(&["Ubuntu", "Iosevka"]);
        assert_eq!(
            pick_mono(&installed, || Some("Iosevka".into())).as_deref(),
            Some("Iosevka")
        );
        assert_eq!(pick_mono(&installed, || Some("Missing".into())), None);
    }

    #[test]
    fn a_warmed_terminal_font_does_not_list_the_fonts_again() {
        let cell = OnceLock::new();
        std::thread::scope(|scope| {
            scope.spawn(|| terminal_in(&cell, || names(&["Menlo", "JetBrainsMono NFM"])));
        });
        let font = terminal_in(&cell, || panic!("listed the installed fonts again"));
        assert_eq!(font.family.as_ref(), "JetBrainsMono NFM");
    }

    #[test]
    fn terminal_leads_with_a_nerd_font_and_falls_back_for_icons() {
        let installed = names(&["Menlo", "JetBrainsMono NFM", "Symbols Nerd Font Mono"]);
        let font = terminal_font(&installed, "Menlo");
        assert_eq!(font.family.as_ref(), "JetBrainsMono NFM");
        assert_eq!(
            font.fallbacks.unwrap().fallback_list(),
            ["Symbols Nerd Font Mono"]
        );

        let installed = names(&["Menlo", "MesloLGS NF", "Hack Nerd Font Mono"]);
        let font = terminal_font(&installed, "Menlo");
        assert_eq!(font.family.as_ref(), "Menlo");
        assert_eq!(
            font.fallbacks.unwrap().fallback_list(),
            ["MesloLGS NF", "Hack Nerd Font Mono"]
        );

        let font = terminal_font(&names(&["Menlo"]), "Menlo");
        assert_eq!(font.family.as_ref(), "Menlo");
        assert!(font.fallbacks.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_font_resolves_medium_to_its_own_face() {
        use gpui::{FontRun, FontWeight, PlatformTextSystem, font, px};
        let text = gpui_apple::AppleTextSystem::new();
        let width = |weight| {
            let mut f = font(".AppleSystemUIFont");
            f.weight = weight;
            let id = text.font_id(&f).unwrap();
            (
                id,
                text.layout_line(
                    "Search",
                    px(14.),
                    &[FontRun {
                        len: 6,
                        font_id: id,
                    }],
                )
                .width,
            )
        };
        let (regular, regular_width) = width(FontWeight::NORMAL);
        let (medium, medium_width) = width(FontWeight::MEDIUM);
        let (semibold, _) = width(FontWeight::SEMIBOLD);
        // `font-medium` labels (rail rows, search, titles) must not fall back to Regular.
        assert_ne!(medium, regular);
        assert_ne!(medium, semibold);
        assert!(medium_width > regular_width);
    }
}
