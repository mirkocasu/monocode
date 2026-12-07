use crate::arcade::Arcade;
use crate::composer_attachments::Attachments;
use crate::composer_completion::Completion;
use crate::composer_motion::ComposerMotion;
use crate::composer_runner::Runner;
use crate::ink_field::InkField;
use crate::input;
use crate::popover::Menu;
use crate::send_morph::Morph;
use crate::transcript::TranscriptView;
use crate::ui::AnchorSlot;
use gpui::{AnyElement, App, AppContext, Entity, Focusable, IntoElement, Subscription, Window};
use monocode_core::context::Usage;
use std::{cell::RefCell, collections::HashMap};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ComposerMenu {
    Add,
    Model,
    /// The recent models, on right-click or `App: Switch Model`.
    Recent,
    Access,
    Account,
    Workspace,
    /// A Mono's model setting pill: 0 is effort, then each model control.
    Setting(usize),
    /// The commit pill's chevron above the composer.
    GitActions,
}

pub(super) struct OpenMenu {
    kind: ComposerMenu,
    menu: Entity<Menu>,
    _events: Vec<Subscription>,
}

impl OpenMenu {
    pub(super) fn kind(&self) -> ComposerMenu {
        self.kind
    }
    pub(super) fn menu(&self) -> &Entity<Menu> {
        &self.menu
    }
}

pub(super) struct State {
    input: Entity<input::Input>,
    completion: Entity<Completion>,
    _completion_event: Subscription,
    _command_removal: Subscription,
    _draft_observation: Subscription,
    _input_focus: Option<[Subscription; 2]>,
    draft_has_value: bool,
    /// The store's saved-draft flag, until the conversation loads its own.
    draft_hint: bool,
    folder_selected: bool,
    attachments: Attachments,
    file_drag: bool,
    app_environment: HashMap<String, String>,
    /// The provider model for the next turn; `None` uses its configured default.
    model: Option<String>,
    resolved_model: Option<String>,
    context: Option<Usage>,
    context_hovered: bool,
    /// The submit button's morph between square and labelled pill.
    send_morph: RefCell<Morph>,
    /// ⌘ (Ctrl elsewhere) as last seen, which flips Queue and Steer.
    send_alternate: bool,
    menu: Option<OpenMenu>,
    add_anchor: AnchorSlot,
    model_anchor: AnchorSlot,
    access_anchor: AnchorSlot,
    account_anchor: AnchorSlot,
    workspace_anchor: AnchorSlot,
    branch_anchor: AnchorSlot,
    context_anchor: AnchorSlot,
    anchor: AnchorSlot,
    motion: ComposerMotion,
    arcade: Option<Entity<Arcade>>,
    ink: Option<Entity<InkField>>,
    runner: Option<Entity<Runner>>,
    classic_layout: bool,
    narrow: bool,
    // A split or review pane sits beside this chat; only then does a narrow
    // pane rest the composer where it docks.
    beside_pane: bool,
    _submission: Subscription,
    _alternate_submission: Subscription,
}

pub(super) struct Subscriptions {
    pub(super) completion_event: Subscription,
    pub(super) command_removal: Subscription,
    pub(super) draft_observation: Subscription,
    pub(super) submission: Subscription,
    pub(super) alternate_submission: Subscription,
}

impl State {
    pub(super) fn new(
        input: Entity<input::Input>,
        completion: Entity<Completion>,
        model: Option<String>,
        subscriptions: Subscriptions,
    ) -> Self {
        Self {
            input,
            completion,
            _completion_event: subscriptions.completion_event,
            _command_removal: subscriptions.command_removal,
            _draft_observation: subscriptions.draft_observation,
            _input_focus: None,
            draft_has_value: false,
            draft_hint: false,
            folder_selected: false,
            attachments: Default::default(),
            file_drag: false,
            app_environment: Default::default(),
            model,
            resolved_model: None,
            context: None,
            context_hovered: false,
            send_morph: Default::default(),
            send_alternate: false,
            menu: None,
            add_anchor: AnchorSlot::default(),
            model_anchor: AnchorSlot::default(),
            access_anchor: AnchorSlot::default(),
            account_anchor: AnchorSlot::default(),
            workspace_anchor: AnchorSlot::default(),
            branch_anchor: AnchorSlot::default(),
            context_anchor: AnchorSlot::default(),
            anchor: AnchorSlot::default(),
            motion: ComposerMotion::default(),
            arcade: None,
            ink: None,
            runner: None,
            classic_layout: false,
            narrow: false,
            beside_pane: false,
            _submission: subscriptions.submission,
            _alternate_submission: subscriptions.alternate_submission,
        }
    }
    pub(super) fn input(&self) -> &Entity<input::Input> {
        &self.input
    }
    pub(super) fn completion(&self) -> &Entity<Completion> {
        &self.completion
    }
    pub(super) fn attachments(&self) -> &Attachments {
        &self.attachments
    }
    pub(super) fn attachments_mut(&mut self) -> &mut Attachments {
        &mut self.attachments
    }
    /// Takes the draft's attachments for sending, clearing any draft-only
    /// attachment warning. Code that moves the draft aside temporarily must
    /// use `stash_attachments` / `restore_attachments` to keep the warning.
    pub(super) fn take_attachment_paths(&mut self) -> Vec<std::path::PathBuf> {
        self.attachments.take()
    }
    pub(super) fn stash_attachments(&mut self) -> (Vec<std::path::PathBuf>, Option<String>) {
        (
            std::mem::take(&mut self.attachments.paths),
            self.attachments.error.take(),
        )
    }
    pub(super) fn restore_attachments(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        error: Option<String>,
    ) {
        self.attachments.paths = paths;
        self.attachments.error = error;
    }
    pub(super) fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
    pub(super) fn model_cloned(&self) -> Option<String> {
        self.model.clone()
    }
    pub(super) fn set_model(&mut self, model: Option<String>) {
        self.model = model;
    }
    pub(super) fn set_resolved_model(&mut self, model: Option<String>) {
        self.resolved_model = model;
    }
    pub(super) fn active_model(&self) -> Option<&str> {
        self.model.as_deref().or(self.resolved_model.as_deref())
    }
    pub(super) fn preview_model(&self) -> Option<&str> {
        self.resolved_model.as_deref().or(self.model.as_deref())
    }
    pub(super) fn context(&self) -> Option<Usage> {
        self.context
    }
    pub(super) fn set_context(&mut self, context: Option<Usage>) {
        self.context = context;
    }
    pub(super) fn clear_context_window(&mut self) {
        if let Some(context) = &mut self.context {
            context.window = None;
        }
    }
    pub(super) fn context_hovered(&self) -> bool {
        self.context_hovered
    }
    pub(super) fn set_context_hovered(&mut self, hovered: bool) {
        self.context_hovered = hovered;
    }
    pub(super) fn draft_has_value(&self) -> bool {
        self.draft_has_value
    }
    pub(super) fn set_draft_has_value(&mut self, has_value: bool) -> bool {
        let changed = self.draft_has_value != has_value;
        self.draft_has_value = has_value;
        changed
    }
    pub(super) fn draft_hint(&self) -> bool {
        self.draft_hint
    }
    pub(super) fn set_draft_hint(&mut self, hint: bool) {
        self.draft_hint = hint;
    }
    pub(super) fn folder_selected(&self) -> bool {
        self.folder_selected
    }
    pub(super) fn set_folder_selected(&mut self, selected: bool) {
        self.folder_selected = selected;
    }
    pub(super) fn file_drag(&self) -> bool {
        self.file_drag
    }
    pub(super) fn set_file_drag(&mut self, over: bool) -> bool {
        let changed = self.file_drag != over;
        self.file_drag = over;
        changed
    }
    pub(super) fn app_environment(&self) -> &HashMap<String, String> {
        &self.app_environment
    }
    pub(super) fn set_app_environment(&mut self, environment: HashMap<String, String>) {
        self.app_environment = environment;
    }
    pub(super) fn classic_layout(&self) -> bool {
        self.classic_layout
    }
    pub(super) fn set_classic_layout(&mut self, classic: bool) -> bool {
        let changed = self.classic_layout != classic;
        self.classic_layout = classic;
        changed
    }
    pub(super) fn narrow(&self) -> bool {
        self.narrow
    }
    pub(super) fn set_narrow(&mut self, narrow: bool) {
        self.narrow = narrow;
    }
    pub(super) fn beside_pane(&self) -> bool {
        self.beside_pane
    }
    pub(super) fn set_beside_pane(&mut self, beside: bool) -> bool {
        let changed = self.beside_pane != beside;
        self.beside_pane = beside;
        changed
    }
    pub(super) fn send_morph(&self) -> &RefCell<Morph> {
        &self.send_morph
    }
    pub(super) fn set_send_alternate(&mut self, alternate: bool) -> bool {
        std::mem::replace(&mut self.send_alternate, alternate) != alternate
    }
    pub(super) fn menu(&self) -> Option<&OpenMenu> {
        self.menu.as_ref()
    }
    pub(super) fn menu_open(&self) -> bool {
        self.menu.is_some()
    }
    pub(super) fn menu_is(&self, kind: ComposerMenu) -> bool {
        self.menu.as_ref().is_some_and(|open| open.kind == kind)
    }
    pub(super) fn open_menu(
        &mut self,
        kind: ComposerMenu,
        menu: Entity<Menu>,
        events: Vec<Subscription>,
    ) {
        self.menu = Some(OpenMenu {
            kind,
            menu,
            _events: events,
        });
    }
    pub(super) fn close_menu(&mut self) {
        self.menu = None;
    }
    pub(super) fn anchor(&self) -> &AnchorSlot {
        &self.anchor
    }
    pub(super) fn add_anchor(&self) -> &AnchorSlot {
        &self.add_anchor
    }
    pub(super) fn model_anchor(&self) -> &AnchorSlot {
        &self.model_anchor
    }
    pub(super) fn access_anchor(&self) -> &AnchorSlot {
        &self.access_anchor
    }
    pub(super) fn account_anchor(&self) -> &AnchorSlot {
        &self.account_anchor
    }
    pub(super) fn workspace_anchor(&self) -> &AnchorSlot {
        &self.workspace_anchor
    }
    pub(super) fn branch_anchor(&self) -> &AnchorSlot {
        &self.branch_anchor
    }
    pub(super) fn context_anchor(&self) -> &AnchorSlot {
        &self.context_anchor
    }
    pub(super) fn motion(&self) -> &ComposerMotion {
        &self.motion
    }
    pub(super) fn capture_motion(&self) {
        self.motion.capture(self.anchor.get());
    }
    pub(super) fn has_input_focus(&self) -> bool {
        self._input_focus.is_some()
    }
    pub(super) fn set_input_focus(&mut self, subs: [Subscription; 2]) {
        self._input_focus = Some(subs);
    }
    pub(super) fn get_or_create_runner(
        &mut self,
        busy: bool,
        transcript: &Entity<TranscriptView>,
        cx: &mut App,
    ) -> Option<Entity<Runner>> {
        if busy && self.runner.is_none() {
            let transcript = transcript.clone();
            self.runner = Some(cx.new(|cx| Runner::new(transcript, cx)));
        }
        self.runner.clone()
    }
    pub(super) fn retire_empty_canvases(
        &mut self,
        arcade: bool,
        ink: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        if arcade && let Some(arcade) = self.arcade.take() {
            arcade.update(cx, |arcade, cx| arcade.release(window, cx));
            if arcade.focus_handle(cx).is_focused(window) {
                window.focus(&self.input.focus_handle(cx), cx);
            }
        }
        if ink {
            self.ink = None;
        }
    }
    pub(super) fn release_empty_canvases(&mut self) {
        self.arcade = None;
        self.ink = None;
    }
    pub(super) fn empty_canvas_fill(
        &mut self,
        fill: crate::settings::EmptySession,
        cx: &mut App,
    ) -> Option<AnyElement> {
        match fill {
            crate::settings::EmptySession::Games => Some(
                self.arcade
                    .get_or_insert_with(|| cx.new(Arcade::new))
                    .clone()
                    .into_any_element(),
            ),
            crate::settings::EmptySession::Ink if !cx.reduce_motion() => Some(
                self.ink
                    .get_or_insert_with(|| cx.new(InkField::new))
                    .clone()
                    .into_any_element(),
            ),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(super) fn empty_canvas_active(&self) -> bool {
        self.ink.is_some() || self.arcade.is_some()
    }
    #[cfg(test)]
    pub(super) fn arcade_for_test(&self) -> Option<&Entity<Arcade>> {
        self.arcade.as_ref()
    }
    #[cfg(test)]
    pub(super) fn set_arcade_for_test(&mut self, arcade: Entity<Arcade>) {
        self.arcade = Some(arcade);
    }
    #[cfg(test)]
    pub(super) fn set_ink_for_test(&mut self, ink: Entity<InkField>) {
        self.ink = Some(ink);
    }
    #[cfg(test)]
    pub(super) fn insert_app_environment_for_test(&mut self, key: String, value: String) {
        self.app_environment.insert(key, value);
    }
    #[cfg(test)]
    pub(super) fn anchor_bounds_for_test(&self) -> Option<gpui::Bounds<gpui::Pixels>> {
        self.anchor.get()
    }
    #[cfg(test)]
    pub(super) fn advance_motion_for_test(&self, duration: std::time::Duration) {
        self.motion.elapsed(duration);
    }
}
