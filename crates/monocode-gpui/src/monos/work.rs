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
                    Ok(Some(document)) => {
                        this.surfaces
                            .docs
                            .work
                            .documents
                            .insert(id.clone(), document);
                        this.surfaces.docs.markdown.remove(&id);
                        this.surfaces.docs.html.remove(&id);
                    }
                    Ok(None) => {
                        this.surfaces.docs.work.documents.remove(&id);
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
    /// Drops every copy and view of a document, so it next opens as written.
    pub(super) fn forget_document(&mut self, id: &str) {
        self.surfaces.docs.work.documents.remove(id);
        self.surfaces.docs.markdown.remove(id);
        self.surfaces.docs.html.remove(id);
        self.surfaces.docs.visuals.remove(id);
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
                let Some(mono) = self_roster_mut(&mut this.roster, &id, session) else {
                    return;
                };
                let old_documents = mono.desktop_document_ids.clone();
                let changed = mono.apply_work(documents, launches).unwrap_or(false);
                if changed {
                    // Replace readers whose body changed while they were open.
                    for id in old_documents
                        .iter()
                        .chain(mono.documents.iter().map(|d| &d.id))
                    {
                        this.surfaces.docs.markdown.remove(id);
                        this.surfaces.docs.html.remove(id);
                        this.surfaces.docs.visuals.remove(id);
                        this.surfaces.docs.work.documents.remove(id);
                    }
                    if this.roster.active.as_deref() == Some(&id)
                        && let Some(Route::Document(document)) =
                            this.surfaces.overview.route.clone()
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
