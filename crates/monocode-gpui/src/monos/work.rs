//! Read selected Mono work metadata in the background, once per source revision.
use super::{Changed, Monos, panels::Route};
use crate::store::locked;
use gpui::Context;
use monocode_core::mono;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
type Revision = (u64, u64, u64);
#[derive(Default)]
pub(super) struct Cache {
    revisions: HashMap<String, Revision>,
    pending: HashSet<String>,
    checked: HashMap<String, std::time::Instant>,
    pub(super) documents: HashMap<String, mono::Document>,
    pub(super) loading_documents: HashSet<String>,
}
impl Cache {
    pub(super) fn forget(&mut self, mono: &str) {
        self.revisions.remove(mono);
        self.pending.remove(mono);
        self.checked.remove(mono);
    }
}
impl Monos {
    pub(super) fn open_document(&mut self, id: &str, cx: &mut Context<Self>) {
        // Visual documents carry their whole body from the chat projection.
        let (mono, written, visual) = self.current().map_or_else(Default::default, |mono| {
            (
                mono.id.clone(),
                mono.native_document(id).cloned(),
                mono.documents
                    .iter()
                    .any(|d| d.id == id && d.kind == "visual"),
            )
        });
        // A native body changes only through artifacts.write, which drops its copy.
        if visual || (written.is_some() && self.surfaces.docs.work.documents.contains_key(id)) {
            return;
        }
        if !self.surfaces.docs.work.loading_documents.insert(id.into()) {
            return;
        }
        let store = self.store.clone();
        let id = id.to_owned();
        let target = id.clone();
        let task = cx.background_executor().spawn(async move {
            let db = locked(&store)?;
            match written {
                Some(mut document) => {
                    document.body = db.mono_body(&mono, &target)?.unwrap_or_default();
                    Ok(Some(document))
                }
                None => db.mono_document(&target),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.surfaces.docs.work.loading_documents.remove(&id);
                match result {
                    // The open reader is rebuilt only if this body or creation time differs.
                    Ok(Some(document)) => {
                        this.surfaces
                            .docs
                            .work
                            .documents
                            .insert(id.clone(), document);
                    }
                    Ok(None) => {
                        // Deleted: its readers go too (`forget_document`), so a
                        // document created again under this id starts without
                        // the old selection.
                        this.forget_document(&id);
                        this.error = Some("Document unavailable. It may have been deleted.".into());
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not open this document: {error}"))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
    /// Drops every cached reader of document `id`.
    pub(super) fn forget_document_readers(&mut self, id: &str) {
        self.surfaces.docs.markdown.remove(id);
        self.surfaces.docs.html.remove(id);
        self.surfaces.docs.visuals.remove(id);
        self.surfaces.docs.visual_meta.remove(id);
    }
    /// Drops every cached reader, as when the panel moves to another Mono.
    pub(super) fn forget_readers(&mut self) {
        self.surfaces.docs.markdown.clear();
        self.surfaces.docs.html.clear();
        self.surfaces.docs.visuals.clear();
        self.surfaces.docs.visual_meta.clear();
        self.surfaces.overview.activity = None;
    }
    /// Drops every copy and view of a document and leaves its detail page if open.
    pub(super) fn forget_document(&mut self, id: &str) {
        self.surfaces.docs.work.documents.remove(id);
        self.forget_document_readers(id);
        if self.surfaces.overview.route == Some(Route::Document(id.into())) {
            self.surfaces.overview.route = None;
        }
    }
    /// Let the next `refresh_work` read the store without waiting out its
    /// once-a-second throttle.
    #[cfg(test)]
    pub(super) fn expire_work_check(&mut self) {
        self.surfaces.docs.work.checked.clear();
    }
    pub(super) fn refresh_work(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.surfaces.docs.work.pending.contains(id)
            || self
                .surfaces
                .docs
                .work
                .checked
                .get(id)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        let Some(session) = self.roster.get(id).and_then(|m| m.session_id) else {
            return;
        };
        self.surfaces.docs.work.pending.insert(id.into());
        self.surfaces
            .docs
            .work
            .checked
            .insert(id.into(), std::time::Instant::now());
        let previous = self.surfaces.docs.work.revisions.get(id).copied();
        let store = self.store.clone();
        let id = id.to_owned();
        let work = cx.background_executor().spawn(async move {
            let db = locked(&store)?;
            let revision = db.mono_work_revision(session)?;
            let data = if revision.is_some() && revision != previous {
                db.mono_work(session)?
            } else {
                None
            };
            Ok::<_, String>((revision, data))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.surfaces.docs.work.pending.remove(&id);
                let (revision, data) = match result {
                    Ok(value) => value,
                    Err(error) => {
                        this.error = Some(format!("Could not refresh this Mono’s work: {error}"));
                        cx.notify();
                        return;
                    }
                };
                if let Some(revision) = revision {
                    this.surfaces
                        .docs
                        .work
                        .revisions
                        .insert(id.clone(), revision);
                }
                let Some((documents, launches)) = data else {
                    return;
                };
                let is_active = this.roster.active.as_deref() == Some(&id);
                let Some(mono) = self_roster_mut(&mut this.roster, &id, session) else {
                    return;
                };
                let old_documents: Vec<String> =
                    mono.documents.iter().map(|d| d.id.clone()).collect();
                let changed = mono.apply_work(documents, launches).unwrap_or(false);
                if changed {
                    // Readers compare their body on render and rebuild only
                    // when it changed, so drop just the readers whose
                    // document is gone. Any refresh of this Mono's work can
                    // change a desktop body, so forget the loaded bodies:
                    // the open one is reloaded in place, the rest on open.
                    let open = is_active
                        .then(|| match &this.surfaces.overview.route {
                            Some(Route::Document(document)) => Some(document.clone()),
                            _ => None,
                        })
                        .flatten();
                    let gone: Vec<String> = old_documents
                        .iter()
                        .filter(|old| !mono.documents.iter().any(|d| &d.id == *old))
                        .cloned()
                        .collect();
                    let current_documents: Vec<String> =
                        mono.documents.iter().map(|d| d.id.clone()).collect();
                    for loaded in old_documents
                        .iter()
                        .chain(current_documents.iter())
                        .filter(|loaded| open.as_ref() != Some(*loaded))
                    {
                        this.surfaces.docs.work.documents.remove(loaded);
                    }
                    for gone in &gone {
                        this.forget_document(gone);
                    }
                    if let Some(document) = open
                        && !gone.iter().any(|g| g == &document)
                    {
                        this.open_document(&document, cx);
                    }
                    this.configure_chat(&id, cx);
                    this.refresh_cards(cx);
                    cx.emit(Changed::Roster);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}
fn self_roster_mut<'a>(
    roster: &'a mut super::roster::State,
    id: &str,
    session: i64,
) -> Option<&'a mut mono::Mono> {
    roster.get_mut(id).filter(|m| m.session_id == Some(session))
}
