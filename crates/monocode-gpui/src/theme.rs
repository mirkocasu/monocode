use crate::syntax::SyntaxKind;
use gpui::{Hsla, px, rgb, rgba};

#[path = "theme_palettes.rs"]
mod palettes;
pub(crate) use palettes::{PALETTES, palette, preset_tint};

pub(crate) const HUE_RANGE: (u32, u32) = (0, 360);
pub(crate) const SATURATION_RANGE: (u32, u32) = (0, 100);
pub(crate) const DARK_LIGHTNESS_RANGE: (u32, u32) = (0, 30);
pub(crate) const SIDEBAR_OPACITY_RANGE: (u32, u32) = (15, 100);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}
impl ThemeMode {
    pub(crate) fn parse(id: &str) -> Self {
        match id {
            "light" => Self::Light,
            "system" => Self::System,
            _ => Self::Dark,
        }
    }
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::System => "system",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DiffPalette {
    #[default]
    Default,
    Colorblind,
    HighContrast,
}
impl DiffPalette {
    pub(crate) fn parse(id: &str) -> Self {
        match id {
            "colorblind" => Self::Colorblind,
            "high-contrast" => Self::HighContrast,
            _ => Self::Default,
        }
    }
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Colorblind => "colorblind",
            Self::HighContrast => "high-contrast",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThemeInput<'a> {
    pub theme: ThemeMode,
    pub workspace_theme: &'a str,
    pub accent_color: Option<&'a str>,
    pub hue: u32,
    pub saturation: u32,
    pub dark_lightness: u32,
    pub sidebar_opacity: u32,
    pub body_glass: bool,
    pub diff_palette: DiffPalette,
}
impl Default for ThemeInput<'_> {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            workspace_theme: "default",
            accent_color: None,
            hue: 240,
            saturation: 0,
            dark_lightness: 9,
            sidebar_opacity: 85,
            body_glass: true,
            diff_palette: DiffPalette::Default,
        }
    }
}

fn clamp(value: u32, (min, max): (u32, u32)) -> u32 {
    value.clamp(min, max)
}
// Shared appearance tokens. Interaction fills use translucent content ink
// rather than opaque replacement greys.
pub(crate) const CHAT: u32 = 0x141414;
pub(crate) const TEXT: u32 = 0xebebeb;
pub(crate) const MUTED: u32 = 0x969696;
pub(crate) const ACCENT: u32 = 0x4da3f5;
pub(crate) const COLUMN: f32 = 832.;
/// The transcript's side padding inside `COLUMN`: the docked composer's
/// 10px inset, 1px border and 12px text padding, so prose lines up with the
/// composer's text as it scrolls past.
pub(crate) const COLUMN_PAD: f32 = 23.;
pub(crate) const TITLE_BAR_HEIGHT: f32 = 40.;
pub(crate) const TITLE_TAB_TEXT_SIZE: f32 = 13.;
pub(crate) const TITLE_TAB_MAX_WIDTH: f32 = 224.;
pub(crate) const PANE_HEADER_HEIGHT: f32 = 36.;
/// Every tab's plate: title, file and terminal tabs, and the new-tab button.
pub(crate) const TAB_PLATE_HEIGHT: f32 = 27.;

/// `#RRGGBB` or `RRGGBB` as a colour, tolerating surrounding spaces; anything
/// else, including shorthand and signs `from_str_radix` would let through, is
/// not a colour.
pub(crate) fn parse_hex(text: &str) -> Option<u32> {
    let text = text.trim();
    let digits = text.strip_prefix('#').unwrap_or(text);
    (digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(digits, 16).ok())
        .flatten()
}

#[derive(Clone, Copy, PartialEq)]
struct Tokens {
    light: bool,
    ink: Hsla,
    accent: Hsla,
    user_accent: Option<Hsla>,
    shell: Hsla,
    pane: Hsla,
    inset_pane: Hsla,
    syntax: [u32; 11],
    diff: [u32; 4],
    diff_strong: bool,
}
thread_local! {
    /// What views paint with: the target, or a step of the tween toward it.
    static TOKENS: std::cell::RefCell<Option<Tokens>> = const { std::cell::RefCell::new(None) };
    static TARGET: std::cell::RefCell<Option<Tokens>> = const { std::cell::RefCell::new(None) };
    static TWEEN: std::cell::Cell<Option<(Tokens, std::time::Instant)>> = const { std::cell::Cell::new(None) };
}
/// Switching to a project with other colors blends into them over this long.
const TWEEN_LENGTH: std::time::Duration = std::time::Duration::from_millis(360);

#[cfg(test)]
pub(crate) fn configure(p: &ThemeInput<'_>, system_light: bool) -> bool {
    configure_project(p, None, system_light, false)
}
/// Paint with `project`'s colors in place of the app-wide ones. With
/// `animate`, a change of colors blends from what is on screen; call again
/// each frame while [`tweening`] so the blend advances. Returns whether the
/// painted colors changed.
pub(crate) fn configure_project(
    p: &ThemeInput<'_>,
    project: Option<&monocode_core::project_appearance::ProjectTheme>,
    system_light: bool,
    animate: bool,
) -> bool {
    configure_project_at(p, project, system_light, animate, std::time::Instant::now())
}

fn configure_project_at(
    p: &ThemeInput<'_>,
    project: Option<&monocode_core::project_appearance::ProjectTheme>,
    system_light: bool,
    animate: bool,
    now: std::time::Instant,
) -> bool {
    let light = light_theme(p.theme, system_light);
    let (workspace_theme, accent_color, hue, saturation, dark_lightness) = match project {
        Some(t) => (
            t.workspace_theme.as_str(),
            t.accent_color.as_deref(),
            t.hue,
            t.saturation,
            t.dark_lightness,
        ),
        None => (
            p.workspace_theme,
            p.accent_color,
            p.hue,
            p.saturation,
            p.dark_lightness,
        ),
    };
    let palette = palette(workspace_theme, light);
    let glass = window_glass(p.theme, system_light);
    // Both layouts derive their surface roles from the same saved settings.
    let shell = gpui::hsla(
        clamp(hue, HUE_RANGE) as f32 / 360.,
        clamp(saturation, SATURATION_RANGE) as f32 / 100.,
        if light {
            0.97
        } else {
            clamp(dark_lightness, DARK_LIGHTNESS_RANGE) as f32 / 100.
        },
        if glass {
            clamp(p.sidebar_opacity, SIDEBAR_OPACITY_RANGE) as f32 / 100.
        } else {
            1.
        },
    );
    let mut pane = shell;
    pane.a = if glass && p.body_glass { 0.28 } else { 1. };
    // The window already paints its glass tint. A glass content card reveals
    // that layer directly; adding another tint would hide the desktop twice.
    // Solid content keeps its deeper dark tone or white light appearance.
    let mut inset_pane = shell;
    inset_pane.l = if light { 1. } else { shell.l * 0.45 };
    inset_pane.a = if glass && p.body_glass { 0. } else { 1. };
    let custom = accent_color.and_then(parse_hex);
    let tokens = Tokens {
        light,
        ink: rgb(palette.content).into(),
        accent: rgb(custom.unwrap_or(palette.accent)).into(),
        user_accent: custom.map(|c| rgb(c).into()),
        shell,
        pane,
        inset_pane,
        diff: diff_palette(p.diff_palette, light),
        diff_strong: p.diff_palette == DiffPalette::HighContrast,
        syntax: syntax_palette(workspace_theme, light),
    };
    if TARGET.with(|t| t.replace(Some(tokens))) != Some(tokens) {
        let shown = TOKENS.with(|t| *t.borrow());
        // A light/dark flip repaints too much at once to blend well.
        TWEEN.set(
            shown
                .filter(|shown| animate && shown.light == light)
                .map(|shown| (shown, now)),
        );
    }
    let painted = match TWEEN.get() {
        Some((from, start)) => {
            let t = (now - start).as_secs_f32() / TWEEN_LENGTH.as_secs_f32();
            if t >= 1. {
                TWEEN.set(None);
                tokens
            } else {
                // Ease out: quick to respond, gentle to settle.
                from.mix(&tokens, 1. - (1. - t).powi(3))
            }
        }
        None => tokens,
    };
    TOKENS.with(|current| current.replace(Some(painted)) != Some(painted))
}
/// Whether colors are still blending toward a project's theme.
pub(crate) fn tweening() -> bool {
    TWEEN.get().is_some()
}
impl Tokens {
    fn mix(&self, to: &Self, t: f32) -> Self {
        let color = |a: Hsla, b: Hsla| -> Hsla {
            let (a, b) = (a.to_rgb(), b.to_rgb());
            gpui::Rgba {
                r: a.r + (b.r - a.r) * t,
                g: a.g + (b.g - a.g) * t,
                b: a.b + (b.b - a.b) * t,
                a: a.a + (b.a - a.a) * t,
            }
            .into()
        };
        let hex = |a: u32, b: u32| -> u32 {
            [16, 8, 0].iter().fold(0, |out, shift| {
                let (a, b) = (((a >> shift) & 0xff) as f32, ((b >> shift) & 0xff) as f32);
                out | (((a + (b - a) * t).round() as u32) << shift)
            })
        };
        Self {
            ink: color(self.ink, to.ink),
            accent: color(self.accent, to.accent),
            // Going to or from the theme's own accent blends through it.
            user_accent: match (self.user_accent, to.user_accent) {
                (None, None) => None,
                (from, to_accent) => Some(color(
                    from.unwrap_or(self.accent),
                    to_accent.unwrap_or(to.accent),
                )),
            },
            shell: color(self.shell, to.shell),
            pane: color(self.pane, to.pane),
            inset_pane: color(self.inset_pane, to.inset_pane),
            syntax: std::array::from_fn(|i| hex(self.syntax[i], to.syntax[i])),
            diff: std::array::from_fn(|i| hex(self.diff[i], to.diff[i])),
            ..*to
        }
    }
}

/// Platforms whose compositor blurs the desktop behind the window: macOS
/// vibrancy and Windows Acrylic. Linux blur is compositor-dependent, so it
/// stays opaque rather than exposing the raw desktop.
pub(crate) const GLASS_PLATFORM: bool = cfg!(any(target_os = "macos", target_os = "windows"));
pub(crate) fn window_glass(theme: ThemeMode, system_light: bool) -> bool {
    GLASS_PLATFORM && !light_theme(theme, system_light)
}
/// Whether `theme` asks for the light theme while the OS shows `system_light`.
/// Views drawn after the shell's render read [`is_light`] instead.
pub(crate) fn light_theme(theme: ThemeMode, system_light: bool) -> bool {
    matches!(theme, ThemeMode::Light) || (matches!(theme, ThemeMode::System) && system_light)
}
/// What the compositor puts behind a window that does or doesn't paint glass.
pub(crate) fn window_backdrop(glass: bool) -> gpui::WindowBackgroundAppearance {
    if glass && GLASS_PLATFORM {
        gpui::WindowBackgroundAppearance::Blurred
    } else {
        gpui::WindowBackgroundAppearance::Opaque
    }
}
pub(crate) fn accent_color() -> Hsla {
    TOKENS.with(|t| {
        t.borrow()
            .as_ref()
            .map(|t| t.accent)
            .unwrap_or_else(|| rgb(ACCENT).into())
    })
}
pub(crate) fn content(alpha: f32) -> Hsla {
    let mut color: Hsla = TOKENS.with(|t| {
        t.borrow()
            .as_ref()
            .map(|t| t.ink)
            .unwrap_or_else(|| rgb(TEXT).into())
    });
    color.a = alpha;
    color
}

/// `[data-composer-box]::before` uses content ink at 3% over its backdrop.
/// Light mode instead gives the box the solid `background-base` surface.
pub(crate) fn composer_fill() -> Hsla {
    let light = TOKENS.with(|tokens| tokens.borrow().as_ref().is_some_and(|t| t.light));
    if light {
        let mut background = shell_fill();
        background.a = 1.;
        background
    } else {
        content(0.03)
    }
}

/// The inset composer's frost; the solid light surface has no backdrop blur.
pub(crate) fn composer_blur() -> f32 {
    let light = TOKENS.with(|tokens| tokens.borrow().as_ref().is_some_and(|t| t.light));
    if light { 0. } else { 24. }
}

/// The accent picked in Settings; `None` keeps the theme's neutral ink.
fn user_accent() -> Option<Hsla> {
    TOKENS.with(|t| t.borrow().as_ref().and_then(|t| t.user_accent))
}
/// `var(--user-accent-color, var(--color-accent))`.
pub(crate) fn picked_accent() -> Hsla {
    user_accent().unwrap_or_else(accent_color)
}
/// `.user-message-bubble`: a picked accent tints sent messages at 24%.
pub(crate) fn user_bubble_fill() -> Hsla {
    user_accent().map_or(content(0.1), |a| a.opacity(0.24))
}
/// `.user-message-bubble[data-draft]`: an 8% wash inside a 38% dashed edge.
pub(crate) fn draft_bubble_fill() -> Hsla {
    user_accent().map_or(content(0.04), |a| a.opacity(0.08))
}
pub(crate) fn draft_bubble_edge() -> Hsla {
    user_accent().map_or(content(0.3), |a| a.opacity(0.38))
}
/// `.primary-action` under `has-user-accent`: the accent, with black or white
/// ink by its relative luminance; `None` keeps the default solid button.
pub(crate) fn primary_action(enabled: bool) -> Option<(Hsla, Hsla)> {
    let accent = user_accent()?;
    if !enabled {
        return Some((accent.opacity(0.28), content(0.35)));
    }
    let rgba = accent.to_rgb();
    let linear = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(rgba.r) + 0.7152 * linear(rgba.g) + 0.0722 * linear(rgba.b);
    Some((
        accent,
        if luminance > 0.179 {
            black(1.)
        } else {
            white(1.)
        },
    ))
}

/// Selected text is tinted with the accent; light surfaces get a paler wash
/// so dark ink stays readable on top.
pub(crate) fn text_selection() -> Hsla {
    accent_color().opacity(if is_light() { 0.2 } else { 0.35 })
}

/// Light mode lifts the solid composer off the matching page with a soft
/// two-layer drop; dark mode's frosted box needs no shadow.
pub(crate) fn composer_shadow() -> Vec<gpui::BoxShadow> {
    if !is_light() {
        return Vec::new();
    }
    vec![
        gpui::BoxShadow::new(px(0.), px(1.), black(0.04)).blur_radius(px(2.)),
        gpui::BoxShadow::new(px(0.), px(6.), black(0.07))
            .blur_radius(px(20.))
            .spread_radius(px(-4.)),
    ]
}

/// Light themes paint floating surfaces opaque instead of frosting them.
pub(crate) fn is_light() -> bool {
    TOKENS.with(|tokens| tokens.borrow().as_ref().is_some_and(|t| t.light))
}
/// The opaque card behind popovers and modals in light themes, and wherever
/// the renderer has no backdrop blur.
pub(crate) fn floating_fill() -> Hsla {
    let mut fill = if is_light() {
        inset_pane_fill()
    } else {
        pane_fill()
    };
    if is_light() {
        fill.l = fill.l.max(0.995);
    }
    fill.a = 1.;
    fill
}

pub(crate) fn composer_border(focused: bool) -> Hsla {
    content(if focused { 0.2 } else { 0.1 })
}

pub(crate) fn title_tab_fill(selected: bool, hovered: bool) -> Hsla {
    content(if selected {
        0.1
    } else if hovered {
        0.07
    } else {
        0.04
    })
}

pub(crate) fn shell_fill() -> Hsla {
    if let Some(fill) = TOKENS.with(|t| t.borrow().as_ref().map(|t| t.shell)) {
        return fill;
    }
    if GLASS_PLATFORM {
        // #0d0d0d at 80%, with the stylesheet's #ebebeb 5% wash above it.
        rgba(0x1b1b1bcf).into()
    } else {
        rgb(0x181818).into()
    }
}
pub(crate) fn pane_fill() -> Hsla {
    if let Some(fill) = TOKENS.with(|t| t.borrow().as_ref().map(|t| t.pane)) {
        return fill;
    }
    if GLASS_PLATFORM {
        rgba(0x06060666).into()
    } else {
        rgb(CHAT).into()
    }
}
/// `--color-background-base`: the theme's opaque surface, also the ink on
/// solid `bg-content` buttons.
pub(crate) fn background_base() -> Hsla {
    let mut base = shell_fill();
    base.a = 1.;
    base
}
/// `--zen-rail`: ink 14% over the opaque base, the tree rails under tool
/// phases and orchestrator/operator rows. Opaque, so the curve and spine
/// overlapping where they meet don't stack into a brighter pixel.
pub(crate) fn rail_color() -> Hsla {
    let (base, ink) = (background_base().to_rgb(), content(1.).to_rgb());
    let mix = |b: f32, i: f32| b + (i - b) * 0.14;
    gpui::Rgba {
        r: mix(base.r, ink.r),
        g: mix(base.g, ink.g),
        b: mix(base.b, ink.b),
        a: 1.,
    }
    .into()
}
/// Apply to surrounding chrome, leaving the content on the window's glass.
pub(crate) fn inset_chrome_wash() -> Hsla {
    content(0.05)
}
pub(crate) fn inset_pane_fill() -> Hsla {
    TOKENS
        .with(|tokens| tokens.borrow().as_ref().map(|t| t.inset_pane))
        .unwrap_or_else(pane_fill)
}

// `.primary-action` paints with literal white and black, not theme ink.
pub(crate) fn white(alpha: f32) -> Hsla {
    gpui::hsla(0., 0., 1., alpha)
}
pub(crate) fn black(alpha: f32) -> Hsla {
    gpui::hsla(0., 0., 0., alpha)
}

/// The editor colors of every workspace preset, by preset id, mode and key.
fn editor_palettes() -> &'static serde_json::Value {
    static PALETTES: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
    PALETTES.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/editor-palettes.json"))
            .expect("bundled editor palettes")
    })
}
fn syntax_palette(theme: &str, light: bool) -> [u32; 11] {
    let palettes = editor_palettes();
    let palette = palettes.get(theme).unwrap_or(&palettes["default"]);
    let palette = &palette[if light { "light" } else { "dark" }];
    SyntaxKind::PAINTED.map(|kind| {
        palette[kind.key()]
            .as_str()
            .and_then(parse_hex)
            .unwrap_or(0xebebeb)
    })
}
/// The colour of a syntax kind in the theme on screen; plain code is the ink.
pub(crate) fn syntax_color(kind: SyntaxKind) -> Hsla {
    let Some(index) = kind.painted() else {
        return content(1.);
    };
    let color = TOKENS
        .with(|t| t.borrow().as_ref().map(|t| t.syntax[index]))
        .unwrap_or_else(|| default_dark_syntax()[index]);
    rgb(color).into()
}
fn default_dark_syntax() -> &'static [u32; 11] {
    static PALETTE: std::sync::OnceLock<[u32; 11]> = std::sync::OnceLock::new();
    PALETTE.get_or_init(|| syntax_palette("default", false))
}
/// A kind's colour in the default dark palette, for surfaces that colour code
/// away from the main thread and its theme, such as the phone's viewer.
pub(crate) fn default_dark_syntax_rgb(kind: SyntaxKind) -> Option<u32> {
    Some(default_dark_syntax()[kind.painted()?])
}
/// Every kind's colour in the theme on screen, to tell when painted lines
/// that cached them have gone stale.
pub(crate) fn syntax_colors() -> [Hsla; 11] {
    SyntaxKind::PAINTED.map(syntax_color)
}

fn diff_palette(palette: DiffPalette, light: bool) -> [u32; 4] {
    match (palette, light) {
        (DiffPalette::Colorblind, false) => [0x388bfd, 0xdb6d28, 0x79c0ff, 0xffa657],
        (DiffPalette::Colorblind, true) => [0x0969da, 0xbc4c00, 0x0550ae, 0x953800],
        (DiffPalette::HighContrast, false) => [0x58a6ff, 0xf0883e, 0xcae8ff, 0xffdfb6],
        (DiffPalette::HighContrast, true) => [0x0550ae, 0x953800, 0x032563, 0x471700],
        (DiffPalette::Default, true) => [0x10b981, 0xf43f5e, 0x047857, 0xbe123c],
        (DiffPalette::Default, false) => [0x10b981, 0xf43f5e, 0x6ee7b7, 0xfda4af],
    }
}
pub(crate) fn diff_foreground(add: bool) -> Hsla {
    let index = if add { 2 } else { 3 };
    let color = TOKENS
        .with(|t| t.borrow().as_ref().map(|t| t.diff[index]))
        .unwrap_or_else(|| diff_palette(DiffPalette::Default, false)[index]);
    rgb(color).into()
}
/// The solid added and deleted colours: gutter marks and the scrollbar's
/// overview, which follow the diff palette like every other diff surface.
pub(crate) fn diff_markers() -> (u32, u32) {
    TOKENS
        .with(|t| t.borrow().as_ref().map(|t| (t.diff[0], t.diff[1])))
        .unwrap_or_else(|| {
            let palette = diff_palette(DiffPalette::Default, false);
            (palette[0], palette[1])
        })
}
pub(crate) fn diff_background(add: bool, gutter: bool) -> Hsla {
    let index = if add { 0 } else { 1 };
    let (color, strong) = TOKENS
        .with(|t| t.borrow().as_ref().map(|t| (t.diff[index], t.diff_strong)))
        .unwrap_or((diff_palette(DiffPalette::Default, false)[index], false));
    let mut color: Hsla = rgb(color).into();
    color.a = match (gutter, strong) {
        (true, true) => 0.45,
        (true, false) => 0.25,
        (false, true) => 0.28,
        _ => 0.15,
    };
    color
}

#[cfg(test)]
mod composer_tests {
    use super::*;

    #[test]
    fn every_preset_has_every_editor_color() {
        for &(id, ..) in PALETTES {
            for mode in ["dark", "light"] {
                for key in SyntaxKind::PAINTED.map(SyntaxKind::key) {
                    let color = editor_palettes()[id][mode][key].as_str();
                    assert!(
                        color.is_some_and(|c| c.len() == 7
                            && c.starts_with('#')
                            && u32::from_str_radix(&c[1..], 16).is_ok()),
                        "{id} {mode} {key}: {color:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn composer_surface_matches_react_dark_ink_and_solid_light_background() {
        struct Restore(Option<Tokens>);
        impl Drop for Restore {
            fn drop(&mut self) {
                TOKENS.with(|tokens| *tokens.borrow_mut() = self.0);
            }
        }
        let _restore = Restore(TOKENS.with(|tokens| *tokens.borrow()));
        let mut input = ThemeInput::default();
        configure(&input, false);
        assert_eq!(composer_fill(), content(0.03));
        assert_eq!(composer_blur(), 24.);
        assert_eq!(composer_border(false), content(0.1));
        assert_eq!(composer_border(true), content(0.2));

        input.theme = ThemeMode::Light;
        input.hue = 180;
        input.saturation = 20;
        configure(&input, false);
        assert_eq!(composer_fill(), gpui::hsla(0.5, 0.2, 0.97, 1.));
        assert_eq!(composer_blur(), 0.);
        assert_eq!(composer_border(false), content(0.1));
        assert_eq!(composer_border(true), content(0.2));
    }

    #[test]
    fn diff_colours_follow_the_chosen_palette_and_theme() {
        let mut input = ThemeInput::default();
        configure(&input, false);
        let green = diff_foreground(true);
        assert_eq!(diff_markers(), (0x10b981, 0xf43f5e));

        input.diff_palette = DiffPalette::Colorblind;
        configure(&input, false);
        assert_eq!(diff_markers(), (0x388bfd, 0xdb6d28));
        assert_ne!(diff_foreground(true), green);

        input.theme = ThemeMode::Light;
        configure(&input, false);
        assert_eq!(diff_markers(), (0x0969da, 0xbc4c00));
    }

    #[test]
    fn one_hex_parser_takes_an_optional_hash_and_exactly_six_digits() {
        assert_eq!(parse_hex("#3b82f6"), Some(0x3b82f6));
        assert_eq!(parse_hex("3B82F6"), Some(0x3b82f6));
        assert_eq!(parse_hex("  #3b82f6 "), Some(0x3b82f6));
        for bad in [
            "", "#", "#fff", "3b82f", "3b82f67", "1234567", "+3b82f6", "#3b82g6",
        ] {
            assert_eq!(parse_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_seven_digit_accent_is_ignored_instead_of_painting_garbage() {
        let mut input = ThemeInput::default();
        configure(&input, false);
        let default = accent_color();
        input.accent_color = Some("1234567");
        configure(&input, false);
        assert_eq!(accent_color(), default);
        input.accent_color = Some("3b82f6");
        configure(&input, false);
        assert_eq!(accent_color(), rgb(0x3b82f6).into());
    }

    #[test]
    fn project_colors_replace_the_app_colors_and_blend_in() {
        let input = ThemeInput::default();
        configure(&input, false);
        let app_accent = accent_color();
        let theme = monocode_core::project_appearance::ProjectTheme {
            accent_color: Some("#ef4444".into()),
            hue: 20,
            saturation: 40,
            ..Default::default()
        };
        let start = std::time::Instant::now();
        assert!(configure_project_at(
            &input,
            Some(&theme),
            false,
            true,
            start
        ));
        assert!(tweening());
        // The blend starts from the colors on screen.
        assert_eq!(accent_color(), app_accent);
        configure_project_at(&input, Some(&theme), false, true, start + TWEEN_LENGTH / 2);
        assert!(tweening());
        let halfway = accent_color();
        assert_ne!(halfway, app_accent);
        assert_ne!(halfway, rgb(0xef4444).into());
        configure_project_at(&input, Some(&theme), false, true, start + TWEEN_LENGTH);
        assert!(!tweening());
        assert_eq!(accent_color(), rgb(0xef4444).into());
        assert_eq!(picked_accent(), rgb(0xef4444).into());
        assert_eq!(shell_fill().h, 20. / 360.);
        // Without animation the app colors return at once.
        assert!(configure_project(&input, None, false, false));
        assert!(!tweening());
        assert_eq!(accent_color(), app_accent);
    }
}
