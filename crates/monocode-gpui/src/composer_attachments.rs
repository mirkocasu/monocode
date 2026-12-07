//! Files a composer sends with its prompt, shared by the session composer and
//! the quick composer: dropped, chosen and pasted files are checked off the UI
//! thread, and pasted images are written there too.
use crate::transcript::attachments::{Origin, Photo};
use gpui::{AppContext, ClipboardItem, Context, Entity, Image};
use monocode_core::composer::{MAX_ATTACHMENTS, MAX_EMBED_BYTES, image_mime, validate_attachments};
use std::{collections::HashMap, path::PathBuf};

/// Reaches a view's [`Attachments`] again when a background read finishes.
pub(crate) type Field<V> = fn(&mut V) -> &mut Attachments;

#[derive(Default)]
pub(crate) struct Attachments {
    pub paths: Vec<PathBuf>,
    /// Files dropped while a read runs; they wait for it rather than being
    /// lost, as rapid successive drops would otherwise be.
    pending: Vec<PathBuf>,
    pub reading: bool,
    pub error: Option<String>,
    /// Bumped whenever attachments are removed or taken so an older in-flight
    /// validation failure cannot overwrite a cleared warning.
    generation: u64,
    photos: HashMap<PathBuf, Entity<Photo>>,
}
impl Attachments {
    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
    pub(crate) fn take(&mut self) -> Vec<PathBuf> {
        self.generation = self.generation.wrapping_add(1);
        self.error = None;
        std::mem::take(&mut self.paths)
    }
    pub(crate) fn remove(&mut self, ix: usize) -> Option<PathBuf> {
        (ix < self.paths.len()).then(|| {
            self.generation = self.generation.wrapping_add(1);
            self.error = None;
            self.paths.remove(ix)
        })
    }
    /// Adds `paths` once they and the files already attached pass the
    /// attachment limits.
    pub(crate) fn add<V: 'static>(
        &mut self,
        paths: Vec<PathBuf>,
        field: Field<V>,
        cx: &mut Context<V>,
    ) {
        self.add_with(paths, field, |_, _| {}, cx);
    }
    pub(crate) fn add_with<V: 'static>(
        &mut self,
        paths: Vec<PathBuf>,
        field: Field<V>,
        on_change: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) {
        for path in paths {
            if !self.paths.contains(&path) && !self.pending.contains(&path) {
                self.pending.push(path);
            }
        }
        if self.reading || self.pending.is_empty() {
            return;
        }
        let incoming = std::mem::take(&mut self.pending);
        let mut all = self.paths.clone();
        all.extend(incoming.iter().cloned());
        self.reading = true;
        let generation = self.generation;
        let work = cx
            .background_executor()
            .spawn(async move { validate_attachments(&all).map(|_| incoming) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                field(this).finish(result, generation, field, on_change, cx);
                on_change(this, cx);
            });
        })
        .detach();
        cx.notify();
    }
    /// Attaches the clipboard's files, or else its images written into the
    /// folder `dir` names. Returns whether the clipboard held either.
    pub(crate) fn paste<V: 'static>(
        &mut self,
        clipboard: ClipboardItem,
        dir: impl FnOnce() -> Result<PathBuf, String> + Send + 'static,
        field: Field<V>,
        cx: &mut Context<V>,
    ) -> bool {
        self.paste_with(clipboard, dir, field, |_, _| {}, cx)
    }
    pub(crate) fn paste_with<V: 'static>(
        &mut self,
        clipboard: ClipboardItem,
        dir: impl FnOnce() -> Result<PathBuf, String> + Send + 'static,
        field: Field<V>,
        on_change: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) -> bool {
        let mut paths = Vec::new();
        let mut images = Vec::new();
        for entry in clipboard.entries() {
            match entry {
                gpui::ClipboardEntry::ExternalPaths(p) => paths.extend(p.paths().iter().cloned()),
                gpui::ClipboardEntry::Image(image) => images.push(image.clone()),
                _ => {}
            }
        }
        if !paths.is_empty() {
            self.add_with(paths, field, on_change, cx);
            return true;
        }
        if images.is_empty() {
            return false;
        }
        if !self.reading {
            self.write_images(images, dir, field, on_change, cx);
        }
        true
    }
    fn write_images<V: 'static>(
        &mut self,
        images: Vec<Image>,
        dir: impl FnOnce() -> Result<PathBuf, String> + Send + 'static,
        field: Field<V>,
        on_change: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) {
        self.reading = true;
        let generation = self.generation;
        let mut all = self.paths.clone();
        let existing = all.len();
        let work = cx.background_executor().spawn(async move {
            if all.len() + images.len() > MAX_ATTACHMENTS
                || images.iter().map(|i| i.bytes().len() as u64).sum::<u64>() > MAX_EMBED_BYTES
            {
                return Err(format!(
                    "Attach up to {MAX_ATTACHMENTS} files totalling {} MB.",
                    MAX_EMBED_BYTES / (1024 * 1024)
                ));
            }
            let root = dir()?;
            std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
            let mut written = Vec::new();
            let stored = (|| {
                for image in images {
                    let path = root.join(format!(
                        "pasted-{}.{}",
                        monocode_core::util::ids::new_id(),
                        image.format().extension()
                    ));
                    std::fs::write(&path, image.bytes()).map_err(|e| e.to_string())?;
                    written.push(path.clone());
                    all.push(path);
                }
                validate_attachments(&all)
            })();
            if let Err(error) = stored {
                for path in written {
                    let _ = std::fs::remove_file(path);
                }
                return Err(error);
            }
            Ok(all.split_off(existing))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                field(this).finish(result, generation, field, on_change, cx);
                on_change(this, cx);
            });
        })
        .detach();
        cx.notify();
    }
    fn finish<V: 'static>(
        &mut self,
        result: Result<Vec<PathBuf>, String>,
        generation: u64,
        field: Field<V>,
        on_change: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) {
        self.reading = false;
        match result {
            Ok(paths) => {
                // Keep removals made while the background read ran.
                for path in paths {
                    if !self.paths.contains(&path) {
                        self.paths.push(path);
                    }
                }
                self.error = None;
            }
            Err(error) if self.generation == generation => self.error = Some(error),
            Err(_) => {}
        }
        let pending = std::mem::take(&mut self.pending);
        self.add_with(pending, field, on_change, cx);
        cx.notify();
    }
    /// The thumbnail of each attached image. Removed chips release theirs.
    pub(crate) fn photos<V: 'static>(
        &mut self,
        cx: &mut Context<V>,
    ) -> &HashMap<PathBuf, Entity<Photo>> {
        let paths = &self.paths;
        self.photos.retain(|path, _| paths.contains(path));
        for path in &self.paths {
            if let Some(mime) = image_mime(path)
                && !self.photos.contains_key(path)
            {
                let origin = Origin::Path(path.clone());
                let photo = cx.new(|cx| Photo::new(origin, mime.into(), false, cx));
                self.photos.insert(path.clone(), photo);
            }
        }
        &self.photos
    }
    #[cfg(test)]
    pub(crate) fn photo_count(&self) -> usize {
        self.photos.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    struct Composer {
        attachments: Attachments,
    }
    fn field(composer: &mut Composer) -> &mut Attachments {
        &mut composer.attachments
    }

    #[gpui::test]
    fn drops_during_a_read_wait_for_it_and_a_bad_file_reports_an_error(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "monocode-attachments-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let [a, b] = ["a.txt", "b.txt"].map(|name| dir.join(name));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let composer = cx.new(|_| Composer {
            attachments: Attachments::default(),
        });
        composer.update(cx, |c, cx| {
            c.attachments.add(vec![a.clone()], field, cx);
            assert!(c.attachments.reading);
            c.attachments.add(vec![b.clone(), a.clone()], field, cx);
            assert!(c.attachments.is_empty());
        });
        cx.run_until_parked();
        composer.read_with(cx, |c, _| {
            assert_eq!(c.attachments.paths, [a.clone(), b.clone()]);
            assert!(!c.attachments.reading);
            assert!(c.attachments.error.is_none());
        });
        composer.update(cx, |c, cx| {
            c.attachments.add(vec![dir.join("missing.txt")], field, cx)
        });
        cx.run_until_parked();
        composer.read_with(cx, |c, _| {
            assert_eq!(c.attachments.paths.len(), 2);
            assert!(
                c.attachments
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("missing.txt")
            );
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn a_pasted_image_the_limits_reject_leaves_no_file(cx: &mut TestAppContext) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("attachments-rejected");
        let full = dir.join("full.bin");
        std::fs::File::create(&full)
            .unwrap()
            .set_len(MAX_EMBED_BYTES)
            .unwrap();
        let staging = dir.join("staging");
        let composer = cx.new(|_| Composer {
            attachments: Attachments {
                paths: vec![full],
                ..Default::default()
            },
        });
        let clipboard =
            ClipboardItem::new_image(&Image::from_bytes(gpui::ImageFormat::Png, b"png".to_vec()));
        composer.update(cx, |c, cx| {
            let target = staging.clone();
            assert!(
                c.attachments
                    .paste(clipboard, move || Ok(target), field, cx)
            );
        });
        cx.run_until_parked();
        composer.read_with(cx, |c, _| {
            assert_eq!(c.attachments.paths.len(), 1);
            assert!(c.attachments.error.is_some());
        });
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    }

    #[gpui::test]
    fn removing_or_taking_attachments_clears_warning_and_stale_errors(cx: &mut TestAppContext) {
        let dir = crate::shell::scratch_dir::ScratchDir::new("attachments-clear-error");
        let kept = dir.join("kept.txt");
        std::fs::write(&kept, "ok").unwrap();
        let composer = cx.new(|_| Composer {
            attachments: Attachments {
                paths: vec![kept.clone()],
                error: Some("Attachments must total 20 MB or less.".into()),
                ..Default::default()
            },
        });
        composer.update(cx, |c, _| {
            assert_eq!(c.attachments.remove(0), Some(kept.clone()));
            assert_eq!(c.attachments.error, None);
            c.attachments.paths.push(kept.clone());
            c.attachments.error = Some("Attachments must total 20 MB or less.".into());
            assert_eq!(c.attachments.take(), vec![kept.clone()]);
            assert_eq!(c.attachments.error, None);
        });
        // Removing a chip while an earlier failing validation is in flight
        // keeps the warning cleared when that stale read finishes.
        composer.update(cx, |c, cx| {
            c.attachments.paths.push(kept.clone());
            c.attachments.add(vec![dir.join("missing.txt")], field, cx);
            assert!(c.attachments.reading);
            assert_eq!(c.attachments.remove(0), Some(kept));
        });
        cx.run_until_parked();
        composer.read_with(cx, |c, _| {
            assert!(!c.attachments.reading);
            assert_eq!(c.attachments.error, None);
        });
    }
}
