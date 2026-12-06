use super::{ChooseFolder, Conversation, FUCHSIA_300, Launch, readiness::Blocker, tool_pill};
use crate::{composer_completion::Builtin, input, store::locked, theme::content, ui::icon};
use gpui::{
    AnyElement, Context, CursorStyle, Focusable, MouseButton, Role, Window, div, prelude::*, px,
};
use monocode_core::{
    agent::{Settings, TurnRequest},
    transcript::Role as RowRole,
};
use std::path::PathBuf;
pub(crate) struct StartOrchestration(pub monocode_core::orchestration::Plan);
pub(crate) struct StopOrchestration;

const TURN_MODES: [input::Command; 3] = [
    input::Command::Plan,
    input::Command::Operator,
    input::Command::Orchestrator,
];
/// The one mode `settings` sends the next turn in. Orchestrator outranks
/// Plan and Plan outranks Operator where stored settings carry several.
pub(super) fn turn_mode(settings: &Settings) -> Option<input::Command> {
    if settings.orchestrator {
        Some(input::Command::Orchestrator)
    } else if settings.plan {
        Some(input::Command::Plan)
    } else if settings.operator {
        Some(input::Command::Operator)
    } else {
        None
    }
}
/// Draft is the composer's own selection and sets no turn mode.
pub(super) fn set_turn_mode(settings: &mut Settings, mode: Option<input::Command>) {
    settings.plan = mode == Some(input::Command::Plan);
    settings.operator = mode == Some(input::Command::Operator);
    settings.orchestrator = mode == Some(input::Command::Orchestrator);
}

impl Conversation {
    pub(crate) fn request_folder(&mut self, cx: &mut Context<Self>) {
        if !self.mono.is_active() {
            self.composer
                .completion()
                .update(cx, |completion, cx| completion.dismiss(cx));
            cx.emit(ChooseFolder(self.composer.anchor().clone()));
            cx.notify();
        }
    }
    pub(crate) fn folder_chosen(&mut self, cx: &mut Context<Self>) {
        self.composer.set_folder_selected(true);
        let text = self.composer.input().read(cx).text().clone();
        if Builtin::AddToFolder.is_typed(text.trim()) {
            self.composer
                .input()
                .update(cx, |input, cx| input.set_text(format!("{text} "), cx));
        }
    }
    pub(crate) fn set_app_environment(
        &mut self,
        environment: std::collections::HashMap<String, String>,
    ) {
        self.composer.set_app_environment(environment);
    }
    /// Whether Operator access is permanently on for this local thread.
    pub(super) fn operator_enabled_in_thread(&self) -> bool {
        !self.is_remote() && self.settings.operator_enabled
    }
    /// Persistent non-interactive pill shown once `/operator` has run in this thread.
    pub(super) fn operator_pill(&self) -> Option<AnyElement> {
        if !self.operator_enabled_in_thread() {
            return None;
        }
        let color = input::Command::Operator.color();
        Some(
            div()
                .id("composer-operator-pill")
                .debug_selector(|| "composer-operator-pill".into())
                .role(Role::Status)
                .aria_label("Operator is on for this thread")
                .flex_shrink_0()
                .h(px(26.))
                .px(px(8.))
                .rounded_full()
                .flex()
                .items_center()
                .gap(px(5.))
                .bg(color.opacity(0.12))
                .text_size(px(12.))
                .text_color(color)
                .child(icon(input::Command::Operator.icon(), 13.).text_color(color))
                .child("Operator")
                .into_any_element(),
        )
    }
    /// The mode the next turn runs in.
    pub(super) fn turn_mode(&self) -> Option<input::Command> {
        turn_mode(&self.settings)
    }
    /// The composer's selection: Draft, or the next turn's mode.
    pub(super) fn mode(&self) -> Option<input::Command> {
        if self.follow_ups.draft_selected() {
            Some(input::Command::Draft)
        } else {
            self.turn_mode()
        }
    }
    pub(super) fn set_mode(&mut self, mode: Option<input::Command>) {
        self.follow_ups
            .set_draft_selected(mode == Some(input::Command::Draft));
        set_turn_mode(&mut self.settings, mode);
    }
    pub(crate) fn enable_mode(&mut self, mode: input::Command, cx: &mut Context<Self>) {
        if self.mode() != Some(mode) {
            self.toggle_mode(mode, cx);
        }
    }
    pub(crate) fn clear_mode(&mut self, mode: input::Command, cx: &mut Context<Self>) {
        if self.mode() == Some(mode) {
            // The input has already been edited. Clearing its old mode must
            // preserve the replacement text and the user's caret position.
            self.set_mode(None);
            self.save_settings(cx);
            cx.notify();
        }
    }
    pub(super) fn clear_submitted_mode(&mut self, cx: &mut Context<Self>) {
        // The accepted turn or queue item already owns its mode. The empty
        // composer starts a fresh draft.
        set_turn_mode(&mut self.settings, None);
        self.composer
            .input()
            .update(cx, |input, cx| input.selected_command(None, cx));
        self.save_settings(cx);
        cx.notify();
    }
    pub(crate) fn toggle_mode(&mut self, mode: input::Command, cx: &mut Context<Self>) {
        if self.is_remote()
            && matches!(
                mode,
                input::Command::Operator | input::Command::Orchestrator
            )
        {
            self.turn
                .set_status("This mode is not available on remote projects.");
            cx.notify();
            return;
        }
        if mode == input::Command::Operator
            && self.operator_enabled_in_thread()
            && self.mode() != Some(input::Command::Operator)
        {
            return;
        }
        let selected = (self.mode() != Some(mode)).then_some(mode);
        self.set_mode(selected);
        let selected = selected.map(input::Command::name);
        self.composer.input().update(cx, |input, cx| {
            let leading = input::Command::leading(input.text());
            if leading.map(input::Command::name) != selected {
                let body = leading.map_or(input.text().as_ref(), |mode| {
                    input.text()[mode.name().len() + 1..].trim_start()
                });
                let next =
                    selected.map_or_else(|| body.to_owned(), |name| format!("/{name} {body}"));
                input.set_text(next, cx);
            }
        });
        self.save_settings(cx);
        cx.notify();
    }
    pub(super) fn consume_mode_command(
        &mut self,
        mut text: String,
        cx: &mut Context<Self>,
    ) -> String {
        for mode in TURN_MODES {
            if let Some(rest) = monocode_core::composer::consume_command(&text, mode.name()) {
                let rest = rest.to_owned();
                set_turn_mode(&mut self.settings, Some(mode));
                self.save_settings(cx);
                text = if rest.is_empty() && mode == input::Command::Operator {
                    "Explain what you can do in MonoCode with the app CLI.".into()
                } else {
                    rest
                };
                break;
            }
        }
        text
    }
    pub(super) fn choose_attachments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files".into()),
        });
        let before = window.focused(cx);
        cx.spawn_in(window, async move |this, cx| {
            let picked = paths.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Ok(Ok(Some(paths))) = picked {
                    this.add_attachments(paths, cx);
                }
                // Hand focus back so typing continues, unless the user moved
                // it elsewhere (another session) while the panel was open.
                let now = window.focused(cx);
                if now.is_none() || now == before {
                    window.focus(&this.composer.input().focus_handle(cx), cx);
                }
            });
        })
        .detach();
    }
    pub(super) fn paste_attachments(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return false;
        };
        let store = self.store.clone();
        let id = self.summary.id;
        // Kept with the conversation so deleting it removes them.
        let dir = move || {
            Ok(locked(&store)?
                .thread_attachments_dir(id)?
                .unwrap_or_else(|| std::env::temp_dir().join("monocode-attachments")))
        };
        self.composer.attachments_mut().paste(
            clipboard,
            dir,
            |this: &mut Self| this.composer.attachments_mut(),
            cx,
        )
    }
    pub(super) fn add_attachments(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.composer.attachments_mut().add(
            paths,
            |this: &mut Self| this.composer.attachments_mut(),
            cx,
        );
    }
    pub(super) fn attachment_chips(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let photos = self.composer.attachments_mut().photos(cx).clone();
        if self.composer.attachments().is_empty()
            && self.composer.attachments().error.is_none()
            && !self.composer.attachments().reading
        {
            return None;
        }
        Some(
            div()
                .debug_selector(|| "composer-attachments".into())
                .px_3()
                .pt_3()
                .flex()
                .flex_wrap()
                .gap_1p5()
                .children(
                    self.composer
                        .attachments()
                        .paths
                        .iter()
                        .enumerate()
                        .map(|(ix, path)| {
                            let label = path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string();
                            let photo = photos.get(path).cloned();
                            let image = monocode_core::composer::image_mime(path).is_some();
                            let remove = div()
                                .id(("remove-attachment", ix))
                                .role(Role::Button)
                                .aria_label(format!("Remove {label}"))
                                .cursor_pointer()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(image, |d| {
                                    d.absolute()
                                        .top(px(-4.))
                                        .right(px(-4.))
                                        .size(px(20.))
                                        .rounded_full()
                                        .bg(content(0.2))
                                        .text_color(content(0.7))
                                        .hover(|s| s.bg(content(0.3)).text_color(content(1.)))
                                })
                                .when(!image, |d| {
                                    d.h(px(26.))
                                        .px(px(6.))
                                        .rounded_md()
                                        .bg(content(0.1))
                                        .text_color(content(1.))
                                        .hover(|s| s.bg(content(0.15)))
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .child(icon("close", if image { 12. } else { 10. }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if this.composer.attachments_mut().remove(ix).is_some() {
                                        cx.notify();
                                    }
                                }));
                            if image {
                                let preview = crate::image_lightbox::Open {
                                    source: crate::image_lightbox::Source::Path(path.clone()),
                                    alt: label.clone().into(),
                                };
                                return div()
                                    .id(("attachment", ix))
                                    .relative()
                                    .size(px(36.))
                                    .flex_shrink_0()
                                    .role(Role::Button)
                                    .focusable()
                                    .debug_selector(move || format!("composer-image-{ix}"))
                                    .aria_label(format!("Open {label} full screen"))
                                    .cursor(CursorStyle::PointingHand)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        window.dispatch_action(Box::new(preview.clone()), cx);
                                    })
                                    .children(photo)
                                    .child(remove)
                                    .into_any_element();
                            }
                            div()
                                .id(("attachment", ix))
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(content(0.06))
                                .text_size(px(11.))
                                .child(crate::file_icons::file_type_icon(
                                    &label,
                                    path.is_dir(),
                                    false,
                                    14.,
                                ))
                                .child(div().max_w(px(190.)).truncate().child(label))
                                .child(remove)
                                .into_any_element()
                        }),
                )
                .when(self.composer.attachments().reading, |d| {
                    d.child(
                        div()
                            .text_size(px(11.))
                            .text_color(content(0.5))
                            .child("Attaching…"),
                    )
                })
                .when_some(self.composer.attachments().error.clone(), |d, error| {
                    d.child(
                        div()
                            .text_size(px(11.))
                            .text_color(crate::ui::tinted(crate::ui::WARNING, 0.9))
                            .child(error),
                    )
                })
                .into_any_element(),
        )
    }
    pub(super) fn finish_orchestration_plan(&mut self, cx: &mut Context<Self>) {
        if !self.turn.planning_orchestration() {
            return;
        }
        self.turn.set_planning_orchestration(false);
        let rows = self.transcript.read(cx).source_rows();
        let start = rows
            .iter()
            .rposition(|row| row.role == RowRole::User)
            .unwrap_or(0);
        let text: String = rows[start..]
            .iter()
            .filter(|row| row.role == RowRole::Assistant)
            .map(|row| row.text.as_str())
            .collect();
        match monocode_core::orchestration::parse(&text) {
            Ok(plan) => self.turn.set_orchestration_plan(Some(plan)),
            Err(error) => self.turn.set_orchestration_error(Some(error)),
        }
    }
    pub(crate) fn set_orchestration_progress(
        &mut self,
        progress: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.turn.set_orchestration_progress(progress);
        if self.needs_history_restore() {
            self.load(cx);
        }
        cx.notify();
    }
    pub(crate) fn external_outcome(&self, cx: &gpui::App) -> (bool, String) {
        let rows = self.transcript.read(cx).source_rows();
        let start = rows
            .iter()
            .rposition(|row| row.role == RowRole::User)
            .unwrap_or(0);
        let text = monocode_core::response::prose(&rows[start..]);
        (
            self.is_ready(),
            monocode_core::util::text::limit(&format!("{}\n{}", self.turn.status(), text), 12_000),
        )
    }
    /// `external_outcome` without the reply: for a caller that keeps the
    /// transcript itself and only needs whether the turn succeeded, and why not.
    pub(crate) fn external_status(&self) -> (bool, String) {
        (self.is_ready(), self.turn.status().to_owned())
    }
    pub(crate) fn ready_for_external(&self, cx: &gpui::App) -> bool {
        !self.blocked_by(
            &[
                Blocker::HistoryUnloaded,
                Blocker::Loading,
                Blocker::EditingLastTurn,
                Blocker::Busy,
                Blocker::Stopping,
                Blocker::PreparingWorktree,
                Blocker::Attaching,
                Blocker::AccountSwitch,
                Blocker::ComposerText,
                Blocker::Attachments,
            ],
            cx,
        )
    }
    /// Managed runs must wait for history restoration and worktree setup as
    /// well as the provider, including submissions deferred by the editor.
    pub(crate) fn external_submission_pending(&self, cx: &gpui::App) -> bool {
        self.blocked_by(
            &[
                Blocker::Busy,
                Blocker::Stopping,
                Blocker::PreparingWorktree,
                Blocker::Attaching,
                Blocker::AccountSwitch,
                Blocker::Loading,
                Blocker::EditingLastTurn,
                Blocker::ExternalPrompt,
            ],
            cx,
        ) || (self.holds(Blocker::DeferredActions, cx) && self.history_ready())
    }
    /// An evicted history can be restored for a managed run; a user's draft
    /// or an already accepted message must keep ownership of this composer.
    pub(crate) fn available_for_managed_run(&self, cx: &gpui::App) -> bool {
        !self.blocked_by(
            &[
                Blocker::Busy,
                Blocker::Stopping,
                Blocker::PreparingWorktree,
                Blocker::Attaching,
                Blocker::AccountSwitch,
                Blocker::EditingLastTurn,
                Blocker::ExternalPrompt,
                Blocker::ComposerText,
                Blocker::Attachments,
                Blocker::QueuedMessages,
                Blocker::SavedDraft,
                Blocker::WorktreeRemoved,
            ],
            cx,
        )
    }
    pub(crate) fn send_coordinator_report(&mut self, prompt: String, cx: &mut Context<Self>) {
        if !self.history_ready() || self.turn.stopping() {
            self.defer_history_action(move |this, cx| this.send_coordinator_report(prompt, cx), cx);
            return;
        }
        let launch = Launch {
            request: TurnRequest {
                internal_message: true,
                ..Default::default()
            },
            ..Default::default()
        };
        self.launch_prompt(prompt, launch, cx);
    }
    pub(super) fn orchestration_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.turn.orchestration_plan().is_none()
            && self.turn.orchestration_error().is_none()
            && self.turn.orchestration_progress().is_none()
        {
            return None;
        }
        let mut card = div()
            .id("orchestration-card")
            .mb_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(crate::ui::tinted(FUCHSIA_300, 0.2))
            .bg(crate::ui::tinted(FUCHSIA_300, 0.04))
            .flex()
            .flex_col()
            .gap_2()
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon("share", 16.).text_color(crate::ui::tinted(FUCHSIA_300, 0.8)))
                    .child(
                        self.turn
                            .orchestration_plan()
                            .as_ref()
                            .map(|p| p.title.clone())
                            .unwrap_or_else(|| "Orchestrator".into()),
                    ),
            );
        if let Some(plan) = self.turn.orchestration_plan() {
            card = card
                .child(
                    div()
                        .text_color(content(0.6))
                        .child(monocode_core::util::text::limit(&plan.summary, 600)),
                )
                .child(
                    div()
                        .id("orchestration-tasks")
                        .max_h(px(200.))
                        .overflow_y_scroll()
                        .children(plan.tasks.iter().map(|task| {
                            div()
                                .py_1()
                                .child(format!("{} · {}", task.id, task.title))
                                .child(div().text_size(px(10.)).text_color(content(0.4)).child(
                                    format!(
                                        "{}{}",
                                        task.files.join(", "),
                                        if task.depends_on.is_empty() {
                                            String::new()
                                        } else {
                                            format!(" · after {}", task.depends_on.join(", "))
                                        }
                                    ),
                                ))
                        })),
                );
            if self.turn.orchestration_progress().is_none() {
                card = card.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            tool_pill("start-orchestration", "Start agents")
                                .bg(content(0.1))
                                .child("Start agents")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(plan) = this.turn.orchestration_plan().cloned() {
                                        cx.emit(StartOrchestration(plan));
                                    }
                                })),
                        )
                        .child(
                            tool_pill("dismiss-orchestration", "Dismiss plan")
                                .child("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.turn.set_orchestration_plan(None);
                                    cx.notify();
                                })),
                        ),
                );
            }
        }
        if let Some(error) = self.turn.orchestration_error() {
            card = card
                .child(
                    div()
                        .text_color(crate::ui::tinted(crate::ui::WARNING, 0.9))
                        .child(error.to_owned()),
                )
                .child(
                    tool_pill("dismiss-plan-error", "Dismiss")
                        .child("Dismiss")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.turn.set_orchestration_error(None);
                            cx.notify();
                        })),
                );
        }
        if let Some(progress) = self.turn.orchestration_progress() {
            card = card
                .child(div().text_color(content(0.6)).child(progress.to_owned()))
                .child(
                    tool_pill("stop-orchestration", "Stop agents")
                        .child("Stop agents")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(StopOrchestration))),
                );
        }
        Some(card.into_any_element())
    }
}
