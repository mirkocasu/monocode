use super::{Monos, panels::Field};
use crate::{input::Input, store::locked, theme::*};
use gpui::{AnyElement, Context, Entity, Focusable, MouseButton, Window, div, prelude::*, px};
use monocode_core::mono::{self, files};

impl Monos {
    pub(crate) fn reset_defaults(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Task<Result<(), String>> {
        let root = self.root.clone();
        let legacy = self.legacy_project(id);
        let id = id.to_owned();
        let target = id.clone();
        let work = cx.background_executor().spawn(async move {
            let current = files::load(&root, &target, legacy.as_deref())?;
            files::save(
                &root,
                &target,
                legacy.as_deref(),
                "SOUL.md",
                mono::DEFAULT_SOUL,
                Some(&current.soul_hash),
            )?;
            files::load(&root, &target, legacy.as_deref())
        });
        cx.spawn(async move |this, cx| {
            let files = work.await?;
            this.update(cx, |this, cx| {
                let mono = this.roster.get_mut(&id).ok_or("Mono no longer exists")?;
                mono.name.clear();
                let key = format!("{id}:SOUL.md");
                let soul = Field::File(key.clone());
                this.surfaces.editor.retain_fields(|field| field != &soul);
                this.surfaces.editor.file_versions.remove(&key);
                if this.roster.active.as_deref() == Some(&id) {
                    this.surfaces.editor.files = Some(files);
                }
                this.configure_chat(&id, cx);
                this.save(cx);
                Ok(())
            })
            .map_err(|e| e.to_string())?
        })
    }
    fn file_editor(
        &mut self,
        path: &str,
        text: String,
        hash: String,
        cx: &mut Context<Self>,
    ) -> Entity<Input> {
        let key = format!(
            "{}:{path}",
            self.roster.active.as_deref().unwrap_or_default()
        );
        let field_key = Field::File(key.clone());
        if let Some((old, old_hash)) = self.surfaces.editor.file_versions.get(&key)
            && old_hash != &hash
            && !self.surfaces.editor.saving_files.contains(&key)
            && let Some(field) = self
                .surfaces
                .editor
                .fields
                .get(&field_key)
                .filter(|f| f.read(cx).text().as_str() == old)
        {
            field.update(cx, |f, cx| f.set_text(text.clone(), cx));
            self.surfaces
                .editor
                .file_versions
                .insert(key.clone(), (text.clone(), hash.clone()));
        }
        self.surfaces
            .editor
            .file_versions
            .entry(key)
            .or_insert((text.clone(), hash));
        self.field(field_key, "Markdown", text, cx)
    }
    pub(super) fn soul_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let body = if let Some(files) = self.surfaces.editor.files.clone() {
            let editor = self.file_editor(
                "SOUL.md",
                files.soul.unwrap_or_default(),
                files.soul_hash,
                cx,
            );
            editor.update(cx, |v, cx| {
                v.set_placeholder("Who it is, and what it should always keep in mind", cx)
            });
            let focus = editor.focus_handle(cx);
            div()
                .id("mono-soul-editor")
                .debug_selector(|| "mono-soul-editor".into())
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px_3()
                .py_3()
                .font_family(crate::fonts::mono())
                .text_size(px(13.))
                .line_height(px(20.))
                .text_color(content(0.85))
                .on_mouse_down(MouseButton::Left, move |_, w, cx| w.focus(&focus, cx))
                .child(editor)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .p_6()
                .text_center()
                .text_size(px(12.))
                .text_color(content(0.45))
                .child("Loading…")
                .into_any_element()
        };
        div()
            .id("mono-soul-page")
            .debug_selector(|| "mono-soul-page".into())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(Self::settings_page_header("Soul"))
            .child(body)
            .into_any_element()
    }
    pub(super) fn settings_page_header(title: &'static str) -> gpui::Div {
        div()
            .h(px(TITLE_BAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .pl_4()
            .pr(px(44.))
            .border_b_1()
            .border_color(content(0.04))
            .text_size(px(13.))
            .font_weight(gpui::FontWeight::MEDIUM)
            .child(div().flex_1().min_w_0().child(title))
    }
    pub(super) fn bind_settings_blurs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let fields = self
            .surfaces
            .editor
            .fields
            .iter()
            .filter(|(key, _)| matches!(key, Field::File(_)))
            .map(|(_, field)| field.clone())
            .collect::<Vec<_>>();
        for field in fields {
            if self.surfaces.editor.field_blurs.insert(field.entity_id()) {
                let blur = cx.on_blur(&field.focus_handle(cx), window, |this, _, cx| {
                    this.save_open_file(cx)
                });
                self.surfaces.editor.observe_field(&field, blur);
            }
        }
    }
    pub(super) fn save_open_file(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.roster.active.clone() else {
            return;
        };
        let prefix = format!("{id}:");
        for (key, (old, hash)) in self.surfaces.editor.file_versions.clone() {
            let Some(path) = key.strip_prefix(&prefix).map(str::to_owned) else {
                continue;
            };
            let Some(field) = self.surfaces.editor.fields.get(&Field::File(key.clone())) else {
                continue;
            };
            let text = field.read(cx).text().to_string();
            if text == old
                || hash.is_empty()
                || !self.surfaces.editor.saving_files.insert(key.clone())
            {
                continue;
            }
            let root = self.root.clone();
            let legacy = self.legacy_project(&id);
            let id = id.clone();
            let target = id.clone();
            let content = text.clone();
            let work = cx.background_executor().spawn(async move {
                files::save(
                    &root,
                    &target,
                    legacy.as_deref(),
                    &path,
                    &content,
                    Some(&hash),
                )
                .map_err(|e| {
                    // What is on disk now becomes the version the next save
                    // goes over, so saving again keeps the editor's text.
                    let current = (e == files::SaveError::Conflict)
                        .then(|| files::read(&root, &target, legacy.as_deref(), &path).ok())
                        .flatten()
                        .map(|file| (file.text.unwrap_or_default(), file.hash));
                    (e, current)
                })
            });
            cx.spawn(async move |this, cx| {
                let result = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.surfaces.editor.saving_files.remove(&key);
                    match result {
                        Ok(hash) => {
                            this.surfaces.editor.file_versions.insert(key, (text, hash));
                            this.reload_files(&id, cx);
                        }
                        Err((e, current)) => {
                            if let Some(current) = current {
                                this.surfaces.editor.file_versions.insert(key, current);
                            }
                            this.error = Some(format!(
                                "Could not save: {e}. Your edits are still in the editor."
                            ))
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    pub(super) fn file_work(
        &mut self,
        id: String,
        work: impl FnOnce() -> Result<(), String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let work = cx.background_executor().spawn(async move { work() });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.reload_files(&id, cx);
                    }
                    Err(e) => this.error = Some(e),
                }
                this.changed(cx);
            });
        })
        .detach();
    }
    pub(super) fn reset_conversation(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = window.prompt(
            gpui::PromptLevel::Critical,
            "Reset conversation?",
            Some("The chat will be cleared. Its soul, memory and habits stay."),
            &["Cancel", "Reset"],
            cx,
        );
        let id = id.to_string();
        cx.spawn(async move |this, cx| {
            if prompt.await.ok() != Some(1) {
                return;
            }
            let _ = this.update(cx, |this, cx| this.clear_conversation(&id, cx));
        })
        .detach();
    }
    /// Starts the Mono's chat afresh, once confirmed here or on the phone.
    pub(super) fn clear_conversation(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(view) = self.roster.remove_chat(id) {
            view.update(cx, |v, cx| v.stop_if_busy(cx));
        }
        // A load still on its way would bring the old conversation back.
        self.forget_chat_load(id);
        if let Some(mono) = self.roster.get_mut(id) {
            mono.session_id = None;
            mono.unavailable_session = None;
            mono.seen_rows = 0;
            mono.outbox.clear();
        }
        self.save(cx);
        self.ensure_chat(id, cx);
    }
    pub(super) fn delete_mono(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = window.prompt(
            gpui::PromptLevel::Critical,
            "Delete mono?",
            Some("Its scheduled habits stop. Sessions and notes it created stay saved."),
            &["Cancel", "Delete"],
            cx,
        );
        let id = id.to_string();
        cx.spawn(async move |this, cx| {
            if prompt.await.ok() != Some(1) {
                return;
            }
            let _ = this.update(cx, |this, cx| this.remove_mono(&id, cx));
        })
        .detach();
    }
    /// Takes the Mono off the roster, once confirmed here or on the phone.
    pub(super) fn remove_mono(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(view) = self.roster.remove_chat(id) {
            view.update(cx, |v, cx| v.stop_if_busy(cx));
        }
        // Detach any running habit/heartbeat (including one waiting on a child
        // session) and release its scheduler slot so other Monos are never blocked.
        let removed_runs: Vec<i64> = self
            .scheduler
            .running
            .iter()
            .filter(|(_, run)| run.mono == id)
            .map(|(&session, _)| session)
            .collect();
        for session in removed_runs {
            if let Some(run) = self.scheduler.running.remove(&session) {
                run.view.update(cx, |v, cx| v.stop_if_busy(cx));
            }
            if self.scheduler.active_run == Some(session) {
                self.scheduler.active_run = None;
            }
        }
        if self
            .scheduler
            .starting
            .as_ref()
            .is_some_and(|(_, mono)| mono == id)
        {
            self.scheduler.starting = None;
            if self.scheduler.active_run == Some(-1) {
                self.scheduler.active_run = None;
            }
        }
        if self
            .scheduler
            .beat_ready
            .as_ref()
            .is_some_and(|(mono, _)| mono == id)
        {
            self.scheduler.beat_ready = None;
        }
        self.host.completion_work.retain(|(mono, _)| mono != id);
        self.hide_floating(id, cx);
        self.forget_chat_load(id);
        let documents = self
            .roster
            .get(id)
            .map(|m| m.documents.iter().map(|d| d.id.clone()).collect::<Vec<_>>());
        for document in documents.into_iter().flatten() {
            self.surfaces.docs.work.documents.remove(&document);
            self.forget_document_readers(&document);
        }
        self.roster.inflight.remove(id);
        self.stop_changes_for_mono(id, cx);
        self.surfaces.forget_mono(id);
        let files = format!("{id}:");
        self.surfaces
            .editor
            .file_versions
            .retain(|key, _| !key.starts_with(&files));
        self.surfaces.editor.retain_fields(|key| match key {
            Field::File(key) => !key.starts_with(&files),
            Field::MemoryEdit(mono, _) => mono != id,
            _ => true,
        });
        self.roster.data.monos.retain(|m| m.id != id);
        if self.roster.active.as_deref() == Some(id) {
            self.pause_changes(cx);
            self.clear_review(cx);
            self.surfaces.overview.route = None;
            self.surfaces
                .overview
                .details
                .update(cx, |details, cx| details.reset(cx));
            self.roster.active = None;
            self.forget_readers();
        }
        let store = self.store.clone();
        let mono = id.to_owned();
        let work = cx
            .background_executor()
            .spawn(async move { locked(&store)?.forget_mono_bodies(&mono) });
        self.surface(work, cx);
        self.save(cx);
        self.wake_tick(cx);
        cx.emit(super::NotificationChanged);
    }
}
