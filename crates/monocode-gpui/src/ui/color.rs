//! Semantic colours: one value per role, so a status reads the same on every
//! surface.
use crate::theme;
use gpui::{Hsla, rgb};

pub(crate) const DANGER: u32 = 0xf87171;
pub(crate) const WARNING: u32 = 0xfbbf24;
pub(crate) const SUCCESS: u32 = 0x34d399;
pub(crate) const INFO: u32 = 0x00bcff;
/// Tailwind sky-300, the hover colour of a file link.
pub(crate) const LINK_HOVER: u32 = 0x7dd3fc;
/// Tailwind teal-400, the check on a finished session.
pub(crate) const DONE: u32 = 0x2dd4bf;
/// The working spinner's slate, peach and pink, top row to bottom, which also
/// tint the ink field.
pub(crate) const WORKING_INK: [u32; 3] = [0x6f84a3, 0xe8b583, 0xe47fa6];
/// Lighter inks for text that sits on a tinted `DANGER`, `WARNING` or
/// `SUCCESS` fill, and for small status marks.
pub(crate) const DANGER_TEXT: u32 = 0xfca5a5;
pub(crate) const WARNING_TEXT: u32 = 0xfcd34d;
pub(crate) const SUCCESS_TEXT: u32 = 0x6ee7b7;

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
