//! The "Copied" and "Saved" states a button shows for a moment after it was
//! pressed.
use gpui::Context;
use std::{collections::HashMap, hash::Hash, time::Duration};

/// Which keys show their feedback right now. Each showing carries its own
/// generation, so the timer of an earlier press cannot end a later one.
pub(crate) struct Feedback<K> {
    shown: HashMap<K, u64>,
    presses: u64,
    /// A press ends whatever another key was showing.
    single: bool,
}

impl<K> Default for Feedback<K> {
    fn default() -> Self {
        Self {
            shown: HashMap::new(),
            presses: 0,
            single: false,
        }
    }
}

impl<K: Hash + Eq + Clone + 'static> Feedback<K> {
    /// Feedback that shows on one key at a time.
    pub(crate) fn single() -> Self {
        Self {
            single: true,
            ..Self::default()
        }
    }

    pub(crate) fn is_shown(&self, key: &K) -> bool {
        self.shown.contains_key(key)
    }

    /// The press behind the feedback on `key`; it changes with every press.
    pub(crate) fn press(&self, key: &K) -> Option<u64> {
        self.shown.get(key).copied()
    }

    pub(crate) fn clear(&mut self, key: &K) {
        self.shown.remove(key);
    }

    /// Follows the keys to where `map` moves them; a key it returns `None`
    /// for is dropped.
    pub(crate) fn rekey(&mut self, map: impl Fn(&K) -> Option<K>) {
        self.shown = std::mem::take(&mut self.shown)
            .into_iter()
            .filter_map(|(key, press)| Some((map(&key)?, press)))
            .collect();
    }

    /// Shows `key` for `duration` and redraws, and again when it ends.
    /// `field` reaches this value from the entity that holds it.
    pub(crate) fn flash<T: 'static>(
        &mut self,
        key: K,
        duration: Duration,
        field: fn(&mut T) -> &mut Self,
        cx: &mut Context<T>,
    ) {
        self.presses += 1;
        let press = self.presses;
        if self.single {
            self.shown.clear();
        }
        self.shown.insert(key, press);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |this, cx| {
                let shown = &mut field(this).shown;
                let before = shown.len();
                shown.retain(|_, shown_press| *shown_press != press);
                if shown.len() != before {
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};

    struct Buttons {
        copied: Feedback<&'static str>,
        redraws: usize,
    }

    impl Buttons {
        fn flash(&mut self, key: &'static str, cx: &mut Context<Self>) {
            self.copied
                .flash(key, Duration::from_secs(2), |this| &mut this.copied, cx);
        }
    }

    fn setup(cx: &mut TestAppContext) -> gpui::Entity<Buttons> {
        let buttons = cx.new(|_| Buttons {
            copied: Feedback::default(),
            redraws: 0,
        });
        cx.update(|cx| {
            cx.observe(&buttons, |this, cx| {
                this.update(cx, |this, _| this.redraws += 1)
            })
            .detach()
        });
        buttons
    }

    fn after(cx: &mut TestAppContext, seconds: f32) {
        cx.executor()
            .advance_clock(Duration::from_secs_f32(seconds));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn feedback_ends_when_its_time_is_up(cx: &mut TestAppContext) {
        let buttons = setup(cx);
        buttons.update(cx, |this, cx| this.flash("a", cx));
        buttons.read_with(cx, |this, _| assert!(this.copied.is_shown(&"a")));
        after(cx, 1.9);
        buttons.read_with(cx, |this, _| assert!(this.copied.is_shown(&"a")));
        after(cx, 0.2);
        buttons.read_with(cx, |this, _| {
            assert!(!this.copied.is_shown(&"a"));
            assert_eq!(this.redraws, 2, "one redraw to show it and one to end it");
        });
    }

    #[gpui::test]
    fn pressing_again_restarts_the_time(cx: &mut TestAppContext) {
        let buttons = setup(cx);
        buttons.update(cx, |this, cx| this.flash("a", cx));
        after(cx, 1.5);
        buttons.update(cx, |this, cx| this.flash("a", cx));
        after(cx, 1.0);
        buttons.read_with(cx, |this, _| {
            assert!(
                this.copied.is_shown(&"a"),
                "the first press's timer ran out, the second press's has not"
            );
        });
        after(cx, 1.1);
        buttons.read_with(cx, |this, _| assert!(!this.copied.is_shown(&"a")));
    }

    #[gpui::test]
    fn each_key_keeps_its_own_time(cx: &mut TestAppContext) {
        let buttons = setup(cx);
        buttons.update(cx, |this, cx| this.flash("a", cx));
        after(cx, 1.0);
        buttons.update(cx, |this, cx| this.flash("b", cx));
        after(cx, 1.5);
        buttons.read_with(cx, |this, _| {
            assert!(!this.copied.is_shown(&"a"));
            assert!(this.copied.is_shown(&"b"));
        });
    }

    #[gpui::test]
    fn single_feedback_moves_to_the_key_pressed_last(cx: &mut TestAppContext) {
        let buttons = setup(cx);
        buttons.update(cx, |this, _| this.copied = Feedback::single());
        buttons.update(cx, |this, cx| this.flash("a", cx));
        buttons.update(cx, |this, cx| this.flash("b", cx));
        buttons.read_with(cx, |this, _| {
            assert!(!this.copied.is_shown(&"a"));
            assert!(this.copied.is_shown(&"b"));
        });
        after(cx, 2.1);
        buttons.read_with(cx, |this, _| assert!(!this.copied.is_shown(&"b")));
    }

    #[gpui::test]
    fn a_cleared_key_stays_clear_when_its_timer_fires(cx: &mut TestAppContext) {
        let buttons = setup(cx);
        buttons.update(cx, |this, cx| this.flash("a", cx));
        buttons.update(cx, |this, _| this.copied.clear(&"a"));
        let before = buttons.read_with(cx, |this, _| this.redraws);
        after(cx, 2.5);
        buttons.read_with(cx, |this, _| assert_eq!(this.redraws, before));
    }

    #[gpui::test]
    fn rekeying_moves_the_feedback_and_keeps_its_time(cx: &mut TestAppContext) {
        let buttons = setup(cx);
        buttons.update(cx, |this, cx| this.flash("a", cx));
        buttons.update(cx, |this, _| {
            this.copied.rekey(|key| (*key == "a").then_some("b"))
        });
        buttons.read_with(cx, |this, _| {
            assert!(this.copied.is_shown(&"b"));
            assert!(!this.copied.is_shown(&"a"));
        });
        after(cx, 2.1);
        buttons.read_with(cx, |this, _| assert!(!this.copied.is_shown(&"b")));
    }
}
