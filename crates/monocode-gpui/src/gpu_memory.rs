//! Keeps the sprite atlases bounded. They keep every glyph, icon and image any
//! frame drew, and renderers keep the buffers of their busiest frame, so
//! without this the footprint only ever grows. While the app is in use, sprites
//! no recent frame drew are evicted once the atlas passes its budget; once the
//! app has been in the background a while, everything is dropped and only what
//! is on screen comes back.
use crate::schedule::{self, Next, Rule, Visibility};
use gpui::{App, AtlasUsage};
use std::time::{Duration, Instant};

const CHECK: Duration = Duration::from_secs(5);
/// How long every window has to be in the background first.
const BACKGROUND_AFTER: Duration = Duration::from_secs(10);
/// An inactive window can stay in view while agents keep drawing in it; clear
/// again no sooner than this.
const AGAIN_AFTER: Duration = Duration::from_secs(300);
/// Texture bytes, over every window, past which unused sprites are evicted.
const ATLAS_BUDGET: u64 = 192 << 20;
/// Frames a sprite may sit unused before it can be evicted, tried from the
/// most forgiving to the least until the atlas is back under budget.
const IDLE_FRAMES: [u64; 3] = [3600, 600, 120];

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    Evict,
    Clear,
}

#[derive(Default)]
struct Governor {
    inactive_since: Option<Instant>,
    /// When the last clear of this background stretch ran.
    cleared: Option<Instant>,
    /// Frames drawn when the last clear ran.
    cleared_frames: Option<u64>,
}
impl Governor {
    fn step(&mut self, now: Instant, active: bool, usage: AtlasUsage) -> Step {
        if active {
            self.inactive_since = None;
            self.cleared = None;
        } else {
            let since = *self.inactive_since.get_or_insert(now);
            // Nothing drawn since the last clear: there is nothing new to drop.
            let due = now.duration_since(since) >= BACKGROUND_AFTER
                && self.cleared_frames != Some(usage.frames)
                && self
                    .cleared
                    .is_none_or(|at| now.duration_since(at) >= AGAIN_AFTER);
            if due {
                self.cleared = Some(now);
                self.cleared_frames = Some(usage.frames);
                return Step::Clear;
            }
        }
        if usage.bytes > ATLAS_BUDGET {
            Step::Evict
        } else {
            Step::Wait
        }
    }

    /// Nothing is left to do until a window is shown again: it cannot draw
    /// into the atlas while hidden, and this stretch's clear has run.
    fn settled(&self, visibility: Visibility, usage: AtlasUsage) -> bool {
        !visibility.is_visible()
            && self.cleared_frames == Some(usage.frames)
            && usage.bytes <= ATLAS_BUDGET
    }
}

pub(crate) fn start(cx: &mut App) {
    let mut governor = Governor::default();
    schedule::every_app(cx, CHECK, Rule::Always, move |cx, tick| {
        let usage = cx.sprite_atlas_usage();
        match governor.step(Instant::now(), tick.visibility.is_active(), usage) {
            Step::Wait => {}
            Step::Evict => evict(cx),
            Step::Clear => clear(cx),
        }
        if governor.settled(tick.visibility, usage) {
            Next::Idle
        } else {
            Next::Every
        }
    });
}

fn evict(cx: &mut App) {
    for idle in IDLE_FRAMES {
        cx.evict_idle_sprites(idle);
        if cx.sprite_atlas_usage().bytes <= ATLAS_BUDGET {
            break;
        }
    }
}

fn clear(cx: &mut App) {
    #[cfg(target_os = "macos")]
    gpui_apple::metal_renderer::trim();
    crate::image_memory::relieve(cx);
    cx.clear_sprite_atlases();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ImageSource, IntoElement, RenderImage, TestAppContext, img, point, px, size};
    use std::sync::Arc;

    fn usage(frames: u64, bytes: u64) -> AtlasUsage {
        AtlasUsage { frames, bytes }
    }

    #[test]
    fn reading_and_scrolling_never_clear_the_atlas() {
        let mut governor = Governor::default();
        let start = Instant::now();
        for second in 0..600 {
            let at = start + Duration::from_secs(second);
            assert_eq!(
                governor.step(at, true, usage(second * 60, 64 << 20)),
                Step::Wait
            );
        }
    }

    #[test]
    fn a_full_atlas_is_evicted_not_cleared_while_active() {
        let mut governor = Governor::default();
        assert_eq!(
            governor.step(Instant::now(), true, usage(10, ATLAS_BUDGET + 1)),
            Step::Evict
        );
    }

    #[test]
    fn the_background_clear_runs_once_until_something_is_drawn_again() {
        let mut governor = Governor::default();
        let start = Instant::now();
        let later = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(governor.step(start, false, usage(5, 1)), Step::Wait);
        assert_eq!(governor.step(later(5), false, usage(5, 1)), Step::Wait);
        assert_eq!(governor.step(later(10), false, usage(5, 1)), Step::Clear);
        assert_eq!(governor.step(later(400), false, usage(5, 1)), Step::Wait);
        // Back for a while, drawing, then away again.
        assert_eq!(governor.step(later(410), true, usage(900, 1)), Step::Wait);
        assert_eq!(governor.step(later(420), false, usage(900, 1)), Step::Wait);
        assert_eq!(governor.step(later(430), false, usage(900, 1)), Step::Clear);
    }

    #[test]
    fn a_window_drawing_in_the_background_is_cleared_once_per_interval() {
        let mut governor = Governor::default();
        let start = Instant::now();
        let mut clears = 0;
        for tick in 0..=(AGAIN_AFTER.as_secs() / 5) {
            let at = start + Duration::from_secs(tick * 5);
            if governor.step(at, false, usage(tick * 300, 1)) == Step::Clear {
                clears += 1;
            }
        }
        assert_eq!(clears, 1);
        let at = start + AGAIN_AFTER + BACKGROUND_AFTER;
        assert_eq!(governor.step(at, false, usage(1 << 20, 1)), Step::Clear);
    }

    #[test]
    fn a_hidden_app_stops_checking_once_its_clear_has_run() {
        let mut governor = Governor::default();
        let start = Instant::now();
        let later = |seconds| start + Duration::from_secs(seconds);
        let state = usage(5, 1);
        governor.step(start, false, state);
        assert!(
            !governor.settled(Visibility::Hidden, state),
            "the clear is still to come"
        );
        assert_eq!(governor.step(later(10), false, state), Step::Clear);
        assert!(governor.settled(Visibility::Hidden, state));
        assert!(
            !governor.settled(Visibility::Inactive, state),
            "a window in view can still draw"
        );
        assert!(
            !governor.settled(Visibility::Hidden, usage(6, 1)),
            "something drew since"
        );
    }

    fn pixel() -> Arc<RenderImage> {
        let frame = image::Frame::new(image::RgbaImage::from_pixel(1, 1, image::Rgba([0; 4])));
        Arc::new(RenderImage::new(vec![frame]))
    }

    #[gpui::test]
    fn eviction_drops_sprites_no_recent_frame_drew_and_keeps_the_rest(cx: &mut TestAppContext) {
        let (old, current) = (pixel(), pixel());
        let window = cx.add_empty_window();
        let draw = |window: &mut gpui::VisualTestContext, shown: Option<Arc<RenderImage>>| {
            window.draw(
                point(px(0.), px(0.)),
                size(px(10.), px(10.)),
                move |_, _| match shown.clone() {
                    Some(image) => img(ImageSource::Render(image)).into_any_element(),
                    None => gpui::div().into_any_element(),
                },
            );
        };
        draw(window, Some(old.clone()));
        for _ in 0..10 {
            draw(window, None);
        }
        draw(window, Some(current.clone()));
        let app: &TestAppContext = window;
        assert_eq!(app.update(|cx| cx.evict_idle_sprites(5)), 1);
        assert!(!window.update(|window, _| window.has_image_atlas_entry(&old)));
        assert!(window.update(|window, _| window.has_image_atlas_entry(&current)));
    }

    #[gpui::test]
    fn clearing_empties_the_sprite_atlas(cx: &mut TestAppContext) {
        cx.update(crate::image_memory::init);
        let image = pixel();
        let window = cx.add_empty_window();
        window.draw(point(px(0.), px(0.)), size(px(10.), px(10.)), |_, _| {
            img(ImageSource::Render(image.clone())).into_any_element()
        });
        assert!(window.update(|window, _| window.has_image_atlas_entry(&image)));

        let app: &TestAppContext = window;
        app.update(clear);
        assert!(!window.update(|window, _| window.has_image_atlas_entry(&image)));
    }
}
