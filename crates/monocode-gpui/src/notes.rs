//! The desktop Notes split view, backed by the same notes and image assets.
mod preview;

use crate::ui::AnchorSlot;
use crate::ui::{icon, icon_button};
use crate::{
    explorer::DraggedFile,
    input::{self, Input},
    popover::{Anchor, popover},
    store::Database,
    theme::*,
};
use gpui::{
    AnyElement, App, ClipboardItem, Context, CursorStyle, Entity, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, FontWeight, KeyBinding, MouseButton, Role, Subscription, Task, Window,
    actions, div, prelude::*, px,
};
use monocode_core::notes::{self, Note};
use std::{collections::HashMap, path::PathBuf, time::Duration};

actions!(notes, [Dismiss]);

/// Escape closes the project picker, then saves and closes Notes.
pub(crate) fn bind(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", Dismiss, Some("Notes"))]);
}

pub(crate) enum Event {
    Close,
    OpenSource(i64),
    AddToChat(Note),
}

pub(crate) struct Notes {
    store: Database,
    notes: Vec<Note>,
    index: NoteIndex,
    selected: Option<String>,
    query: Entity<Input>,
    title: Entity<Input>,
    body: Entity<Input>,
    tag: Entity<Input>,
    project_query: Entity<Input>,
    project_anchor: AnchorSlot,
    project_open: bool,
    cwd: String,
    projects: Vec<String>,
    appearances: Entity<crate::appearances::Appearances>,
    source: bool,
    modes: HashMap<String, bool>,
    document: Option<Entity<preview::Preview>>,
    dirty: bool,
    revision: u64,
    loading: bool,
    error: Option<String>,
    debounce: Option<Task<()>>,
    image_busy: bool,
    image_drag: bool,
    list_width: f32,
    resize: Option<(f32, f32)>,
    _subscriptions: Vec<Subscription>,
}

/// What the list filters and shows for each note, rebuilt only when the saved
/// note changes so a keystroke in the filter never re-reads the bodies.
#[derive(Default)]
struct NoteIndex {
    rows: HashMap<String, NoteRow>,
}
struct NoteRow {
    stamp: (i64, usize, usize, usize),
    title: String,
    body: String,
    slug: String,
    preview: String,
}
impl NoteIndex {
    fn sync(&mut self, notes: &[Note]) {
        for note in notes {
            let stamp = (
                note.updated_at,
                note.title.len(),
                note.body.len(),
                note.slug.len(),
            );
            if self
                .rows
                .get(&note.id)
                .is_some_and(|row| row.stamp == stamp)
            {
                continue;
            }
            self.rows.insert(
                note.id.clone(),
                NoteRow {
                    stamp,
                    title: note.title.to_lowercase(),
                    body: note.body.to_lowercase(),
                    slug: note.slug.to_lowercase(),
                    preview: note.preview(),
                },
            );
        }
        if self.rows.len() > notes.len() {
            let ids: std::collections::HashSet<_> = notes.iter().map(|note| &note.id).collect();
            self.rows.retain(|id, _| ids.contains(id));
        }
    }

    /// [`Note::matches`] over the cached lowercase text; `needle` is already
    /// trimmed and lowercased.
    fn matches(&self, note: &Note, needle: &str) -> bool {
        let Some(row) = self.rows.get(&note.id) else {
            return note.matches(needle);
        };
        needle.is_empty()
            || [&row.title, &row.body, &row.slug]
                .iter()
                .any(|value| value.contains(needle))
            || note
                .tags
                .iter()
                .any(|tag| tag.contains(needle.trim_start_matches('#')))
            || note
                .project_name()
                .is_some_and(|name| name.to_lowercase().contains(needle))
    }

    fn preview(&self, id: &str) -> &str {
        self.rows.get(id).map_or("", |row| row.preview.as_str())
    }
}

impl EventEmitter<Event> for Notes {}
impl Focusable for Notes {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.focus_handle(cx)
    }
}

impl Notes {
    pub(crate) fn new(store: Database, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| Input::field("Filter notes", "Filter notes", content(0.4), cx));
        query.update(cx, |input, _| input.set_font_size(12.));
        let title = cx.new(|cx| {
            let mut input = Input::field("Note title", "Untitled", content(0.35), cx);
            input.set_font_size(20.);
            input.set_max_chars(notes::MAX_TITLE);
            input
        });
        let body = cx.new(|cx| {
            let mut input = Input::editor(cx);
            input.set_font_size(13.);
            input.set_editor_path("note.md".into());
            input.set_max_chars(notes::MAX_BODY);
            input
        });
        let tag = cx.new(|cx| {
            let mut input = Input::field("Add note tag", "Add tag…", content(0.35), cx);
            input.set_font_size(11.);
            input.set_max_chars(notes::MAX_TAG_LENGTH + 1);
            input
        });
        let project_query =
            cx.new(|cx| Input::field("Find project", "Find project…", content(0.4), cx));
        let appearances = crate::appearances::Appearances::global(cx);
        let subscriptions = vec![
            cx.observe(&appearances, |_, _, cx| cx.notify()),
            cx.subscribe(&query, |_, _, _: &input::Changed, cx| cx.notify()),
            cx.subscribe(&title, |this, _, _: &input::Changed, cx| this.edited(cx)),
            cx.subscribe(&body, |this, _, _: &input::Changed, cx| {
                this.highlight_source(cx);
                this.edited(cx);
            }),
            cx.subscribe(&body, |this, _, event: &input::Rejected, cx| {
                this.error = Some(event.0.into());
                cx.notify();
            }),
            cx.subscribe(&tag, |this, _, _: &input::Changed, cx| {
                if this.tag.read(cx).text().ends_with(',') {
                    this.add_tag(cx);
                }
            }),
            cx.subscribe(&tag, |this, _, _: &input::Submitted, cx| this.add_tag(cx)),
            cx.subscribe(&title, |this, _, _: &input::Submitted, cx| this.flush(cx)),
            cx.subscribe(&project_query, |_, _, _: &input::Changed, cx| cx.notify()),
            cx.on_blur(&title.focus_handle(cx), window, |this, _, cx| {
                this.flush(cx)
            }),
            cx.on_blur(&tag.focus_handle(cx), window, |this, _, cx| {
                this.add_tag(cx)
            }),
        ];
        let mut this = Self {
            store,
            notes: Vec::new(),
            index: NoteIndex::default(),
            selected: None,
            query,
            title,
            body,
            tag,
            project_query,
            project_anchor: AnchorSlot::default(),
            project_open: false,
            cwd: String::new(),
            projects: Vec::new(),
            appearances,
            source: false,
            modes: HashMap::new(),
            document: None,
            dirty: false,
            revision: 0,
            loading: true,
            error: None,
            debounce: None,
            image_busy: false,
            image_drag: false,
            list_width: 280.,
            resize: None,
            _subscriptions: subscriptions,
        };
        this.refresh(cx);
        this
    }

    fn project_label(&self, path: &str, cx: &App) -> String {
        self.appearances.read(cx).label(path)
    }

    fn project_mark(&self, path: &str, side: f32, cx: &App) -> AnyElement {
        self.appearances.read(cx).mark(path, side)
    }

    fn highlight_source(&self, cx: &mut Context<Self>) {
        let text = self.body.read(cx).text().clone();
        let mut at = 0;
        let mut analysis = crate::file_editor::analysis::Analysis::default();
        for line in text.split_inclusive('\n') {
            let start = at;
            at += line.len();
            let trimmed = line.trim_start_matches(' ');
            let count = trimmed.bytes().take_while(|byte| *byte == b'#').count();
            if line.len() - trimmed.len() <= 3
                && (1..=6).contains(&count)
                && trimmed[count..].starts_with(char::is_whitespace)
            {
                analysis.tokens.push(crate::file_editor::analysis::Token {
                    from: start,
                    to: at - usize::from(line.ends_with('\n')),
                    kind: crate::syntax::SyntaxKind::Heading,
                });
            }
        }
        self.body
            .update(cx, |input, cx| input.set_editor_analysis(analysis, cx));
    }

    pub(crate) fn set_context(
        &mut self,
        cwd: String,
        projects: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.cwd = cwd;
        self.projects = projects;
        cx.notify();
    }

    pub(crate) fn count(&self) -> Option<usize> {
        (!self.loading).then_some(self.notes.len())
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.flush(cx);
        if self.dirty {
            return;
        }
        let revision = self.revision;
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            store.flush_writes().await;
            store.read(|db| db.list_notes())
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                if this.revision != revision {
                    return;
                }
                match result {
                    Ok(mut notes) => {
                        // Preserve edits made while the refresh was in flight.
                        if this.dirty
                            && let Some(draft) = this.draft(cx)
                        {
                            notes.retain(|note| note.id != draft.id);
                            notes.insert(0, draft);
                        }
                        this.notes = notes;
                        let next = this
                            .selected
                            .clone()
                            .filter(|id| this.notes.iter().any(|note| &note.id == id))
                            .or_else(|| this.notes.first().map(|note| note.id.clone()));
                        if !this.dirty || next != this.selected || this.document.is_none() {
                            this.load_selection(next, cx);
                        }
                        this.error = None;
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn selected_note(&self) -> Option<&Note> {
        self.notes
            .iter()
            .find(|note| Some(&note.id) == self.selected.as_ref())
    }

    fn draft(&self, cx: &App) -> Option<Note> {
        let mut note = self.selected_note()?.clone();
        note.title = self.title.read(cx).text().to_string();
        note.body = self.body.read(cx).text().to_string();
        Some(note)
    }

    fn edited(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        self.revision = self.revision.wrapping_add(1);
        self.error = None;
        self.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = this.update(cx, |this, cx| this.persist(false, cx));
        }));
        cx.notify();
    }

    /// Serializing at the editor boundary means a delayed save never overwrites
    /// a newer edit or resurrects a deleted note.
    pub(crate) fn flush(&mut self, cx: &mut Context<Self>) {
        self.add_tag(cx);
        self.persist(true, cx);
    }

    fn persist(&mut self, finalize: bool, cx: &mut Context<Self>) {
        self.debounce = None;
        let Some(mut draft) = self.draft(cx) else {
            return;
        };
        let saved_title = self
            .notes
            .iter()
            .find(|note| note.id == draft.id)
            .map(|note| note.title.clone())
            .unwrap_or_default();
        if !self.dirty && !(finalize && (draft.slug_pending || draft.title != saved_title)) {
            return;
        }
        self.dirty = true;
        if draft.title.trim().is_empty() {
            draft.title = if finalize {
                notes::title(&draft.body)
            } else {
                saved_title
            };
        }
        let note_id = draft.id.clone();
        self.revision = self.revision.wrapping_add(1);
        let save_revision = self.revision;
        let upsert = draft.upsert(finalize);
        self.dirty = false;
        self.error = None;
        if let Some(note) = self.notes.iter_mut().find(|note| note.id == note_id) {
            note.title = upsert.title.clone();
            note.body = upsert.body.clone();
            note.tags = upsert.tags.clone();
            note.source_cwd = upsert.source_cwd.clone();
            if finalize {
                note.slug_pending = false;
            }
        }
        let task = self
            .store
            .write(cx, move |store| store.upsert_note(&upsert));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(saved) => {
                        if this.revision == save_revision {
                            this.notes.retain(|note| note.id != saved.id);
                            this.notes.push(saved.clone());
                            this.notes.sort_by(|a, b| {
                                b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id))
                            });
                            if finalize && this.selected.as_deref() == Some(&note_id) {
                                this.title.update(cx, |input, cx| {
                                    input.set_text_silently(saved.title.clone(), cx)
                                });
                            }
                            this.error = None;
                        }
                    }
                    Err(error) => {
                        this.error = Some(format!("Could not save note: {error}"));
                        if this.selected.as_deref() == Some(&note_id)
                            && this.revision == save_revision
                        {
                            this.dirty = true;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&id) {
            return;
        }
        self.flush(cx);
        if self.dirty {
            return;
        }
        self.load_selection(Some(id), cx);
    }

    fn load_selection(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.project_open = false;
        self.selected = id;
        self.dirty = false;
        self.error = None;
        let note = self
            .notes
            .iter()
            .find(|note| Some(&note.id) == self.selected.as_ref())
            .cloned();
        self.title.update(cx, |input, cx| {
            input.set_text_silently(
                note.as_ref()
                    .map(|note| note.title.clone())
                    .unwrap_or_default(),
                cx,
            )
        });
        self.body.update(cx, |input, cx| {
            input.set_text_silently(
                note.as_ref()
                    .map(|note| note.body.clone())
                    .unwrap_or_default(),
                cx,
            )
        });
        self.highlight_source(cx);
        self.body
            .update(cx, |input, cx| input.set_word_wrap(true, cx));
        self.tag
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.source = note.as_ref().is_some_and(|note| {
            self.modes
                .get(&note.id)
                .copied()
                .unwrap_or(note.body.trim().is_empty() && note.title == "Untitled")
        });
        self.update_preview(cx);
        cx.notify();
    }

    fn update_preview(&mut self, cx: &mut Context<Self>) {
        self.document = self.draft(cx).map(|note| {
            let data_dir = self.store.data_dir();
            cx.new(|_| {
                preview::Preview::new(
                    &note.body,
                    note.source_cwd.as_deref().unwrap_or(&self.cwd),
                    data_dir,
                )
            })
        });
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush(cx);
        if self.dirty {
            return;
        }
        let cwd = self.cwd.clone();
        let task = self
            .store
            .write(cx, move |store| store.create_note(Some(cwd)));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(note) => {
                        this.revision = this.revision.wrapping_add(1);
                        let id = note.id.clone();
                        this.notes.insert(0, note);
                        this.query
                            .update(cx, |input, cx| input.set_text(String::new(), cx));
                        this.load_selection(Some(id), cx);
                        window.focus(&this.body.focus_handle(cx), cx);
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.debounce = None;
        self.revision = self.revision.wrapping_add(1);
        self.notes.retain(|note| note.id != id);
        self.modes.remove(&id);
        self.dirty = false;
        self.load_selection(self.notes.first().map(|note| note.id.clone()), cx);
        let task = self.store.write(cx, move |store| store.delete_note(&id));
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(error);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn add_tag(&mut self, cx: &mut Context<Self>) {
        let text = self
            .tag
            .read(cx)
            .text()
            .trim()
            .trim_end_matches(',')
            .to_owned();
        if text.is_empty() {
            return;
        }
        self.tag
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if let Some(note) = self
            .notes
            .iter_mut()
            .find(|note| Some(&note.id) == self.selected.as_ref())
        {
            let tags = notes::normalize_tags(&[note.tags.clone(), vec![text]].concat());
            if tags != note.tags {
                note.tags = tags;
                self.edited(cx);
            }
        }
    }

    fn remove_tag(&mut self, tag: &str, cx: &mut Context<Self>) {
        if let Some(note) = self
            .notes
            .iter_mut()
            .find(|note| Some(&note.id) == self.selected.as_ref())
        {
            note.tags.retain(|saved| saved != tag);
            self.edited(cx);
        }
    }

    fn move_project(&mut self, path: String, cx: &mut Context<Self>) {
        if let Some(note) = self
            .notes
            .iter_mut()
            .find(|note| Some(&note.id) == self.selected.as_ref())
        {
            note.source_cwd = Some(path);
            self.revision = self.revision.wrapping_add(1);
            self.dirty = true;
            self.persist(false, cx);
            self.update_preview(cx);
        }
        self.project_open = false;
        cx.notify();
    }

    fn add_images(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() || self.image_busy {
            return;
        }
        let Some(id) = self.selected.clone() else {
            return;
        };
        let range = if self.source {
            self.body.read(cx).selection_range()
        } else {
            let length = self.body.read(cx).text().len();
            length..length
        };
        let store = self.store.clone();
        self.image_busy = true;
        self.image_drag = false;
        let work = cx.background_executor().spawn(async move {
            store.flush_writes().await;
            if store.read(|s| Ok(s.get_note(&id)?.is_none()))? {
                return Err("Note no longer exists".into());
            }
            let data_dir = store.data_dir();
            let mut images = Vec::new();
            let mut failure = None;
            for path in paths {
                match monocode_core::store::copy_note_image(data_dir, &id, &path) {
                    Ok(image) => images.push(image),
                    Err(error) => failure = Some(error),
                }
            }
            if images.is_empty() {
                return Err(
                    failure.unwrap_or_else(|| "Drop a PNG, JPG, GIF, WebP, or SVG image.".into())
                );
            }
            Ok((id, images))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.image_busy = false;
                match result {
                    Ok((id, images)) => {
                        let block = images
                            .iter()
                            .map(notes::image_markdown)
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        if this.selected.as_deref() == Some(&id) {
                            let text = this.body.read(cx).text().to_string();
                            let from = range.start.min(text.len());
                            let to = range.end.max(from).min(text.len());
                            let range = if text.is_char_boundary(from) && text.is_char_boundary(to)
                            {
                                from..to
                            } else {
                                text.len()..text.len()
                            };
                            let before = &text[..range.start];
                            let after = &text[range.end..];
                            let leading = if before.is_empty() || before.ends_with("\n\n") {
                                ""
                            } else if before.ends_with('\n') {
                                "\n"
                            } else {
                                "\n\n"
                            };
                            let trailing = if after.is_empty() || after.starts_with("\n\n") {
                                ""
                            } else if after.starts_with('\n') {
                                "\n"
                            } else {
                                "\n\n"
                            };
                            let insert = format!("{leading}{block}{trailing}");
                            let cursor = leading.len() + block.len();
                            this.body.update(cx, |input, cx| {
                                input.replace_bytes(range, &insert, cursor, cx)
                            });
                            this.edited(cx);
                            this.update_preview(cx);
                            if this.source {
                                window.focus(&this.body.focus_handle(cx), cx);
                            }
                        } else if let Some(note) = this.notes.iter_mut().find(|note| note.id == id)
                        {
                            this.revision = this.revision.wrapping_add(1);
                            // Finish a drop on its original note after navigation.
                            note.body = format!(
                                "{}{}{}",
                                note.body,
                                if note.body.is_empty() || note.body.ends_with("\n\n") {
                                    ""
                                } else {
                                    "\n\n"
                                },
                                block
                            );
                            let update = note.upsert(false);
                            let task = this
                                .store
                                .write(cx, move |store| store.upsert_note(&update));
                            cx.spawn(async move |this, cx| {
                                if let Err(error) = task.await {
                                    let _ = this.update(cx, |this, cx| {
                                        this.error = Some(error);
                                        cx.notify();
                                    });
                                }
                            })
                            .detach();
                        }
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn project_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.project_query.read(cx).text().to_lowercase();
        let mut projects = self.projects.clone();
        if notes::is_project(&self.cwd) {
            projects.insert(0, self.cwd.clone());
        }
        for note in &self.notes {
            if let Some(path) = note
                .source_cwd
                .as_ref()
                .filter(|path| notes::is_project(path))
            {
                projects.push(path.clone());
            }
        }
        let mut seen = std::collections::HashSet::new();
        projects.retain(|path| seen.insert(path.clone()) && path.to_lowercase().contains(&query));
        let weak = cx.weak_entity();
        popover(
            "note-project-picker",
            Anchor::Slot(self.project_anchor.clone()),
        )
        .width(300.)
        .max_height(340.)
        .on_dismiss(move |_, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.project_open = false;
                cx.notify();
            });
        })
        .child(
            div()
                .p_2()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().px_2().py_1().child(self.project_query.clone()))
                .child(
                    div()
                        .id("note-no-project")
                        .role(Role::Button)
                        .aria_label("No project")
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .text_size(px(12.))
                        .hover(|style| style.bg(content(0.08)))
                        .child("No project")
                        .on_click(cx.listener(|this, _, _, cx| this.move_project("~".into(), cx))),
                )
                .child(
                    div()
                        .id("note-project-results")
                        .min_h_0()
                        .overflow_y_scroll()
                        .children(projects.into_iter().enumerate().map(|(ix, path)| {
                            let name = monocode_core::files::leaf_name(&path);
                            div()
                                .id(("note-project", ix))
                                .role(Role::Button)
                                .aria_label(path.clone())
                                .px_2()
                                .py_1p5()
                                .rounded_md()
                                .text_size(px(12.))
                                .hover(|style| style.bg(content(0.08)))
                                .child(name)
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(10.))
                                        .text_color(content(0.4))
                                        .child(path.clone()),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.move_project(path.clone(), cx)
                                }))
                        })),
                ),
        )
        .into_any_element()
    }

    fn detail(&self, note: &Note, cx: &mut Context<Self>) -> AnyElement {
        let source = note.source_session_id.clone();
        let can_add = !self.body.read(cx).text().trim().is_empty();
        let project = div()
            .relative()
            .id("note-move-project")
            .role(Role::Button)
            .aria_label("Move note to project")
            .rounded_md()
            .px_1p5()
            .py_1()
            .hover(|style| style.bg(content(0.08)))
            .child(self.project_anchor.probe())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        note.source_cwd
                            .as_deref()
                            .map(|path| self.project_mark(path, 12., cx))
                            .unwrap_or_else(|| icon("folder", 12.).into_any_element()),
                    )
                    .child(
                        note.project_name()
                            .and(note.source_cwd.as_deref())
                            .map(|path| self.project_label(path, cx))
                            .unwrap_or_else(|| "No project".into()),
                    )
                    .child(icon("chevron-down", 11.)),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.project_open = !this.project_open;
                if this.project_open {
                    this.project_query
                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                    window.focus(&this.project_query.focus_handle(cx), cx);
                }
                cx.notify();
            }));
        let tags = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .text_size(px(11.))
            .child(div().mr(px(2.)).text_color(content(0.45)).child("Tags"))
            .children(note.tags.iter().enumerate().map(|(ix, tag)| {
                let tag = tag.clone();
                div()
                    .h(px(24.))
                    .max_w(px(192.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .bg(content(0.08))
                    .pl_2()
                    .pr_1()
                    .text_color(content(0.7))
                    .child(div().truncate().child(format!("#{tag}")))
                    .child(
                        div()
                            .id(("remove-note-tag", ix))
                            .role(Role::Button)
                            .aria_label(format!("Remove #{tag}"))
                            .size(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .hover(|style| style.bg(content(0.1)))
                            .child(icon("close", 10.))
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_tag(&tag, cx))),
                    )
            }))
            .when(note.tags.len() < notes::MAX_TAGS, |d| {
                d.child(div().min_w(px(80.)).flex_1().child(self.tag.clone()))
            });
        // Solid ink on the inverted fill: dark text on a light button in dark
        // mode, light text on a dark one in light mode.
        let mut ink = shell_fill();
        ink.a = 1.;
        let danger: gpui::Hsla = gpui::rgb(crate::ui::DANGER).into();
        let actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(
                div()
                    .id("note-add-to-chat")
                    .role(Role::Button)
                    .aria_label("Add to chat")
                    .h(px(28.))
                    .px_3()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(content(1.))
                    .text_color(ink)
                    .map(|d| {
                        if can_add {
                            d.cursor_pointer()
                                .hover(move |s| s.bg(content(0.85)).text_color(ink))
                        } else {
                            d.opacity(0.4)
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if can_add {
                            this.flush(cx);
                            if !this.dirty
                                && let Some(note) = this.draft(cx)
                            {
                                cx.emit(Event::AddToChat(note));
                            }
                        }
                    }))
                    .child("Add to chat"),
            )
            .child(
                div()
                    .id("delete-note")
                    .role(Role::Button)
                    .aria_label("Delete note")
                    .h(px(28.))
                    .px_3()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(danger)
                    .cursor_pointer()
                    .hover(|style| style.bg(content(0.08)))
                    .child(icon("trash", 14.).text_color(danger))
                    .child("Delete")
                    .on_click(cx.listener(|this, _, _, cx| this.delete(cx))),
            )
            .when_some(source, |d, source| {
                d.child(
                    div()
                        .id("note-source-session")
                        .role(Role::Button)
                        .aria_label("Open source conversation")
                        .rounded_md()
                        .px_2()
                        .py_1()
                        .text_size(px(12.))
                        .text_color(content(0.5))
                        .hover(|style| style.bg(content(0.08)))
                        .child("Source conversation")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.flush(cx);
                            if this.dirty {
                                return;
                            }
                            if let Some(id) = this.store.resolve_existing_session_id_cached(&source)
                            {
                                cx.emit(Event::OpenSource(id));
                            } else {
                                let store = this.store.clone();
                                let source = source.clone();
                                let work = cx.background_executor().spawn(async move {
                                    store.read(|s| Ok(s.resolve_existing_session_id(&source)))
                                });
                                cx.spawn(async move |this, cx| {
                                    let result = work.await;
                                    let _ = this.update(cx, |this, cx| match result {
                                        Ok(Some(id)) => cx.emit(Event::OpenSource(id)),
                                        Ok(None) => {
                                            this.error = Some(
                                                "Source conversation no longer exists.".into(),
                                            );
                                            cx.notify();
                                        }
                                        Err(error) => {
                                            this.error = Some(error);
                                            cx.notify();
                                        }
                                    });
                                })
                                .detach();
                            }
                        })),
                )
            })
            .child(
                icon_button("copy-note", "Copy note", "response-copy").on_click(cx.listener(
                    |this, _, _, cx| {
                        let body = this.body.read(cx).text().to_string();
                        cx.write_to_clipboard(ClipboardItem::new_string(body))
                    },
                )),
            );
        let tabs = div()
            .id("note-sections")
            .role(Role::TabList)
            .aria_label("Note sections")
            .h(px(PANE_HEADER_HEIGHT))
            .flex()
            .items_stretch()
            .gap_4()
            .border_b_1()
            .border_color(content(0.07))
            .children(
                [(false, "Preview"), (true, "Source")].map(|(source, label)| {
                    div()
                        .id(if source {
                            "note-source"
                        } else {
                            "note-preview"
                        })
                        .role(Role::Tab)
                        .aria_label(label)
                        .aria_selected(self.source == source)
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(content(if self.source == source { 1. } else { 0.5 }))
                        .when(self.source == source, |d| {
                            d.border_b_2().border_color(content(1.))
                        })
                        .hover(|style| style.text_color(content(1.)))
                        .child(label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.source = source;
                            if let Some(id) = &this.selected {
                                this.modes.insert(id.clone(), source);
                            }
                            if source {
                                window.focus(&this.body.focus_handle(cx), cx);
                            } else {
                                this.flush(cx);
                                this.update_preview(cx);
                            }
                            cx.notify();
                        }))
                }),
            );
        let image_drag = self.image_drag && cx.has_active_drag();
        let editor = div()
            .id("note-image-drop-zone")
            .relative()
            .min_h(px(448.))
            .rounded_lg()
            .border_1()
            .border_color(if image_drag {
                accent_color()
            } else {
                content(0.)
            })
            .on_drag_move::<ExternalPaths>(cx.listener(
                |this, event: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                    this.image_drag = event.bounds.contains(&event.event.position);
                    cx.notify();
                },
            ))
            .on_drag_move::<DraggedFile>(cx.listener(
                |this, event: &gpui::DragMoveEvent<DraggedFile>, _, cx| {
                    this.image_drag = event.bounds.contains(&event.event.position);
                    cx.notify();
                },
            ))
            .on_file_drop_exit(cx.listener(|this, _, _, cx| {
                this.image_drag = false;
                cx.notify();
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_images(paths.paths().to_vec(), cx)
            }))
            .on_drop(cx.listener(|this, file: &DraggedFile, _, cx| {
                this.add_images(vec![file.0.clone()], cx)
            }))
            .when(self.source, |d| {
                d.h(px((self.body.read(cx).editor_line_count() as f32 * 20.
                    + 16.)
                    .clamp(448., 2000.)))
                    .child(self.body.clone())
            })
            .when(!self.source, |d| {
                d.when_some(self.document.clone(), |d, preview| d.child(preview))
            })
            .when(image_drag || self.image_busy, |d| {
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded_lg()
                        .bg(pane_fill().opacity(0.9))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(content(0.7))
                        .child(if self.image_busy {
                            "Adding images…"
                        } else {
                            "Drop images here"
                        }),
                )
            });
        div()
            .id("note-detail")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(20.))
                    .w_full()
                    .max_w(px(1024.))
                    .mx_auto()
                    .p(px(32.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(12.))
                                    .text_color(content(0.5))
                                    .child(icon("note", 14.))
                                    .child("Note")
                                    .child(div().min_w_0().truncate().child(note.slug.clone()))
                                    .child(project),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.title.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(content(0.5))
                                    .child(format!("Updated {}", relative_time(note.updated_at))),
                            )
                            .child(tags)
                            .child(actions),
                    )
                    .child(tabs)
                    .child(editor),
            )
            .into_any_element()
    }
}

impl gpui::Render for Notes {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.query.read(cx).text().to_string();
        self.index.sync(&self.notes);
        let needle = query.trim().to_lowercase();
        let visible: Vec<&Note> = self
            .notes
            .iter()
            .filter(|note| self.index.matches(note, &needle))
            .collect();
        let list = div().relative().w(px(self.list_width)).h_full().flex_shrink_0().min_h_0().flex().flex_col().border_r_1().border_color(content(0.07))
            .child(div().h(px(PANE_HEADER_HEIGHT)).flex_shrink_0().px_2().flex().items_center().gap_1().border_b_1().border_color(content(0.07)).child(icon("search", 12.))
                .child(div().flex_1().min_w_0().child(self.query.clone()))
                .child(icon_button("create-note", "New note", "plus").on_click(cx.listener(|this, _, window, cx| this.create(window, cx)))))
            .child(div().id("notes-list").role(Role::ListBox).aria_label("Saved notes").flex_1().min_h_0().overflow_y_scroll().p(px(6.))
                .when(visible.is_empty(), |d| d.child(div().px_1p5().py_2().text_size(px(12.)).text_color(content(0.5)).child(if self.loading { "Loading notes…" } else if !query.trim().is_empty() { "No matching notes" } else { "No notes yet. Save a turn from the transcript, or create one here." })))
                .children(visible.iter().enumerate().map(|(ix, note)| {
                    let id = note.id.clone();
                    let active = self.selected.as_ref() == Some(&id);
                    let preview = self.index.preview(&note.id).to_owned();
                    div().id(("saved-note", ix)).role(Role::Button).aria_label(note.title.clone()).aria_selected(active).mb(px(2.)).px(px(10.)).py_2().rounded_md().text_color(content(0.8)).hover(|style| style.bg(content(0.05))).when(active, |d| d.bg(content(0.1)))
                        .child(div().flex().items_center().gap_2().text_size(px(11.)).text_color(content(0.45))
                            .child(div().flex_1().truncate().when_some(note.project_name().and(note.source_cwd.as_deref()), |d, path| d.child(div().flex().items_center().gap_1p5().child(self.project_mark(path, 12., cx)).child(self.project_label(path, cx)))))
                            .child(relative_time(note.updated_at)))
                        .child(div().mt_1().truncate().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(content(1.)).child(note.title.clone()))
                        .when(!preview.is_empty(), |d| d.child(div().mt_1().truncate().text_size(px(12.)).text_color(content(0.45)).child(preview)))
                        .when(!note.tags.is_empty(), |d| d.child(div().mt_1p5().flex().items_center().gap_1().overflow_hidden()
                            .children(note.tags.iter().take(3).map(|tag| div().max_w(px(96.)).truncate().rounded_sm().bg(content(0.08)).px_1p5().py(px(2.)).text_size(px(10.)).text_color(content(0.55)).child(format!("#{tag}"))))
                            .when(note.tags.len() > 3, |d| d.child(div().text_size(px(10.)).text_color(content(0.4)).child(format!("+{}", note.tags.len() - 3))))))
                        .on_click(cx.listener(move |this, _, _, cx| this.select(id.clone(), cx)))
                })))
            .child(div().id("resize-notes-list").role(Role::Splitter).aria_label("Resize notes list").absolute().top_0().bottom_0().right(px(-3.)).w(px(6.)).cursor(CursorStyle::ResizeLeftRight).hover(|style| style.bg(content(0.1)))
                .on_mouse_down(MouseButton::Left, cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| { if event.click_count == 2 { this.list_width = 280.; } else { this.resize = Some((event.position.x.as_f32(), this.list_width)); } cx.notify(); })));
        let detail = if let Some(note) = self.selected_note() {
            self.detail(note, cx)
        } else {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .text_size(px(13.))
                .text_color(content(0.45))
                .child(icon("note", 24.))
                .child("Select a note")
                .into_any_element()
        };
        div()
            .id("notes-view")
            .role(Role::Region)
            .aria_label("Notes")
            .size_full()
            .flex()
            .flex_col()
            .text_color(content(1.))
            .key_context("Notes")
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
                if this.project_open {
                    this.project_open = false;
                } else {
                    this.flush(cx);
                    if !this.dirty {
                        cx.emit(Event::Close);
                    }
                }
                cx.notify();
            }))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                if key == "enter"
                    && this.title.focus_handle(cx).is_focused(window)
                    && !this.title.read(cx).is_composing()
                {
                    this.flush(cx);
                    window.focus(&this.query.focus_handle(cx), cx);
                    cx.stop_propagation();
                } else if (event.keystroke.modifiers.platform || event.keystroke.modifiers.control)
                    && key == "s"
                {
                    this.flush(cx);
                    cx.stop_propagation();
                } else if (event.keystroke.modifiers.platform || event.keystroke.modifiers.control)
                    && key == "n"
                {
                    this.create(window, cx);
                    cx.stop_propagation();
                } else if key == "backspace"
                    && this.tag.focus_handle(cx).is_focused(window)
                    && this.tag.read(cx).text().is_empty()
                    && let Some(tag) = this.draft(cx).and_then(|note| note.tags.last().cloned())
                {
                    this.remove_tag(&tag, cx);
                }
            }))
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    if let Some((start, width)) = this.resize {
                        this.list_width = (width + event.position.x.as_f32() - start).clamp(
                            240.,
                            420_f32
                                .min(window.viewport_size().width.as_f32() * 0.5)
                                .max(240.),
                        );
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.resize = None),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.resize = None),
            )
            .child(div().flex_1().min_h_0().flex().child(list).child(detail))
            .when_some(self.error.clone(), |d, error| {
                d.child(
                    div()
                        .id("note-error")
                        .role(Role::Alert)
                        .flex_shrink_0()
                        .px_4()
                        .py_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(12.))
                        .text_color(gpui::rgb(crate::ui::DANGER))
                        .child(div().flex_1().child(error))
                        .child(
                            div()
                                .id("retry-note-save")
                                .role(Role::Button)
                                .aria_label("Retry saving note")
                                .underline()
                                .child("Retry")
                                .on_click(cx.listener(|this, _, _, cx| this.flush(cx))),
                        ),
                )
            })
            .when(self.project_open, |d| d.child(self.project_picker(cx)))
    }
}

fn relative_time(at: i64) -> String {
    let seconds = (monocode_core::time::now_ms() as i64 - at).max(0) / 1000;
    match seconds {
        0..60 => "now".into(),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        86400..604800 => format!("{}d", seconds / 86400),
        _ => monocode_core::time::date_label(at.max(0) as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowHandle};

    #[gpui::test]
    fn escape_closes_the_project_picker_before_the_notes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::input::bind(cx);
            bind(cx);
        });
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        store.create_note(Some("/work/app".into())).unwrap();
        let store = Database::new(store);
        let (window, notes) = crate::ui::testing::open_under_workspace(cx, |window, cx| {
            cx.new(|cx| Notes::new(store, window, cx))
        });
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = closed.clone();
        let subscription = cx.update(|cx| {
            cx.subscribe(&notes, move |_, event: &Event, _| {
                if matches!(event, Event::Close) {
                    seen.set(true);
                }
            })
        });
        window
            .update(cx, |_, window, cx| {
                notes.update(cx, |notes, cx| {
                    notes.project_open = true;
                    window.focus(&notes.query.focus_handle(cx), cx);
                })
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "escape");
        assert!(!notes.read_with(cx, |notes, _| notes.project_open));
        assert!(!closed.get());
        cx.simulate_keystrokes(window.into(), "escape");
        assert!(closed.get());
        let dismissed = window.read_with(cx, |host, _| host.dismissed).unwrap();
        assert!(!dismissed, "the shell's Escape never ran");
        drop(subscription);
    }

    fn note(id: &str, title: &str, body: &str) -> Note {
        Note {
            id: id.into(),
            slug: format!("{id}-slug"),
            title: title.into(),
            body: body.into(),
            tags: vec!["Work".to_lowercase()],
            source_session_id: None,
            source_cwd: Some("/work/app".into()),
            slug_pending: false,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn open(cx: &mut TestAppContext, notes: usize) -> WindowHandle<Notes> {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        for _ in 0..notes {
            store.create_note(Some("/work/app".into())).unwrap();
        }
        let store = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| Notes::new(store, window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        window
    }

    #[gpui::test]
    fn selecting_a_note_loads_it_without_marking_it_edited(cx: &mut TestAppContext) {
        let window = open(cx, 2);
        window
            .update(cx, |notes, _, cx| {
                assert!(notes.selected.is_some());
                assert!(!notes.dirty && notes.debounce.is_none());
                notes.error = Some("Source conversation no longer exists.".into());
                let other = notes.notes[1].id.clone();
                notes.select(other, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |notes, _, _| {
                assert!(
                    !notes.dirty && notes.debounce.is_none(),
                    "a load is not an edit, so it schedules no save"
                );
                assert!(
                    notes.error.is_none(),
                    "another note starts without the old error"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_title_and_tag_blur_handlers_exist_before_the_first_frame(cx: &mut TestAppContext) {
        cx.skip_drawing();
        let window = open(cx, 1);
        window
            .update(cx, |notes, _, _| {
                assert_eq!(notes._subscriptions.len(), 11);
            })
            .unwrap();
    }

    #[gpui::test]
    fn flushing_an_edit_leaves_the_note_clean(cx: &mut TestAppContext) {
        let window = open(cx, 1);
        window
            .update(cx, |notes, _, cx| {
                notes
                    .title
                    .update(cx, |input, cx| input.set_text("Plan".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |notes, _, cx| {
                assert!(notes.dirty);
                notes.flush(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |notes, _, _| {
                assert!(
                    !notes.dirty && notes.debounce.is_none(),
                    "writing the title back must not queue another write"
                );
                assert_eq!(notes.notes[0].title, "Plan");
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_projects_label_follows_its_appearance_while_notes_are_open(cx: &mut TestAppContext) {
        let window = open(cx, 0);
        let appearances = cx.update(crate::appearances::Appearances::global);
        window
            .update(cx, |notes, _, cx| {
                assert_eq!(notes.project_label("/work/app", cx), "app");
            })
            .unwrap();
        appearances.update(cx, |appearances, cx| {
            appearances.set(
                "/work/app".into(),
                monocode_core::project_appearance::ProjectAppearance {
                    name: "Shop".into(),
                    ..Default::default()
                },
                cx,
            )
        });
        window
            .update(cx, |notes, _, cx| {
                assert_eq!(notes.project_label("/work/app", cx), "Shop");
            })
            .unwrap();
    }

    #[test]
    fn the_index_filters_like_the_note_and_rebuilds_only_changed_notes() {
        let mut notes = vec![
            note("a", "Release Plan", "Ship on FRIDAY"),
            note("b", "Groceries", "milk"),
        ];
        let mut index = NoteIndex::default();
        index.sync(&notes);
        for query in ["", "plan", "friday", "#work", "app", "b-slug", "zzz"] {
            for note in &notes {
                assert_eq!(index.matches(note, query), note.matches(query), "{query}");
            }
        }
        assert_eq!(index.preview("a"), notes[0].preview());

        let kept = index.rows["b"].body.as_ptr();
        notes[0].body = "Ship on Monday".into();
        notes[0].updated_at = 2;
        index.sync(&notes);
        assert!(index.matches(&notes[0], "monday"));
        assert!(!index.matches(&notes[0], "friday"));
        assert_eq!(index.rows["b"].body.as_ptr(), kept, "b was left alone");

        notes.pop();
        index.sync(&notes);
        assert_eq!(index.rows.len(), 1);
    }

    #[gpui::test]
    fn note_mutations_on_ui_thread_skip_the_writer_mutex(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "monocode-notes-nonblocking-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("shot.png");
        std::fs::write(&image, b"png").unwrap();
        let store = monocode_core::store::Store::open(&dir.join("native.db")).unwrap();
        let n1 = store.create_note(Some("/work/app".into())).unwrap();
        let n2 = store.create_note(Some("/work/app".into())).unwrap();
        let db = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| Notes::new(db.clone(), window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let db = db.clone();
            move || {
                let _guard = db.lock().unwrap();
                held_tx.send(()).unwrap();
                let _ = done_rx.recv();
            }
        });
        held_rx.recv().unwrap();

        crate::store::forbid_store_locks(|| {
            window
                .update(cx, |notes, _, cx| {
                    notes.select(n2.id.clone(), cx);
                    notes.delete(cx);
                    notes.select(n1.id.clone(), cx);
                    notes.title.update(cx, |input, cx| {
                        input.set_text("Queued Note".into(), cx);
                    });
                    notes.body.update(cx, |input, cx| {
                        input.set_text("Body".into(), cx);
                    });
                    notes.persist(true, cx);
                    notes.add_images(vec![image.clone()], cx);
                })
                .unwrap();
        });

        let _ = done_tx.send(());
        holder.join().unwrap();
        cx.run_until_parked();

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let db = db.clone();
            move || {
                let _guard = db.lock().unwrap();
                held_tx.send(()).unwrap();
                let _ = done_rx.recv();
            }
        });
        held_rx.recv().unwrap();

        crate::store::forbid_store_locks(|| {
            window
                .update(cx, |notes, window, cx| {
                    notes.create(window, cx);
                })
                .unwrap();
        });

        let _ = done_tx.send(());
        holder.join().unwrap();
        cx.run_until_parked();

        let saved = db.read(|s| s.list_notes()).unwrap();
        assert_eq!(saved.len(), 2);
        assert!(saved.iter().all(|n| n.id != n2.id));
        let edited = saved.iter().find(|n| n.id == n1.id).unwrap();
        assert_eq!(edited.title, "Queued Note");
        assert!(edited.body.contains("Body"));
        assert_ne!(edited.body.trim(), "Body");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn queued_autosave_followed_by_finalize_applies_final_title(cx: &mut gpui::TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let note = store.create_note(Some("/work".into())).unwrap();
        let db = Database::new(store);
        let window = cx.update(|cx| {
            crate::input::bind(cx);
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| Notes::new(db.clone(), window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();

        window
            .update(cx, |notes, _, cx| {
                notes.select(note.id.clone(), cx);
                notes.title.update(cx, |input, cx| {
                    input.set_text(String::new(), cx);
                });
                notes.body.update(cx, |input, cx| {
                    input.set_text("# Derived Title\nContent".into(), cx);
                });
            })
            .unwrap();
        window
            .update(cx, |notes, _, cx| {
                notes.persist(false, cx);
                notes.persist(true, cx);
            })
            .unwrap();
        cx.run_until_parked();

        window
            .read_with(cx, |notes, cx| {
                assert_eq!(notes.title.read(cx).text().as_ref(), "Derived Title");
            })
            .unwrap();
    }
}
