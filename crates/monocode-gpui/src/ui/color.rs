//! Semantic colours: one value per role, so a status reads the same on every
//! surface.
use crate::theme;
use gpui::{Hsla, rgb};

pub(crate) const DANGER: u32 = 0xf87171;
pub(crate) const WARNING: u32 = 0xfbbf24;
pub(crate) const SUCCESS: u32 = 0x34d399;
pub(crate) const INFO: u32 = 0x00bcff;

/// `hex` at `alpha`.
pub(crate) fn tinted(hex: u32, alpha: f32) -> Hsla {
    let mut color: Hsla = rgb(hex).into();
    color.a = alpha;
    color
}
pub(crate) fn danger(alpha: f32) -> Hsla {
    tinted(DANGER, alpha)
}
pub(crate) fn warning(alpha: f32) -> Hsla {
    tinted(WARNING, alpha)
}
pub(crate) fn success(alpha: f32) -> Hsla {
    tinted(SUCCESS, alpha)
}
/// The theme's accent at `alpha`.
pub(crate) fn accent(alpha: f32) -> Hsla {
    let mut color = theme::accent_color();
    color.a = alpha;
    color
}
