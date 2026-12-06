//! The transcript's own link menu, beside its selection and file context.
use super::*;
use crate::link_menu::{HINT_ROWS, OpenMenu, Target, error_toast, needs_locating, run_action};
use crate::popover::MenuEvent;
use gpui::AnyElement;

#[derive(Default)]
pub(super) struct State {
    pub(super) open: Option<OpenMenu>,
    error: Option<String>,
}
impl TranscriptView {
    #[cfg(test)]
    pub(crate) fn has_open_link_menu(&self) -> bool {
        self.links.open.is_some()
    }
    /// The rows `existing_or_located` reads, copied for a background lookup.
    pub(crate) fn link_hint_rows(&self) -> Vec<Row> {
        self.source[self.source.len().saturating_sub(HINT_ROWS)..].to_vec()
    }
    /// `link_hint_rows`, when `path` has to be looked up at all.
    fn hint_rows_for(&self, path: &str) -> Vec<Row> {
        if needs_locating(path) {
            self.link_hint_rows()
        } else {
            Vec::new()
        }
    }
    pub(super) fn open_link_menu(
        &mut self,
        request: &markdown::LinkMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = (match self.mono_link_scope().cloned() {
            Some(scope) => Target::resolve_mono(&request.url, scope),
            None => Target::resolve(&request.url, self.file_link_base.as_deref()),
        }) else {
            return;
        };
        self.selection.hide_menu();
        self.links.error = None;
        self.links.open = None;
        // Replacing an open menu must restore to the transcript, rather than
        // retaining a focus handle owned by the menu that is being discarded.
        if let Some(focus) = &self.selection_focus {
            window.focus(focus, cx);
        }
        self.links.open = Some(OpenMenu::new(
            target,
            request.position,
            window,
            cx,
            |this, target, event, window, cx| {
                this.links.open = None;
                if let MenuEvent::Picked(id, _) = event {
                    this.run_link_action(id, target, window, cx);
                }
                cx.notify();
            },
        ));
        cx.notify();
    }
    fn run_link_action(
        &mut self,
        action: &str,
        target: &Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = match target {
            Target::File { path, .. } => self.hint_rows_for(path),
            Target::MonoFile { .. } => self.link_hint_rows(),
            Target::Web(_) => Vec::new(),
        };
        let Some(work) = run_action(action, target, rows, window, cx) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Err(error) = work.await {
                let _ = this.update(cx, |this, cx| {
                    this.links.error = Some(error);
                    cx.notify();
                });
            }
        })
        .detach();
    }
    pub(super) fn link_overlays(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.weak_entity();
        div()
            .absolute()
            .inset_0()
            .when_some(self.links.open.as_ref(), |d, open| {
                d.child(open.popover(cx))
            })
            .when_some(self.links.error.clone(), |d, error| {
                d.child(error_toast("transcript-link-error", error, move |_, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.links.error = None;
                        cx.notify();
                    });
                }))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn hint_rows_are_copied_only_for_a_file_that_has_to_be_found(cx: &mut TestAppContext) {
        let folder = crate::shell::scratch_dir::ScratchDir::new("link-hints");
        let existing = folder.join("present.rs");
        std::fs::write(&existing, "fn main() {}").unwrap();
        let missing = folder.join("absent.rs");
        let view = cx.new(|_| TranscriptView::new());
        view.update(cx, |view, cx| {
            let row = |role: &str, text: &str| Row {
                role: role.into(),
                text: text.into(),
                first: true,
                sent_at: None,
                action: None,
            };
            view.patch(0, vec![row("user", "Look"), row("assistant", "Done")], cx);
            assert!(view.hint_rows_for(&existing.to_string_lossy()).is_empty());
            assert_eq!(view.hint_rows_for(&missing.to_string_lossy()).len(), 2);
        });
    }
}
