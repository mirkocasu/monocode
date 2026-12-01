//! App-wide preferences the Settings pages edit. The fields and defaults
//! live in `monocode_core::prefs_schema`, which the desktop import fills too.
use monocode_core::prefs_schema;
use serde::{Deserialize, Serialize};
use std::ops::{Deref, DerefMut};

pub(crate) use prefs_schema::{ModelChoice, UI_SCALE_PERCENTS};

/// The schema as a GPUI global; the orphan rule keeps `Global` off the
/// core type.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Preferences(prefs_schema::Preferences);

impl From<prefs_schema::Preferences> for Preferences {
    fn from(schema: prefs_schema::Preferences) -> Self {
        Self(schema)
    }
}

impl Deref for Preferences {
    type Target = prefs_schema::Preferences;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Preferences {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl gpui::Global for Preferences {}

impl Preferences {
    pub(crate) fn apply_workspace_theme(&mut self, id: String) {
        (
            self.theme_hue,
            self.theme_saturation,
            self.theme_dark_lightness,
        ) = super::palettes::preset_tint(&id);
        self.workspace_theme = id;
    }

    pub(crate) fn wayland_decorations(&self, compositor: &str) -> Option<gpui::WindowDecorations> {
        (compositor == "Wayland").then_some(if self.wayland_window_decorations {
            gpui::WindowDecorations::Server
        } else {
            gpui::WindowDecorations::Client
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Preferences;
    use crate::settings::PALETTES;

    #[test]
    fn decoration_requests_are_scoped_to_the_wayland_backend() {
        for enabled in [true, false] {
            let prefs = Preferences::from(monocode_core::prefs_schema::Preferences {
                wayland_window_decorations: enabled,
                ..Default::default()
            });
            for compositor in ["X11", "Headless", ""] {
                assert_eq!(prefs.wayland_decorations(compositor), None);
            }
            assert_eq!(
                prefs.wayland_decorations("Wayland"),
                Some(if enabled {
                    gpui::WindowDecorations::Server
                } else {
                    gpui::WindowDecorations::Client
                })
            );
        }
    }

    #[test]
    fn decorations_default_persist_and_restore() {
        let mut prefs: Preferences = serde_json::from_str("{}").unwrap();
        assert!(prefs.wayland_window_decorations);
        prefs.wayland_window_decorations = false;
        let saved = serde_json::to_string(&prefs).unwrap();
        let mut restored: Preferences = serde_json::from_str(&saved).unwrap();
        assert!(!restored.wayland_window_decorations);
        restored.restore_appearance();
        assert!(restored.wayland_window_decorations);
    }

    #[test]
    fn the_import_accepts_exactly_the_themes_the_palettes_define() {
        let palettes: Vec<_> = PALETTES.iter().map(|(id, ..)| *id).collect();
        assert_eq!(palettes, monocode_core::prefs_schema::WORKSPACE_THEMES);
    }
}
