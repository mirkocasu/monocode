//! The views that host visuals. Each view owns a script interpreter that
//! reserves up to `MEMORY_LIMIT_BYTES`, so hosts keep only the last few alive
//! and rebuild an evicted one from its document when it is shown again.
use super::{VisualChanged, VisualView, dither};
use gpui::{AppContext as _, Context, Entity, Subscription};
use monocode_core::visual::VisualDocument;
use std::{borrow::Borrow, collections::HashMap, hash::Hash, sync::Arc, time::Instant};

/// How many visual views a host keeps.
pub(crate) const RETAINED: usize = crate::memory_policy::VISUALS_RETAINED;

struct Pooled {
    document: Arc<VisualDocument>,
    view: Entity<VisualView>,
    touched: Instant,
    _changes: Subscription,
}

/// Visual views by the host's key, least recently shown dropped first.
pub(crate) struct VisualPool<K> {
    capacity: usize,
    entries: HashMap<K, Pooled>,
}

impl<K: Eq + Hash + Clone> VisualPool<K> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
        }
    }

    /// The document `key` was built from.
    pub(crate) fn document(&self, key: &K) -> Option<&VisualDocument> {
        self.entries.get(key).map(|pooled| &*pooled.document)
    }

    /// The view for `key`, marked as just shown.
    pub(crate) fn touch(&mut self, key: &K) -> Option<Entity<VisualView>> {
        let pooled = self.entries.get_mut(key)?;
        pooled.touched = Instant::now();
        Some(pooled.view.clone())
    }

    /// Builds the view for `key`, replacing its old one and making room by
    /// dropping the least recently shown. `on_changed` runs on every
    /// `VisualChanged`, which a host that sizes the visual's row has to
    /// answer by remeasuring it.
    pub(crate) fn insert<H: 'static>(
        &mut self,
        key: K,
        document: Arc<VisualDocument>,
        motion: dither::Motion,
        on_changed: impl Fn(&mut H, &mut Context<H>) + 'static,
        cx: &mut Context<H>,
    ) -> Entity<VisualView> {
        self.entries.remove(&key);
        if self.entries.len() >= self.capacity
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, pooled)| pooled.touched)
                .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest);
        }
        let view = cx.new(|cx| VisualView::entering((*document).clone(), motion, cx));
        let changes = cx.subscribe(&view, move |host, _, _: &VisualChanged, cx| {
            on_changed(host, cx)
        });
        self.entries.insert(
            key,
            Pooled {
                document,
                view: view.clone(),
                touched: Instant::now(),
                _changes: changes,
            },
        );
        view
    }

    pub(crate) fn remove<Q>(&mut self, key: &Q)
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.remove(key);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Keeps the views whose key passes `keep`.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.entries.retain(|key, _| keep(key));
    }

    /// Renames every key; one `f` maps to `None` loses its view.
    pub(crate) fn rekey(&mut self, f: impl Fn(&K) -> Option<K>) {
        self.entries = std::mem::take(&mut self.entries)
            .into_iter()
            .filter_map(|(key, pooled)| Some((f(&key)?, pooled)))
            .collect();
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(test)]
    pub(crate) fn views(&self) -> Vec<Entity<VisualView>> {
        self.entries.values().map(|p| p.view.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{VisualChanged, VisualPool, VisualView};
    use gpui::{AppContext as _, Context, Entity, TestAppContext};
    use monocode_core::visual::VisualDocument;
    use std::sync::Arc;

    struct Host {
        pool: VisualPool<usize>,
        changes: usize,
    }

    fn document(id: &str) -> Arc<VisualDocument> {
        Arc::new(VisualDocument {
            id: id.into(),
            title: id.into(),
            source: "return () => visual.text('Ready');".into(),
        })
    }

    fn add(host: &mut Host, key: usize, cx: &mut Context<Host>) -> Entity<VisualView> {
        host.pool.insert(
            key,
            document(&format!("visual-{key}")),
            Default::default(),
            |host: &mut Host, _| host.changes += 1,
            cx,
        )
    }

    #[gpui::test]
    fn the_least_recently_shown_view_makes_room(cx: &mut TestAppContext) {
        let host = cx.new(|_| Host {
            pool: VisualPool::new(2),
            changes: 0,
        });
        host.update(cx, |host, cx| {
            add(host, 1, cx);
            std::thread::sleep(std::time::Duration::from_millis(2));
            add(host, 2, cx);
            std::thread::sleep(std::time::Duration::from_millis(2));
            assert!(host.pool.touch(&1).is_some());
            std::thread::sleep(std::time::Duration::from_millis(2));
            add(host, 3, cx);
            assert_eq!(host.pool.len(), 2);
            assert!(host.pool.contains(&1) && host.pool.contains(&3));
            assert!(!host.pool.contains(&2));
        });
    }

    #[gpui::test]
    fn every_host_hears_about_changes_to_its_views(cx: &mut TestAppContext) {
        let host = cx.new(|_| Host {
            pool: VisualPool::new(2),
            changes: 0,
        });
        let view = host.update(cx, |host, cx| add(host, 1, cx));
        view.update(cx, |_, cx| cx.emit(VisualChanged));
        cx.run_until_parked();
        assert_eq!(host.read_with(cx, |host, _| host.changes), 1);
        host.update(cx, |host, _| host.pool.remove(&1usize));
        view.update(cx, |_, cx| cx.emit(VisualChanged));
        cx.run_until_parked();
        assert_eq!(
            host.read_with(cx, |host, _| host.changes),
            1,
            "a dropped view no longer reaches its host"
        );
    }

    #[gpui::test]
    fn keys_can_be_renumbered_and_lost(cx: &mut TestAppContext) {
        let host = cx.new(|_| Host {
            pool: VisualPool::new(4),
            changes: 0,
        });
        host.update(cx, |host, cx| {
            for key in [2, 5, 9] {
                add(host, key, cx);
            }
            host.pool.rekey(|&key| (key != 5).then_some(key - 2));
            assert!(host.pool.contains(&0) && host.pool.contains(&7));
            assert_eq!(host.pool.len(), 2);
            assert_eq!(host.pool.document(&7).unwrap().id, "visual-9");
        });
    }
}
