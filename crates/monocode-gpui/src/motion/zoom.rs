//! The zoom every viewer shares: how far it goes, how big a key press steps
//! and which way the wheel turns.

/// How far a viewer may zoom, as a factor of its natural size, and how far
/// one press of the zoom keys takes it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub min: f32,
    pub max: f32,
    pub step: f32,
}

/// A file viewer's image.
pub(crate) const IMAGE: Limits = Limits::new(0.1, 16., 1.5);
/// A file viewer's PDF pages.
pub(crate) const PDF: Limits = Limits::new(0.1, 8., 1.25);
/// The lightbox, which never shows an image smaller than fitted.
pub(crate) const LIGHTBOX: Limits = Limits::new(1., 8., 1.25);

impl Limits {
    pub(crate) const fn new(min: f32, max: f32, step: f32) -> Self {
        Self { min, max, step }
    }

    pub(crate) fn clamp(self, scale: f32) -> f32 {
        scale.clamp(self.min, self.max)
    }

    pub(crate) fn zoom_in(self, scale: f32) -> f32 {
        self.clamp(scale * self.step)
    }

    pub(crate) fn zoom_out(self, scale: f32) -> f32 {
        self.clamp(scale / self.step)
    }
}

/// The factor a ctrl or cmd wheel turn of `delta_y` pixels scales by. GPUI's
/// wheel deltas have the opposite sign to a browser's: scrolling up is
/// positive and zooms in.
pub(crate) fn wheel_factor(delta_y: f32) -> f32 {
    (delta_y * 0.01).exp()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wheel_zooms_in_when_it_scrolls_up_and_out_when_it_scrolls_down() {
        assert!(wheel_factor(16.) > 1.);
        assert!(wheel_factor(-16.) < 1.);
        assert_eq!(wheel_factor(0.), 1.);
        assert!((wheel_factor(16.) * wheel_factor(-16.) - 1.).abs() < 1e-6);
    }

    #[test]
    fn keys_step_back_and_forth_and_stop_at_each_viewers_limits() {
        for limits in [IMAGE, PDF, LIGHTBOX] {
            let up = limits.zoom_in(2.);
            assert!(up > 2.);
            assert!((limits.zoom_out(up) - 2.).abs() < 1e-6);
            assert_eq!(limits.zoom_in(limits.max), limits.max);
            assert_eq!(limits.zoom_out(limits.min), limits.min);
        }
        assert_eq!(IMAGE.clamp(100.), 16.);
        assert_eq!(PDF.clamp(100.), 8.);
        assert_eq!(LIGHTBOX.clamp(0.2), 1.);
    }
}
