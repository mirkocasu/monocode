use super::ease_out;
use std::time::{Duration, Instant};

/// A value easing from one number to another over a fixed time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tween {
    pub from: f32,
    pub to: f32,
    start: Instant,
    duration: Duration,
    ease: fn(f32) -> f32,
}

impl Tween {
    /// The shared ease-out curve.
    pub(crate) fn new(from: f32, to: f32, start: Instant, duration: Duration) -> Self {
        Self::eased(from, to, start, duration, ease_out)
    }

    pub(crate) fn eased(
        from: f32,
        to: f32,
        start: Instant,
        duration: Duration,
        ease: fn(f32) -> f32,
    ) -> Self {
        Self {
            from,
            to,
            start,
            duration,
            ease,
        }
    }

    #[cfg(test)]
    pub(crate) fn start(&self) -> Instant {
        self.start
    }

    /// A tween already at its end.
    pub(crate) fn settled(value: f32, now: Instant) -> Self {
        Self::new(value, value, now, Duration::ZERO)
    }

    /// The linear progress, 0 to 1.
    pub(crate) fn progress(&self, now: Instant) -> f32 {
        if self.duration.is_zero() {
            return 1.;
        }
        (now.saturating_duration_since(self.start).as_secs_f32() / self.duration.as_secs_f32())
            .clamp(0., 1.)
    }

    /// The value now, and whether it has arrived.
    pub(crate) fn at(&self, now: Instant) -> (f32, bool) {
        let t = self.progress(now);
        if t >= 1. {
            return (self.to, true);
        }
        (super::lerp(self.from, self.to, (self.ease)(t)), false)
    }

    pub(crate) fn done(&self, now: Instant) -> bool {
        self.progress(now) >= 1.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eases_between_the_ends_and_reports_arrival() {
        let start = Instant::now();
        let tween = Tween::new(10., 20., start, Duration::from_millis(200));
        assert_eq!(tween.at(start), (10., false));
        let (halfway, done) = tween.at(start + Duration::from_millis(100));
        assert!(halfway > 15. && halfway < 20. && !done);
        assert_eq!(tween.at(start + Duration::from_millis(200)), (20., true));
        assert_eq!(tween.at(start - Duration::from_millis(50)).0, 10.);
    }

    #[test]
    fn a_settled_tween_is_already_there() {
        let now = Instant::now();
        assert_eq!(Tween::settled(3., now).at(now), (3., true));
    }
}
