//! The colour and visibility sliders Settings, Theme Colors and Background
//! Image share: their ranges, the thumb's travel and a drag that follows the
//! pointer until the button is released.
use super::Preferences;
use crate::theme::content;
use crate::ui::AnchorSlot;
use gpui::{
    AnyElement, Bounds, Context, DispatchPhase, Div, MouseButton, MouseMoveEvent, MouseUpEvent,
    Pixels, WeakEntity, canvas, div, prelude::*, px, relative,
};
use monocode_core::project_appearance::{
    BACKGROUND_VISIBILITY_RANGE, DARK_LIGHTNESS_RANGE, HUE_RANGE, SATURATION_RANGE,
    SIDEBAR_OPACITY_RANGE,
};
use std::rc::Rc;

const THUMB: f32 = 12.;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SliderKind {
    Hue,
    Saturation,
    DarkLightness,
    SidebarOpacity,
    BackgroundEmpty,
    BackgroundSession,
}
impl SliderKind {
    pub(super) fn id(self) -> &'static str {
        match self {
            SliderKind::Hue => "hue",
            SliderKind::Saturation => "saturation",
            SliderKind::DarkLightness => "dark-lightness",
            SliderKind::SidebarOpacity => "sidebar-opacity",
            SliderKind::BackgroundEmpty => "background-empty",
            SliderKind::BackgroundSession => "background-session",
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            SliderKind::Hue => "Hue",
            SliderKind::Saturation => "Saturation",
            SliderKind::DarkLightness => "Dark-mode lightness",
            SliderKind::SidebarOpacity => "Sidebar opacity",
            SliderKind::BackgroundEmpty => "Empty chat background visibility",
            SliderKind::BackgroundSession => "Session background visibility",
        }
    }
    pub(crate) fn range(self) -> (u32, u32) {
        match self {
            SliderKind::Hue => HUE_RANGE,
            SliderKind::Saturation => SATURATION_RANGE,
            SliderKind::DarkLightness => DARK_LIGHTNESS_RANGE,
            SliderKind::SidebarOpacity => SIDEBAR_OPACITY_RANGE,
            SliderKind::BackgroundEmpty | SliderKind::BackgroundSession => {
                BACKGROUND_VISIBILITY_RANGE
            }
        }
    }
    pub(crate) fn clamp(self, value: u32) -> u32 {
        let (min, max) = self.range();
        value.clamp(min, max)
    }
    pub(crate) fn display(self, value: u32) -> String {
        match self {
            SliderKind::Hue => format!("{value}°"),
            _ => format!("{value}%"),
        }
    }
    /// Where `value` puts the thumb, from 0 at the minimum to 1 at the maximum.
    pub(crate) fn fraction(self, value: u32) -> f32 {
        let (min, max) = self.range();
        (self.clamp(value) - min) as f32 / (max - min) as f32
    }
    /// The value a pointer at `x` picks on a track laid out at `track`.
    pub(crate) fn value_at(self, track: Bounds<Pixels>, x: Pixels) -> u32 {
        let (min, max) = self.range();
        // A range input's thumb travels the track less its own width.
        let travel = (track.size.width.as_f32() - THUMB).max(1.);
        let fraction = ((x - track.left()).as_f32() - THUMB / 2.).clamp(0., travel) / travel;
        min + ((max - min) as f32 * fraction).round() as u32
    }
    /// Where an arrow, Home or End key moves `value`; `None` for other keys.
    pub(crate) fn step(self, value: u32, key: &str) -> Option<u32> {
        let (min, max) = self.range();
        match key {
            "left" | "down" => Some(value.saturating_sub(1).max(min)),
            "right" | "up" => Some((value + 1).min(max)),
            "home" => Some(min),
            "end" => Some(max),
            _ => None,
        }
    }
    pub(super) fn get(self, p: &Preferences) -> u32 {
        match self {
            SliderKind::Hue => p.theme_hue,
            SliderKind::Saturation => p.theme_saturation,
            SliderKind::DarkLightness => p.theme_dark_lightness,
            SliderKind::SidebarOpacity => p.sidebar_opacity,
            SliderKind::BackgroundEmpty => p.chat_background_empty,
            SliderKind::BackgroundSession => p.chat_background_session,
        }
    }
    pub(super) fn set(self, p: &mut Preferences, value: u32) {
        match self {
            SliderKind::Hue => p.theme_hue = value,
            SliderKind::Saturation => p.theme_saturation = value,
            SliderKind::DarkLightness => p.theme_dark_lightness = value,
            SliderKind::SidebarOpacity => p.sidebar_opacity = value,
            SliderKind::BackgroundEmpty => p.chat_background_empty = value,
            SliderKind::BackgroundSession => p.chat_background_session = value,
        }
    }
}

/// A 12px-high track: the 4px rail, the 12px thumb at `fraction` of its
/// travel, and the probe `SliderKind::value_at` reads the track's place from.
pub(crate) fn track(slot: &AnchorSlot, fraction: f32) -> Div {
    div()
        .relative()
        .h(px(THUMB))
        .flex()
        .items_center()
        .child(slot.probe())
        .child(div().w_full().h(px(4.)).rounded_full().bg(content(0.15)))
        .child(
            div()
                .absolute()
                .top_0()
                .left(relative(fraction))
                .ml(px(-THUMB * fraction))
                .size(px(THUMB))
                .rounded_full()
                .bg(content(1.)),
        )
}

/// Reports a held thumb's pointer anywhere in the window: `Some(x)` as it
/// moves, `None` once the button is up. Element move and up listeners only
/// hear the pointer while it is over their element.
pub(crate) fn drag_watch<V: 'static>(
    view: WeakEntity<V>,
    drag: impl Fn(&mut V, Option<Pixels>, &mut Context<V>) + 'static,
) -> AnyElement {
    let drag = Rc::new(drag);
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let (moves, on_move) = (view.clone(), drag.clone());
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture {
                    let held = event.pressed_button == Some(MouseButton::Left);
                    let _ = moves.update(cx, |this, cx| {
                        on_move(this, held.then_some(event.position.x), cx)
                    });
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    let _ = view.update(cx, |this, cx| drag(this, None, cx));
                }
            });
        },
    )
    .absolute()
    .size_0()
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    #[test]
    fn the_thumb_travels_the_track_less_its_width() {
        let track = Bounds::new(point(px(100.), px(0.)), size(px(172.), px(12.)));
        let kind = SliderKind::BackgroundEmpty;
        assert_eq!(kind.value_at(track, px(0.)), 5);
        assert_eq!(kind.value_at(track, px(106.)), 5);
        assert_eq!(kind.value_at(track, px(186.)), 35);
        assert_eq!(kind.value_at(track, px(266.)), 65);
        assert_eq!(kind.value_at(track, px(900.)), 65);
        assert_eq!(kind.fraction(35), 0.5);
        assert_eq!(kind.fraction(0), 0.);
    }

    #[test]
    fn every_slider_reads_the_range_core_clamps_to() {
        let ranges = [
            (SliderKind::Hue, (0, 360)),
            (SliderKind::Saturation, (0, 100)),
            (SliderKind::DarkLightness, (0, 30)),
            (SliderKind::SidebarOpacity, (15, 100)),
            (SliderKind::BackgroundEmpty, (5, 65)),
            (SliderKind::BackgroundSession, (5, 65)),
        ];
        for (kind, range) in ranges {
            assert_eq!(kind.range(), range, "{kind:?}");
        }
    }

    #[test]
    fn keys_step_within_the_range() {
        let kind = SliderKind::SidebarOpacity;
        assert_eq!(kind.step(15, "left"), Some(15));
        assert_eq!(kind.step(50, "down"), Some(49));
        assert_eq!(kind.step(100, "up"), Some(100));
        assert_eq!(kind.step(50, "home"), Some(15));
        assert_eq!(kind.step(50, "end"), Some(100));
        assert_eq!(kind.step(50, "a"), None);
    }
}
