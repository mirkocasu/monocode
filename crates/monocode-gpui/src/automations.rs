//! Automations: persisted list, example gallery, trigger editor and run
//! history. All scheduling lives in monocode-core.
use crate::ui::AnchorSlot;
use crate::ui::{icon, icon_button, provider_icon};
use crate::{
    input::{self, Input},
    pickers::{ModelList, ModelPicked, ProjectPicked, ProjectPicker, cached_model_name},
    popover::{Anchor, popover},
    store::{Database, locked},
    theme::*,
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyBinding, Role,
    SharedString, Subscription, Window, actions, div, prelude::*, px, rgb,
};
use monocode_core::{
    agent::control,
    automations::{self, Automation, AutomationRun, AutomationTrigger, DueAutomationRun},
    provider::Kind,
    session_groups::Folder,
};
use serde::Deserialize;
use std::collections::HashMap;

mod editor;
mod gallery;
mod trigger_menu;

/// Event providers and schedules are separate from agent harness branding.
fn trigger_mark(kind: &str, side: f32) -> AnyElement {
    let Some(provider) = monocode_core::inbox::Provider::parse(kind) else {
        let path = if kind == "time" { "clock" } else { "zap" };
        return icon(path, side)
            .text_color(content(0.45))
            .into_any_element();
    };
    if let Some(artwork) = provider.color_artwork() {
        return gpui::img(artwork)
            .size(px(side))
            .flex_shrink_0()
            .object_fit(gpui::ObjectFit::Contain)
            .into_any_element();
    }
    crate::inbox::provider_icon(provider, side, 0.65).into_any_element()
}

actions!(automations, [Dismiss]);

/// Escape steps back one level: open pickers, then the editor, then the view.
pub(crate) fn bind(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", Dismiss, Some("Automations"))]);
}

pub(crate) enum Event {
    Close,
    Launch(Box<DueAutomationRun>),
    OpenSession(String),
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Template {
    id: String,
    category: String,
    #[serde(default)]
    popular: bool,
    icon: String,
    name: String,
    description: String,
    prompt: String,
    trigger: AutomationTrigger,
}
struct TriggerFields {
    id: String,
    cron: Entity<Input>,
    repos: Entity<Input>,
}
struct RefreshData {
    list: Vec<Automation>,
    runs: Vec<AutomationRun>,
    warning: Option<String>,
}
struct Editor {
    draft: Automation,
    name: Entity<Input>,
    prompt: Entity<Input>,
    completion: Entity<crate::composer_completion::Completion>,
    fields: Vec<TriggerFields>,
    saved: bool,
    /// The draft differs from the saved automation, or was never saved.
    dirty: bool,
    /// The user changed something since the editor opened or last saved.
    edited: bool,
    /// Counts the changes, so a save can tell whether more came in meanwhile.
    revision: u64,
    _subscriptions: Vec<Subscription>,
}
impl Editor {
    fn edit(&mut self) {
        self.dirty = true;
        self.edited = true;
        self.revision += 1;
    }
}
#[derive(Clone)]
enum Choice {
    Access,
    Workspace,
    Conversation,
    Folder,
    Grace,
    AddTrigger,
    TriggerEvent(String),
    Time(String),
    Minute(String),
    Weekday(String),
    Interval(String),
    ModelSetting(String),
}
struct ChoiceMenu {
    field: Choice,
    options: Vec<(String, String)>,
    anchor: AnchorSlot,
}

pub(crate) struct Automations {
    database: Database,
    cwd: String,
    projects: Vec<String>,
    appearances: Entity<crate::appearances::Appearances>,
    automations: Vec<Automation>,
    runs: Vec<AutomationRun>,
    selected: Option<String>,
    editor: Option<Editor>,
    loading: bool,
    error: Option<String>,
    /// The banner shows a failed refresh, which the next good one clears.
    refresh_failed: bool,
    saving: bool,
    running: bool,
    gallery: bool,
    category: String,
    templates: Vec<Template>,
    filter: Entity<Input>,
    focus: FocusHandle,
    _filter_subscription: Subscription,
    _preferences: Subscription,
    _appearances: Subscription,
    #[cfg(test)]
    pub(crate) renders: usize,
    history: bool,
    advanced: bool,
    folders: Vec<Folder>,
    choice: Option<ChoiceMenu>,
    models: Option<Entity<ModelList>>,
    model_controls: Vec<monocode_core::catalog::ModelControl>,
    project_picker: Option<Entity<ProjectPicker>>,
    picker_subscription: Option<Subscription>,
    project_anchor: AnchorSlot,
    model_anchor: AnchorSlot,
    trigger_anchor: AnchorSlot,
    trigger_menu: Option<Entity<trigger_menu::TriggerMenu>>,
    trigger_subscription: Option<Subscription>,
    trigger_connections: HashMap<monocode_core::inbox::Provider, bool>,
    request_generation: u64,
    editor_generation: u64,
}
impl EventEmitter<Event> for Automations {}
impl Focusable for Automations {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Automations {
    pub(crate) fn new(
        database: Database,
        cwd: String,
        projects: Vec<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter =
            cx.new(|cx| Input::field("Filter automations", "Filter automations", content(0.4), cx));
        let subscription = cx.subscribe(&filter, |_, _, _: &input::Changed, cx| cx.notify());
        // The model settings follow where Preferences place the model controls.
        let preferences = cx.observe_global::<crate::settings::Preferences>(|_, cx| cx.notify());
        let appearances = crate::appearances::Appearances::global(cx);
        let appearance_changes = cx.observe(&appearances, |_, _, cx| cx.notify());
        let mut this = Self {
            database,
            cwd,
            projects,
            appearances,
            automations: Vec::new(),
            runs: Vec::new(),
            selected: None,
            editor: None,
            loading: true,
            error: None,
            refresh_failed: false,
            saving: false,
            running: false,
            gallery: true,
            category: "popular".into(),
            templates: Vec::new(),
            filter,
            focus: cx.focus_handle(),
            _filter_subscription: subscription,
            _preferences: preferences,
            _appearances: appearance_changes,
            #[cfg(test)]
            renders: 0,
            history: false,
            advanced: false,
            folders: Vec::new(),
            choice: None,
            models: None,
            model_controls: Vec::new(),
            project_picker: None,
            picker_subscription: None,
            project_anchor: AnchorSlot::default(),
            model_anchor: AnchorSlot::default(),
            trigger_anchor: AnchorSlot::default(),
            trigger_menu: None,
            trigger_subscription: None,
            trigger_connections: HashMap::new(),
            request_generation: 0,
            editor_generation: 0,
        };
        match serde_json::from_str(include_str!("automations/templates.json")) {
            Ok(templates) => this.templates = templates,
            Err(error) => this.report(format!(
                "The example automations could not be read: {error}"
            )),
        }
        this.refresh(cx);
        this
    }
    fn report(&mut self, error: String) {
        self.error = Some(error);
        self.refresh_failed = false;
    }
    fn project_label(&self, path: &str, cx: &App) -> String {
        self.appearances.read(cx).label(path)
    }
    fn project_mark(&self, path: &str, side: f32, cx: &App) -> AnyElement {
        self.appearances.read(cx).mark(path, side)
    }
    pub(crate) fn set_context(
        &mut self,
        cwd: String,
        projects: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.cwd = cwd;
        self.projects = projects;
        self.load_folders(cx);
        cx.notify();
    }
    /// Runs `proceed` right away, or after the user agrees to drop the open
    /// editor's unsaved edits.
    fn confirm_discard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        proceed: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        if !self.editor.as_ref().is_some_and(|editor| editor.edited) {
            proceed(self, cx);
            return;
        }
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            "Discard your changes?",
            Some("This automation has edits that are not saved."),
            &["Discard", "Keep editing"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if prompt.await == Ok(0) {
                let _ = this.update(cx, |this, cx| proceed(this, cx));
            }
        })
        .detach();
    }
    fn leave_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(window, cx, |this, cx| this.show_gallery(cx));
    }
    fn show_gallery(&mut self, cx: &mut Context<Self>) {
        self.editor = None;
        self.selected = None;
        self.runs.clear();
        self.gallery = true;
        self.history = false;
        self.choice = None;
        self.trigger_menu = None;
        self.models = None;
        self.project_picker = None;
        self.error = None;
        self.request_generation += 1;
        self.editor_generation += 1;
        cx.notify();
    }
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        let database = self.database.clone();
        let selected = self.selected.clone();
        let selected_for_work = selected.clone();
        let work = cx.background_executor().spawn(async move {
            let mut db = locked(&database)?;
            let mut service = db.automations()?;
            let (list, warning) = service.list_report()?;
            let runs = selected_for_work
                .as_deref()
                .map(|id| service.runs(id))
                .transpose()?
                .unwrap_or_default();
            Ok::<_, String>(RefreshData {
                list,
                runs,
                warning,
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.refreshed(selected, result, cx));
        })
        .detach();
    }
    fn refreshed(
        &mut self,
        selected: Option<String>,
        result: Result<RefreshData, String>,
        cx: &mut Context<Self>,
    ) {
        self.loading = false;
        match result {
            Ok(data) => {
                if let Some(warning) = data.warning {
                    self.report(warning);
                    self.refresh_failed = true;
                } else if self.refresh_failed {
                    self.error = None;
                    self.refresh_failed = false;
                }
                self.automations = data.list;
                if self.selected == selected {
                    self.runs = data.runs;
                }
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|id| !self.automations.iter().any(|a| &a.id == id))
                {
                    self.selected = None;
                    if !self.editor.as_ref().is_some_and(|e| e.dirty) {
                        self.editor = None;
                        self.gallery = true;
                        self.editor_generation += 1;
                    }
                }
            }
            Err(error) => {
                self.report(error);
                self.refresh_failed = true;
            }
        }
        cx.notify();
    }
    fn load_folders(&mut self, cx: &mut Context<Self>) {
        let database = self.database.clone();
        let cwd = self
            .editor
            .as_ref()
            .map(|e| e.draft.cwd.clone())
            .unwrap_or_else(|| self.cwd.clone());
        let expected = cwd.clone();
        let work = cx
            .background_executor()
            .spawn(async move { locked(&database)?.groups(&cwd) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .editor
                    .as_ref()
                    .map(|e| e.draft.cwd.as_str())
                    .unwrap_or(&this.cwd)
                    == expected
                {
                    match result {
                        Ok(groups) => this.folders = groups.folders,
                        Err(error) => {
                            this.folders.clear();
                            this.report(format!("Session folders could not be read: {error}"));
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
    fn begin(&mut self, template: Option<Template>, cx: &mut Context<Self>) {
        let choice = cx
            .try_global::<crate::settings::Preferences>()
            .map(|prefs| {
                let mut choice = crate::shell::new_chat_choice::resolve(prefs, &self.cwd);
                choice.model = prefs.stable_model(choice.kind.id(), &self.cwd);
                choice
            })
            .unwrap_or_else(|| {
                crate::shell::new_chat_choice::resolve(
                    &crate::settings::Preferences::default(),
                    &self.cwd,
                )
            });
        let mut draft = Automation::new(
            self.cwd.clone(),
            choice.kind.id().into(),
            choice.model.unwrap_or_default(),
        );
        if let Some(template) = template {
            draft.name = template.name;
            draft.prompt = template.prompt;
            let mut trigger = template.trigger;
            if trigger.id.is_empty() {
                trigger.id = monocode_core::util::ids::new_id();
            }
            draft.triggers = vec![trigger];
        }
        self.selected = None;
        self.runs.clear();
        self.set_editor(draft, false, cx);
    }
    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(automation) = self.automations.iter().find(|a| a.id == id) else {
            return;
        };
        let draft = automation.clone();
        self.selected = Some(id);
        self.runs.clear();
        self.set_editor(draft, true, cx);
        self.refresh(cx);
    }
    fn set_editor(&mut self, draft: Automation, saved: bool, cx: &mut Context<Self>) {
        self.editor_generation += 1;
        let name = cx.new(|cx| {
            let mut input = Input::new(cx)
                .single_line(25.)
                .label("Automation name")
                .placeholder("Untitled")
                .font_size(20.)
                .line_height(25.);
            input.set_text_silently(draft.name.clone(), cx);
            input
        });
        let prompt = cx.new(|cx| {
            let mut input = Input::textarea(cx)
                .label("Instructions")
                .placeholder("Tell the agent what to do when this automation runs…")
                .font_size(14.)
                .line_height(22.)
                .rows(88., f32::MAX)
                .reveal_in_parent();
            input.set_text_silently(draft.prompt.clone(), cx);
            input
        });
        let completion = cx.new(|cx| {
            crate::composer_completion::Completion::new(prompt.clone(), draft.cwd.clone(), cx)
                .inline_field()
                .with_store(self.database.clone())
        });
        completion.update(cx, |completion, cx| {
            completion.set_provider(&draft.harness, cx)
        });
        let mut subscriptions = Vec::new();
        for field in [&name, &prompt] {
            subscriptions.push(cx.subscribe(field, |this, _, _: &input::Changed, cx| {
                if let Some(editor) = &mut this.editor {
                    editor.edit();
                }
                cx.notify();
            }));
        }
        self.editor = Some(Editor {
            draft,
            name,
            prompt,
            completion,
            fields: Vec::new(),
            saved,
            dirty: !saved,
            edited: false,
            revision: 0,
            _subscriptions: subscriptions,
        });
        self.rebuild_trigger_fields(cx);
        self.gallery = false;
        self.history = false;
        self.choice = None;
        self.trigger_menu = None;
        self.models = None;
        self.project_picker = None;
        self.error = None;
        self.load_folders(cx);
        self.load_controls(cx);
        cx.notify();
    }
    fn rebuild_trigger_fields(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let triggers = editor.draft.triggers.clone();
        editor
            .fields
            .retain(|fields| triggers.iter().any(|t| t.id == fields.id));
        for trigger in triggers {
            if editor.fields.iter().any(|f| f.id == trigger.id) {
                continue;
            }
            let cron = cx.new(|cx| {
                let mut input =
                    Input::field("Cron expression", "0 6-20/2 * * *", content(0.35), cx);
                input.set_text_silently(trigger.cron, cx);
                input
            });
            let repos_text = trigger
                .repos
                .iter()
                .chain(std::iter::once(&trigger.repo))
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let repos = cx.new(|cx| {
                let mut input =
                    Input::field("Trigger repositories", "Any repository", content(0.35), cx);
                input.set_text_silently(repos_text, cx);
                input
            });
            for input in [&cron, &repos] {
                editor._subscriptions.push(cx.subscribe(
                    input,
                    |this, _, _: &input::Changed, cx| {
                        if let Some(e) = &mut this.editor {
                            e.edit();
                        }
                        cx.notify();
                    },
                ));
            }
            editor.fields.push(TriggerFields {
                id: trigger.id,
                cron,
                repos,
            });
        }
    }
    fn collected(&self, cx: &App) -> Option<Automation> {
        let editor = self.editor.as_ref()?;
        let mut draft = editor.draft.clone();
        draft.name = editor.name.read(cx).text().trim().to_string();
        // Runs later without the picker's index, so save full mention paths.
        draft.prompt = editor
            .completion
            .read(cx)
            .expand_mentions(editor.prompt.read(cx).text());
        for trigger in &mut draft.triggers {
            trigger.time = trigger.time.trim().to_string();
            trigger.actor = "anyone".into();
            if let Some(fields) = editor.fields.iter().find(|f| f.id == trigger.id) {
                trigger.cron = fields.cron.read(cx).text().trim().to_string();
                trigger.repo.clear();
                trigger.repos = fields
                    .repos
                    .read(cx)
                    .text()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
            }
        }
        draft.sync_triggers(monocode_core::time::now_ms() as i64);
        Some(draft)
    }
    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(draft) = self.collected(cx) else {
            return;
        };
        let generation = self.editor_generation;
        let revision = self.editor.as_ref().map_or(0, |editor| editor.revision);
        self.saving = true;
        self.error = None;
        let database = self.database.clone();
        let work = cx
            .background_executor()
            .spawn(async move { locked(&database)?.automations()?.upsert(draft) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.saved(generation, revision, result, cx));
        })
        .detach();
        cx.notify();
    }
    /// Keeps the editor, its inputs and its focus through a save, and leaves
    /// it dirty when the user changed something while the save ran.
    fn saved(
        &mut self,
        generation: u64,
        revision: u64,
        result: Result<Automation, String>,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        match result {
            Ok(saved) => {
                if self.editor_generation == generation {
                    self.selected = Some(saved.id.clone());
                    if let Some(editor) = &mut self.editor {
                        editor.saved = true;
                        if editor.revision == revision {
                            editor.draft = saved;
                            editor.dirty = false;
                            editor.edited = false;
                        } else {
                            editor.draft.id = saved.id;
                        }
                    }
                    self.rebuild_trigger_fields(cx);
                }
                self.refresh(cx);
            }
            Err(error) => self.report(error),
        }
        cx.notify();
    }
    fn toggle(&mut self, id: String, enabled: bool, cx: &mut Context<Self>) {
        let database = self.database.clone();
        let work = cx
            .background_executor()
            .spawn(async move { locked(&database)?.automations()?.set_enabled(&id, enabled) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.toggled(result, cx));
        })
        .detach();
    }
    fn toggled(&mut self, result: Result<Automation, String>, cx: &mut Context<Self>) {
        match result {
            Ok(saved) => {
                self.error = None;
                if let Some(editor) = &mut self.editor
                    && editor.draft.id == saved.id
                {
                    editor.draft.enabled = saved.enabled;
                }
            }
            Err(error) => self.report(error),
        }
        self.refresh(cx);
    }
    fn run(&mut self, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let Some(automation) = self
            .selected
            .as_ref()
            .and_then(|id| self.automations.iter().find(|a| &a.id == id))
            .cloned()
        else {
            return;
        };
        self.running = true;
        let database = self.database.clone();
        let work = cx.background_executor().spawn(async move {
            let run = locked(&database)?
                .automations()?
                .run_now(&automation.id, monocode_core::time::now_ms() as i64)?;
            Ok::<_, String>(DueAutomationRun { automation, run })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.running = false;
                match result {
                    Ok(run) => {
                        this.error = None;
                        cx.emit(Event::Launch(Box::new(run)));
                    }
                    Err(error) => this.report(error),
                }
                this.refresh(cx);
            });
        })
        .detach();
        cx.notify();
    }
    /// Asks with the standard confirmation before deleting the open automation.
    fn ask_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = window.prompt(
            gpui::PromptLevel::Critical,
            "Delete this automation?",
            Some("Its run history will be deleted too."),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if prompt.await == Ok(0) {
                let _ = this.update(cx, |this, cx| this.delete(cx));
            }
        })
        .detach();
    }
    fn delete(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let database = self.database.clone();
        let deleted = id.clone();
        let work = cx
            .background_executor()
            .spawn(async move { locked(&database)?.automations()?.delete(&id) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.error = None;
                        if this.selected.as_deref() == Some(deleted.as_str()) {
                            this.editor = None;
                            this.selected = None;
                            this.gallery = true;
                            this.runs.clear();
                            this.editor_generation += 1;
                        }
                    }
                    Err(error) => this.report(error),
                }
                this.refresh(cx);
            });
        })
        .detach();
    }
    fn load_controls(&mut self, cx: &mut Context<Self>) {
        self.model_controls.clear();
        self.request_generation += 1;
        let generation = self.request_generation;
        let Some(editor) = &self.editor else {
            return;
        };
        let kind = Kind::from_id(&editor.draft.harness);
        let model = monocode_core::store::native_model(&editor.draft.model, &editor.draft.harness)
            .unwrap_or_default();
        let profile = crate::accounts::get(cx)
            .map(|a| a.read(cx).selected(kind, &editor.draft.cwd))
            .unwrap_or_default();
        let outside = crate::outside::get(cx);
        let work = cx.background_executor().spawn(async move {
            outside
                .ok_or_else(|| "Models are unavailable".to_owned())?
                .models(kind, &profile)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.request_generation != generation {
                    return;
                }
                if let Ok(models) = result
                    && let Some(model) = models
                        .iter()
                        .find(|m| m.id == model)
                        .or_else(|| models.iter().find(|m| m.default))
                {
                    this.model_controls = model.controls.clone();
                    if !model.efforts.is_empty()
                        && !this
                            .model_controls
                            .iter()
                            .any(|c| control::is_effort(&c.id))
                    {
                        this.model_controls
                            .push(monocode_core::catalog::ModelControl {
                                id: "reasoningEffort".into(),
                                name: kind.facts().effort_noun.into(),
                                current: model
                                    .default_effort
                                    .clone()
                                    .unwrap_or_else(|| "medium".into()),
                                choices: model
                                    .efforts
                                    .iter()
                                    .map(|e| (e.clone(), e.clone()))
                                    .collect(),
                            });
                    }
                    if !model.tiers.is_empty()
                        && !this
                            .model_controls
                            .iter()
                            .any(|c| control::is_service_tier(&c.id))
                    {
                        let mut choices = vec![("default".into(), "Standard".into())];
                        choices.extend(model.tiers.clone());
                        this.model_controls
                            .push(monocode_core::catalog::ModelControl {
                                id: control::SERVICE_TIER.into(),
                                name: "Speed".into(),
                                current: "default".into(),
                                choices,
                            });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn choose_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            return;
        };
        let kind = Kind::from_id(&editor.draft.harness);
        let profile = crate::accounts::get(cx)
            .map(|a| a.read(cx).selected(kind, &editor.draft.cwd))
            .unwrap_or_default();
        let picker = cx.new(|cx| {
            ModelList::new_for(
                kind,
                monocode_core::store::native_model(&editor.draft.model, &editor.draft.harness),
                &editor.draft.cwd,
                profile,
                cx,
            )
        });
        self.picker_subscription = Some(cx.subscribe_in(
            &picker,
            window,
            |this, _, picked: &ModelPicked, window, cx| {
                if let Some(editor) = &mut this.editor {
                    let current = monocode_core::store::native_model(
                        &editor.draft.model,
                        &editor.draft.harness,
                    );
                    let picked_model = picked
                        .1
                        .as_deref()
                        .and_then(|model| monocode_core::store::native_model(model, picked.0.id()));
                    if Kind::from_id(&editor.draft.harness) != picked.0 || current != picked_model {
                        editor.draft.harness = picked.0.id().into();
                        editor.draft.model = picked.1.clone().unwrap_or_default();
                        editor.completion.update(cx, |completion, cx| {
                            completion.set_provider(picked.0.id(), cx)
                        });
                        editor.edit();
                    }
                }
                this.models = None;
                this.load_controls(cx);
                window.focus(&this.focus, cx);
                cx.notify();
            },
        ));
        window.focus(&picker.read(cx).search_focus(cx), cx);
        self.models = Some(picker);
        self.choice = None;
        self.trigger_menu = None;
        cx.notify();
    }
    fn choose_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            return;
        };
        let picker = cx.new(|cx| {
            ProjectPicker::new(&self.projects, &editor.draft.cwd, cx)
                .appearance(self.appearances.read(cx).all().clone())
        });
        self.picker_subscription = Some(cx.subscribe_in(
            &picker,
            window,
            |this, _, picked: &ProjectPicked, window, cx| {
                this.project_picker = None;
                match picked {
                    ProjectPicked::Project(path) => {
                        if let Some(editor) = &mut this.editor {
                            editor.draft.cwd = path.clone();
                            editor.draft.session_folder_id.clear();
                            editor
                                .completion
                                .update(cx, |completion, cx| completion.set_cwd(path, cx));
                            editor.edit();
                        }
                        this.load_folders(cx);
                        this.load_controls(cx);
                    }
                    ProjectPicked::New => this.browse_project(cx),
                    ProjectPicked::Remote | ProjectPicked::Mono(_) => {}
                }
                window.focus(&this.focus, cx);
                cx.notify();
            },
        ));
        window.focus(&picker.read(cx).search_focus(cx), cx);
        self.project_picker = Some(picker);
        self.choice = None;
        self.trigger_menu = None;
        cx.notify();
    }
    fn browse_project(&mut self, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose project".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = prompt.await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Ok(Some(paths))) = result
                    && let Some(path) = paths.first()
                {
                    let path = path.to_string_lossy().to_string();
                    if !this.projects.contains(&path) {
                        this.projects.push(path.clone());
                    }
                    if let Some(e) = &mut this.editor {
                        e.draft.cwd = path;
                        e.completion
                            .update(cx, |completion, cx| completion.set_cwd(&e.draft.cwd, cx));
                        e.draft.session_folder_id.clear();
                        e.edit();
                    }
                    this.load_folders(cx);
                    this.load_controls(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

fn button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let label: SharedString = label.into();
    div()
        .id(id)
        .role(Role::Button)
        .px(px(12.))
        .h(px(28.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .text_size(px(12.))
        .text_color(content(0.8))
        .border_1()
        .border_color(content(0.15))
        .hover(|s| s.bg(content(0.1)).border_color(content(0.3)))
        .child(label)
}
impl Render for Automations {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let query = self.filter.read(cx).text().to_lowercase();
        let visible: Vec<&Automation> = self
            .automations
            .iter()
            .filter(|a| {
                query.trim().is_empty()
                    || format!("{} {} {}", a.name, a.prompt, a.cwd)
                        .to_lowercase()
                        .contains(query.trim())
            })
            .collect();
        let mut list = div()
            .id("automations-list")
            .role(Role::ListBox)
            .aria_label("Automations")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(6.))
            .flex()
            .flex_col()
            .gap(px(2.));
        if visible.is_empty() {
            list = list.child(
                div()
                    .px(px(12.))
                    .py(px(32.))
                    .text_size(px(12.))
                    .text_color(content(0.45))
                    .child(if self.loading {
                        "Loading automations…"
                    } else if query.trim().is_empty() {
                        "No automations yet"
                    } else {
                        "No matching automations"
                    }),
            );
        }
        for automation in visible {
            let id = automation.id.clone();
            let toggle_id = id.clone();
            let enabled = automation.enabled;
            let active = !self.gallery && self.selected.as_deref() == Some(&id);
            let kind = Kind::from_id(&automation.harness);
            let model = monocode_core::store::native_model(&automation.model, &automation.harness);
            list = list.child(
                div()
                    .id(SharedString::from(format!("automation-{id}")))
                    .relative()
                    .rounded(px(6.))
                    .when(active, |d| d.bg(content(0.1)))
                    .hover(|s| s.bg(content(0.05)))
                    .child(
                        div()
                            .id(SharedString::from(format!("open-{id}")))
                            .role(Role::Button)
                            .aria_label(format!("Open {}", automation.name))
                            .px(px(10.))
                            .py(px(8.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .pr(px(36.))
                                    .truncate()
                                    .text_size(px(10.))
                                    .text_color(content(0.45))
                                    .child(automation.trigger_label()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(automation.name.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_size(px(11.))
                                    .text_color(content(0.45))
                                    .child(self.project_mark(&automation.cwd, 12., cx))
                                    .child(
                                        div()
                                            .flex_1()
                                            .truncate()
                                            .child(self.project_label(&automation.cwd, cx)),
                                    )
                                    .child(provider_icon(kind.id(), 13.))
                                    .child(
                                        div()
                                            .max_w(px(100.))
                                            .truncate()
                                            .child(cached_model_name(kind, model.as_deref())),
                                    ),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.confirm_discard(window, cx, {
                                    let id = id.clone();
                                    move |this, cx| this.select(id, cx)
                                })
                            })),
                    )
                    .child(
                        div().absolute().right(px(10.)).top(px(8.)).child(
                            editor::toggle(
                                SharedString::from(format!("toggle-{toggle_id}")),
                                enabled,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.toggle(toggle_id.clone(), !enabled, cx),
                            )),
                        ),
                    ),
            );
        }
        let aside = div()
            .w(px(280.))
            .flex_shrink_0()
            .border_r_1()
            .border_color(content(0.07))
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(PANE_HEADER_HEIGHT))
                    .px(px(8.))
                    .border_b_1()
                    .border_color(content(0.07))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(icon("search", 12.))
                    .child(div().flex_1().min_w_0().child(self.filter.clone()))
                    .child(
                        icon_button("new-automation", "New automation", "plus").on_click(
                            cx.listener(|this, _, window, cx| this.leave_editor(window, cx)),
                        ),
                    ),
            )
            .child(list);
        let main_content = if self.gallery || self.editor.is_none() {
            self.render_gallery(cx)
        } else {
            self.render_editor(cx)
        };
        let mut root = div()
            .id("automations-view")
            .role(Role::Region)
            .aria_label("Automations")
            .track_focus(&self.focus)
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .text_color(content(1.))
            .key_context("Automations")
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                // The trigger menu closes its active submenu first.
                if this.trigger_menu.is_some() {
                    cx.propagate();
                    return;
                }
                if this.choice.is_some() || this.models.is_some() || this.project_picker.is_some() {
                    this.choice = None;
                    this.models = None;
                    this.project_picker = None;
                } else if this.editor.is_some() && !this.gallery {
                    this.leave_editor(window, cx);
                } else {
                    cx.emit(Event::Close);
                }
                cx.notify();
            }))
            .child(
                div().flex_1().min_h_0().flex().child(aside).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .when_some(self.error.clone(), |d, error| {
                            d.child(
                                div()
                                    .m(px(16.))
                                    .p(px(10.))
                                    .rounded(px(8.))
                                    .bg(crate::ui::danger(0.08))
                                    .text_size(px(12.))
                                    .text_color(rgb(crate::ui::DANGER_TEXT))
                                    .child(error),
                            )
                        })
                        .child(main_content),
                ),
            );
        if let Some(menu) = &self.trigger_menu {
            root = root.child(
                menu.read(cx)
                    .popover(Anchor::Slot(self.trigger_anchor.clone()), cx),
            );
        }
        if let Some(menu) = &self.choice {
            let weak = cx.weak_entity();
            let field = menu.field.clone();
            root = root.child(
                popover("automation-choice", Anchor::Slot(menu.anchor.clone()))
                    .width(250.)
                    .on_dismiss(move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.choice = None;
                            cx.notify();
                        });
                    })
                    .child(
                        div()
                            .id("automation-choices")
                            .max_h(px(360.))
                            .overflow_y_scroll()
                            .p(px(4.))
                            .children(menu.options.iter().enumerate().map(
                                |(index, (value, label))| {
                                    let field = field.clone();
                                    let value = value.clone();
                                    div()
                                        .id(("automation-choice", index))
                                        .role(Role::MenuItem)
                                        .aria_label(label.clone())
                                        .px(px(8.))
                                        .py(px(8.))
                                        .rounded(px(6.))
                                        .text_size(px(13.))
                                        .hover(|s| s.bg(content(0.07)))
                                        .child(label.clone())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.apply_choice(field.clone(), value.clone(), cx)
                                        }))
                                },
                            )),
                    ),
            );
        }
        if let Some(picker) = &self.models {
            let weak = cx.weak_entity();
            root = root.child(
                popover(
                    "automation-model-picker",
                    Anchor::Slot(self.model_anchor.clone()),
                )
                .width(340.)
                .on_dismiss(move |_, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.models = None;
                        cx.notify();
                    });
                })
                .child(self.render_model_settings(cx))
                .child(div().h(px(440.)).child(picker.clone())),
            );
        }
        if let Some(picker) = &self.project_picker {
            let weak = cx.weak_entity();
            root = root.child(
                popover(
                    "automation-project-picker",
                    Anchor::Slot(self.project_anchor.clone()),
                )
                .width(320.)
                .on_dismiss(move |_, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.project_picker = None;
                        cx.notify();
                    });
                })
                .child(picker.clone()),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowHandle};

    #[gpui::test]
    fn escape_leaves_the_editor_before_closing_automations(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::input::bind(cx);
            bind(cx);
        });
        let (database, saved) = seeded();
        let (window, view) = crate::ui::testing::open_under_workspace(cx, |_, cx| {
            cx.new(|cx| Automations::new(database, "/work/app".into(), vec![], cx))
        });
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = closed.clone();
        let subscription = cx.update(|cx| {
            cx.subscribe(&view, move |_, event: &Event, _| {
                if matches!(event, Event::Close) {
                    seen.set(true);
                }
            })
        });
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |view, cx| {
                    view.select(saved[0].id.clone(), cx);
                    window.focus(&view.focus, cx);
                })
            })
            .unwrap();
        cx.run_until_parked();
        let state = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, _| (view.editor.is_some(), view.gallery))
        };
        assert_eq!(state(cx), (true, false));
        cx.simulate_keystrokes(window.into(), "escape");
        cx.run_until_parked();
        assert_eq!(state(cx), (false, true));
        assert!(!closed.get());
        cx.simulate_keystrokes(window.into(), "escape");
        assert!(closed.get());
        let dismissed = window.read_with(cx, |host, _| host.dismissed).unwrap();
        assert!(!dismissed, "the shell's Escape never ran");
        drop(subscription);
    }

    fn seeded() -> (Database, Vec<Automation>) {
        let database = Database::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        );
        let saved = ["Nightly review", "Weekly digest"]
            .into_iter()
            .map(|name| {
                let mut draft = Automation::new("/work/app".into(), "codex".into(), "".into());
                draft.name = name.into();
                draft.prompt = format!("{name} prompt");
                draft.triggers = vec![AutomationTrigger::new("time", "weekdays")];
                draft.sync_triggers(monocode_core::time::now_ms() as i64);
                locked(&database)
                    .unwrap()
                    .automations()
                    .unwrap()
                    .upsert(draft)
                    .unwrap()
            })
            .collect();
        (database, saved)
    }

    fn open(cx: &mut TestAppContext) -> (WindowHandle<Automations>, Vec<Automation>) {
        let (database, saved) = seeded();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Automations::new(database, "/work/app".into(), vec![], cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        (window, saved)
    }

    #[gpui::test]
    fn each_open_reads_the_folders_and_says_when_it_cannot(cx: &mut TestAppContext) {
        let (window, _) = open(cx);
        let database = window
            .read_with(cx, |view, _| view.database.clone())
            .unwrap();
        let reopen = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, cx| {
                    view.set_context("/work/app".into(), vec![], cx)
                })
                .unwrap();
            cx.run_until_parked();
        };
        reopen(cx);
        window
            .update(cx, |view, _, _| assert!(view.folders.is_empty()))
            .unwrap();

        // A folder made in the sidebar while Automations was closed.
        let mut groups = monocode_core::session_groups::Groups::default();
        groups.create_folder(&[1], "folder".into());
        locked(&database)
            .unwrap()
            .save_groups("/work/app", &groups)
            .unwrap();
        reopen(cx);
        window
            .update(cx, |view, _, _| assert_eq!(view.folders.len(), 1))
            .unwrap();

        let poisoned = database.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("leave the store lock poisoned");
        })
        .join();
        reopen(cx);
        window
            .update(cx, |view, _, _| {
                assert!(view.folders.is_empty());
                assert!(
                    view.error
                        .as_deref()
                        .is_some_and(|error| error.starts_with("Session folders could not be read"))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_editor_takes_a_models_controls_from_the_seam(cx: &mut TestAppContext) {
        let fake = std::sync::Arc::new(crate::outside::fake::Fake {
            models: vec![monocode_core::catalog::Model {
                alias_target: None,
                id: "fake-model".into(),
                name: "Fake".into(),
                efforts: vec!["low".into(), "high".into()],
                default_effort: Some("high".into()),
                fast: false,
                thinking: false,
                default: true,
                tiers: vec![],
                controls: vec![],
            }],
            ..Default::default()
        });
        cx.update(|cx| crate::outside::install(fake.clone(), cx));
        let (window, saved) = open(cx);
        window
            .update(cx, |view, _, cx| view.select(saved[0].id.clone(), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.model_controls.len(), 1);
                assert_eq!(view.model_controls[0].current, "high");
            })
            .unwrap();
        assert_eq!(fake.asked("models"), 1);
    }

    #[gpui::test]
    fn the_editor_has_no_model_controls_without_a_seam(cx: &mut TestAppContext) {
        let (window, saved) = open(cx);
        window
            .update(cx, |view, _, cx| view.select(saved[0].id.clone(), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(view.model_controls.is_empty()))
            .unwrap();
    }

    #[gpui::test]
    fn the_example_gallery_loads(cx: &mut TestAppContext) {
        let (window, _) = open(cx);
        window
            .update(cx, |view, _, _| {
                assert!(!view.templates.is_empty());
                assert!(view.error.is_none());
                for template in &view.templates {
                    assert!(
                        automations::TriggerKind::parse(&template.trigger.kind).is_some(),
                        "unknown trigger kind in {}",
                        template.id
                    );
                    let choices = automations::trigger_choices(&template.trigger.kind);
                    assert!(
                        choices.iter().any(|(id, _)| id == &template.trigger.event),
                        "unknown trigger event {} in {}",
                        template.trigger.event,
                        template.id
                    );
                    assert!(!template.trigger.label().is_empty());
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_list_toggle_reaches_the_open_draft_even_when_it_has_edits(cx: &mut TestAppContext) {
        let (window, saved) = open(cx);
        window
            .update(cx, |view, _, cx| {
                view.select(saved[0].id.clone(), cx);
                view.editor.as_mut().unwrap().edit();
                let mut paused = saved[0].clone();
                paused.enabled = false;
                view.toggled(Ok(paused), cx);
                let editor = view.editor.as_ref().unwrap();
                assert!(!editor.draft.enabled, "Save must not enable it again");
                assert!(editor.dirty && editor.edited, "the edits stay");
            })
            .unwrap();
    }

    #[gpui::test]
    fn leaving_an_edited_editor_asks_first(cx: &mut TestAppContext) {
        let (window, saved) = open(cx);
        window
            .update(cx, |view, window, cx| {
                view.select(saved[0].id.clone(), cx);
                let id = saved[1].id.clone();
                view.confirm_discard(window, cx, move |view, cx| view.select(id, cx));
                assert_eq!(
                    view.selected.as_ref(),
                    Some(&saved[1].id),
                    "an untouched editor is replaced without asking"
                );
                view.editor.as_mut().unwrap().edit();
                view.leave_editor(window, cx);
            })
            .unwrap();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Keep editing");
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                assert!(
                    view.editor.is_some() && !view.gallery,
                    "nothing was dropped"
                );
                view.leave_editor(window, cx);
            })
            .unwrap();
        cx.simulate_prompt_answer("Discard");
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.editor.is_none() && view.gallery);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_failure_stays_until_something_succeeds(cx: &mut TestAppContext) {
        let (window, saved) = open(cx);
        window
            .update(cx, |view, _, cx| {
                view.toggled(Err("database busy".into()), cx);
                view.refreshed(
                    None,
                    Ok(RefreshData {
                        list: saved.clone(),
                        runs: vec![],
                        warning: None,
                    }),
                    cx,
                );
                assert_eq!(
                    view.error.as_deref(),
                    Some("database busy"),
                    "the refresh that follows a failed toggle must not hide it"
                );
                view.toggled(Ok(saved[0].clone()), cx);
                assert!(view.error.is_none(), "a good toggle clears it");

                view.refreshed(None, Err("busy".into()), cx);
                assert_eq!(view.error.as_deref(), Some("busy"));
                view.refreshed(
                    None,
                    Ok(RefreshData {
                        list: saved.clone(),
                        runs: vec![],
                        warning: None,
                    }),
                    cx,
                );
                assert!(view.error.is_none(), "so does the next good refresh");
            })
            .unwrap();
    }

    #[gpui::test]
    fn saving_keeps_the_inputs_and_what_was_typed_meanwhile(cx: &mut TestAppContext) {
        let (window, saved) = open(cx);
        let (name, prompt) = window
            .update(cx, |view, _, cx| {
                view.select(saved[0].id.clone(), cx);
                let editor = view.editor.as_mut().unwrap();
                editor.edit();
                (editor.name.clone(), editor.prompt.clone())
            })
            .unwrap();
        window
            .update(cx, |view, _, cx| {
                let generation = view.editor_generation;
                let revision = view.editor.as_ref().unwrap().revision;
                view.saving = true;
                view.editor.as_mut().unwrap().edit();
                view.saved(generation, revision, Ok(saved[0].clone()), cx);
                let editor = view.editor.as_ref().unwrap();
                assert_eq!(editor.name, name);
                assert_eq!(editor.prompt, prompt);
                assert!(editor.dirty, "the later edit is not saved yet");

                let revision = editor.revision;
                view.saved(generation, revision, Ok(saved[0].clone()), cx);
                let editor = view.editor.as_ref().unwrap();
                assert_eq!(editor.name, name);
                assert!(!editor.dirty && !editor.edited);
            })
            .unwrap();
    }

    #[gpui::test]
    fn saving_legacy_automation_with_hidden_actor_normalizes_it_to_anyone(cx: &mut TestAppContext) {
        let (window, _) = open(cx);
        let legacy_id = window
            .update(cx, |view, _, cx| {
                let mut legacy = Automation::new("/work/app".into(), "codex".into(), "".into());
                legacy.name = "Legacy actor".into();
                legacy.prompt = "Review PR".into();
                let mut trigger = AutomationTrigger::new("github", "pull_request_opened");
                trigger.actor = "alice".into();
                legacy.triggers = vec![trigger];
                legacy.sync_triggers(monocode_core::time::now_ms() as i64);
                let id = legacy.id.clone();
                view.automations.push(legacy);
                view.select(id.clone(), cx);
                let collected = view.collected(cx).unwrap();
                assert_eq!(collected.triggers[0].actor, "anyone");
                id
            })
            .unwrap();
        let saved = window
            .update(cx, |view, _, cx| {
                let draft = view.collected(cx).unwrap();
                locked(&view.database)
                    .unwrap()
                    .automations()
                    .unwrap()
                    .upsert(draft)
                    .unwrap()
            })
            .unwrap();
        assert_eq!(saved.id, legacy_id);
        assert_eq!(saved.triggers[0].actor, "anyone");
    }

    #[gpui::test]
    fn begin_uses_new_chat_choice_and_skips_hidden_providers(cx: &mut TestAppContext) {
        let (window, _) = open(cx);
        cx.update(|cx| {
            let mut prefs = crate::settings::Preferences::default();
            prefs.hidden_providers = vec!["codex".into()];
            cx.set_global(prefs);
        });
        window
            .update(cx, |view, _, cx| {
                view.begin(None, cx);
                let editor = view.editor.as_ref().expect("draft editor opened");
                assert_ne!(editor.draft.harness, "codex");
                assert_eq!(editor.draft.harness, "claude");
            })
            .unwrap();
    }

    #[gpui::test]
    fn switching_editors_during_save_or_delete_keeps_the_open_editor_intact(
        cx: &mut TestAppContext,
    ) {
        let (window, saved) = open(cx);
        let a_id = saved[0].id.clone();
        let b_id = saved[1].id.clone();
        let database = window
            .read_with(cx, |view, _| view.database.clone())
            .unwrap();

        // 1) Save A, then immediately switch to B before A's background upsert completes.
        window
            .update(cx, |view, _, cx| {
                view.select(a_id.clone(), cx);
                let name = view.editor.as_ref().unwrap().name.clone();
                name.update(cx, |input, cx| {
                    input.set_text("Nightly review updated".into(), cx)
                });
                view.save(cx);
                view.select(b_id.clone(), cx);
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.selected.as_deref(),
                    Some(b_id.as_str()),
                    "A's save completion must not hijack selection back from B"
                );
                let editor = view.editor.as_ref().expect("B editor stays open");
                assert_eq!(
                    editor.draft.id, b_id,
                    "A's save completion must not graft A's id onto B's draft"
                );
                assert_eq!(editor.name.read(cx).text(), "Weekly digest");
                // Saving B now must update B without overwriting A in SQLite.
                let name = editor.name.clone();
                name.update(cx, |input, cx| {
                    input.set_text("Weekly digest updated".into(), cx)
                });
                view.save(cx);
            })
            .unwrap();
        cx.run_until_parked();

        let rows = locked(&database)
            .unwrap()
            .automations()
            .unwrap()
            .list()
            .unwrap();
        assert_eq!(
            rows.iter().find(|a| a.id == a_id).map(|a| a.name.as_str()),
            Some("Nightly review updated"),
            "saving B must not overwrite A"
        );
        assert_eq!(
            rows.iter().find(|a| a.id == b_id).map(|a| a.name.as_str()),
            Some("Weekly digest updated")
        );

        // 2) Save a template, then return to gallery before the async save finishes.
        window
            .update(cx, |view, _, cx| {
                view.begin(
                    Some(Template {
                        id: "tpl".into(),
                        category: "Code".into(),
                        popular: false,
                        icon: "sparkles".into(),
                        name: "Template job".into(),
                        description: "desc".into(),
                        prompt: "Run checks".into(),
                        trigger: AutomationTrigger::new("time", "weekdays"),
                    }),
                    cx,
                );
                view.save(cx);
                view.show_gallery(cx);
            })
            .unwrap();
        cx.run_until_parked();

        window
            .read_with(cx, |view, _| {
                assert!(view.gallery, "stale template save must not leave gallery");
                assert!(view.selected.is_none());
                assert!(view.editor.is_none());
                assert_eq!(view.automations.len(), 3);
            })
            .unwrap();

        // 3) Delete A, then immediately switch to B before A's background delete finishes.
        window
            .update(cx, |view, _, cx| {
                view.select(a_id.clone(), cx);
                view.delete(cx);
                view.select(b_id.clone(), cx);
            })
            .unwrap();
        cx.run_until_parked();

        window
            .read_with(cx, |view, _| {
                assert_eq!(
                    view.selected.as_deref(),
                    Some(b_id.as_str()),
                    "deleting A must not clear B's open editor"
                );
                assert!(!view.gallery);
                assert_eq!(
                    view.editor.as_ref().map(|e| e.draft.id.as_str()),
                    Some(b_id.as_str())
                );
                assert!(!view.automations.iter().any(|a| a.id == a_id));
            })
            .unwrap();
    }
}
