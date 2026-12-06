/// A `cubic-bezier(x1, y1, x2, y2)` curve solved for `t` in `0..=1`.
pub(crate) fn bezier(t: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    if t <= 0. {
        return 0.;
    }
    if t >= 1. {
        return 1.;
    }
    let f = |s: f32, a: f32, b: f32| {
        3. * (1. - s) * (1. - s) * s * a + 3. * (1. - s) * s * s * b + s * s * s
    };
    let (mut low, mut high) = (0., 1.);
    for _ in 0..12 {
        let middle = (low + high) * 0.5;
        if f(middle, x1, x2) < t {
            low = middle;
        } else {
            high = middle;
        }
    }
    f((low + high) * 0.5, y1, y2)
}

/// The standard ease-out, `cubic-bezier(0.22, 1, 0.36, 1)`.
pub(crate) fn ease_out(t: f32) -> f32 {
    bezier(t, 0.22, 1., 0.36, 1.)
}

/// A cubic ease-out, as the modal and question card enter.
pub(crate) fn cubic_out(t: f32) -> f32 {
    1. - (1. - t.clamp(0., 1.)).powi(3)
}

/// A quadratic ease-out, as the tab strip's slots move.
pub(crate) fn quad_out(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    1. - (1. - t) * (1. - t)
}

pub(crate) fn lerp(from: f32, to: f32, t: f32) -> f32 {
    from + (to - from) * t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curves_start_at_zero_end_at_one_and_never_go_back() {
        for curve in [ease_out, cubic_out, quad_out] {
            assert_eq!((curve(0.), curve(1.)), (0., 1.));
            assert_eq!((curve(-1.), curve(2.)), (0., 1.));
            let mut previous = 0.;
            for step in 1..=20 {
                let value = curve(step as f32 / 20.);
                assert!(value >= previous);
                previous = value;
            }
        }
    }

    #[test]
    fn the_shared_ease_out_is_the_css_curve() {
        assert!((ease_out(0.5) - bezier(0.5, 0.22, 1., 0.36, 1.)).abs() < f32::EPSILON);
        assert!(ease_out(0.25) > 0.6, "ease-out is fast at the start");
    }
}
