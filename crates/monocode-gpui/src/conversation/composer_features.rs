use super::{
    ChooseFolder, Conversation, FUCHSIA_300, Launch, OrchestrationMenu, pill_label,
    readiness::Blocker, tool_pill,
};
use crate::{
    composer_completion::Builtin,
    input,
    pickers::{ModelPicked, cached_model_name, effort_name},
    popover::{MenuAction, MenuItem},
    store::locked,
    theme::content,
    ui::{icon, provider_icon, tinted},
};
use gpui::{
    AnyElement, Context, CursorStyle, Focusable, MouseButton, Role, SharedString, Window, div,
    prelude::*, px,
};
use monocode_core::{
    agent::{Settings, TurnRequest, control},
    catalog::{self, Model},
    provider::Kind,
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
/// Sets the next turn's mode.
pub(super) fn set_turn_mode(settings: &mut Settings, mode: Option<input::Command>) {
    settings.plan = mode == Some(input::Command::Plan);
    settings.operator = mode == Some(input::Command::Operator);
    settings.orchestrator = mode == Some(input::Command::Orchestrator);
}

impl Conversation {
    /// Configure both roles before asking the lead to prepare a plan. Keep the
    /// controls visible after the one-shot composer mode clears on submission.
    pub(super) fn orchestration_setup(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.is_remote() {
            return None;
        }
        let configured = self.settings.orchestrator
            || self.turn.planning_orchestration()
            || self.turn.orchestration_plan().is_some()
            || self.turn.orchestration_progress().is_some();
        if !configured {
            return None;
        }
        let running = self.turn.orchestration_progress().is_some();
        let lead_locked = self.turn.busy() || running;
        let worker = self.settings.orchestration_worker.as_ref();
        let worker_label = worker.map_or_else(
            || SharedString::from("Same as lead"),
            |worker| cached_model_name(Kind::from_id(&worker.provider), worker.model.as_deref()),
        );
        let row = div()
            .px_2()
            .pb_2()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .text_size(px(12.))
            .child(
                tool_pill("orchestration-toggle", "Toggle Orchestrator")
                    .debug_selector(|| "orchestration-toggle".into())
                    .when(self.settings.orchestrator, |d| {
                        d.bg(tinted(FUCHSIA_300, 0.15))
                    })
                    .opacity(if lead_locked { 0.5 } else { 1. })
                    .child(icon("share", 14.))
                    .child("Orchestrator")
                    .when(self.settings.orchestrator, |d| d.child(icon("check", 12.)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.turn.busy() && this.turn.orchestration_progress().is_none() {
                            this.toggle_mode(input::Command::Orchestrator, cx);
                        }
                    })),
            )
            .child(
                tool_pill("orchestration-lead-model", "Choose Orchestrator lead model")
                    .debug_selector(|| "orchestration-lead-model".into())
                    .child(self.orchestration_lead_anchor.probe())
                    .aria_expanded(self.orchestration_menu_is(OrchestrationMenu::Lead))
                    .max_w(px(260.))
                    .min_w_0()
                    .opacity(if lead_locked { 0.5 } else { 1. })
                    .child("Lead")
                    .child(provider_icon(&self.summary.provider, 16.))
                    .child(pill_label(self.model_label()))
                    .child(icon("chevron-down", 12.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if !this.turn.busy() && this.turn.orchestration_progress().is_none() {
                            this.toggle_orchestration_menu(OrchestrationMenu::Lead, window, cx);
                        }
                    })),
            )
            .child(
                tool_pill("orchestration-worker-model", "Choose sub-agent model")
                    .debug_selector(|| "orchestration-worker-model".into())
                    .child(self.orchestration_anchor.probe())
                    .aria_expanded(self.orchestration_menu_is(OrchestrationMenu::Workers))
                    .max_w(px(300.))
                    .min_w_0()
                    .opacity(if running { 0.5 } else { 1. })
                    .child("Sub-agents")
                    .when_some(worker, |d, worker| {
                        d.child(provider_icon(&worker.provider, 16.))
                    })
                    .child(pill_label(worker_label))
                    .child(icon("chevron-down", 12.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.turn.orchestration_progress().is_none() {
                            this.toggle_orchestration_menu(OrchestrationMenu::Workers, window, cx);
                        }
                    })),
            )
            .child(
                tool_pill("orchestration-worker-thinking", "Choose sub-agent thinking")
                    .debug_selector(|| "orchestration-worker-thinking".into())
                    .child(self.worker_thinking_anchor.probe())
                    .aria_expanded(self.orchestration_menu_is(OrchestrationMenu::WorkerThinking))
                    .opacity(if running { 0.5 } else { 1. })
                    .child("Thinking")
                    .child(self.worker_thinking_label())
                    .child(icon("chevron-down", 12.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.turn.orchestration_progress().is_none() {
                            this.toggle_orchestration_menu(
                                OrchestrationMenu::WorkerThinking,
                                window,
                                cx,
                            );
                        }
                    })),
            );
        Some(row.into_any_element())
    }

    pub(super) fn refresh_worker_catalog(&mut self, cx: &mut Context<Self>) {
        self.worker_catalog_epoch += 1;
        self.worker_catalog = None;
        self.worker_catalog_error = None;
        let Some(worker) = self.settings.orchestration_worker.clone() else {
            return;
        };
        let kind = Kind::from_id(&worker.provider);
        let account = crate::accounts::get(cx)
            .map(|center| center.read(cx).selected(kind, &self.summary.cwd))
            .unwrap_or_default();
        let select = |models: &[Model]| match worker.model.as_deref() {
            Some(id) => models.iter().find(|model| model.id == id).cloned(),
            None => models
                .iter()
                .find(|model| model.default)
                .cloned()
                .or_else(|| models.first().cloned()),
        };
        if let Some(models) = catalog::cached_models_for(kind, &account) {
            self.worker_catalog = select(&models);
        }
        if self.is_remote() {
            return;
        }
        let Some(outside) = crate::outside::get(cx) else {
            return;
        };
        let epoch = self.worker_catalog_epoch;
        let work = cx
            .background_executor()
            .spawn(async move { outside.models(kind, &account) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.worker_catalog_epoch != epoch {
                    return;
                }
                match result {
                    Ok(models) => {
                        this.worker_catalog = match worker.model.as_deref() {
                            Some(id) => models.into_iter().find(|model| model.id == id),
                            None => models
                                .iter()
                                .find(|model| model.default)
                                .cloned()
                                .or_else(|| models.into_iter().next()),
                        };
                        if this.worker_catalog.is_none() {
                            this.worker_catalog_error = Some(
                                "Choose an available sub-agent model to load its thinking options."
                                    .into(),
                            );
                        }
                    }
                    Err(error) => this.worker_catalog_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn worker_model_info(&self) -> Option<&Model> {
        if self.settings.orchestration_worker.is_none() {
            self.model_info()
        } else {
            self.worker_catalog.as_ref()
        }
    }

    fn worker_thinking_label(&self) -> SharedString {
        let Some(worker) = &self.settings.orchestration_worker else {
            return "Same as lead".into();
        };
        if let Some(value) = &worker.effort {
            return effort_name(value).into();
        }
        if let Some(model) = self.worker_model_info() {
            for control in model
                .controls
                .iter()
                .filter(|control| worker_thinking_key(&control.id))
            {
                if let Some(value) = worker.model_settings.get(&control.id) {
                    return control
                        .choices
                        .iter()
                        .find(|(id, _)| id == value)
                        .map(|(_, name)| name.clone())
                        .unwrap_or_else(|| value.clone())
                        .into();
                }
            }
        }
        if let Some(thinking) = worker.thinking {
            return if thinking { "On" } else { "Off" }.into();
        }
        if self.worker_catalog_error.is_some() {
            return "Unavailable".into();
        }
        if self.worker_model_info().is_none() {
            return "Loading…".into();
        }
        "Model default".into()
    }

    pub(super) fn worker_thinking_items(&self) -> Vec<MenuItem> {
        let action = |key: &str, value: &str, label: String, checked: bool| {
            MenuAction::new(
                format!(
                    "worker-thinking:{}",
                    serde_json::to_string(&(key, value)).unwrap()
                ),
                label,
            )
            .checked(checked)
            .into()
        };
        let worker = self.settings.orchestration_worker.as_ref();
        let mut items = vec![action(
            "default",
            "",
            "Use model default".into(),
            worker.is_some_and(|w| {
                w.effort.is_none() && w.thinking.is_none() && w.model_settings.is_empty()
            }),
        )];
        let Some(model) = self.worker_model_info() else {
            items.push(MenuItem::Header(
                self.worker_catalog_error
                    .clone()
                    .unwrap_or_else(|| "Load the sub-agent model to see thinking options".into())
                    .into(),
            ));
            items.push(MenuAction::new("worker-thinking:reload", "Reload thinking options").into());
            return items;
        };
        let controls: Vec<_> = model
            .controls
            .iter()
            .filter(|control| worker_thinking_key(&control.id))
            .collect();
        if controls.is_empty() {
            for effort in &model.efforts {
                items.push(action(
                    "effort",
                    effort,
                    effort_name(effort),
                    worker.and_then(|w| w.effort.as_deref()) == Some(effort.as_str()),
                ));
            }
        } else {
            for control in &controls {
                items.push(MenuItem::Header(control.name.clone().into()));
                for (value, name) in &control.choices {
                    items.push(action(
                        &control.id,
                        value,
                        name.clone(),
                        worker.and_then(|w| w.model_settings.get(&control.id)) == Some(value),
                    ));
                }
            }
        }
        if model.thinking {
            items.push(MenuItem::Header("Thinking".into()));
            for (value, label) in [("true", "On"), ("false", "Off")] {
                items.push(action(
                    "thinking-toggle",
                    value,
                    label.into(),
                    worker.and_then(|w| w.thinking) == Some(value == "true"),
                ));
            }
        }
        if controls.is_empty() && model.efforts.is_empty() && !model.thinking {
            items.push(MenuItem::Header(
                "This model exposes no thinking settings".into(),
            ));
        }
        items
    }

    pub(super) fn apply_worker_thinking(&mut self, choice: &str, cx: &mut Context<Self>) {
        if self.turn.orchestration_progress().is_some() {
            return;
        }
        if choice == "reload" {
            self.refresh_worker_catalog(cx);
            cx.notify();
            return;
        }
        let Ok((key, value)) = serde_json::from_str::<(String, String)>(choice) else {
            return;
        };
        let valid = key == "default"
            || self
                .worker_model_info()
                .is_some_and(|model| match key.as_str() {
                    "effort" if !model.controls.iter().any(|control| control.id == key) => {
                        model.efforts.contains(&value)
                    }
                    "thinking-toggle" => {
                        model.thinking && matches!(value.as_str(), "true" | "false")
                    }
                    _ => {
                        worker_thinking_key(&key)
                            && model.controls.iter().any(|control| {
                                control.id == key
                                    && control.choices.iter().any(|(id, _)| id == &value)
                            })
                    }
                });
        if !valid {
            return;
        }
        let info = self.worker_model_info().cloned();
        let effort_only = key == "effort"
            && info.as_ref().is_some_and(|model| {
                !model.efforts.is_empty() && !model.controls.iter().any(|c| c.id == key)
            });
        if self.settings.orchestration_worker.is_none() {
            self.worker_catalog = info;
        }
        let worker = self.settings.orchestration_worker.get_or_insert_with(|| {
            monocode_core::orchestration::Worker {
                provider: self.summary.provider.clone(),
                model: self.composer.model_cloned(),
                ..Default::default()
            }
        });
        match key.as_str() {
            "default" => {
                worker.effort = None;
                worker.thinking = None;
                worker.model_settings.clear();
            }
            "thinking-toggle" => worker.thinking = Some(value == "true"),
            _ => {
                worker.effort = None;
                worker
                    .model_settings
                    .retain(|key, _| !worker_thinking_key(key));
                // OpenCode consumes its variant through model_settings, while
                // providers with an effort-only catalog use Settings::effort.
                if effort_only {
                    worker.effort = Some(value);
                } else {
                    worker.model_settings.insert(key, value);
                }
            }
        }
        self.save_settings(cx);
        cx.notify();
    }

    pub(super) fn apply_orchestration_worker(
        &mut self,
        picked: &ModelPicked,
        cx: &mut Context<Self>,
    ) {
        if self.turn.orchestration_progress().is_some() {
            return;
        }
        if !self
            .settings
            .orchestration_worker
            .as_ref()
            .is_some_and(|worker| worker.provider == picked.0.id() && worker.model == picked.1)
        {
            self.settings.orchestration_worker = Some(monocode_core::orchestration::Worker {
                provider: picked.0.id().into(),
                model: picked.1.clone(),
                ..Default::default()
            });
        }
        self.refresh_worker_catalog(cx);
        self.save_settings(cx);
        cx.notify();
    }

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
    /// The composer's selected turn mode.
    pub(super) fn mode(&self) -> Option<input::Command> {
        self.turn_mode()
    }
    pub(super) fn set_mode(&mut self, mode: Option<input::Command>) {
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
        self.composer.attachments_mut().paste_with(
            clipboard,
            dir,
            |this: &mut Self| this.composer.attachments_mut(),
            Self::queue_composer_draft,
            cx,
        )
    }
    pub(super) fn add_attachments(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.composer.attachments_mut().add_with(
            paths,
            |this: &mut Self| this.composer.attachments_mut(),
            Self::queue_composer_draft,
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
                                        this.queue_composer_draft(cx);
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

fn worker_thinking_key(key: &str) -> bool {
    control::is_effort_control(key)
}

const PROMPT_HISTORY_KEY: &str = "composer_prompt_history_v1";

/// Sent prompts shared across conversations (capped at 100 entries) and
/// persisted in the store's settings table.
#[derive(Default)]
pub(super) struct PromptHistory {
    pub(super) entries: Vec<String>,
    hydrated: bool,
}
impl gpui::Global for PromptHistory {}

impl Conversation {
    /// Hydrates shared prompt history from the store once per app session
    /// without taking a store lock on the UI thread.
    pub(super) fn hydrate_prompt_history(&self, cx: &mut Context<Self>) {
        if cx
            .try_global::<PromptHistory>()
            .is_some_and(|history| history.hydrated)
        {
            return;
        }
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            store
                .read(|db| db.setting(PROMPT_HISTORY_KEY))
                .ok()
                .flatten()
        });
        cx.spawn(async move |_, cx| {
            let raw = work.await;
            cx.update(|cx| {
                let history = cx.default_global::<PromptHistory>();
                if history.hydrated {
                    return;
                }
                history.hydrated = true;
                if let Some(raw) = raw {
                    let mut merged = monocode_core::composer::parse_prompt_history(&raw);
                    for entry in &history.entries {
                        merged = monocode_core::composer::push_prompt_history(
                            &merged,
                            entry,
                            monocode_core::composer::PROMPT_HISTORY_LIMIT,
                        );
                    }
                    history.entries = merged;
                }
            });
        })
        .detach();
    }

    /// Records a successfully submitted prompt in shared history and resets
    /// this conversation's walk cursor.
    pub(super) fn record_prompt_history(&mut self, text: &str, cx: &mut Context<Self>) {
        self.prompt_history_cursor = Default::default();
        self.prompt_history_revision = None;
        let history = cx.default_global::<PromptHistory>();
        let next = monocode_core::composer::push_prompt_history(
            &history.entries,
            text,
            monocode_core::composer::PROMPT_HISTORY_LIMIT,
        );
        if next == history.entries {
            return;
        }
        history.entries = next.clone();
        if let Ok(json) = serde_json::to_string(&next) {
            self.store
                .write(cx, move |db| db.save_setting(PROMPT_HISTORY_KEY, &json))
                .detach();
        }
    }

    pub(super) fn has_open_composer_picker(&self, cx: &gpui::App) -> bool {
        self.composer.completion().read(cx).is_open()
            || self.composer.menu_open()
            || self.orchestration_menu.is_some()
            || self.git.picker().is_some()
            || self.mono.models_open()
    }

    /// Walks shared prompt history on unmodified Up (first line) / Down (last
    /// line) when no composer picker, IME composition, selection, or last-turn
    /// edit is active. Returns `true` when the keystroke was handled.
    pub(super) fn step_prompt_history(
        &mut self,
        direction: monocode_core::composer::HistoryDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        use monocode_core::composer::HistoryDirection;
        if self.editing_last_turn.pending() || self.has_open_composer_picker(cx) {
            return false;
        }
        let (current, eligible) = {
            let input = self.composer.input().read(cx);
            if input.is_composing() || !input.selection_range().is_empty() {
                return false;
            }
            let at_edge = match direction {
                HistoryDirection::Up => input.on_first_line(),
                HistoryDirection::Down => input.on_last_line(),
            };
            (input.text().to_string(), at_edge)
        };
        if !eligible {
            return false;
        }
        if direction == HistoryDirection::Down && self.prompt_history_cursor.index.is_none() {
            return false;
        }
        let entries = cx
            .try_global::<PromptHistory>()
            .map(|history| history.entries.clone())
            .unwrap_or_default();
        if entries.is_empty() {
            return false;
        }
        let step = monocode_core::composer::step_prompt_history(
            &entries,
            &self.prompt_history_cursor,
            direction,
            &current,
        );
        self.prompt_history_cursor = step.cursor;
        if step.text != current {
            let revision = self.composer.input().update(cx, |input, cx| {
                input.set_text(step.text, cx);
                input.text_revision()
            });
            self.prompt_history_revision = Some(revision);
        }
        true
    }
}

#[cfg(test)]
mod prompt_history_tests {
    use super::*;
    use crate::store::Database;
    use gpui::{TestAppContext, WindowHandle};
    use monocode_core::store::Store;
    use std::path::Path;

    fn conversation(cx: &mut TestAppContext) -> WindowHandle<Conversation> {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut summary = store.create("codex", "/tmp").unwrap();
        summary.provider = "fixture".into();
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::composer_completion::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view
                })
            })
            .unwrap()
        });
        window
            .update(cx, |view, window, cx| {
                window.focus(&view.composer.input().focus_handle(cx), cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
    }

    #[gpui::test]
    fn composer_prompt_history_walks_sent_prompts_stashes_draft_and_shares_across_sessions(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("first prompt".into(), cx));
                view.send(cx);
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("second prompt".into(), cx));
                view.send(cx);
                assert_eq!(view.composer.input().read(cx).text(), "");
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("half typed".into(), cx));
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_cursor_for_test(0, cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "second prompt");
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "first prompt");
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "down");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "second prompt");
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "down");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "half typed");
            })
            .unwrap();

        // A second session in the same app shares the recorded history.
        let second = conversation(cx);
        cx.simulate_keystrokes(second.into(), "up");
        cx.run_until_parked();
        second
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "second prompt");
            })
            .unwrap();
    }

    #[gpui::test]
    fn composer_prompt_history_respects_multiline_cursor_and_completion_picker(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.record_prompt_history("older prompt", cx);
                view.composer.input().update(cx, |input, cx| {
                    input.set_text("line one\nline two".into(), cx);
                    input.set_cursor_for_test("line one\n".len(), cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        // Caret on line 2: Up must NOT recall history.
        cx.simulate_keystrokes(window.into(), "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "line one\nline two");
                // Caret on line 1: Up recalls history.
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_cursor_for_test(2, cx));
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "older prompt");
                // Open slash completion menu: Up/Down must yield to the picker.
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("/".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.composer.completion().read(cx).is_open());
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "/");
            })
            .unwrap();
    }

    #[gpui::test]
    fn composer_prompt_history_skips_rejected_sends(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.settings.worktree_removed = true;
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text("blocked send".into(), cx));
                view.send(cx);
                assert_eq!(view.composer.input().read(cx).text(), "blocked send");
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "");
            })
            .unwrap();
    }

    #[gpui::test]
    fn manual_edit_and_draft_restore_reset_prompt_history_cursor(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.record_prompt_history("first prompt", cx);
                view.record_prompt_history("second prompt", cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Up walks to "second prompt", then a manual edit must reset the cursor
        // so Down does NOT clobber the user's edited text.
        cx.simulate_keystrokes(window.into(), "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.composer.input().read(cx).text(), "second prompt");
                assert!(view.prompt_history_cursor.index.is_some());
                view.composer.input().update(cx, |input, cx| {
                    input.set_text("second prompt edited".into(), cx)
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(
                    view.prompt_history_cursor.index.is_none(),
                    "manual edit must reset prompt_history_cursor"
                );
                assert!(
                    !view.step_prompt_history(monocode_core::composer::HistoryDirection::Down, cx),
                    "Down after manual edit must not restore old draft"
                );
                assert_eq!(
                    view.composer.input().read(cx).text(),
                    "second prompt edited"
                );
            })
            .unwrap();

        // Restoring a composer draft or adopting a saved draft also resets the cursor.
        window
            .update(cx, |view, _, cx| {
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "up");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.prompt_history_cursor.index.is_some());
                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
                // Force a stale cursor before restore_composer_draft.
                view.prompt_history_cursor.index = Some(0);
                view.restore_composer_draft(
                    monocode_core::follow_up::Message {
                        text: "restored draft".into(),
                        ..Default::default()
                    },
                    cx,
                );
                assert!(view.prompt_history_cursor.index.is_none());

                view.composer
                    .input()
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
                view.hold_saved_draft(monocode_core::follow_up::Message {
                    text: "adopted draft".into(),
                    ..Default::default()
                });
                view.prompt_history_cursor.index = Some(0);
                view.adopt_saved_draft(cx);
                assert!(view.prompt_history_cursor.index.is_none());
            })
            .unwrap();
    }
}
