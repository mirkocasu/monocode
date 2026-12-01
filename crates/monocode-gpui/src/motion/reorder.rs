//! Drag-to-reorder along a row of items: how far a press must travel before it
//! is a drag, which slot the dragged item is over, the neighbours easing out of
//! its way, and the glide into place after the drop.
//!
//! The row can change while the pointer is down (a tab opens, a terminal
//! closes). A [`Reorder`] holds the keys it was pressed on and says whether the
//! row still matches them, so the drop never applies indices to another row.
use super::Tween;
use gpui::{Bounds, Pixels, px};
use std::{collections::HashMap, hash::Hash, time::Duration, time::Instant};

/// How far the pointer travels before a press becomes a drag.
pub(crate) const THRESHOLD: Pixels = px(4.);
/// `--motion-reorder-duration`: a neighbour stepping aside or a dropped item
/// settling.
pub(crate) const DURATION: Duration = Duration::from_millis(160);

/// The slot nearest to `offset`, and `offset` held between the first and last
/// slots. `slots` are positions relative to the dragged item's own slot.
pub(crate) fn locate(slots: &[Pixels], offset: Pixels) -> (Pixels, usize) {
    let (Some(&first), Some(&last)) = (slots.first(), slots.last()) else {
        return (offset, 0);
    };
    let offset = offset.max(first).min(last);
    let slot = slots
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (**a - offset)
                .abs()
                .as_f32()
                .total_cmp(&(**b - offset).abs().as_f32())
        })
        .map_or(0, |(ix, _)| ix);
    (offset, slot)
}

/// A drag along a horizontal strip whose items keep their slots' bounds from
/// the press.
pub(crate) struct Reorder<K> {
    keys: Vec<K>,
    bounds: Vec<Bounds<Pixels>>,
    pub from: usize,
    pub to: usize,
    origin: Pixels,
    pub offset: Pixels,
    pub active: bool,
}

impl<K: PartialEq> Reorder<K> {
    /// A press on item `from` of the row `keys`, whose slots are `bounds`.
    pub(crate) fn start(
        keys: Vec<K>,
        bounds: Vec<Bounds<Pixels>>,
        from: usize,
        origin: Pixels,
    ) -> Option<Self> {
        (from < keys.len() && bounds.len() == keys.len()).then_some(Self {
            keys,
            bounds,
            from,
            to: from,
            origin,
            offset: px(0.),
            active: false,
        })
    }

    pub(crate) fn key(&self) -> &K {
        &self.keys[self.from]
    }

    pub(crate) fn keys(&self) -> &[K] {
        &self.keys
    }

    pub(crate) fn bounds(&self) -> &[Bounds<Pixels>] {
        &self.bounds
    }

    /// Whether `row` is still the row the press landed on.
    pub(crate) fn matches(&self, row: &[K]) -> bool {
        self.keys == row
    }

    /// The pointer moved to `x`. A drag starts once it has travelled the
    /// threshold, or at once when `force` says something else already
    /// started it. Returns `None` before that, else whether the target slot
    /// changed.
    pub(crate) fn moved(&mut self, x: Pixels, force: bool) -> Option<bool> {
        let travelled = x - self.origin;
        if !self.active && !force && travelled.abs() < THRESHOLD {
            return None;
        }
        self.active = true;
        let base = self.bounds[self.from].left();
        let slots: Vec<_> = self.bounds.iter().map(|b| b.left() - base).collect();
        let (offset, to) = locate(&slots, travelled);
        self.offset = offset;
        let changed = to != self.to;
        self.to = to;
        Some(changed)
    }

    /// The item goes back to its own slot while the drag is aimed elsewhere.
    pub(crate) fn rest(&mut self) {
        self.offset = px(0.);
        self.to = self.from;
    }

    /// How far item `ix` is shifted from its slot by the drag in progress: the
    /// dragged item by the pointer, the ones it passed by one slot.
    pub(crate) fn shift(&self, ix: usize) -> Pixels {
        if !self.active {
            return px(0.);
        }
        if ix == self.from {
            return self.offset;
        }
        if self.from < self.to && ix > self.from && ix <= self.to {
            return self.bounds[ix - 1].left() - self.bounds[ix].left();
        }
        if self.from > self.to && ix >= self.to && ix < self.from {
            return self.bounds[ix + 1].left() - self.bounds[ix].left();
        }
        px(0.)
    }

    /// After a drop that left the row as `row`: how far each item is drawn
    /// from the slot it now has, counting the shifts still easing, for
    /// [`Shifts::settle`].
    pub(crate) fn settling(&self, shifts: &Shifts<K>, row: &[K], now: Instant) -> Vec<(K, f32)>
    where
        K: Clone + Eq + Hash,
    {
        let drawn = |ix: usize, key: &K| {
            let shift = match shifts.get(key) {
                Some(shift) => shift.at(now).0,
                None if ix == self.from => self.offset.as_f32(),
                None => 0.,
            };
            self.bounds[ix].left().as_f32() + shift
        };
        row.iter()
            .enumerate()
            .filter_map(|(slot, key)| {
                let ix = self.keys.iter().position(|k| k == key)?;
                Some((
                    key.clone(),
                    drawn(ix, key) - self.bounds.get(slot)?.left().as_f32(),
                ))
            })
            .collect()
    }
}

/// Items easing from one offset to another while a drag moves their
/// neighbours.
pub(crate) struct Shifts<K>(HashMap<K, Tween>);

impl<K> Default for Shifts<K> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Clone + Eq + Hash> Shifts<K> {
    pub(crate) fn at(&self, key: &K, now: Instant) -> f32 {
        self.0.get(key).map_or(0., |shift| shift.at(now).0)
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<Tween> {
        self.0.remove(key)
    }

    pub(crate) fn insert(&mut self, key: K, shift: Tween) {
        self.0.insert(key, shift);
    }

    pub(crate) fn get(&self, key: &K) -> Option<&Tween> {
        self.0.get(key)
    }

    /// Whether any item is still on its way somewhere else.
    pub(crate) fn moving(&self, now: Instant) -> bool {
        self.0
            .values()
            .any(|shift| shift.from != shift.to && !shift.done(now))
    }

    /// Eases `key` toward `target` from wherever it is drawn, or when `reduced`
    /// puts it there at once. The dragged item (`follow`) rides the pointer, and
    /// its offset is kept as a settled shift so a drop can start from it.
    /// Returns the offset to draw and whether it is still moving.
    pub(crate) fn ease(
        &mut self,
        key: K,
        target: f32,
        follow: bool,
        reduced: bool,
        now: Instant,
    ) -> (f32, bool) {
        if follow || reduced {
            self.0.remove(&key);
            if follow {
                self.0.insert(key, Tween::settled(target, now));
            }
            return (target, false);
        }
        let current = self.0.get(&key).map(|shift| shift.at(now).0);
        if self.0.get(&key).is_none_or(|shift| shift.to != target) {
            let from = current.unwrap_or(0.);
            if from == target {
                self.0.remove(&key);
                return (target, false);
            }
            self.0
                .insert(key.clone(), Tween::new(from, target, now, DURATION));
        }
        let (value, done) = self.0[&key].at(now);
        if done && target == 0. {
            self.0.remove(&key);
        }
        (value, !done)
    }

    /// Aims `key` at `target`, easing from where it is drawn.
    pub(crate) fn retarget(&mut self, key: K, target: f32, reduced: bool, now: Instant) {
        let from = if reduced { target } else { self.at(&key, now) };
        self.0.insert(key, Tween::new(from, target, now, DURATION));
    }

    /// After a drop or cancel: every item glides from the offset it was drawn
    /// at (`from`) to its slot. Reduced motion skips the glide.
    pub(crate) fn settle(
        &mut self,
        items: impl IntoIterator<Item = (K, f32)>,
        reduced: bool,
        now: Instant,
    ) {
        self.0.clear();
        if reduced {
            return;
        }
        for (key, from) in items {
            if from.abs() > 0.5 {
                self.0.insert(key, Tween::new(from, 0., now, DURATION));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    fn strip(widths: &[f32]) -> Vec<Bounds<Pixels>> {
        let mut left = 0.;
        widths
            .iter()
            .map(|w| {
                let b = Bounds::new(point(px(left), px(0.)), size(px(*w), px(20.)));
                left += w;
                b
            })
            .collect()
    }

    fn drag(from: usize) -> Reorder<char> {
        Reorder::start(vec!['a', 'b', 'c', 'd'], strip(&[100.; 4]), from, px(150.)).unwrap()
    }

    #[test]
    fn a_press_becomes_a_drag_past_the_threshold_and_follows_the_pointer() {
        let mut d = drag(1);
        assert_eq!(d.moved(px(152.), false), None);
        assert!(!d.active);
        assert_eq!(d.shift(1), px(0.));
        assert_eq!(d.moved(px(155.), false), Some(false));
        assert_eq!((d.offset, d.to), (px(5.), 1));
        assert_eq!(d.moved(px(265.), false), Some(true));
        assert_eq!((d.offset, d.to), (px(115.), 2));
        // The passed tab steps back by one slot, the dragged one rides along.
        assert_eq!(d.shift(1), px(115.));
        assert_eq!(d.shift(2), px(-100.));
        assert_eq!(d.shift(3), px(0.));
        // Held between the first and last slot.
        d.moved(px(900.), false);
        assert_eq!((d.offset, d.to), (px(200.), 3));
        d.moved(px(-900.), false);
        assert_eq!((d.offset, d.to), (px(-100.), 0));
        assert_eq!((d.shift(0), d.shift(1)), (px(100.), px(-100.)));
    }

    #[test]
    fn something_else_can_start_the_drag_and_rest_returns_the_item() {
        let mut d = drag(2);
        assert_eq!(d.moved(px(150.), true), Some(false));
        assert!(d.active);
        d.moved(px(10.), false);
        assert_ne!(d.to, 2);
        d.rest();
        assert_eq!((d.offset, d.to), (px(0.), 2));
        assert_eq!(d.shift(1), px(0.));
    }

    #[test]
    fn the_drag_knows_when_the_row_changed_under_it() {
        let d = drag(1);
        assert!(d.matches(&['a', 'b', 'c', 'd']));
        assert!(!d.matches(&['a', 'x', 'b', 'c', 'd']));
        assert!(!d.matches(&['a', 'b', 'c']));
        assert_eq!(d.key(), &'b');
        assert!(Reorder::start(vec!['a'], strip(&[10., 10.]), 0, px(0.)).is_none());
        assert!(Reorder::start(vec!['a'], strip(&[10.]), 1, px(0.)).is_none());
    }

    #[test]
    fn neighbours_ease_aside_and_a_follower_keeps_its_offset_for_the_drop() {
        let mut shifts = Shifts::<char>::default();
        let t0 = Instant::now();
        assert_eq!(shifts.ease('a', -100., false, false, t0), (0., true));
        let (mid, moving) = shifts.ease('a', -100., false, false, t0 + DURATION / 2);
        assert!(moving && mid < 0. && mid > -100.);
        assert_eq!(
            shifts.ease('a', -100., false, false, t0 + DURATION),
            (-100., false)
        );
        // Back to its slot: the shift is dropped once it arrives.
        shifts.ease('a', 0., false, false, t0 + DURATION);
        assert_eq!(
            shifts.ease('a', 0., false, false, t0 + DURATION * 2),
            (0., false)
        );
        assert!(shifts.get(&'a').is_none());

        assert_eq!(shifts.ease('b', 37., true, false, t0), (37., false));
        assert_eq!(shifts.at(&'b', t0 + DURATION * 4), 37.);
        assert_eq!(shifts.ease('c', 50., false, true, t0), (50., false));
        assert!(shifts.get(&'c').is_none());
    }

    #[test]
    fn a_drop_glides_each_item_from_where_it_was_drawn() {
        let mut d = drag(0);
        d.moved(px(260.), false);
        let t0 = Instant::now();
        let mut shifts = Shifts::default();
        for ix in 0..4 {
            let key = d.keys()[ix];
            shifts.ease(key, d.shift(ix).as_f32(), ix == d.from, false, t0);
        }
        let later = t0 + DURATION;
        // After the drop the row is b a c d: `a` was drawn at 110, 10 right of
        // its new slot, and `b` is already in its slot.
        let settling = d.settling(&shifts, &['b', 'a', 'c', 'd'], later);
        assert_eq!(settling, [('b', 0.), ('a', 10.), ('c', 0.), ('d', 0.)]);
        shifts.settle(settling, false, later);
        assert_eq!(shifts.at(&'a', later), 10.);
        assert!(shifts.moving(later));
        assert!(shifts.get(&'b').is_none());
        assert_eq!(shifts.at(&'a', later + DURATION), 0.);
        assert!(!shifts.moving(later + DURATION));
        shifts.settle([('a', 50.)], true, later);
        assert!(!shifts.moving(later));
    }

    #[test]
    fn an_item_let_go_while_easing_home_glides_from_where_it_is_drawn() {
        let mut d = drag(0);
        d.moved(px(260.), false);
        let t0 = Instant::now();
        let mut shifts = Shifts::default();
        shifts.ease('a', d.shift(0).as_f32(), true, false, t0);
        // Pulled out of the strip, the item heads back to its slot.
        d.rest();
        shifts.ease('a', d.shift(0).as_f32(), false, false, t0);
        let now = t0 + DURATION / 2;
        let drawn = shifts.at(&'a', now);
        assert!(drawn > 0. && drawn < 110.);
        let settling = d.settling(&shifts, &['a', 'b', 'c', 'd'], now);
        assert_eq!(settling[0], ('a', drawn));
    }

    #[test]
    fn a_shift_that_has_nowhere_to_go_asks_for_no_frames() {
        let t0 = Instant::now();
        let mut shifts = Shifts::default();
        shifts.retarget('a', 40., true, t0);
        assert_eq!(shifts.at(&'a', t0), 40.);
        assert!(!shifts.moving(t0));
        shifts.retarget('b', 40., false, t0);
        assert!(shifts.moving(t0));
    }

    #[test]
    fn locate_holds_the_offset_between_the_ends() {
        let slots = [px(-100.), px(0.), px(100.)];
        assert_eq!(locate(&slots, px(-400.)), (px(-100.), 0));
        assert_eq!(locate(&slots, px(40.)), (px(40.), 1));
        assert_eq!(locate(&slots, px(60.)), (px(60.), 2));
        assert_eq!(locate(&[], px(5.)), (px(5.), 0));
    }
}
