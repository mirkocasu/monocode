//! How each provider looks: the one table every provider mark is drawn from.
use monocode_core::provider::Kind;

pub(crate) struct Art {
    /// The mark by itself, as an asset path.
    pub icon: &'static str,
    /// Whether the mark takes the theme's ink; brand colours stay as drawn.
    pub monochrome: bool,
    pub scale: f32,
    /// The mark on a brand tile.
    pub glyph: &'static str,
    /// The brand tile's gradient, top and bottom. `None` for a multicolour
    /// logo that sits on a neutral tile.
    pub tile: Option<(u32, u32)>,
}

const fn art(
    icon: &'static str,
    monochrome: bool,
    tile: Option<(u32, u32)>,
    glyph: &'static str,
    scale: f32,
) -> Art {
    Art {
        icon,
        monochrome,
        scale,
        glyph,
        tile,
    }
}

const NEUTRAL_DARK: Option<(u32, u32)> = Some((0x343434, 0x161616));
const DIMMER_DARK: Option<(u32, u32)> = Some((0x3A3A3E, 0x1E1E22));

/// A provider id this build does not know gets its own mark, never another
/// provider's.
pub(crate) fn of(provider: &str) -> Art {
    match Kind::from_id(provider) {
        // Codex's glyph is its mark without the white disc behind it, so the
        // prompt cut out of it shows the tile's colour.
        Kind::Codex => art(
            "codex.svg",
            false,
            Some((0x7A8CFF, 0x4048FF)),
            "codex-glyph.svg",
            1.,
        ),
        Kind::Claude => art(
            "claude.svg",
            false,
            Some((0xE3876A, 0xD06A49)),
            "claude.svg",
            1.,
        ),
        Kind::Cursor => art("cursor.svg", true, NEUTRAL_DARK, "cursor.svg", 1.),
        Kind::Grok => art("grok.svg", true, NEUTRAL_DARK, "grok.svg", 1.),
        Kind::OpenCode => art(
            "opencode.svg",
            true,
            Some((0x3B3636, 0x1F1C1C)),
            "opencode.svg",
            1.,
        ),
        Kind::Antigravity => art("antigravity.svg", false, None, "antigravity.svg", 1.),
        Kind::Pi => art("pi.svg", true, NEUTRAL_DARK, "pi.svg", 1.),
        // The violet-to-pink of its mark.
        Kind::Omp => art("omp.svg", false, Some((0xC45BE0, 0x8A5CF2)), "omp.svg", 1.),
        Kind::Fx => art("fx.svg", true, NEUTRAL_DARK, "fx.svg", 1.),
        Kind::Hermes => art("hermes.svg", true, DIMMER_DARK, "hermes.svg", 0.72),
        Kind::Devin => art("devin.svg", true, DIMMER_DARK, "devin.svg", 0.88),
        Kind::Unknown => art("alert-circle", true, DIMMER_DARK, "alert-circle", 1.),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_provider_has_its_own_mark_and_an_unknown_one_is_not_codex() {
        let mut icons = std::collections::HashSet::new();
        for kind in Kind::ALL {
            assert!(icons.insert(of(kind.id()).icon), "{}", kind.id());
        }
        let unknown = of("a-provider-from-the-future");
        assert!(!icons.contains(unknown.icon));
        assert_eq!(unknown.icon, of(Kind::Unknown.id()).icon);
        assert_ne!(unknown.glyph, of("codex").glyph);
    }

    #[test]
    fn marks_are_assets_the_app_ships() {
        use gpui::AssetSource;
        for kind in Kind::ALL.into_iter().chain([Kind::Unknown]) {
            let art = of(kind.id());
            for path in [art.icon, art.glyph] {
                assert!(
                    crate::assets::Assets.load(path).unwrap().is_some(),
                    "{path} is missing"
                );
            }
        }
    }
}
