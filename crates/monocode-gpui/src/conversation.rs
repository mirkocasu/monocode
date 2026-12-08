mod accounts;
mod approvals;
mod attachment_drop;
mod background_tasks;
mod btw;
pub(crate) use btw::supported as btw_supported;
mod changes_shelf;
mod commands;
mod composer;
pub(crate) mod composer_features;
mod composer_shelf;
mod composer_toolbar;
mod edit_last_turn;
mod follow_up;
pub(crate) mod git_actions;
mod history;
mod mobile;
mod mono;
mod notifications;
mod open_pr;
mod readiness;
mod remote;
pub(crate) mod remote_plans;
mod response_menu;
mod restart;
pub(crate) use response_menu::{Request as ResponseRequest, Transfer};
#[path = "runtime/apply.rs"]
mod apply;
mod shell;
#[cfg(test)]
mod submission_tests;
mod title;
mod turn;
use turn::{Launch, Launched, Run, WAITING_FOR_ANSWER, WAITING_FOR_APPROVAL};
mod worktree_naming;
use crate::composer_completion::Builtin;
use crate::ui::AnchorSlot;
use crate::ui::{icon, provider_icon};
use crate::{
    git_picker::{GitPicker, Mode as GitMode, Picked as GitPicked},
    input,
    pickers::{
        ModelList, ModelPicked, cached_model_name, default_access, effort_name, model_display_name,
        model_name, preferred_effort, remember_access, remember_model, without_claude,
    },
    popover::{
        Anchor, Flyout, Menu, MenuAction, MenuEvent, MenuItem, MenuStyle, Side, menu_popover,
        popover,
    },
    runtime::{coalesce, run_turn, spawn_worker},
    store::{Database, locked},
    theme::*,
    transcript::TranscriptView,
};
pub(crate) use accounts::UsageResumed;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, Focusable, MouseButton, Role, SharedString,
    StyleRefinement, Subscription, Window, canvas, div, prelude::*, px,
};
pub(crate) use mobile::{
    Usage as MobileUsage, Waiting as MobileWaiting, mobile_access_modes,
    usage_state as mobile_usage_state,
};
#[cfg(test)]
pub(crate) use mono::QUEUE_ERROR_LIMIT as MONO_QUEUE_ERROR_LIMIT;
pub(crate) use mono::QueueChanged as MonoQueueChanged;
pub(crate) use mono::Submitted as MonoSubmitted;
pub(crate) use mono::short_error as mono_short_error;
use monocode_core::util::paths::is_remote_path;
use monocode_core::{
    agent::{AccessMode, Settings, TurnRequest, control},
    catalog::{self, Model},
};
use monocode_core::{provider::Kind, store::Session};
use std::{path::Path, sync::Arc};
// Keep empty and docked composers aligned with the transcript column. Below
// this width the empty session drops its title.
const COMPOSER_COLUMN: f32 = COLUMN;
const COMPOSER_RADIUS: f32 = 12.;
// Accents the composer menus tint their icons with.
const YELLOW_300: u32 = 0xffdf20;
const SKY_300: u32 = 0x74d4ff;
const FUCHSIA_300: u32 = 0xf4a8ff;

use composer::ComposerMenu;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OrchestrationMenu {
    Lead,
    Workers,
    WorkerThinking,
}
struct OpenOrchestrationMenu {
    kind: OrchestrationMenu,
    menu: Entity<Menu>,
    _events: Vec<Subscription>,
}
/// What changed in a session, so each observer runs only the work it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionChanged {
    /// A turn started, stopped or finished.
    Busy,
    /// Only the title.
    Title,
    /// The summary, the settings around it (provider, account, model, usage
    /// limit) or the loaded history.
    Summary,
    /// The checkout it works in: a worktree was created, named or deleted, or
    /// its files were rewritten.
    Worktree,
    /// The follow-up queue, saved.
    Queue,
    /// What it waits on: approvals, questions or notification input.
    Marks,
}
pub(crate) struct ChooseFolder(pub(crate) AnchorSlot);
/// The review card asked to open the session's recorded changes.
pub(crate) struct OpenSessionChanges(pub(crate) crate::review::ReviewTab);
pub(crate) struct Conversation {
    editing_last_turn: edit_last_turn::State,
    btw: btw::Slot,
    summary: Session,
    remote_state: remote::State,
    remote_plans: remote_plans::State,
    store: Database,
    transcript: Entity<TranscriptView>,
    review: Entity<crate::session_review::SessionReview>,
    _review_events: Subscription,
    _review_observation: Subscription,
    composer: composer::State,
    composer_draft: follow_up::ComposerDraft,
    _shell_submission: Subscription,
    shell: shell::State,
    prompt_history_cursor: monocode_core::composer::PromptHistoryCursor,
    /// `Input::text_revision()` last written by `step_prompt_history`, so
    /// `draft_observation` preserves the walk cursor for that revision and
    /// resets it on any manual edit (regardless of GPUI effect flush timing).
    prompt_history_revision: Option<u64>,
    follow_ups: follow_up::FollowUps,
    background: background_tasks::BackgroundTasks,
    changes: changes_shelf::ChangesShelf,
    settings: Settings,
    turn: turn::State,
    mono: mono::State,
    project_appearance: monocode_core::project_appearance::ProjectAppearance,
    accounts: accounts::State,
    approval_ui: approvals::State,
    mobile_approval_tokens: std::collections::HashMap<String, String>,
    git: git_actions::State,
    response_menu: response_menu::State,
    pending_menu: Option<ComposerMenu>,
    orchestration_menu: Option<OpenOrchestrationMenu>,
    orchestration_anchor: AnchorSlot,
    orchestration_lead_anchor: AnchorSlot,
    worker_thinking_anchor: AnchorSlot,
    worker_catalog: Option<Model>,
    worker_catalog_epoch: u64,
    worker_catalog_error: Option<String>,
    /// `/pr` is checking the branch or opening the pull request.
    pr_busy: bool,
    work_item_write: Option<async_channel::Receiver<()>>,
    meter_open: bool,
    /// Whether the last paint showed only the ring, and how many times the
    /// capsule has grown out of that: each growth is one morph animation.
    meter_morph: std::cell::Cell<(Option<bool>, u32)>,
    stats_anchor: AnchorSlot,
    stats_countdown: crate::context_meter::CacheCountdown,
    /// The auto-compact switch was turned off: messages keep the full history
    /// even after the cache lapses.
    keep_full_history: bool,
    /// Run by an automation or orchestration; its owner handles recovery.
    pub(crate) managed: bool,
}

/// Saves a response as a note in the background and reports the outcome on
/// the turn's note button.
fn save_note(
    store: &Database,
    transcript: &Entity<TranscriptView>,
    turn: usize,
    title: String,
    body: &str,
    (source_session, source_cwd): (i64, String),
    cx: &mut gpui::App,
) {
    let note = monocode_core::response::Note {
        id: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64,
        title,
        body: body.to_owned(),
        tags: Vec::new(),
        source_session,
        source_cwd,
    };
    let store = store.clone();
    let work = cx
        .background_executor()
        .spawn(async move { locked(&store)?.save_note(&note) });
    let transcript = transcript.downgrade();
    cx.spawn(async move |cx| {
        let result = work.await;
        let _ = transcript.update(cx, |view, cx| view.note_result(turn, result, cx));
    })
    .detach();
}

impl Drop for Conversation {
    fn drop(&mut self) {
        self.turn.cancel_worktree_name();
        self.cancel_shell();
        if !is_remote_path(&self.summary.cwd) {
            self.turn.cancel_active();
        }
        self.cancel_title_generation();
    }
}
impl Conversation {
    /// Seed workspace metadata before an unloaded blank can render or submit.
    /// Loaded/running conversations keep their current agent settings.
    pub(crate) fn restore_worktree(
        &mut self,
        path: Option<String>,
        branch: Option<String>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if !self.turn.loaded() && self.settings.revision == 0 && self.settings.worktree_cwd != path
        {
            self.settings.worktree_cwd = path;
            let snapshot = self
                .settings
                .worktree_cwd
                .as_deref()
                .and_then(crate::git_status::get);
            self.git.set_worktree_snapshot(branch, snapshot);
            self.sync_tool_paths(cx);
            cx.notify();
        } else if !self.turn.loaded() && branch.is_some() && self.git.branch() != branch.as_deref()
        {
            self.git.set_branch(branch);
            cx.notify();
        }
        self.settings.worktree_cwd.clone()
    }
    pub(crate) fn catalog(&self) -> &[Model] {
        self.accounts.catalog()
    }
    pub(crate) fn settings_models(&self) -> Vec<(String, String)> {
        self.accounts
            .catalog()
            .iter()
            .map(|model| {
                (
                    model.id.clone(),
                    model_display_name(
                        Kind::from_id(&self.summary.provider),
                        &model.id,
                        &model.name,
                    )
                    .to_string(),
                )
            })
            .collect()
    }
    pub(crate) fn set_classic_layout(&mut self, classic: bool, cx: &mut Context<Self>) {
        if self.composer.set_classic_layout(classic) {
            cx.notify();
        }
    }
    pub(crate) fn set_beside_pane(&mut self, beside: bool, cx: &mut Context<Self>) {
        if self.composer.set_beside_pane(beside) {
            cx.notify();
        }
    }
    pub(crate) fn set_project_appearance(
        &mut self,
        appearance: &monocode_core::project_appearance::ProjectAppearance,
        cx: &mut Context<Self>,
    ) {
        if self.project_appearance != *appearance {
            self.project_appearance = appearance.clone();
            cx.notify();
        }
    }
    /// Whether the session's latest message is saved as a draft rather than
    /// sent (`session.draft`).
    pub(crate) fn has_saved_draft(&self) -> bool {
        if self.turn.loaded() {
            self.follow_ups.has_draft()
        } else {
            self.composer.draft_hint()
        }
    }
    pub(crate) fn archive_shortcut_blocked(&self, cx: &gpui::App) -> bool {
        self.composer.menu_open()
            || self.response_menu.is_open()
            || self.git.picker_open()
            || self.needs_approval()
            || self.composer.input().read(cx).is_composing()
    }
    pub(crate) fn needs_approval(&self) -> bool {
        self.turn.has_approvals() || self.turn.has_questions()
    }
    /// What the status line says while a turn waits on the user.
    fn waiting_status(&self) -> Option<&'static str> {
        if !self.approval_ui.saving.is_empty() {
            Some("Saving permission…")
        } else if self.turn.has_approvals() {
            Some(WAITING_FOR_APPROVAL)
        } else if self.turn.has_questions() {
            Some(WAITING_FOR_ANSWER)
        } else {
            None
        }
    }
    fn turn_status(&self) -> &'static str {
        self.waiting_status().unwrap_or("Working…")
    }
    /// Drops the question cards `gone` picks; the one on screen fades out.
    fn dismiss_questions(
        &mut self,
        gone: impl Fn(&Entity<crate::questions::QuestionCard>, &gpui::App) -> bool,
        cx: &mut Context<Self>,
    ) {
        self.turn.dismiss_questions(gone, cx);
    }
    pub(crate) fn summary(&self) -> &Session {
        &self.summary
    }
    pub(crate) fn transcript(&self) -> &Entity<TranscriptView> {
        &self.transcript
    }
    pub(crate) fn input(&self) -> &Entity<input::Input> {
        self.composer.input()
    }
    pub(crate) fn settings(&self) -> &Settings {
        &self.settings
    }
    /// Where the session works: its worktree, else its folder.
    pub(crate) fn working_copy(&self) -> &str {
        self.settings
            .worktree_cwd
            .as_deref()
            .unwrap_or(&self.summary.cwd)
    }
    /// The checkout the session's review reads and undoes in.
    pub(crate) fn review_checkout(&self, cx: &gpui::App) -> String {
        self.review.read(cx).session().1.to_owned()
    }
    pub(crate) fn set_review_undo_locked(&mut self, locked: bool, cx: &mut Context<Self>) {
        self.review
            .update(cx, |review, cx| review.set_undo_locked(locked, cx));
    }
    pub(crate) fn composer_focus(&self, cx: &gpui::App) -> gpui::FocusHandle {
        self.composer.input().focus_handle(cx)
    }
    pub(crate) fn draft_is_empty(&self, cx: &gpui::App) -> bool {
        self.composer.input().read(cx).text().is_empty()
    }
    /// Appends `text` to the draft as its own paragraph. Returns false and
    /// leaves the draft alone while an input method is composing.
    pub(crate) fn append_to_draft(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let input = self.composer.input().clone();
        if input.read(cx).is_composing() {
            return false;
        }
        input.update(cx, |input, cx| {
            let draft = input.text().to_string();
            let separator = if draft.is_empty() || draft.ends_with("\n\n") {
                ""
            } else if draft.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            input.replace_all(format!("{draft}{separator}{}\n\n", text.trim()), cx);
        });
        true
    }
    pub(crate) fn apply_preferences(
        &mut self,
        prefs: &crate::settings::Preferences,
        cx: &mut Context<Self>,
    ) {
        self.transcript
            .update(cx, |transcript, cx| transcript.apply_preferences(prefs, cx));
    }
    pub(crate) fn is_busy(&self) -> bool {
        self.turn.busy()
    }
    /// Distinguish a provider default from settings that have yet to load.
    pub(crate) fn model_for_app_list(&self) -> Option<Option<&str>> {
        let model = self.settings.model.as_deref();
        (self.turn.loaded() || self.settings.revision != 0 || model.is_some()).then_some(model)
    }
    pub(crate) fn app_read_only(&self) -> bool {
        self.turn.app_read_only()
    }
    pub(crate) fn receipts(&self) -> &monocode_core::agent::TurnReceipts {
        self.turn.receipts()
    }
    pub(crate) fn mono_turn(&self) -> u64 {
        self.mono.turn()
    }
    pub(crate) fn submission_generation(&self) -> u64 {
        self.turn.submission_generation()
    }
    pub(crate) fn is_mono_or_orchestrating(&self) -> bool {
        self.mono.context().is_some()
            || self.turn.orchestration_plan().is_some()
            || self.turn.orchestration_progress().is_some()
    }
    pub(crate) fn clear_orchestration_plan(&mut self) {
        self.turn.set_orchestration_plan(None);
    }
    pub(crate) fn set_draft_hint(&mut self, hint: bool) {
        self.composer.set_draft_hint(hint);
    }
    pub(crate) fn set_archived(&mut self, archived: bool) {
        self.summary.archived = archived;
    }
    pub(crate) fn set_pinned(&mut self, pinned: bool) {
        self.summary.pinned = pinned;
    }
    pub(crate) fn set_work_item(&mut self, item: Option<monocode_core::session_groups::WorkItem>) {
        self.summary.work_item = item;
    }
    pub(crate) fn apply_remote_summary(&mut self, summary: Session, cx: &mut Context<Self>) {
        if !self.turn.busy() {
            if self.summary != summary {
                self.summary = summary;
                cx.notify();
            }
        } else if self.summary.title != summary.title {
            // A running turn owns the rest; a host title is metadata.
            self.summary.title = summary.title;
            cx.emit(SessionChanged::Title);
            cx.notify();
        }
    }
    #[cfg(test)]
    pub(crate) fn summary_mut(&mut self) -> &mut Session {
        &mut self.summary
    }
    pub(crate) fn seed_usage_limit(
        &mut self,
        limit: monocode_core::usage::Limit,
        cx: &mut Context<Self>,
    ) {
        self.settings.usage_limit = Some(limit);
        self.sync_usage_watch(cx);
    }
    #[cfg(test)]
    pub(crate) fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }
    #[cfg(test)]
    pub(crate) fn set_busy_for_test(&mut self, busy: bool) {
        self.turn.set_busy(busy);
    }
    #[cfg(test)]
    pub(crate) fn status_for_test(&self) -> &str {
        self.turn.status()
    }
    #[cfg(test)]
    pub(crate) fn set_status_for_test(&mut self, status: String) {
        self.turn.set_status(status);
    }
    #[cfg(test)]
    pub(crate) fn set_mono_for_test(&mut self, mono: Option<monocode_core::agent::MonoContext>) {
        self.mono.set_context_for_test(mono);
    }
    pub(crate) fn responding(&self) -> bool {
        self.turn.responding() && !self.background.is_yielded()
    }
    pub(crate) fn sidebar_details(&self) -> Option<(SharedString, Option<String>)> {
        self.turn
            .loaded()
            .then(|| (self.model_label(), self.git.branch_cloned()))
    }
    pub(crate) fn preview(&self, done: bool) -> AnyElement {
        let kind = Kind::from_id(&self.summary.provider);
        let model = self.composer.preview_model();
        let name = model
            .and_then(|id| self.accounts.find_model(kind, Some(id)))
            .map(|entry| model_display_name(kind, &entry.id, &entry.name))
            .unwrap_or_else(|| cached_model_name(kind, model));
        let cwd = self.execution_cwd();
        let directory = monocode_core::util::paths::tilde(cwd);
        let linked = self.settings.worktree_cwd.is_some() || self.git.is_linked();
        let detail = |label: &'static str, value: String| {
            div()
                .flex()
                .gap_2()
                .child(
                    div()
                        .w(px(72.))
                        .flex_shrink_0()
                        .text_color(content(0.45))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(content(0.8))
                        .child(value),
                )
        };
        div()
            .px_3()
            .py_2p5()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(11.))
                            .text_color(content(0.55))
                            .child(provider_icon(&self.summary.provider, 14.))
                            .child(div().min_w_0().truncate().child(name)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .text_color(if self.needs_approval() {
                                gpui::rgb(crate::ui::WARNING).into()
                            } else if self.responding() {
                                accent_color()
                            } else if done {
                                gpui::rgb(crate::ui::SUCCESS).into()
                            } else {
                                content(0.45)
                            })
                            .child(if self.needs_approval() {
                                "Needs approval".to_owned()
                            } else if self.responding() {
                                "Working…".to_owned()
                            } else if done {
                                "Done".to_owned()
                            } else if self.turn.loading() {
                                "Loading…".to_owned()
                            } else {
                                monocode_core::time::relative(
                                    self.summary.updated_at,
                                    monocode_core::time::now_ms(),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .mt_1p5()
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(content(1.))
                    .child(self.display_title()),
            )
            .child(
                div()
                    .mt_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(content(0.08))
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .when_some(self.git.branch_cloned(), |d, branch| {
                        d.child(detail("Branch", branch))
                    })
                    .child(detail(
                        if linked { "Worktree" } else { "Directory" },
                        directory,
                    )),
            )
            .into_any_element()
    }

    pub(crate) fn new(summary: Session, store: Database, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| input::Input::new(cx).rows(input::LINE_HEIGHT, input::MAX_HEIGHT));
        // A new tab shows its folder's checkout from the first frame; the
        // load below confirms it rather than popping it in.
        let git = (!summary.has_messages)
            .then(|| crate::git_status::get(&summary.cwd))
            .flatten();
        let completion = cx.new(|cx| {
            crate::composer_completion::Completion::new(input.clone(), summary.cwd.clone(), cx)
                .with_store(store.clone())
        });
        completion.update(cx, |completion, cx| {
            completion.set_provider(&summary.provider, cx)
        });
        let completion_event = cx.subscribe(
            &completion,
            |this, _, event: &crate::composer_completion::ModePicked, cx| {
                if event.0 == Builtin::AddToFolder {
                    this.request_folder(cx);
                } else if event.0 == Builtin::Model {
                    this.open_pending_menu(ComposerMenu::Model, cx);
                } else if let Some(mode) = event.0.mode() {
                    this.enable_mode(mode, cx);
                }
            },
        );
        let command_removal = cx.subscribe(&input, |this, _, event: &input::CommandRemoved, cx| {
            if let Some(mode) = input::Command::from_name(event.0) {
                this.clear_mode(mode, cx);
            }
        });
        let mut seen = None;
        let mut was_shell = false;
        let draft_observation = cx.observe(&input, move |this, input, cx| {
            let draft = (
                input.read(cx).text_revision(),
                input.read(cx).is_composing(),
                input.read(cx).shell_mode(),
            );
            if seen == Some(draft) {
                return;
            }
            seen = Some(draft);
            if this.prompt_history_revision == Some(draft.0) {
                this.prompt_history_revision = None;
            } else {
                this.prompt_history_cursor = Default::default();
                this.prompt_history_revision = None;
            }
            let shell_mode = draft.2;
            let content = input.read(cx).text().clone();
            let folder = Builtin::AddToFolder.consume(&content);
            if folder.is_none() {
                this.composer.set_folder_selected(false);
            }
            if !this.composer.folder_selected()
                && folder == Some("")
                && content.ends_with(' ')
                && !input.read(cx).is_composing()
            {
                input.update(cx, |input, cx| {
                    input.set_text(content.trim_end().into(), cx)
                });
                this.request_folder(cx);
            }
            let has_value = input.read(cx).has_message_text();
            let shell_changed = was_shell != shell_mode;
            was_shell = shell_mode;
            if this.composer.set_draft_has_value(has_value) || shell_changed {
                cx.notify();
            }
            this.queue_composer_draft(cx);
            this.open_typed_btw(cx);
        });
        input.update(cx, |input, _| input.set_alternate_submit(true));
        let submission = cx.subscribe(&input, |this, _, _: &input::Submitted, cx| this.send(cx));
        let alternate_submission = cx
            .subscribe(&input, |this, _, _: &input::AlternateSubmitted, cx| {
                this.send_follow_up(true, cx)
            });
        let shell_submission = cx.subscribe(&input, |this, _, _: &input::ShellSubmitted, cx| {
            this.submit_shell(cx)
        });
        let review =
            cx.new(|_| crate::session_review::SessionReview::new(summary.id, summary.cwd.clone()));
        let review_events = cx.subscribe(&review, |this, review, event, cx| match event {
            crate::session_review::SessionReviewEvent::Open { path } => {
                let (session, cwd) = review.read(cx).session();
                cx.emit(OpenSessionChanges(crate::review::ReviewTab::Session {
                    cwd: cwd.to_owned(),
                    session,
                    path: path.clone(),
                }));
            }
            // Undo and Keep may rewrite files; the checkout's views reread.
            crate::session_review::SessionReviewEvent::Changed => {
                this.refresh_git(cx);
                cx.emit(SessionChanged::Worktree);
            }
        });
        // The changes pill and its ledge card read the review's files. Files
        // the recorded turns changed, also through shell commands, count as
        // this session's edits for the commit pill.
        let review_observation = cx.observe(&review, |this, review, cx| {
            let paths = review.read(cx).paths();
            let known = this.git.session_edits_len();
            this.remember_session_edits(paths);
            if this.git.session_edits_len() != known {
                this.refresh_git_actions(cx);
            }
            cx.notify();
        });
        let transcript = cx.new(|_| {
            let mut view = TranscriptView::new();
            view.identity(&summary.provider, Kind::from_id(&summary.provider).label());
            view.init_file_link_base(summary.cwd.clone());
            view
        });
        let account = crate::accounts::get(cx)
            .map(|center| {
                center
                    .read(cx)
                    .selected(Kind::from_id(&summary.provider), &summary.cwd)
            })
            .unwrap_or_default();
        let account_usage = crate::accounts::get(cx).map(|center| {
            cx.observe(&center, |this, _, cx| {
                if this.settings.usage_limit.is_some() {
                    this.tick_usage(cx);
                }
            })
        });
        let account_tick = crate::accounts::get(cx).map(|center| {
            cx.subscribe(&center, |this, _, _: &crate::accounts::UsageTick, cx| {
                if this.settings.usage_limit.is_some() {
                    this.tick_usage(cx);
                }
            })
        });
        #[cfg(feature = "dev")]
        let initial_model = std::env::var(format!(
            "MONOCODE_{}_MODEL",
            summary.provider.to_uppercase()
        ))
        .ok();
        #[cfg(not(feature = "dev"))]
        let initial_model = None;
        let composer = composer::State::new(
            input,
            completion,
            initial_model,
            composer::Subscriptions {
                completion_event,
                command_removal,
                draft_observation,
                submission,
                alternate_submission,
            },
        );
        #[cfg(feature = "dev")]
        perf_prompt(cx);
        let this = Self {
            editing_last_turn: Default::default(),
            btw: Default::default(),
            store,
            mono: mono::State::default(),
            transcript,
            review,
            _review_events: review_events,
            _review_observation: review_observation,
            composer,
            composer_draft: Default::default(),
            _shell_submission: shell_submission,
            shell: Default::default(),
            prompt_history_cursor: Default::default(),
            prompt_history_revision: None,
            follow_ups: Default::default(),
            background: Default::default(),
            changes: Default::default(),
            turn: Default::default(),
            settings: Settings {
                account,
                access: default_access(cx),
                effort: preferred_effort(&summary.provider, cx),
                ..Default::default()
            },
            project_appearance: Default::default(),
            accounts: accounts::State::new(account_usage, account_tick),
            approval_ui: Default::default(),
            mobile_approval_tokens: Default::default(),
            git: git_actions::State::new(git),
            response_menu: Default::default(),
            pending_menu: None,
            orchestration_menu: None,
            orchestration_anchor: AnchorSlot::default(),
            orchestration_lead_anchor: AnchorSlot::default(),
            worker_thinking_anchor: AnchorSlot::default(),
            worker_catalog: None,
            worker_catalog_epoch: 0,
            worker_catalog_error: None,
            pr_busy: false,
            work_item_write: None,
            meter_open: false,
            meter_morph: Default::default(),
            stats_anchor: AnchorSlot::default(),
            stats_countdown: Default::default(),
            keep_full_history: false,
            managed: false,
            summary,
            remote_state: remote::State::default(),
            remote_plans: remote_plans::State::default(),
        };
        this.hydrate_prompt_history(cx);
        this
    }
    #[cfg(test)]
    pub(crate) fn empty_canvas_active(&self) -> bool {
        self.composer.empty_canvas_active()
    }
    pub(crate) fn reveal_search(&mut self, row: usize, query: String, cx: &mut Context<Self>) {
        if !self.turn.loaded() || self.turn.history_unloaded() {
            self.turn.set_pending_search((row, query));
            self.load(cx);
            return;
        }
        self.transcript
            .update(cx, |view, cx| view.reveal_saved_search(row, &query, cx));
    }
    /// Reads this conversation's older turns for the transcript as it scrolls.
    pub(crate) fn history_pager(&self) -> crate::transcript::HistoryPager {
        let store = self.store.clone();
        let id = self.summary.id;
        Arc::new(move |before, all| locked(&store)?.load_before(id, before, all))
    }
    pub(crate) fn load(&mut self, cx: &mut Context<Self>) {
        if self.is_remote() {
            self.load_remote(cx);
            return;
        }
        if self.turn.history_unloaded() {
            self.reload_history(cx);
            return;
        }
        if self.turn.loaded() || self.turn.loading() {
            return;
        }
        self.turn.set_loading(true);
        self.refresh_catalog(cx);
        let store = self.store.clone();
        let id = self.summary.id;
        let mono = self.mono.is_active();
        let work = cx.background_executor().spawn(async move {
            let opened = locked(&store).and_then(|s| s.open_conversation(id, !mono));
            opened.map(|mut opened| {
                // A reply still waiting for disk space shows meanwhile.
                crate::runtime::show_kept(&store, id, &mut opened.transcript.rows);
                (
                    crate::transcript::PreparedHistory::new(opened.transcript.rows, mono),
                    opened.edits,
                    opened.settings,
                    opened.receipts,
                    opened.context,
                    opened.follow_ups,
                    opened.before,
                )
            })
        });
        cx.spawn(async move |this, cx| {
            let opened = work.await;
            let _ = this.update(cx, |this, cx| {
                this.turn.set_loading(false);
                let (history, edits, settings, receipts, context, follow_ups, before) = match opened
                {
                    Ok(opened) => opened,
                    Err(error) => {
                        this.turn.set_status(error);
                        this.load_git(cx);
                        return;
                    }
                };
                this.composer.set_context(context);
                let draft = this.follow_ups.load(follow_ups);
                if draft.is_some() {
                    this.summary.has_messages = true;
                }
                this.adopt_saved_draft(cx);
                let draft = this.follow_ups.draft().cloned();
                this.transcript
                    .update(cx, |view, cx| view.set_saved_draft(draft, cx));
                // The composer may have a newer revision while history loads;
                // historical turn provenance still belongs to the loaded rows.
                this.transcript
                    .update(cx, |view, _| view.set_turns(receipts.clone()));
                this.turn.set_receipts(receipts);
                if let Some(mut settings) = settings
                    && settings.revision >= this.settings.revision
                {
                    if !this.summary.has_messages
                        && settings.revision == 0
                        && settings.account.id == monocode_core::accounts::DEFAULT
                    {
                        settings.account = crate::accounts::get(cx)
                            .map(|center| {
                                center.read(cx).selected(
                                    Kind::from_id(&this.summary.provider),
                                    &this.summary.cwd,
                                )
                            })
                            .unwrap_or_default();
                    }
                    this.composer.set_model(settings.model.clone());
                    this.set_settings(settings, cx);
                    this.attach_account(cx);
                }
                this.remember_session_edits(edits);
                let pager = this.history_pager();
                this.transcript.update(cx, |v, cx| {
                    v.install_prepared_history(history, cx);
                    v.set_history_pager(before, Some(pager));
                });
                this.turn.set_status("Ready");
                this.turn.set_loaded(true);
                // The app can quit between a provider pick and the read of its
                // brief, leaving the saved handoff without one.
                if let Some(handoff) = &this.settings.handoff
                    && handoff.brief.is_empty()
                {
                    this.arm_handoff(handoff.from.clone(), cx);
                }
                if let Some((row, query)) = this.turn.take_pending_search() {
                    this.reveal_search(row, query, cx);
                }
                this.sync_review(cx);
                this.run_history_actions(cx);
                this.pump_follow_ups(cx);
                // Git can take tens of milliseconds; history shows first.
                if let Some(git) = crate::git_status::get(this.execution_cwd()) {
                    this.git.set_snapshot(Some(git));
                }
                this.load_git(cx);
                this.mono_flush_external(cx);
                cx.emit(SessionChanged::Summary);
                cx.notify();
            });
        })
        .detach();
    }
    pub(crate) fn quick_attach(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if !paths.is_empty() {
            self.add_attachments(paths, cx);
        }
    }
    pub(crate) fn quick_submit(
        &mut self,
        prompt: String,
        settings: Settings,
        cx: &mut Context<Self>,
    ) {
        if self.editing_last_turn.pending() {
            self.defer_edit_transfer(settings, Some(prompt), cx);
            return;
        }
        if self.needs_history_restore() || self.turn.stopping() {
            self.defer_history_action(
                move |this, cx| {
                    if this.preserve_new_composer(cx) {
                        this.install_transfer(settings, None, cx);
                        this.enqueue_restored_prompt(prompt, cx);
                    } else {
                        this.quick_submit(prompt, settings, cx);
                    }
                },
                cx,
            );
            return;
        }
        self.turn.set_loaded(true);
        self.composer.set_model(settings.model.clone());
        self.set_settings(settings, cx);
        self.composer
            .input()
            .update(cx, |input, cx| input.set_text(prompt, cx));
        self.send(cx);
    }
    fn send(&mut self, cx: &mut Context<Self>) {
        self.send_follow_up(false, cx);
    }
    /// `invert` sends a mid-turn message the opposite way from the follow-up
    /// preference: queued when it steers, steering when it queues.
    fn send_follow_up(&mut self, invert: bool, cx: &mut Context<Self>) {
        if self.is_remote() && self.remote_send_guard(cx) {
            return;
        }
        if self.needs_history_restore() {
            self.defer_history_action(move |this, cx| this.send_follow_up(invert, cx), cx);
            return;
        }
        if self.submit_edited(cx) {
            return;
        }
        if self.handle_local_command(cx) {
            return;
        }
        if self.mono.is_active() {
            if self.composer.attachments().reading || self.composer.input().read(cx).is_composing()
            {
                return;
            }
            let text = self
                .composer
                .input()
                .update(cx, |input, cx| input.take(cx))
                .unwrap_or_default();
            let attachments = self.composer.take_attachment_paths();
            if !attachments.is_empty() {
                self.save_composer_draft(cx);
            }
            if !text.trim().is_empty() || !attachments.is_empty() {
                self.record_prompt_history(&text, cx);
                cx.emit(mono::Submitted { text, attachments });
                cx.notify();
            }
            return;
        }
        if self.settings.worktree_removed {
            self.turn
                .set_status("Select a branch or worktree to continue this conversation.");
            cx.notify();
            return;
        }
        if !self.turn.loaded()
            || (self.turn.preparing_worktree() && !self.turn.busy() && !self.turn.stopping())
        {
            return;
        }
        if !self.composer.folder_selected()
            && Builtin::AddToFolder
                .consume(self.composer.input().read(cx).text())
                .is_some()
        {
            self.request_folder(cx);
            return;
        }
        if self.composer.attachments().reading
            || (!self.composer.input().read(cx).has_message_text()
                && self.composer.attachments().is_empty())
        {
            return;
        }
        if self.composer.input().read(cx).is_composing() {
            return;
        }
        let raw = self
            .composer
            .input()
            .update(cx, |i, cx| i.take(cx))
            .unwrap_or_default();
        let typed = raw.clone();
        let raw = Builtin::AddToFolder
            .consume(&raw)
            .map(str::to_owned)
            .unwrap_or(raw);
        // `\!` sends a message that starts with a literal `!`.
        let raw = match raw.strip_prefix("\\!") {
            Some(rest) => format!("!{rest}"),
            None => raw,
        };
        self.composer.set_folder_selected(false);
        let prompt = self.consume_mode_command(raw, cx);
        if prompt.trim().is_empty() && self.composer.attachments().is_empty() {
            return;
        }
        self.record_prompt_history(&typed, cx);
        self.composer
            .completion()
            .update(cx, |completion, cx| completion.dismiss(cx));
        let mode = self.turn_mode();
        if self.settings.pending_provider_switch.is_some() && self.turn.busy() {
            // Picking a provider only arms the change. Sending is what stops
            // the outgoing provider and commits the handoff.
            self.stop(cx);
        }
        if self.sends_as_follow_up() {
            self.enqueue_follow_up_inverted(prompt, mode, invert, cx);
            if self.turn.stopping() || self.settings.pending_provider_switch.is_some() {
                // A fresh Send continues the conversation, while older queued
                // messages remain paused after Stop.
                self.continue_with_last_follow_up();
            }
            if mode.is_some() {
                self.clear_submitted_mode(cx);
            }
            return;
        }
        self.turn
            .set_planning_orchestration(mode == Some(input::Command::Orchestrator));
        self.turn.set_orchestration_plan(None);
        self.turn.set_orchestration_error(None);
        self.launch_prompt(prompt, Launch::default(), cx);
        if self.turn.busy() && mode.is_some() {
            self.clear_submitted_mode(cx);
        }
    }
    /// A message sent now joins the follow-ups instead of starting a turn.
    fn sends_as_follow_up(&self) -> bool {
        self.turn.stopping()
            || self.turn.busy()
            || self.shell_busy()
            || self.settings.pending_provider_switch.is_some()
            || self.follow_ups.has_active_queue()
    }
    /// The submit icon for a message that will steer or queue, if it will.
    fn follow_up_action(
        &self,
        alternate: bool,
        cx: &gpui::App,
    ) -> Option<crate::send_morph::Action> {
        use crate::send_morph::Action;
        // Stop and provider switches send the message as the next turn.
        if self.mono.is_active()
            || self.is_remote()
            || self.turn.stopping()
            || self.settings.pending_provider_switch.is_some()
            || !self.sends_as_follow_up()
        {
            return None;
        }
        // Once the agent has answered and only background tasks remain, a plain
        // message continues chatting normally rather than steering an active turn.
        if self.background.is_waiting()
            && self.turn.busy()
            && self.turn_mode().is_none()
            && Kind::from_id(&self.summary.provider).can_steer()
        {
            return None;
        }
        Some(
            if self.turn.busy()
                && self.turn_mode().is_none()
                && self.steers_follow_up(alternate, cx)
            {
                Action::Steer
            } else {
                Action::Queue
            },
        )
    }
    /// Starts `prompt` as a turn, or parks it until the conversation can take
    /// it; the launch is parked whole, so it still carries its request and
    /// mode when it runs. A plain launch that meets a stop waits as a queued
    /// follow-up instead, which the user sees.
    fn start_prompt(&mut self, prompt: String, launch: Launch, cx: &mut Context<Self>) -> Launched {
        if self.turn.stopping() && launch.is_queueable() {
            let mode = launch.mode.unwrap_or_else(|| self.turn_mode());
            self.enqueue_follow_up_message(prompt, launch.request.attachments, mode, false, cx);
            self.continue_with_last_follow_up();
            return Launched::Deferred;
        }
        if self.turn.stopping() || !self.history_ready() {
            self.defer_history_action(
                move |this, cx| {
                    this.launch_prompt(prompt, launch, cx);
                },
                cx,
            );
            return Launched::Deferred;
        }
        if self.accounts.is_switching() {
            self.turn
                .set_status("Wait for the account switch to finish.");
            cx.notify();
            return Launched::Refused;
        }
        let kind = Kind::from_id(&self.summary.provider);
        if self.settings.account.id != monocode_core::accounts::DEFAULT
            && crate::accounts::get(cx)
                .is_some_and(|center| !center.read(cx).exists(kind, &self.settings.account.id))
        {
            self.account_unavailable(cx);
            return Launched::Refused;
        }
        let Launch {
            request,
            mode,
            own_attachments,
            skip_cache_compaction: _,
        } = launch;
        let previous = mode.map(|mode| {
            let previous = self.turn_mode();
            composer_features::set_turn_mode(&mut self.settings, mode);
            self.turn
                .set_planning_orchestration(mode == Some(input::Command::Orchestrator));
            self.turn.set_orchestration_plan(None);
            self.turn.set_orchestration_error(None);
            previous
        });
        self.start_turn(prompt, request, own_attachments, cx);
        if let Some(previous) = previous {
            composer_features::set_turn_mode(&mut self.settings, previous);
        }
        Launched::Started
    }
    fn is_ready(&self) -> bool {
        self.turn.is_ready()
    }
    /// The transport-only form of `text` (selected MCP servers and the like),
    /// when it differs from what the user typed.
    pub(super) fn prepared(&self, text: &str, cx: &gpui::App) -> Option<String> {
        let prepared = self.composer.completion().read(cx).prepare_prompt(text);
        (prepared != text).then_some(prepared)
    }
    /// A request carrying this chat's Mono and the bridges it may call, which
    /// every provider run for the chat starts from.
    pub(super) fn bridged_request(&self) -> TurnRequest {
        let mut environment = self.mono.environment().clone();
        environment.extend(self.composer.app_environment().clone());
        TurnRequest {
            mono: self.mono.context().cloned(),
            environment,
            ..Default::default()
        }
    }
    /// What the user's preferences and this chat's bridges add to a turn.
    fn equip_request(&self, request: &mut TurnRequest, cx: &gpui::App) {
        request.disable_claude_hooks = !crate::settings::Preferences::claude_hooks_in(cx);
        request.disabled_skill_paths = crate::settings::Preferences::disabled_skills_in(cx);
        let bridged = self.bridged_request();
        request.mono = bridged.mono;
        request.environment = bridged.environment;
    }
    fn start_turn(
        &mut self,
        prompt: String,
        mut request: TurnRequest,
        own_attachments: bool,
        cx: &mut Context<Self>,
    ) {
        self.settings.usage_limit = None;
        self.sync_usage_watch(cx);
        self.attach_account(cx);
        if let Some(item) = self
            .composer
            .completion()
            .read(cx)
            .picked_item(&prompt)
            .map(|item| item.work_item())
        {
            self.link_first_work_item(item, cx);
        }
        let composer: &[std::path::PathBuf] = if own_attachments {
            &[]
        } else {
            &self.composer.attachments().paths
        };
        let worktree_message = if prompt.trim().is_empty() {
            request
                .attachments
                .iter()
                .chain(composer)
                .filter_map(|path| path.file_name())
                .map(|name| name.to_string_lossy())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            prompt.clone()
        };
        if !self.is_remote() {
            if !self.summary.has_messages {
                self.generate_worktree_branch(&worktree_message, cx);
            }
            self.generate_title(&prompt, cx);
        }
        let model_label = self.model_label();
        self.sync_tool_paths(cx);
        self.transcript
            .update(cx, |v, _| v.identity(&self.summary.provider, &model_label));
        self.begin_turn(cx);
        let run = Run {
            generation: self.turn.submission_generation(),
            source_provider: self.summary.provider.clone(),
            source_account: self.settings.account.id.clone(),
            worktree_message,
            model_id: None,
        };
        self.turn
            .set_status(if self.settings.pending_provider_switch.is_some() {
                "Preparing handoff…"
            } else {
                "Connecting…"
            });
        let cancel = self.turn.reset_cancel();
        let summary = self.summary.clone();
        let store = self.store.clone();
        // Composer modes reset after Send; the thread grant and running turn's
        // access policy must outlive that reset and edits to the next draft.
        self.settings.operator_enabled |= self.settings.operator;
        self.turn.set_app_read_only(
            self.settings.plan
                || self.settings.orchestrator
                || self.settings.access == AccessMode::ReadOnly,
        );
        let mut settings = self.settings.clone();
        request.resume_after_restart = !self.managed;
        let handoff_brief = self.accounts.take_handoff_brief();
        if let Some(model) = self.model_info() {
            for control in &model.controls {
                settings
                    .model_settings
                    .entry(control.id.clone())
                    .or_insert_with(|| control.current.clone());
            }
        }
        request.turn_model = Some(monocode_core::agent::TurnInfo {
            provider: self.summary.provider.clone(),
            model: model_label.to_string(),
            model_id: self
                .model_info()
                .map(|model| model.id.clone())
                .or_else(|| self.composer.model_cloned()),
            started_at: Some(monocode_core::time::now_ms()),
            ..Default::default()
        });
        if !self.is_remote() && request.prepared_prompt.is_none() {
            request.prepared_prompt = self.prepared(&prompt, cx);
        }
        self.equip_request(&mut request, cx);
        settings.model = self.composer.model_cloned();
        if !own_attachments
            && request.remote_action.as_ref().is_none_or(|action| {
                (action["type"] == "send"
                    && action["draftBlockId"].is_null()
                    && action["planBlockId"].is_null())
                    || action["type"] == "draft"
            })
        {
            let taken = self.composer.take_attachment_paths();
            if !taken.is_empty() {
                request.attachments.extend(taken);
                self.save_composer_draft(cx);
            }
        }
        if request
            .remote_action
            .as_ref()
            .is_some_and(|action| action["planBlockId"].is_string())
        {
            request.attachments.clear();
        }
        self.turn.set_delivering(request.mono_message_id.clone());
        let preparing = settings.new_worktree && settings.worktree_cwd.is_none();
        self.turn.set_preparing_worktree(preparing);
        if preparing {
            settings.worktree_base = settings.worktree_base.or_else(|| self.git.branch_cloned());
            self.turn.set_status("Creating worktree…");
        }
        if request.mono.is_none()
            && request
                .remote_action
                .as_ref()
                .is_none_or(|action| action["type"] == "send")
        {
            self.transcript.update(cx, |view, cx| {
                view.submit_prompt(&prompt, &settings, &request, cx)
            });
        }
        if settings.orchestrator {
            settings.plan = true;
            settings.operator = false;
            self.settings.orchestrator = false;
        }
        if self.settings.handoff.take().is_some() {
            self.save_settings(cx);
        }
        let (controls, control_rx) = std::sync::mpsc::channel();
        self.turn.set_controls(controls);
        self.turn.clear_approvals();
        self.approval_ui.clear();
        self.mobile_approval_tokens.clear();
        self.turn.clear_questions();
        let (tx, rx) = async_channel::bounded(8);
        let mut run = run;
        run.model_id = request
            .turn_model
            .as_ref()
            .and_then(|turn| turn.model_id.clone())
            .or_else(|| settings.model.clone());
        let remote = self
            .is_remote()
            .then(|| self.remote_state.client().cloned());
        let pending_writes = store.pending_session_writes(self.summary.id);
        let outside = crate::outside::get(cx);
        let launch_worker = move |cx: &gpui::App| {
            spawn_worker(cx, move || {
                if let Some(brief) = handoff_brief
                    && let Some(handoff) = &mut settings.handoff
                    && handoff.brief.is_empty()
                {
                    handoff.brief = brief.text().to_owned();
                }
                if let Some(client) = remote {
                    crate::runtime::remote::run(
                        client, summary, prompt, settings, request, control_rx, store, cancel, tx,
                    );
                } else {
                    run_turn(
                        summary,
                        prompt,
                        settings,
                        request,
                        control_rx,
                        store,
                        cancel,
                        tx,
                        move |kind| outside.as_ref()?.binary(kind),
                    );
                }
            });
        };
        if pending_writes.is_empty() {
            launch_worker(cx);
        } else {
            cx.spawn(async move |_, cx| {
                pending_writes.wait().await;
                cx.update(|cx| launch_worker(cx));
            })
            .detach();
        }
        cx.spawn(async move |this, cx| {
            let mut run = run;
            while let Ok(first) = rx.recv().await {
                // Land each beat's updates together on the spinners' 30Hz beat:
                // the reply then redraws in their frames instead of adding
                // frames of its own.
                if !first.finished() {
                    crate::pulse::beat(cx).await;
                }
                for update in coalesce(first, &rx) {
                    if this
                        .update(cx, |this, cx| {
                            this.link_opened_pull_request_from_update(&update, &run, cx);
                            this.apply_update(update, &mut run, cx);
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
        })
        .detach();
        cx.emit(SessionChanged::Busy);
        cx.notify();
    }
    fn begin_turn(&mut self, cx: &mut Context<Self>) {
        if !self.summary.has_messages {
            self.composer.capture_motion();
        }
        self.turn.begin();
        self.review
            .update(cx, |review, cx| review.set_busy(true, cx));
        self.follow_ups.set_ready(false);
        self.mono.advance_turn();
        self.summary.updated_at = monocode_core::time::now_ms();
        self.transcript.update(cx, |v, cx| v.streaming(true, cx));
        self.summary.has_messages = true;
    }
}

impl EventEmitter<SessionChanged> for Conversation {}
impl EventEmitter<ChooseFolder> for Conversation {}
impl EventEmitter<OpenSessionChanges> for Conversation {}
impl EventEmitter<Transfer> for Conversation {}
impl EventEmitter<composer_features::StartOrchestration> for Conversation {}
impl EventEmitter<composer_features::StopOrchestration> for Conversation {}

impl Conversation {
    pub(crate) fn install_transfer(
        &mut self,
        settings: Settings,
        prompt: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.editing_last_turn.pending() {
            self.defer_edit_transfer(settings, prompt, cx);
            return;
        }
        if self.needs_history_restore() || self.turn.stopping() {
            self.defer_history_action(
                move |this, cx| match prompt {
                    Some(prompt) if this.preserve_new_composer(cx) => {
                        this.install_transfer(settings, None, cx);
                        this.enqueue_restored_prompt(prompt, cx);
                    }
                    prompt => this.install_transfer(settings, prompt, cx),
                },
                cx,
            );
            return;
        }
        self.composer.set_model(settings.model.clone());
        self.set_settings(settings, cx);
        self.attach_account(cx);
        self.turn.set_loaded(true);
        self.turn.set_status("Ready");
        self.refresh_catalog(cx);
        self.refresh_git(cx);
        if let Some(prompt) = prompt {
            self.composer
                .input()
                .update(cx, |i, cx| i.set_text(prompt, cx));
            self.send(cx);
        } else {
            cx.notify();
        }
    }
    fn close_response_menu(&mut self, cx: &mut Context<Self>) {
        self.response_menu.close();
        self.transcript
            .update(cx, |view, cx| view.set_target_action(None, cx));
        cx.notify();
    }
    fn response_request(
        &mut self,
        request: &ResponseRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match request {
            ResponseRequest::RemotePlan { id, text, build } => {
                self.remote_plan_request(id, text, *build, cx)
            }
            ResponseRequest::QuoteSelection { text } => self.mono_quote(text, window, cx),
            ResponseRequest::EditLastTurn { turn } => self.begin_edit_last_turn(*turn, window, cx),
            ResponseRequest::Draft { send } => self.draft_action(*send, cx),
            ResponseRequest::SaveNote {
                turn,
                text,
                selection,
            } => {
                let title = self.display_title();
                let title = if *selection || title.trim().is_empty() || self.untitled() {
                    monocode_core::notes::title(text)
                } else {
                    title
                };
                save_note(
                    &self.store,
                    &self.transcript,
                    *turn,
                    title,
                    text,
                    (self.summary.id, self.summary.cwd.clone()),
                    cx,
                );
            }
            ResponseRequest::Target { turn, kind, anchor } => {
                if self.response_menu.is_same_request(*turn, *kind) {
                    self.close_response_menu(cx);
                    return;
                }
                let turn = *turn;
                let kind = *kind;
                let anchor = anchor.clone();
                self.composer.close_menu();
                self.git.close_picker();
                let token = self.response_menu.begin_request(turn, kind);
                self.transcript.update(cx, |view, cx| {
                    view.set_target_action(Some((turn, kind)), cx)
                });
                self.open_response_menu(turn, kind, token, anchor, window, cx);
                cx.notify();
            }
        }
    }
    fn finish_response_target(
        &mut self,
        turn: usize,
        kind: monocode_core::response::TransferKind,
        id: &str,
        cx: &mut Context<Self>,
    ) {
        let Ok(target) = serde_json::from_str::<monocode_core::response::Target>(id) else {
            return;
        };
        let from = self
            .transcript
            .read(cx)
            .turn_info(turn)
            .map(|t| t.provider.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.summary.provider)
            .to_owned();
        let transcript = self.transcript.read(cx);
        let response = transcript.response_range(turn);
        let through = transcript.history_rows()[..response.end].to_vec();
        let transfer = Transfer {
            kind,
            target,
            from,
            turn: through[response].to_vec(),
            through,
            cwd: self.summary.cwd.clone(),
            title: self.summary.title.clone(),
            settings: self.settings.clone(),
        };
        self.close_response_menu(cx);
        cx.emit(transfer);
    }
    pub(crate) fn worktree_deleted(
        &mut self,
        summary: Session,
        settings: Settings,
        cx: &mut Context<Self>,
    ) {
        self.summary = summary;
        self.set_settings(settings, cx);
        self.composer.set_context(None);
        self.turn.set_status("Worktree deleted");
        self.refresh_git(cx);
        cx.emit(SessionChanged::Worktree);
        cx.notify();
    }
    fn execution_cwd(&self) -> &str {
        if self.settings.worktree_removed {
            return &self.summary.cwd;
        }
        self.settings
            .worktree_cwd
            .as_deref()
            .unwrap_or(&self.summary.cwd)
    }
    fn sync_tool_paths(&mut self, cx: &mut Context<Self>) {
        let cwd = self.execution_cwd().to_owned();
        self.transcript
            .update(cx, |view, cx| view.set_file_link_base(cwd, cx));
    }
    /// The review card follows the checkout and rereads its recorded turn.
    pub(crate) fn sync_review(&mut self, cx: &mut Context<Self>) {
        self.sync_tool_paths(cx);
        if self.mono.is_active() || self.is_remote() {
            return;
        }
        self.collect_session_edits(cx);
        let cwd = self.execution_cwd().to_owned();
        self.review.update(cx, |review, cx| review.follow(cwd, cx));
    }
    fn refresh_git(&mut self, cx: &mut Context<Self>) {
        self.sync_review(cx);
        self.load_git(cx);
    }
    fn load_git(&mut self, cx: &mut Context<Self>) {
        let cwd = self.execution_cwd().to_owned();
        let work_cwd = cwd.clone();
        let project_cwd = self.summary.cwd.clone();
        let check_worktree = !self.is_remote()
            && !self.settings.worktree_removed
            && self.settings.worktree_cwd.is_some();
        let work = cx.background_executor().spawn(async move {
            let missing_worktree = check_worktree
                && Path::new(&project_cwd).is_dir()
                && !Path::new(&work_cwd).is_dir();
            let git = if missing_worktree {
                None
            } else {
                crate::git_status::load(Path::new(&work_cwd)).ok()
            };
            (git, missing_worktree)
        });
        cx.spawn(async move |this, cx| {
            let (git, missing_worktree) = work.await;
            let _ = this.update(cx, |this, cx| {
                if missing_worktree
                    && !this.settings.worktree_removed
                    && this.settings.worktree_cwd.as_deref() == Some(cwd.as_str())
                {
                    this.mark_worktree_removed(cx);
                    return;
                }
                if this.execution_cwd() == cwd {
                    this.git.set_snapshot(git);
                    cx.notify();
                }
            });
        })
        .detach();
    }
    fn mark_worktree_removed(&mut self, cx: &mut Context<Self>) {
        if self.settings.worktree_removed {
            return;
        }
        self.settings.worktree_removed = true;
        self.save_settings(cx);
        self.refresh_git(cx);
        cx.emit(SessionChanged::Summary);
        cx.notify();
    }
    fn recover_from_removed_worktree(&mut self, cx: &mut Context<Self>) {
        if !self.turn.busy() {
            self.turn.set_status("Ready");
        }
        cx.emit(SessionChanged::Summary);
        self.pump_follow_ups(cx);
    }
    fn prepare_worktree(&mut self, cx: &mut Context<Self>) {
        self.turn.set_preparing_worktree(true);
        self.turn.set_status("Creating worktree…");
        let cwd = self.summary.cwd.clone();
        let base = self
            .settings
            .worktree_base
            .clone()
            .or_else(|| self.git.branch_cloned())
            .unwrap_or_else(|| "HEAD".into());
        let id = self.summary.id;
        let work = cx
            .background_executor()
            .spawn(async move { monocode_core::git::create_worktree(Path::new(&cwd), &base, id) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.turn.set_preparing_worktree(false);
                match result {
                    Ok(path) => {
                        this.settings.worktree_cwd = Some(path.to_string_lossy().into_owned());
                        this.settings.new_worktree = false;
                        this.save_settings(cx);
                        this.refresh_git(cx);
                        if this.follow_ups.is_empty() {
                            this.send(cx);
                        } else {
                            this.pump_follow_ups(cx);
                        }
                    }
                    Err(error) => {
                        this.turn.set_status(error.clone());
                        if let Some(id) = this.follow_ups.first_message_id() {
                            this.fail_follow_up(&id, error, cx);
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn open_git(&mut self, mode: GitMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.turn.busy() || self.turn.preparing_worktree() {
            return;
        }
        if self.git.close_picker() {
            window.focus(&self.composer.input().focus_handle(cx), cx);
            cx.notify();
            return;
        }
        self.composer.close_menu();
        let cwd = self.execution_cwd().into();
        let selected = if mode == GitMode::Base {
            self.settings
                .worktree_base
                .clone()
                .or_else(|| self.git.branch_cloned())
        } else {
            self.git.branch_cloned()
        };
        let picker = cx.new(|cx| GitPicker::new(cwd, mode, selected, cx));
        let events = cx.subscribe_in(&picker, window, |this, _, event: &GitPicked, window, cx| {
            match event {
                GitPicked::Changed => {
                    let was_removed = this.settings.worktree_removed;
                    if was_removed {
                        this.settings.worktree_removed = false;
                        this.settings.worktree_cwd = None;
                        this.save_settings(cx);
                    }
                    this.refresh_git(cx);
                    if was_removed {
                        this.recover_from_removed_worktree(cx);
                    }
                }
                GitPicked::Base(base) => {
                    this.settings.worktree_base = Some(base.clone());
                    this.save_settings(cx);
                }
                GitPicked::Worktree(path) => {
                    if !this.use_existing_worktree(path, cx) {
                        return;
                    }
                }
                GitPicked::Dismissed => {}
            }
            this.git.close_picker();
            window.focus(&this.composer.input().focus_handle(cx), cx);
            cx.notify();
        });
        window.focus(&picker.read(cx).focus(cx), cx);
        self.git.open_picker(picker, events);
        cx.notify();
    }
    fn use_existing_worktree(&mut self, path: &str, cx: &mut Context<Self>) -> bool {
        if self.summary.has_messages && !self.settings.worktree_removed {
            return false;
        }
        let was_removed = self.settings.worktree_removed;
        self.settings.worktree_removed = false;
        self.settings.worktree_cwd = (monocode_core::files::path_key(path)
            != monocode_core::files::path_key(&self.summary.cwd))
        .then(|| path.to_owned());
        self.settings.new_worktree = false;
        self.save_settings(cx);
        self.refresh_git(cx);
        if was_removed {
            self.recover_from_removed_worktree(cx);
        }
        true
    }
    fn refresh_catalog(&mut self, cx: &mut Context<Self>) {
        self.refresh_worker_catalog(cx);
        let Some(outside) = crate::outside::get(cx) else {
            return;
        };
        let kind = Kind::from_id(&self.summary.provider);
        self.attach_account(cx);
        if self.is_remote()
            && let Some((cached, false)) =
                monocode_core::catalog::cached_full_remote_catalog(&self.summary.cwd)
            && cached.providers.contains(&kind)
            && !cached.errors.contains_key(&kind)
            && let Some(models) = cached.models.get(&kind).filter(|m| !m.is_empty())
        {
            let epoch = self.accounts.bump_catalog_epoch();
            if self.accounts.apply_catalog(epoch, models.clone()) {
                if self.composer.model().is_none() {
                    self.composer.set_model(self.accounts.default_model_id());
                    self.settings.model = self.composer.model_cloned();
                    self.save_settings(cx);
                }
                cx.emit(SessionChanged::Summary);
                cx.notify();
            }
            return;
        }
        let epoch = self.accounts.bump_catalog_epoch();
        let account = self.settings.account.clone();
        let work = cx.background_executor().spawn({
            let remote_project = self.is_remote().then(|| self.summary.cwd.clone());
            async move {
                if let Some(project) = remote_project {
                    outside.remote_models(&project, kind)
                } else {
                    outside.models(kind, &account)
                }
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok(models) = work.await {
                let _ = this.update(cx, |this, cx| {
                    if Kind::from_id(&this.summary.provider) == kind
                        && this.accounts.apply_catalog(epoch, models)
                    {
                        if this.is_remote() && this.composer.model().is_none() {
                            this.composer.set_model(this.accounts.default_model_id());
                            this.settings.model = this.composer.model_cloned();
                            this.save_settings(cx);
                        }
                        cx.emit(SessionChanged::Summary);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }
    fn model_info(&self) -> Option<&Model> {
        self.accounts.find_model(
            Kind::from_id(&self.summary.provider),
            self.composer.active_model(),
        )
    }
    /// A new tab shows the model and access it was created with from its
    /// first frame instead of flipping when the stored settings load.
    pub(crate) fn seed_new_settings(&mut self, settings: Settings, cx: &mut Context<Self>) {
        if self.turn.loaded() || self.settings.revision != 0 {
            return;
        }
        if settings.model.is_some() {
            self.composer.set_model(settings.model.clone());
        }
        self.set_settings(settings, cx);
        cx.notify();
    }
    fn save_settings(&mut self, cx: &mut Context<Self>) {
        self.sync_usage_watch(cx);
        self.settings.revision = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        // App tools can clone the live settings before the save reaches disk.
        self.settings.model = self.composer.model_cloned();
        let settings = self.settings.clone();
        let id = self.summary.id;
        let provider = self.summary.provider.clone();
        let remote = self.is_remote();
        let title = (!self.summary.has_messages).then(|| self.summary.title.clone());
        self.store
            .write_sessions_db(cx, &[id], move |store| {
                let title = {
                    let s = locked(&store)?;
                    s.configure_agent(id, &provider, &settings)?;
                    match title {
                        Some(title) => {
                            let current = s
                                .agent_settings(id)?
                                .is_some_and(|saved| saved.revision == settings.revision);
                            current.then_some(title)
                        }
                        None => None,
                    }
                };
                if let Some(title) = title {
                    store.remote().set_title(id, &title)?;
                }
                if remote {
                    let _ = crate::runtime::remote::configure_saved(store, id);
                }
                Ok(())
            })
            .detach();
    }
    fn menu_choice(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(choice) = id.strip_prefix("worker-thinking:") {
            self.apply_worker_thinking(choice, cx);
            return;
        }
        if id == "inherit-worker-model" {
            if self.turn.orchestration_progress().is_some() {
                return;
            }
            self.settings.orchestration_worker = None;
            self.refresh_worker_catalog(cx);
            self.save_settings(cx);
            cx.notify();
            return;
        }
        if self.git_action_choice(id, cx) {
            return;
        }
        if let Some(choice) = id.strip_prefix("recent-model:") {
            if let Ok((provider, model)) = serde_json::from_str::<(String, Option<String>)>(choice)
                && let Some(kind) = Kind::parse(&provider)
            {
                let picked = ModelPicked(kind, model);
                if self.apply_model_pick(&picked, cx) {
                    remember_model(kind, picked.1, cx);
                }
            }
            return;
        }
        if let Some(id) = id.strip_prefix("usage-account:") {
            if let Some(center) = crate::accounts::get(cx) {
                let kind = Kind::from_id(&self.summary.provider);
                if center.read(cx).exists(kind, id) {
                    let profile = center.read(cx).profile(id);
                    self.switch_account(profile, cx);
                }
            }
            return;
        }
        #[cfg(feature = "dev")]
        if std::env::var_os("MONOCODE_NATIVE_TRACE").is_some() {
            eprintln!("native settings session={} action={id}", self.summary.id);
        }
        if let Some(mode) = id.strip_prefix("access:") {
            let mode =
                Kind::from_id(&self.summary.provider).supported_access(AccessMode::from_id(mode));
            self.settings.access = mode;
            remember_access(mode, cx);
        } else if let Some(effort) = id.strip_prefix("effort:") {
            self.set_effort_choice(effort, cx);
        } else if let Some(tier) = id.strip_prefix("tier:") {
            self.settings.service_tier = (!tier.is_empty()).then(|| tier.to_owned());
            self.settings.model_settings.remove(control::SERVICE_TIER);
        } else if let Some(setting) = id.strip_prefix("model-setting:") {
            if let Ok((key, value)) = serde_json::from_str::<(String, String)>(setting) {
                if control::is_effort(&key)
                    && (!self.is_remote() || matches!(key.as_str(), "effort" | "reasoningEffort"))
                {
                    self.set_effort_choice(&value, cx);
                }
                self.settings.model_settings.insert(key, value);
            }
        } else if let Some(key) = id.strip_prefix("model-toggle:") {
            let current = self
                .settings
                .model_settings
                .get(key)
                .map(String::as_str)
                .or_else(|| {
                    self.model_info()
                        .and_then(|model| model.controls.iter().find(|c| c.id == key))
                        .map(|c| c.current.as_str())
                });
            let value = if current == Some("true") {
                "false"
            } else {
                "true"
            };
            self.settings
                .model_settings
                .insert(key.to_owned(), value.to_owned());
        } else {
            match id {
                "workspace:current" => {
                    let was_removed = self.settings.worktree_removed;
                    self.settings.worktree_removed = false;
                    self.settings.new_worktree = false;
                    self.settings.worktree_cwd = None;
                    self.refresh_git(cx);
                    if was_removed {
                        self.recover_from_removed_worktree(cx);
                    }
                }
                "workspace:new" => {
                    let was_removed = self.settings.worktree_removed;
                    self.settings.worktree_removed = false;
                    self.settings.new_worktree = true;
                    self.settings.worktree_cwd = None;
                    self.settings.worktree_base = self
                        .settings
                        .worktree_base
                        .clone()
                        .or_else(|| self.git.branch_cloned());
                    self.refresh_git(cx);
                    if was_removed {
                        self.recover_from_removed_worktree(cx);
                    }
                }
                "fast" => self.settings.fast = !self.settings.fast,
                "fast:on" => self.settings.fast = true,
                "fast:off" => self.settings.fast = false,
                "thinking" => {
                    self.settings.thinking = Some(!self.settings.thinking.unwrap_or(false))
                }
                _ => {
                    if let Some(mode) = input::Command::from_name(id) {
                        self.toggle_mode(mode, cx);
                    }
                    return;
                }
            }
        }
        self.save_settings(cx);
        cx.notify();
    }
    fn set_effort_choice(&mut self, effort: &str, cx: &mut Context<Self>) {
        self.settings
            .model_settings
            .retain(|key, _| !control::is_effort(key));
        self.settings.effort = (!effort.is_empty()).then(|| effort.to_owned());
        let provider = self.summary.provider.clone();
        let effort = (!effort.is_empty()).then(|| effort.to_owned());
        crate::settings::Preferences::set_provider_effort(provider, effort, cx);
    }
    fn selected_effort(&self) -> Option<&str> {
        self.settings
            .effort
            .as_deref()
            .or_else(|| control::stored_effort(&self.settings.model_settings))
            .or_else(|| self.model_info().and_then(|m| m.default_effort.as_deref()))
            .or_else(|| {
                self.model_info()
                    .and_then(|m| m.efforts.first().map(String::as_str))
            })
    }
    fn effort_label(&self) -> SharedString {
        effort_name(self.selected_effort().unwrap_or("default")).into()
    }
    fn effort_setting_label(&self) -> &'static str {
        Kind::from_id(&self.summary.provider).facts().effort_noun
    }
    fn selected_tier(&self) -> Option<&str> {
        self.settings
            .service_tier
            .as_deref()
            .or_else(|| {
                self.settings
                    .model_settings
                    .get(control::SERVICE_TIER)
                    .map(String::as_str)
            })
            .filter(|value| !value.is_empty() && *value != control::DEFAULT_TIER)
    }
    /// The model trigger's fast-mode bolt: shown while fast mode is on,
    /// unless beside mode already has its own Fast pill.
    fn trigger_fast(&self, beside: bool) -> bool {
        self.model_info().is_some_and(|model| {
            model.fast
                && self.settings.fast
                && !(beside && model.efforts.is_empty() && model.tiers.is_empty())
        })
    }
    /// The effort part of the combined model trigger; beside mode renders them
    /// as separate pills.
    fn trigger_effort_label(&self) -> Option<SharedString> {
        if let Some(model) = self.model_info() {
            if let Some((_, control)) = effort_control(model) {
                let selected = self
                    .settings
                    .model_settings
                    .get(&control.id)
                    .unwrap_or(&control.current);
                return Some(
                    control
                        .choices
                        .iter()
                        .find(|(value, _)| value == selected)
                        .map(|(_, label)| label)
                        .unwrap_or(selected)
                        .clone()
                        .into(),
                );
            }
            return (!model.efforts.is_empty()).then(|| self.effort_label());
        }
        // Keep the saved effort visible while the live catalog is loading.
        self.settings.effort.as_ref().map(|_| self.effort_label())
    }
    fn effort_items(&self) -> Vec<MenuAction> {
        self.model_info().map_or_else(Vec::new, |model| {
            model
                .efforts
                .iter()
                .map(|effort| {
                    MenuAction::new(format!("effort:{effort}"), effort_name(effort))
                        .checked(self.selected_effort() == Some(effort.as_str()))
                })
                .collect()
        })
    }
    /// The pill's label, which drops the catalog names' "Claude " prefix.
    pub(crate) fn model_label(&self) -> SharedString {
        let name = self
            .model_info()
            .map(|m| model_display_name(Kind::from_id(&self.summary.provider), &m.id, &m.name))
            .unwrap_or_else(|| {
                model_name(
                    Kind::from_id(&self.summary.provider),
                    self.composer.active_model(),
                )
            });
        if Kind::from_id(&self.summary.provider) == Kind::Claude {
            without_claude(&name).to_owned().into()
        } else {
            name
        }
    }
    /// A different provider is armed for the next submission. The running
    /// provider retains its controls, account and immutable turn identity.
    pub(super) fn apply_model_pick(
        &mut self,
        picked: &ModelPicked,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.editing_last_turn.pending() || self.turn.status() == "Preparing handoff…" {
            return false;
        }
        let changed_model =
            self.summary.provider != picked.0.id() || self.composer.model() != picked.1.as_deref();
        let restoring_provider = self.summary.provider != picked.0.id()
            && self
                .settings
                .pending_provider_switch
                .as_ref()
                .is_some_and(|pending| pending.from == picked.0.id());
        #[cfg(feature = "dev")]
        if std::env::var_os("MONOCODE_NATIVE_TRACE").is_some() {
            eprintln!(
                "native model session={} provider={} model={:?}",
                self.summary.id,
                picked.0.id(),
                picked.1
            );
        }
        let mut provider_switch: Option<(String, Option<String>)> = None;
        if self.summary.provider != picked.0.id() {
            if self.is_remote() && (self.remote_state.bound() || self.summary.provider_id.is_some())
            {
                self.turn
                    .set_status("Start a new remote conversation to change provider");
                cx.notify();
                return false;
            }
            let restored = restoring_provider
                .then(|| self.settings.pending_provider_switch.clone())
                .flatten();
            let restored_provider_id = restored
                .as_ref()
                .and_then(|pending| pending.provider_id.clone());
            provider_switch = Some((picked.0.id().to_string(), restored_provider_id));
            if let Some(pending) = restored {
                self.settings.account = pending.account;
                self.settings.usage_limit = pending.usage_limit;
                self.sync_usage_watch(cx);
                if self.settings.usage_limit.is_some() {
                    self.follow_ups.pause();
                    self.save_follow_ups(cx);
                }
                self.summary.provider_id = pending.provider_id;
                self.settings.pending_provider_switch = None;
                self.settings.handoff = None;
                self.accounts.clear_handoff_brief();
            } else {
                let has_history = self.turn.busy()
                    || self
                        .transcript
                        .read(cx)
                        .source_rows()
                        .iter()
                        .any(|row| row.is_prompt());
                if has_history && self.settings.pending_provider_switch.is_none() {
                    self.settings.pending_provider_switch =
                        Some(self.provider_switch(self.settings.usage_limit.is_some()));
                }
                self.settings.account = crate::accounts::get(cx)
                    .map(|center| center.read(cx).selected(picked.0, &self.summary.cwd))
                    .unwrap_or_default();
                self.summary.provider_id = None;
                if let Some(pending) = &self.settings.pending_provider_switch {
                    self.arm_handoff(pending.from.clone(), cx);
                }
            }
            self.summary.provider = picked.0.id().into();
            self.composer.completion().update(cx, |completion, cx| {
                completion.set_provider(picked.0.id(), cx)
            });
            self.accounts.clear_catalog();
            if !self.summary.has_messages {
                self.summary.title = title::placeholder(picked.0);
            }
        }
        self.composer.set_model(picked.1.clone());
        self.composer.clear_context_window();
        let id = self.summary.id;
        let context = self.composer.context();
        if provider_switch.is_some() || context.is_some() {
            let task = self.store.write_session(cx, id, move |store| {
                if let Some((provider, restored_id)) = provider_switch {
                    store.change_provider(id, &provider)?;
                    if let Some(restored_id) = restored_id.as_deref() {
                        store.provider_id(id, restored_id)?;
                    }
                }
                if let Some(context) = context {
                    store.save_context_usage(id, &context)?;
                }
                Ok(())
            });
            cx.spawn(async move |this, cx| {
                if let Err(error) = task.await {
                    let _ = this.update(cx, |this, cx| {
                        this.turn.set_status(error);
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        self.composer.set_resolved_model(None);
        self.settings.effort = preferred_effort(&self.summary.provider, cx);
        self.settings.fast = false;
        self.settings.thinking = None;
        self.settings.service_tier = None;
        self.settings.model_settings.clear();
        if changed_model
            && self.settings.usage_limit.is_some()
            && !self.turn.busy()
            && !restoring_provider
        {
            self.recover_usage_after_model_change(cx);
        }
        self.refresh_catalog(cx);
        self.save_settings(cx);
        cx.emit(SessionChanged::Summary);
        true
    }
    /// What the outgoing provider was running, for the turn that hands off.
    pub(super) fn provider_switch(
        &self,
        skip_outgoing_recap: bool,
    ) -> monocode_core::agent::ProviderSwitch {
        monocode_core::agent::ProviderSwitch {
            from: self.summary.provider.clone(),
            model_label: self.model_label().to_string(),
            cwd: self.execution_cwd().to_owned(),
            model: self.composer.model_cloned(),
            model_settings: self.settings.model_settings.clone(),
            effort: self.settings.effort.clone(),
            fast: self.settings.fast,
            service_tier: self.settings.service_tier.clone(),
            thinking: self.settings.thinking,
            skip_outgoing_recap,
            usage_limit: self.settings.usage_limit.clone(),
            account: self.settings.account.clone(),
            provider_id: self.summary.provider_id.clone(),
        }
    }
    /// Arms the handoff away from `from`. Its brief is read from the
    /// transcript off the main thread; a turn launched before it lands waits
    /// for it on its own thread.
    pub(super) fn arm_handoff(&mut self, from: String, cx: &mut Context<Self>) {
        let transcript = self.transcript.read(cx);
        let rows = transcript.history_snapshot();
        let window = rows.len() - transcript.source_rows().len();
        let brief = accounts::HandoffBrief::new(rows, window);
        self.settings.handoff = Some(monocode_core::agent::Handoff {
            from: from.clone(),
            brief: String::new(),
        });
        self.accounts.arm_handoff_brief(brief.clone());
        let work = cx.background_executor().spawn({
            let brief = brief.clone();
            async move { brief.text().to_owned() }
        });
        cx.spawn(async move |this, cx| {
            let text = work.await;
            let _ = this.update(cx, |this, cx| {
                if !this.accounts.finish_handoff_brief(&brief) {
                    return;
                }
                if let Some(handoff) = &mut this.settings.handoff
                    && handoff.from == from
                    && handoff.brief.is_empty()
                {
                    handoff.brief = text;
                    this.save_settings(cx);
                }
            });
        })
        .detach();
    }
    fn menu_is(&self, kind: ComposerMenu) -> bool {
        self.composer.menu_is(kind)
    }
    fn anchor(&self, kind: ComposerMenu) -> &AnchorSlot {
        match kind {
            ComposerMenu::Add => self.composer.add_anchor(),
            ComposerMenu::Model | ComposerMenu::Recent => self.composer.model_anchor(),
            ComposerMenu::Access => self.composer.access_anchor(),
            ComposerMenu::Account => self.composer.account_anchor(),
            ComposerMenu::Workspace => self.composer.workspace_anchor(),
            ComposerMenu::GitActions => self.git.action_anchor(),
            ComposerMenu::Setting(ix) => self
                .mono
                .setting_anchor(ix)
                .unwrap_or_else(|| self.composer.model_anchor()),
        }
    }
    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.close_menu();
        self.orchestration_menu = None;
        window.focus(&self.composer.input().focus_handle(cx), cx);
        cx.notify();
    }
    pub(super) fn orchestration_menu_is(&self, kind: OrchestrationMenu) -> bool {
        self.orchestration_menu
            .as_ref()
            .is_some_and(|open| open.kind == kind)
    }
    fn orchestration_menu_anchor(&self, kind: OrchestrationMenu) -> &AnchorSlot {
        match kind {
            OrchestrationMenu::Lead => &self.orchestration_lead_anchor,
            OrchestrationMenu::Workers => &self.orchestration_anchor,
            OrchestrationMenu::WorkerThinking => &self.worker_thinking_anchor,
        }
    }
    pub(super) fn toggle_orchestration_menu(
        &mut self,
        kind: OrchestrationMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mono.close_models();
        if self.orchestration_menu_is(kind) {
            self.close_menu(window, cx);
            return;
        }
        self.composer.close_menu();
        self.orchestration_menu = None;
        self.composer
            .completion()
            .update(cx, |completion, cx| completion.dismiss(cx));
        self.git.close_picker();
        let mut events = Vec::new();
        let (label, items, width, style) =
            self.orchestration_menu_items(kind, &mut events, window, cx);
        let menu = cx.new(|cx| {
            Menu::new(label, items, window, cx)
                .width(width)
                .style(style)
        });
        events.push(
            cx.subscribe_in(&menu, window, |this, menu, event: &MenuEvent, _, cx| {
                if let MenuEvent::Picked(id, _) = event {
                    let toggle = menu.read(cx).toggle_state(id);
                    this.menu_choice(id, cx);
                    if let Some(on) = toggle {
                        menu.update(cx, |menu, cx| menu.set_toggle(id, !on, cx));
                        cx.notify();
                        return;
                    }
                }
                this.orchestration_menu = None;
                cx.notify();
            }),
        );
        self.orchestration_menu = Some(OpenOrchestrationMenu {
            kind,
            menu,
            _events: events,
        });
        cx.notify();
    }
    fn orchestration_menu_items(
        &self,
        kind: OrchestrationMenu,
        events: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (&'static str, Vec<MenuItem>, f32, MenuStyle) {
        let provider = Kind::from_id(&self.summary.provider);
        match kind {
            OrchestrationMenu::Lead | OrchestrationMenu::Workers => {
                let workers = kind == OrchestrationMenu::Workers;
                let selected = workers
                    .then_some(self.settings.orchestration_worker.as_ref())
                    .flatten();
                let provider = selected
                    .and_then(|worker| Kind::parse(&worker.provider))
                    .unwrap_or(provider);
                let model = selected.map_or_else(
                    || self.composer.model_cloned(),
                    |worker| worker.model.clone(),
                );
                let account = if workers {
                    crate::accounts::get(cx)
                        .map(|center| center.read(cx).selected(provider, &self.summary.cwd))
                        .unwrap_or_default()
                } else {
                    self.settings.account.clone()
                };
                let list = cx.new(|cx| {
                    let hidden =
                        crate::settings::Preferences::hidden_for_cwd_in(&self.summary.cwd, cx);
                    ModelList::new_for(provider, model.clone(), &self.summary.cwd, account, cx)
                        .hide_providers(hidden)
                        .allow_provider_switch(true)
                });
                events.push(cx.subscribe_in(
                    &list,
                    window,
                    move |this, _, picked: &ModelPicked, window, cx| {
                        if workers {
                            this.apply_orchestration_worker(picked, cx);
                            this.close_menu(window, cx);
                        } else if this.apply_model_pick(picked, cx) {
                            this.close_menu(window, cx);
                        }
                    },
                ));
                let focus = list.read(cx).search_focus(cx);
                let mut items = if workers {
                    vec![
                        MenuAction::new("inherit-worker-model", "Use lead model")
                            .checked(self.settings.orchestration_worker.is_none())
                            .into(),
                    ]
                } else if crate::settings::Preferences::model_controls_in(cx)
                    != crate::settings::ModelControls::Beside
                {
                    self.mono_model_options()
                } else {
                    Vec::new()
                };
                items.push(
                    MenuAction::new("model", "Model")
                        .value_image(provider.id())
                        .value(if workers {
                            cached_model_name(provider, model.as_deref())
                        } else {
                            self.model_label()
                        })
                        .flyout(Flyout {
                            view: list.into(),
                            width: 310.,
                            padding: 0.,
                            height: Some(442.),
                            max_height: None,
                            focus: Some(focus),
                            surface: None,
                        })
                        .into(),
                );
                (
                    if workers {
                        "Swarm worker model"
                    } else {
                        "Model and settings"
                    },
                    items,
                    250.,
                    MenuStyle::Settings,
                )
            }
            OrchestrationMenu::WorkerThinking => (
                "Sub-agent thinking",
                self.worker_thinking_items(),
                260.,
                MenuStyle::Settings,
            ),
        }
    }
    fn open_pending_menu(&mut self, kind: ComposerMenu, cx: &mut Context<Self>) {
        self.pending_menu = Some(kind);
        cx.notify();
    }
    fn toggle_menu(&mut self, kind: ComposerMenu, window: &mut Window, cx: &mut Context<Self>) {
        if kind == ComposerMenu::Model
            && crate::settings::Preferences::model_controls_in(cx)
                == crate::settings::ModelControls::Beside
        {
            self.toggle_mono_models(window, cx);
            return;
        }
        self.mono.close_models();
        if self.composer.menu_is(kind) {
            self.close_menu(window, cx);
            return;
        }
        // Another menu gives way at once rather than overlapping this one.
        self.composer.close_menu();
        self.orchestration_menu = None;
        self.composer
            .completion()
            .update(cx, |completion, cx| completion.dismiss(cx));
        self.git.close_picker();
        let mut events = Vec::new();
        let (label, items, width, style) = self.menu_items(kind, &mut events, window, cx);
        // The recent models open on the current one.
        let current = (kind == ComposerMenu::Recent)
            .then(|| {
                items.iter().find_map(|item| match item {
                    MenuItem::Action(action) if action.checked => Some(action.id.clone()),
                    _ => None,
                })
            })
            .flatten();
        let menu = cx.new(|cx| {
            let menu = Menu::new(label, items, window, cx)
                .width(width)
                .style(style);
            match current {
                Some(id) => menu.select_value(&id),
                None => menu,
            }
        });
        events.push(
            cx.subscribe_in(&menu, window, |this, menu, event: &MenuEvent, w, cx| {
                if let MenuEvent::Picked(id, _) = event {
                    let toggle = menu.read(cx).toggle_state(id);
                    if id.as_ref() == "upload" {
                        this.choose_attachments(w, cx);
                    } else {
                        this.menu_choice(id, cx);
                    }
                    if let Some(on) = toggle {
                        menu.update(cx, |menu, cx| menu.set_toggle(id, !on, cx));
                        cx.notify();
                        return;
                    }
                }
                this.composer.close_menu();
                cx.notify();
            }),
        );
        self.composer.open_menu(kind, menu, events);
        cx.notify();
    }
    fn menu_items(
        &self,
        kind: ComposerMenu,
        events: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (&'static str, Vec<MenuItem>, f32, MenuStyle) {
        let provider = Kind::from_id(&self.summary.provider);
        match kind {
            ComposerMenu::Account => {
                let items = crate::accounts::get(cx)
                    .map(|center| {
                        center
                            .read(cx)
                            .accounts(provider)
                            .iter()
                            .map(|account| {
                                MenuAction::new(
                                    format!("usage-account:{}", account.id),
                                    account.label.clone(),
                                )
                                .checked(account.id == self.settings.account.id)
                                .into()
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                ("Switch account", items, 250., MenuStyle::Explorer)
            }
            ComposerMenu::Workspace => {
                let picker = cx.new(|cx| {
                    GitPicker::new(
                        self.summary.cwd.clone().into(),
                        GitMode::Worktree,
                        Some(self.execution_cwd().to_owned()),
                        cx,
                    )
                    .existing_worktrees()
                });
                events.push(cx.subscribe_in(
                    &picker,
                    window,
                    |this, _, picked: &GitPicked, window, cx| match picked {
                        GitPicked::Worktree(path) => {
                            if this.use_existing_worktree(path, cx) {
                                this.close_menu(window, cx);
                            }
                        }
                        GitPicked::Dismissed => this.close_menu(window, cx),
                        _ => {}
                    },
                ));
                let focus = picker.read(cx).focus(cx);
                (
                    "Workspace",
                    vec![
                        MenuItem::Header("Workspace".into()),
                        MenuAction::new("workspace:current", "Current checkout")
                            .icon("folder")
                            .checked(
                                !self.settings.new_worktree && self.settings.worktree_cwd.is_none(),
                            )
                            .into(),
                        MenuAction::new("workspace:new", "New worktree")
                            .icon("folder-tree")
                            .checked(self.settings.new_worktree)
                            .into(),
                        MenuItem::Separator,
                        MenuAction::new("workspace:existing", "Existing worktrees")
                            .icon("folder-tree")
                            .flyout(Flyout {
                                view: picker.into(),
                                width: 300.,
                                padding: 0.,
                                height: None,
                                max_height: Some(320.),
                                focus: Some(focus),
                                surface: None,
                            })
                            .into(),
                    ],
                    240.,
                    MenuStyle::Settings,
                )
            }
            // The plus menu: native mode and attachment actions.
            ComposerMenu::Add => {
                let mut items = vec![MenuItem::Header("Add to message".into())];
                items.extend(
                    [
                        MenuAction::new("upload", "Upload file")
                            .icon("file-add")
                            .description("Attach files or images"),
                        MenuAction::new("plan", "Plan mode")
                            .icon("ai-idea")
                            .icon_color(crate::ui::tinted(YELLOW_300, 0.8))
                            .description("Review a plan before building"),
                        MenuAction::new("operator", "Operator")
                            .disabled(self.is_remote())
                            .icon("cursor-magic")
                            .icon_color(crate::ui::tinted(SKY_300, 0.8))
                            .description(if self.operator_enabled_in_thread() {
                                "Operator is on for this thread"
                            } else {
                                "Give this thread access to MonoCode"
                            }),
                        MenuAction::new("orchestrator", "Orchestrator")
                            .disabled(self.is_remote())
                            .icon("share")
                            .icon_color(crate::ui::tinted(FUCHSIA_300, 0.65))
                            .badge("v1")
                            .description("Plan and coordinate agent work"),
                    ]
                    .into_iter()
                    .map(|action| {
                        let checked = match input::Command::from_name(&action.id) {
                            Some(input::Command::Operator) => {
                                self.turn_mode() == Some(input::Command::Operator)
                                    || self.operator_enabled_in_thread()
                            }
                            Some(mode) => self.turn_mode() == Some(mode),
                            None => false,
                        };
                        action.checked(checked).into()
                    }),
                );
                ("Add to message", items, 250., MenuStyle::Composer)
            }
            ComposerMenu::GitActions => (
                "Git actions",
                self.git_action_menu_items(cx),
                250.,
                MenuStyle::Composer,
            ),
            // A "Model" row whose flyout lists the models.
            ComposerMenu::Model => {
                let list = cx.new(|cx| {
                    let hidden =
                        crate::settings::Preferences::hidden_for_cwd_in(&self.summary.cwd, cx);
                    ModelList::new_for(
                        provider,
                        self.composer.model_cloned(),
                        &self.summary.cwd,
                        self.settings.account.clone(),
                        cx,
                    )
                    .hide_providers(hidden)
                    .allow_provider_switch(true)
                });
                events.push(cx.subscribe_in(
                    &list,
                    window,
                    |this, _, picked: &ModelPicked, window, cx| {
                        if this.apply_model_pick(picked, cx) {
                            this.close_menu(window, cx);
                        }
                    },
                ));
                let focus = list.read(cx).search_focus(cx);
                let mut items = if crate::settings::Preferences::model_controls_in(cx)
                    != crate::settings::ModelControls::Beside
                {
                    self.mono_model_options()
                } else {
                    Vec::new()
                };
                items.push(
                    MenuAction::new("model", "Model")
                        .value_image(provider.id())
                        .value(self.model_info().map_or_else(
                            || model_name(provider, self.composer.model()),
                            |model| model_display_name(provider, &model.id, &model.name),
                        ))
                        .flyout(Flyout {
                            view: list.into(),
                            width: 310.,
                            padding: 0.,
                            height: Some(442.),
                            max_height: None,
                            focus: Some(focus),
                            surface: None,
                        })
                        .into(),
                );
                ("Model and settings", items, 250., MenuStyle::Settings)
            }
            ComposerMenu::Recent => (
                "Recently used models",
                self.recent_model_items(cx),
                250.,
                MenuStyle::Recent,
            ),
            ComposerMenu::Access => {
                let items = self.mono_access_options();
                ("Access", items, 288., MenuStyle::Access)
            }
            ComposerMenu::Setting(ix) => self.mono_setting_menu(ix),
        }
    }
    /// The model trigger: the composer's model menu.
    #[cfg(test)]
    pub(crate) fn toggle_model_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mono.is_active() {
            self.toggle_mono_models(window, cx);
            return;
        }
        self.toggle_menu(ComposerMenu::Model, window, cx);
    }
    /// `App: Switch Model`: toggles the recent models.
    pub(crate) fn toggle_recent_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mono.close_models();
        self.toggle_menu(ComposerMenu::Recent, window, cx);
    }
    /// `App: Change Effort` (Cmd+/): toggles the effort pill's menu, or the
    /// provider's effort control when the model has no efforts of its own.
    pub(crate) fn toggle_effort_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(model) = self.model_info() else {
            return;
        };
        // Open whichever control the trigger's effort label shows.
        let ix = if let Some((ix, _)) = effort_control(model) {
            ix + 1
        } else if !model.efforts.is_empty() {
            0
        } else {
            return;
        };
        let beside = crate::settings::Preferences::model_controls_in(cx)
            == crate::settings::ModelControls::Beside;
        // Without the pills their anchors are stale, so open at the model trigger.
        if !self.mono.is_active() && !beside {
            self.mono.clear_setting_anchors();
        }
        self.mono.close_models();
        self.toggle_menu(ComposerMenu::Setting(ix), window, cx);
    }
    /// Right-clicking the model trigger opens the recent models over any menu.
    fn open_recent_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.menu_is(ComposerMenu::Recent) {
            self.toggle_recent_models(window, cx);
        }
    }
    /// Up to six remembered choices, with the current model added when it is
    /// not among them. Hidden providers and models drop out, except the current one.
    fn recent_model_items(&self, cx: &gpui::App) -> Vec<MenuItem> {
        let provider = Kind::from_id(&self.summary.provider);
        let current = (provider, self.composer.model_cloned());
        let hidden = crate::settings::Preferences::hidden_for_cwd_in(&self.summary.cwd, cx);
        let hidden_models =
            crate::settings::Preferences::hidden_models_for_cwd_in(&self.summary.cwd, cx);
        let same = |a: &(Kind, Option<String>), b: &(Kind, Option<String>)| -> bool {
            a.0 == b.0
                && match (a.1.as_deref(), b.1.as_deref()) {
                    (Some(left), Some(right)) => {
                        monocode_core::catalog::same_cached_model(a.0, left, right)
                    }
                    (left, right) => left == right,
                }
        };
        let mut choices: Vec<(Kind, Option<String>)> = Vec::new();
        for choice in crate::settings::Preferences::recents_in(cx) {
            let Some(kind) = Kind::parse(&choice.provider) else {
                continue;
            };
            let Some(model_id) = choice.model.as_deref() else {
                continue;
            };
            let entry = (kind, choice.model.clone());
            let shown = (kind == provider || !hidden.iter().any(|id| id == kind.id()))
                && !crate::settings::model_is_hidden(&hidden_models, kind, model_id);
            if (shown || same(&entry, &current))
                && !choices.iter().any(|existing| same(existing, &entry))
            {
                choices.push(entry);
            }
        }
        if !choices.iter().any(|existing| same(existing, &current)) {
            choices.push(current.clone());
        }
        choices.truncate(6);
        choices
            .into_iter()
            .map(|(kind, model)| {
                let selected = same(&(kind, model.clone()), &current);
                let name = if selected {
                    self.model_label()
                } else {
                    let name = cached_model_name(kind, model.as_deref());
                    if kind == Kind::Claude {
                        without_claude(&name).to_owned().into()
                    } else {
                        name
                    }
                };
                let id = serde_json::to_string(&(kind.id(), &model)).unwrap_or_default();
                MenuAction::new(format!("recent-model:{id}"), name)
                    .image(kind.id())
                    .description(kind.label())
                    .checked(selected)
                    .into()
            })
            .collect()
    }
    /// `Session: Stop` on Escape: cancels a running turn or `!command`.
    pub(crate) fn stop_if_busy(&mut self, cx: &mut Context<Self>) {
        if self.cancel_edit_last_turn(cx) {
            return;
        }
        if self.turn.busy() {
            self.stop(cx);
        } else if self.shell_running() {
            self.cancel_shell();
        }
    }
    fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.turn.busy() || self.turn.stopping() {
            return;
        }
        self.turn.stop_state();
        self.approval_ui.clear();
        self.mobile_approval_tokens.clear();
        self.cancel_usage_resume(cx);
        if self.follow_ups.pause_on_stop() {
            self.save_follow_ups(cx);
        }
        self.clear_background();
        self.dismiss_questions(|_, _| true, cx);
        self.transcript
            .update(cx, |view, cx| view.stop_streaming(cx));
        self.review
            .update(cx, |review, cx| review.set_busy(false, cx));
        cx.emit(SessionChanged::Busy);
        cx.notify();
    }
    // The composer in the inset layout: a frosted, rounded box holding the
    // field and its toolbar, with the workspace bar sitting under it.
    fn composer_runner(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<Entity<crate::composer_runner::Runner>> {
        // A Mono already signs its turns with its own mascot.
        if self.mono.is_active() || !crate::settings::Preferences::composer_mascot_in(cx) {
            return None;
        }
        let active = self.responding();
        let runner = self
            .composer
            .get_or_create_runner(active, &self.transcript, cx)?;
        let name = monocode_core::project_appearance::MASCOTS
            [self.project_appearance.mascot(&self.summary.cwd)];
        let color = self.project_appearance.color(&self.summary.cwd);
        runner.update(cx, |r, cx| r.configure(active, name, color, cx));
        Some(runner)
    }
    fn composer(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let radius = COMPOSER_RADIUS;
        let command = self.mode();
        let shell_available = self.shell_available();
        self.composer.input().update(cx, |input, cx| {
            input.selected_command(command, cx);
            input.set_shell_commands(shell_available, cx);
        });
        let runner = self.composer_runner(cx);
        let input = self.composer.input().read(cx);
        let has_value = input.has_message_text() || !self.composer.attachments().is_empty();
        let shell_mode = input.shell_mode();
        let (border, fading) = self.shell_border(
            composer_border(self.composer.input().focus_handle(cx).is_focused(window)),
            shell_mode,
            cx,
        );
        if fading {
            window.request_animation_frame();
        }
        let shell_progress = self.shell_progress();
        let pills = (!shell_mode)
            .then(|| self.model_and_access_pills("composer-model", "composer-access", cx));
        self.composer.completion().update(cx, |completion, cx| {
            completion.set_cwd(self.execution_cwd(), cx)
        });
        let menu: Vec<_> = self
            .composer
            .menu()
            .map(|open| {
                menu_popover(
                    open.menu(),
                    Anchor::Slot(self.anchor(open.kind()).clone()),
                    cx,
                )
                .side(Side::Top)
                .when(open.kind() == ComposerMenu::Account, |p| {
                    p.width(250.).max_height(260.)
                })
            })
            .into_iter()
            .collect();
        let orchestration_menu: Vec<_> = self
            .orchestration_menu
            .as_ref()
            .map(|open| {
                menu_popover(
                    &open.menu,
                    Anchor::Slot(self.orchestration_menu_anchor(open.kind).clone()),
                    cx,
                )
                .side(Side::Top)
            })
            .into_iter()
            .collect();
        div()
            .relative()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(self.composer.anchor().probe())
            .children(menu)
            .children(orchestration_menu)
            .children(self.model_list_popover(cx))
            .children(self.orchestration_card(cx))
            .children(if self.is_remote() { None } else { self.usage_notice(false, cx) })
            .child(self.changes_shelf(window, cx))
            .child(self.background_shelf(window, cx))
            .children(self.shell_queue(cx))
            .child(self.message_queue(window, cx))
            .children(if self.is_remote() { None } else { self.auth_notice(cx) })
            .when(self.settings.worktree_removed, |d| {
                d.child(
                    div()
                        .mb_2()
                        .p_3()
                        .rounded_lg()
                        .border_1()
                        .border_color(content(0.1))
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(12.))
                        .child(
                            div().flex_1().child(
                                "Worktree deleted. Select a branch or worktree to continue this conversation.",
                            ),
                        )
                        .child(
                            tool_pill("use-current-checkout", "Use current checkout")
                                .child("Use current checkout")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.menu_choice("workspace:current", cx);
                                })),
                        )
                        .child(
                            tool_pill("reattach-worktree", "Select worktree")
                                .child("Select worktree")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_git(GitMode::Worktree, window, cx)
                                })),
                        ),
                )
            })
            .when_some(self.settings.handoff.clone(), |d, handoff| {
                d.child(
                    div()
                        .mb(px(6.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(content(0.05))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(12.))
                        .text_color(content(0.7))
                        .child(icon("response-handoff", 14.))
                        .child(div().min_w_0().flex_1().child(format!(
                            "Handoff from {} · Add your next instruction below",
                            Kind::from_id(&handoff.from).label()
                        )))
                        .child(
                            tool_pill("dismiss-handoff", "Dismiss handoff")
                                .child(icon("close", 12.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.settings.handoff = None;
                                    this.accounts.clear_handoff_brief();
                                    this.save_settings(cx);
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when_some(self.git.picker().cloned(), |d, picker| {
                let anchor = if picker.read(cx).mode() == GitMode::Worktree {
                    self.composer.workspace_anchor().clone()
                } else {
                    self.composer.branch_anchor().clone()
                };
                let weak = cx.entity().downgrade();
                d.child(
                    popover("composer-git-picker", Anchor::Slot(anchor))
                        .side(Side::Top)
                        .width(300.)
                        .height(320.)
                        .on_dismiss(move |window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.git.close_picker();
                                window.focus(&this.composer.input().focus_handle(cx), cx);
                                cx.notify();
                            });
                        })
                        .child(picker),
                )
            })
            .child(self.approval_shelf(window, cx))
            .child(
                div()
                    .id("composer-box")
                    .debug_selector(|| "composer-box".into())
                    .capture_action(cx.listener(|this, _: &input::Paste, _, cx| {
                        if this.paste_attachments(cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .capture_action(cx.listener(|this, _: &input::Up, _, cx| {
                        if this.step_prompt_history(
                            monocode_core::composer::HistoryDirection::Up,
                            cx,
                        ) {
                            cx.stop_propagation();
                        }
                    }))
                    .capture_action(cx.listener(|this, _: &input::Down, _, cx| {
                        if this.step_prompt_history(
                            monocode_core::composer::HistoryDirection::Down,
                            cx,
                        ) {
                            cx.stop_propagation();
                        }
                    }))
                    .relative()
                    .rounded(px(radius))
                    .border_1()
                    .border_color(border)
                    .shadow(composer_shadow())
                    .when(self.composer.file_drag(), |d| {
                        d.border_color(accent_color().opacity(0.6))
                    })
                    .flex()
                    .flex_col()
                    .on_mouse_down(
                        MouseButton::Left,
                        // Keep a focus-tracking ancestor from taking focus back.
                        cx.listener(|this, _, window, cx| {
                            window.focus(&this.composer.input().focus_handle(cx), cx);
                            window.prevent_default();
                        }),
                    )
                    .child(self.composer.completion().read(cx).composer_probe())
                    .child(self.btw.home_probe())
                    .child(composer_surface(radius))
                    .children(self.attachment_chips(cx))
                    .child(
                        div()
                            .px_3()
                            .pt(px(10.))
                            .pb(px(14.))
                            .child(self.composer.completion().clone()),
                    )
                    .children(self.orchestration_setup(cx))
                    .child(
                        div()
                            .debug_selector(|| "composer-toolbar".into())
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .pb(px(10.))
                            .child(
                                tool_pill("composer-add", "Add files or choose a mode")
                                    .aria_expanded(self.menu_is(ComposerMenu::Add))
                                    .when(self.menu_is(ComposerMenu::Add), |d| d.bg(content(0.2)))
                                    .child(self.composer.add_anchor().probe())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_menu(ComposerMenu::Add, window, cx)
                                    }))
                                    .w(px(26.))
                                    .justify_center()
                                    .text_color(content(0.5))
                                    .child(
                                        icon("plus", 14.)
                                            .text_color(content(0.5))
                                            .group_hover("composer-add", |s| {
                                                s.text_color(content(1.))
                                            }),
                                    ),
                            )
                            .children(self.operator_pill())
                            .child(match pills {
                                Some(pills) => pills
                                    .when(shell_progress > 0., |d| d.opacity(1. - shell_progress))
                                    .into_any_element(),
                                None => self.shell_chip(shell_progress).into_any_element(),
                            })
                            .child(self.action(has_value, window, cx)),
                    )
                    .children(self.attachment_drop_overlay(12.)),
            )
            .children(runner.map(|runner| {
                runner.cached(crate::composer_runner::Runner::placement())
            }))
            .children(self.remote_notice(cx))
            .child(self.workspace_bar(cx))
            .into_any_element()
    }
    fn current_cache_state(&self) -> Option<monocode_core::context::CacheState> {
        let stats = monocode_core::context::SessionStats::from_turns(self.turn.receipts().values());
        stats.started_at?;
        let ttl = self.composer.context().and_then(|usage| usage.cache_ttl_ms);
        monocode_core::context::cache_state(
            &stats,
            ttl,
            monocode_core::time::now_ms(),
            self.turn.busy(),
        )
    }

    /// The footer's session meter: context ring, spend and prompt-cache state
    /// in one capsule, with the details and the auto-compact switch in a
    /// popover. Each part is hidden when the provider cannot tell.
    fn session_meter(
        &self,
        show_context: bool,
        can_compact: bool,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        use monocode_core::context::{self as stats_mod, CacheState};
        /// How long the ring takes to grow into the full capsule.
        const METER_MORPH: std::time::Duration = std::time::Duration::from_millis(320);
        /// The widest the cost and cache values get; the unroll opens up to it.
        const METER_VALUES_MAX: f32 = 140.;

        let stats = stats_mod::SessionStats::from_turns(self.turn.receipts().values());
        let has_stats = stats.started_at.is_some();
        let now = monocode_core::time::now_ms();
        let context = self.composer.context();
        let ttl = context.and_then(|usage| usage.cache_ttl_ms);
        let cache = has_stats
            .then(|| stats_mod::cache_state(&stats, ttl, now, self.turn.busy()))
            .flatten();
        let amber: gpui::Hsla = gpui::rgb(crate::ui::WARNING).into();
        let green: gpui::Hsla = gpui::rgb(crate::ui::SUCCESS).into();
        let approx = if stats.cost_partial { "≥" } else { "" };
        let cost = has_stats
            .then(|| {
                stats
                    .cost_usd
                    .map(|usd| format!("{approx}{}", stats_mod::format_cost(usd)))
            })
            .flatten();
        // The capsule shows the state as a dot and a short value; the words
        // live in the popover and the accessible label.
        let (cache_label, cache_dot): (Option<String>, Option<(String, gpui::Hsla, bool)>) =
            match cache {
                Some(CacheState::Live) => (
                    Some("cache live".into()),
                    Some(("live".into(), green, false)),
                ),
                Some(CacheState::Cold) => (
                    Some("cache cold".into()),
                    Some(("cold".into(), content(0.35), true)),
                ),
                Some(CacheState::Warm {
                    remaining_ms,
                    warning,
                }) => {
                    let short = stats_mod::format_countdown(remaining_ms);
                    (
                        Some(format!("cache {short}")),
                        Some((short, if warning { amber } else { content(0.35) }, false)),
                    )
                }
                None => (None, None),
            };
        self.stats_countdown.sync(
            cache,
            cx,
            |this| this.current_cache_state(),
            |this| &this.stats_countdown,
        );
        let auto_available = self.cache_compaction_available();
        let auto_on = auto_available && !self.keep_full_history;
        let pending = auto_on && self.cache_compaction_pending();
        let ratio = context.and_then(|usage| usage.meter_ratio());
        if !show_context && cost.is_none() && cache_dot.is_none() && !auto_available {
            return None;
        }
        let open = self.meter_open;
        let tooltip = context.map(|usage| usage.tooltip());
        let headline = tooltip
            .as_ref()
            .map(|t| t.headline.clone())
            .unwrap_or_else(|| "No context used yet".into());
        let detail = tooltip.as_ref().map(|t| t.detail.clone());
        let capacity = tooltip.as_ref().and_then(|t| t.capacity.clone());
        let summary = cost
            .iter()
            .chain(cache_label.iter())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let aria = [
            show_context.then(|| headline.clone()),
            show_context.then(|| detail.clone()).flatten(),
            show_context.then(|| capacity.clone()).flatten(),
            (!summary.is_empty()).then_some(summary),
            auto_available.then(|| {
                if auto_on {
                    "auto-compact on".to_string()
                } else {
                    "auto-compact off".to_string()
                }
            }),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ");
        let separator = || {
            div()
                .w(px(1.))
                .h(px(10.))
                .flex_shrink_0()
                .bg(content(0.12))
                .into_any_element()
        };
        let mut extras: Vec<gpui::AnyElement> = Vec::new();
        if let Some(cost) = cost.clone() {
            extras.push(
                div()
                    .text_color(content(1.))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(cost)
                    .into_any_element(),
            );
        }
        if let Some((short, color, hollow)) = cache_dot.clone() {
            extras.push(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .size(px(6.))
                            .flex_shrink_0()
                            .rounded_full()
                            .when(hollow, |d| d.border(px(1.25)).border_color(color))
                            .when(!hollow, |d| d.bg(color)),
                    )
                    .child(
                        div()
                            .when(color == amber, |d| d.text_color(amber))
                            .child(short),
                    )
                    .into_any_element(),
            );
        }
        // With only the ring (and maybe the bolt) there is nothing to frame:
        // the outline and the lopsided padding made it a pill around one dot.
        let bare = extras.is_empty();
        // The first paint, and a paint that shrinks back to the ring, take no
        // animation. Growing into the pill morphs: the outline fades in and the
        // values unroll beside the ring.
        let (was_bare, morphs) = self.meter_morph.get();
        let morphs = if was_bare.is_some_and(|was| was != bare) {
            morphs + 1
        } else {
            morphs
        };
        self.meter_morph.set((Some(bare), morphs));
        let animate = morphs > 0 && !bare && !cx.reduce_motion();
        let lead = show_context;
        let mut capsule_children: Vec<gpui::AnyElement> = Vec::new();
        if show_context {
            capsule_children
                .push(crate::context_meter::labeled_ring(ratio.unwrap_or(0.)).into_any_element());
        }
        if !extras.is_empty() {
            let mut row = div()
                .flex()
                .items_center()
                .flex_shrink_0()
                .gap(px(7.))
                .overflow_hidden()
                .when(lead, |d| d.pl(px(7.)));
            for (ix, part) in extras.into_iter().enumerate() {
                if lead || ix > 0 {
                    row = row.child(separator());
                }
                row = row.child(part);
            }
            // The values clip to a width that opens up to their own.
            capsule_children.push(if animate {
                gpui::AnimationExt::with_animation(
                    row,
                    ("session-meter-values", morphs),
                    gpui::Animation::new(METER_MORPH).with_easing(gpui::ease_out_quint()),
                    |el, t| {
                        if t >= 1. {
                            el
                        } else {
                            el.max_w(px(METER_VALUES_MAX * t)).opacity(t)
                        }
                    },
                )
                .into_any_element()
            } else {
                row.into_any_element()
            });
        }
        // The bolt marks auto-compact as on, beside the last value.
        if auto_on {
            capsule_children.push(
                div()
                    .when(!bare || lead, |d| d.ml(px(7.)))
                    .child(icon("zap", 12.).text_color(content(0.7)))
                    .into_any_element(),
            );
        }
        let capsule = div()
            .id("session-meter")
            .role(Role::Button)
            .aria_label(format!("Session meter: {aria}"))
            .aria_expanded(open)
            .child(self.stats_anchor.probe())
            .flex_shrink_0()
            .h(px(26.))
            .rounded_full()
            .border_1()
            .border_color(if bare {
                gpui::transparent_black()
            } else {
                content(0.12)
            })
            .when(bare, |d| d.px(px(5.)))
            .when(!bare, |d| d.pl(px(6.)).pr(px(10.)))
            .flex()
            .items_center()
            .text_size(px(11.))
            .text_color(content(0.7))
            .font_features(crate::ui::tabular())
            .cursor_pointer()
            .when(open, |d| d.bg(content(0.08)).text_color(content(1.)))
            .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .children(capsule_children)
            .on_click(cx.listener(|this, _, _, cx| {
                this.meter_open = !this.meter_open;
                cx.notify();
            }));
        let capsule = if animate {
            gpui::AnimationExt::with_animation(
                capsule,
                ("session-meter-shell", morphs),
                gpui::Animation::new(METER_MORPH).with_easing(gpui::ease_out_quint()),
                |el, t| {
                    el.border_color(content(0.12 * t))
                        .pl(px(5. + t))
                        .pr(px(5. + 5. * t))
                },
            )
            .into_any_element()
        } else {
            capsule.into_any_element()
        };

        let popover_body = open.then(|| {
            let percent = |hit: Option<f64>| hit.map_or("n/a".to_string(), |h| format!("{h:.0}%"));
            let rewrite = (cache == Some(CacheState::Cold))
                .then(|| context.map(|usage| usage.used))
                .flatten()
                .filter(|used| *used > 0)
                .map(|used| {
                    format!(
                        "Next message re-writes ~{} tokens to cache",
                        stats_mod::format_tokens(used)
                    )
                });
            let ring_color = match ratio {
                Some(r) if r >= 0.9 => gpui::rgb(crate::ui::DANGER).into(),
                Some(r) if r >= 0.75 => amber,
                _ => content(0.6),
            };
            let mut sections: Vec<gpui::AnyElement> = Vec::new();
            if show_context {
                sections.push(
                    meter_section("Context")
                        .child(meter_row(
                            headline.clone(),
                            detail.clone().unwrap_or_default(),
                            true,
                        ))
                        .child(
                            div()
                                .h(px(4.))
                                .my(px(6.))
                                .rounded(px(2.))
                                .bg(content(0.1))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(ratio.unwrap_or(0.)))
                                        .rounded(px(2.))
                                        .bg(ring_color),
                                ),
                        )
                        .when_some(capacity.clone(), |d, capacity| {
                            d.child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .text_color(content(0.5))
                                    .font_features(crate::ui::tabular())
                                    .child(capacity),
                            )
                        })
                        .when(can_compact, |d| {
                            d.child(
                                div()
                                    .id("compact-context")
                                    .role(Role::Button)
                                    .aria_label("Compact context")
                                    .mt(px(8.))
                                    .h(px(24.))
                                    .px(px(8.))
                                    .rounded_md()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(11.))
                                    .text_color(content(0.8))
                                    .bg(content(0.08))
                                    .hover(|s| s.bg(content(0.14)).text_color(content(1.)))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .child("Compact context")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.meter_open = false;
                                        this.compact_context(cx);
                                    })),
                            )
                        })
                        .into_any_element(),
                );
            }
            if has_stats {
                sections.push(
                    meter_section("Prompt cache")
                        .when_some(cache_label.clone(), |d, label| {
                            d.child(meter_row(
                                "Status".into(),
                                label.trim_start_matches("cache ").to_string(),
                                false,
                            ))
                        })
                        .child(meter_row(
                            "Hit rate".into(),
                            format!(
                                "{} session · {} last turn",
                                percent(stats.session_hit_percent),
                                percent(stats.last_hit_percent)
                            ),
                            false,
                        ))
                        .child(meter_row(
                            "Tokens".into(),
                            format!(
                                "{} read · {} written",
                                stats_mod::format_tokens(stats.cache_read_tokens),
                                stats_mod::format_tokens(stats.cache_write_tokens)
                            ),
                            false,
                        ))
                        .children(rewrite.map(|text| {
                            div()
                                .mt(px(4.))
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .text_color(amber)
                                .child(text)
                        }))
                        .into_any_element(),
                );
                sections.push(
                    meter_section("Session")
                        .when_some(cost.clone(), |d, cost| {
                            d.child(meter_row("Cost (API list price)".into(), cost, false))
                        })
                        .child(meter_row(
                            "Agent worked".into(),
                            stats_mod::format_span(stats.working_ms),
                            false,
                        ))
                        .into_any_element(),
                );
            }
            if auto_available {
                let accent = accent_color();
                sections.push(
                    meter_section_bare()
                        .child(
                            div()
                                .id("auto-compact")
                                .role(Role::Switch)
                                .aria_label("Auto-compact")
                                .aria_description(
                                    "Compact a large thread when the prompt cache expires.",
                                )
                                .flex()
                                .items_start()
                                .gap(px(10.))
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .child(
                                    div()
                                        .mt(px(1.))
                                        .relative()
                                        .w(px(28.))
                                        .h(px(16.))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(if auto_on { accent } else { content(0.18) })
                                        .child(
                                            div()
                                                .absolute()
                                                .top(px(2.))
                                                .left(px(if auto_on { 14. } else { 2. }))
                                                .size(px(12.))
                                                .rounded_full()
                                                .bg(gpui::white()),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .line_height(px(18.))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(content(1.))
                                                .child("Auto-compact"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .line_height(px(15.))
                                                .text_color(content(0.5))
                                                .child(
                                                    "Compact a large thread when the prompt cache expires.",
                                                ),
                                        ),
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.keep_full_history = !this.keep_full_history;
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                );
            }
            let mut body = div().flex().flex_col();
            for (ix, section) in sections.into_iter().enumerate() {
                body = body.child(
                    div()
                        .when(ix > 0, |d| {
                            d.mt(px(11.))
                                .pt(px(11.))
                                .border_t_1()
                                .border_color(content(0.1))
                        })
                        .child(section),
                );
            }
            body
        });
        Some(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(8.))
                .when(pending, |d| {
                    d.child(
                        div()
                            .text_size(px(11.))
                            .text_color(content(0.45))
                            .child("Compacts next"),
                    )
                })
                .child(capsule)
                .when_some(popover_body, |d, body| {
                    d.child(
                        popover(
                            "session-meter-popover",
                            Anchor::Slot(self.stats_anchor.clone()),
                        )
                        .side(Side::Top)
                        .align(crate::popover::Align::End)
                        .gap(7.)
                        .width(290.)
                        .padding(12.)
                        .ignore(self.stats_anchor.clone())
                        .on_dismiss({
                            let this = cx.entity().downgrade();
                            move |_, cx| {
                                let _ = this.update(cx, |this, cx| {
                                    this.meter_open = false;
                                    cx.notify();
                                });
                            }
                        })
                        .child(body),
                    )
                })
                .into_any_element(),
        )
    }

    fn workspace_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let draft = !self.summary.has_messages;
        let can_pick_workspace = draft || self.settings.worktree_removed;
        let linked = !self.settings.worktree_removed
            && (self.git.is_linked() || self.settings.worktree_cwd.is_some());
        let new = draft && self.settings.new_worktree;
        let label = if self.settings.worktree_removed {
            "Worktree deleted"
        } else if new {
            "New worktree"
        } else if linked {
            "Worktree"
        } else {
            "Current checkout"
        };
        let enabled = !self.turn.busy()
            && !self.turn.preparing_worktree()
            && (self.git.has_snapshot() || self.settings.worktree_removed);
        // Still reading git is not unavailable: don't dim, then brighten.
        let dimmed =
            !enabled && (self.turn.loaded() || self.turn.busy() || self.turn.preparing_worktree());
        let workspace = if can_pick_workspace {
            bar_trigger(
                "composer-workspace",
                if new || linked || self.settings.worktree_removed {
                    "folder-tree"
                } else {
                    "folder"
                },
                label.into(),
            )
            .aria_label(format!("Workspace {label}"))
            .aria_expanded(self.menu_is(ComposerMenu::Workspace))
            .child(self.composer.workspace_anchor().probe())
            .when(dimmed, |d| d.opacity(0.4))
            .on_click(cx.listener(move |this, _, window, cx| {
                if enabled {
                    this.refresh_git(cx);
                    this.toggle_menu(ComposerMenu::Workspace, window, cx);
                }
            }))
            .into_any_element()
        } else {
            // A started conversation owns this working copy.
            div()
                .id("composer-workspace")
                .role(Role::Group)
                .aria_label(format!("Workspace {label}"))
                .flex_shrink_0()
                .h(px(24.))
                .ml(px(-6.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.))
                .text_color(content(0.55 * 0.4))
                .child(
                    icon(if linked { "folder-tree" } else { "folder" }, 14.)
                        .text_color(content(0.55 * 0.4)),
                )
                .child(label)
                .into_any_element()
        };
        let branch = if new {
            self.settings
                .worktree_base
                .clone()
                .or_else(|| self.git.branch_cloned())
        } else {
            self.git.branch_cloned()
        };
        let ratio = self
            .composer
            .context()
            .and_then(|usage| usage.meter_ratio());
        let show_context = ratio.is_some_and(|ratio| ratio > 0.);
        let can_compact = !new
            && !self.turn.busy()
            && self.summary.provider_id.is_some()
            && monocode_core::provider::supports_compact(Kind::from_id(&self.summary.provider));
        div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(10.))
            .pt(px(6.))
            .px(px(15.))
            .child(workspace)
            .when_some(branch, |d, branch| {
                let detached = !new && self.git.is_detached();
                let label = if detached {
                    format!("detached {branch}")
                } else {
                    branch
                };
                d.child(
                    bar_trigger("composer-branch", "git-branch", label.clone().into())
                        .aria_label(format!(
                            "{} {label}",
                            if new { "Worktree base" } else { "Branch" }
                        ))
                        .aria_description(self.execution_cwd().to_owned())
                        .max_w(px(256.))
                        .child(self.composer.branch_anchor().probe())
                        .when(dimmed, |d| d.opacity(0.4))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if enabled {
                                this.open_git(
                                    if new { GitMode::Base } else { GitMode::Branch },
                                    window,
                                    cx,
                                );
                            }
                        })),
                )
            })
            .child(
                div()
                    .ml_auto()
                    .flex_shrink_0()
                    // The session meter's height, so the bar holds still when it appears.
                    .min_h(px(26.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when(self.editing_last_turn.pending(), |d| {
                        d.child(
                            div()
                                .id("cancel-edit-last-turn")
                                .role(Role::Button)
                                .aria_label("Cancel editing")
                                .text_size(px(11.))
                                .text_color(content(0.6))
                                .child("Cancel edit")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_edit_last_turn(cx);
                                })),
                        )
                    })
                    .when(
                        !self.is_ready()
                            && !self.turn.busy()
                            && !self.turn.loading()
                            && self.settings.usage_limit.is_none(),
                        |d| {
                            d.child(
                                div()
                                    .id("provider-status")
                                    .debug_selector(|| "provider-status".into())
                                    .role(Role::Status)
                                    .aria_label(self.turn.status().to_owned())
                                    .max_w(px(220.))
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(content(0.45))
                                    .child(self.turn.status().to_owned()),
                            )
                        },
                    )
                    .children(self.session_meter(show_context, can_compact, cx)),
            )
    }

    // A solid submit, dimmed while empty; Stop while busy.
    fn action(&self, has_value: bool, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        // Stop outlives the spinner: a reply waiting on background tasks is still a live turn.
        let busy = (self.turn.responding() || self.shell_running()) && !has_value;
        let modifiers = window.modifiers();
        let alternate = if cfg!(target_os = "macos") {
            modifiers.platform
        } else {
            modifiers.control
        };
        let follow_up = has_value
            .then(|| self.follow_up_action(alternate, cx))
            .flatten();
        let enabled = !self.composer.attachments().reading
            && (!self.turn.preparing_worktree() || self.turn.busy() || self.turn.stopping())
            && (busy || (has_value && self.turn.loaded()));
        let shell = !busy && self.composer.input().read(cx).shell_mode();
        if shell {
            let can_run = enabled && self.composer.input().read(cx).shell_command().is_some();
            let ink = input::Input::shell_color();
            return div()
                .id("send-or-stop")
                .role(Role::Button)
                .aria_label("Run command")
                .flex_shrink_0()
                .h(px(26.))
                .px(px(10.))
                .rounded(px(7.))
                .border_1()
                .border_color(ink.opacity(if can_run { 0.45 } else { 0.18 }))
                .bg(ink.opacity(if can_run { 0.2 } else { 0.08 }))
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.))
                .text_color(ink.opacity(if can_run { 1. } else { 0.45 }))
                .when(can_run, |d| {
                    d.cursor_pointer().hover(move |s| s.bg(ink.opacity(0.28)))
                })
                .child(icon("terminal", 14.).text_color(ink.opacity(if can_run {
                    1.
                } else {
                    0.45
                })))
                .child("Run command")
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if can_run {
                        this.submit_shell(cx);
                    }
                }))
                .into_any_element();
        }
        // Something to send grows the button into a pill naming the action;
        // empty or stopping, it rests as a square.
        use crate::send_morph::Action;
        let face = crate::send_morph::Face {
            action: if busy {
                Action::Stop
            } else {
                follow_up.unwrap_or(Action::Send)
            },
            expanded: !busy && has_value,
        };
        let frame = self.composer.send_morph().borrow_mut().frame(
            face,
            crate::send_morph::expanded_width(face.action.label(), window),
            !cx.reduce_motion(),
        );
        if frame.moving {
            window.request_animation_frame();
        }
        crate::send_morph::button("send-or-stop", face, &frame, enabled)
            // Holding ⌘ (Ctrl elsewhere) flips Queue and Steer; redraw so the
            // label rolls to it while the key is down.
            // Only ⌘'s own changes matter, and only while it changes the action.
            .on_modifiers_changed(cx.listener(
                |this, event: &gpui::ModifiersChangedEvent, _, cx| {
                    let alternate = if cfg!(target_os = "macos") {
                        event.modifiers.platform
                    } else {
                        event.modifiers.control
                    };
                    if this.composer.set_send_alternate(alternate)
                        && this.follow_up_action(alternate, cx).is_some()
                    {
                        cx.notify();
                    }
                },
            ))
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                if !enabled {
                    return;
                }
                if busy && this.shell_running() && !this.turn.busy() {
                    this.cancel_shell();
                } else if busy {
                    this.stop(cx);
                } else if this.composer.input().read(cx).shell_mode() {
                    this.submit_shell(cx);
                } else {
                    let modifiers = event.modifiers();
                    let alternate = if cfg!(target_os = "macos") {
                        modifiers.platform
                    } else {
                        modifiers.control
                    };
                    this.send_follow_up(alternate, cx);
                }
            }))
            .into_any_element()
    }
    /// The empty session's canvases hold a game engine and ink grids, so they
    /// go once the session or its preference no longer shows them. A game in
    /// play hands the keyboard back first.
    fn retire_empty_canvases(
        &mut self,
        arcade: bool,
        ink: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer.retire_empty_canvases(arcade, ink, window, cx);
    }
    // The empty session: the composer centred under its question, or resting
    // where it will dock once a neighbouring pane squeezes it narrower than the
    // column. A narrow window alone keeps it centred.
    fn empty(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // A chat background replaces the canvas; the ink only lives in motion.
        let fill = crate::settings::Preferences::empty_session_in(cx);
        self.retire_empty_canvases(
            fill != crate::settings::EmptySession::Games,
            fill != crate::settings::EmptySession::Ink || cx.reduce_motion(),
            window,
            cx,
        );
        let canvas_fill = self.composer.empty_canvas_fill(fill, cx);
        let this = cx.entity().downgrade();
        let narrow = self.composer.narrow();
        let docked = narrow && self.composer.beside_pane();
        self.attachment_drop_target("empty-session", cx)
            .relative()
            .size_full()
            .flex()
            .justify_center()
            .children(canvas_fill)
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let now = bounds.size.width < px(COMPOSER_COLUMN);
                        if now != narrow {
                            cx.defer(move |cx| {
                                let _ = this.update(cx, |this, cx| {
                                    this.composer.set_narrow(now);
                                    cx.notify();
                                });
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .w_full()
                    .max_w(px(COMPOSER_COLUMN))
                    .flex()
                    .flex_col()
                    .px(px(10.))
                    .pt(px(24.))
                    .pb(px(6.))
                    .child(div().flex_grow(1.).flex_basis(px(0.)))
                    .when(!docked, |d| {
                        d.child(
                            div()
                                .id("empty-session-title")
                                .role(Role::Heading)
                                .flex_shrink_0()
                                .mb_4()
                                .px(px(10.))
                                .text_size(px(18.))
                                .line_height(px(28.))
                                .text_color(content(1.))
                                .truncate()
                                .child(format!(
                                    "What should we work on in {}?",
                                    self.project_appearance.label(&self.summary.cwd)
                                )),
                        )
                    })
                    .child(self.composer(window, cx))
                    .when(!docked, |d| {
                        d.child(div().flex_grow(1.).flex_shrink(1.).flex_basis(px(18.)))
                    }),
            )
            .into_any()
    }
}

/// For profiling without clicking: with `MONOCODE_PERF_PROMPT=<text>`, the
/// first chat created switches to Claude and sends that text once, a few
/// seconds after launch. scripts/perf/frame-run.sh sets it. It only runs
/// while `MONOCODE_CLAUDE_BINARY` replaces `claude`, so it never reaches a
/// real provider.
#[cfg(feature = "dev")]
fn perf_prompt(cx: &mut Context<Conversation>) {
    static SENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(prompt) = std::env::var("MONOCODE_PERF_PROMPT")
        .ok()
        .filter(|prompt| !prompt.is_empty())
    else {
        return;
    };
    if std::env::var_os("MONOCODE_CLAUDE_BINARY").is_none()
        || SENT.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        return;
    }
    cx.spawn(async move |this, cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_secs(3))
            .await;
        this.update(cx, |this, cx| {
            if this.summary.has_messages {
                return;
            }
            let claude = monocode_core::provider::Kind::Claude.id();
            if this.summary.provider != claude {
                this.summary.provider = claude.into();
                this.summary.provider_id = None;
                this.composer.set_model(None);
                this.composer
                    .completion()
                    .update(cx, |completion, cx| completion.set_provider(claude, cx));
                this.accounts.clear_catalog();
            }
            this.launch_prompt(prompt, Launch::default(), cx);
        })
        .ok();
    })
    .detach();
}

/// The provider control that stands in for effort, as the trigger shows it
/// and `App: Change Effort` opens it.
fn effort_control(model: &Model) -> Option<(usize, &catalog::ModelControl)> {
    model.controls.iter().enumerate().find(|(_, control)| {
        !model_control_toggle(control) && control::is_effort_control(&control.id)
    })
}

fn model_control_toggle(control: &catalog::ModelControl) -> bool {
    control.choices.len() == 2
        && control.choices.iter().any(|(value, _)| value == "true")
        && control.choices.iter().any(|(value, _)| value == "false")
}

#[cfg(test)]
mod composer_motion_tests {
    use super::*;
    use gpui::{
        Bounds, EntityInputHandler, TestAppContext, WindowBounds, WindowOptions, point, size,
    };
    use monocode_core::store::Store;
    use std::time::Duration;

    fn window(cx: &mut TestAppContext, width: f32) -> gpui::WindowHandle<Conversation> {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/work/monocode").unwrap();
        let store = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(width), px(700.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| cx.new(|cx| Conversation::new(summary, store, cx)),
            )
            .unwrap()
        });
        window
            .update(cx, |c, w, cx| {
                c.turn.set_loaded(true);
                c.turn.set_status("Ready");
                w.focus(&c.composer.input().focus_handle(cx), cx);
                c.composer.input().update(cx, |i, cx| {
                    i.replace_text_in_range(None, "First message", w, cx)
                });
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
    }
    fn begin(
        window: gpui::WindowHandle<Conversation>,
        cx: &mut TestAppContext,
    ) -> Bounds<gpui::Pixels> {
        let from = window
            .update(cx, |c, _, cx| {
                let from = c.composer.anchor_bounds_for_test().unwrap();
                // Use the first-send presentation path without a provider request.
                c.composer.input().update(cx, |i, cx| {
                    i.take(cx);
                });
                c.begin_turn(cx);
                cx.notify();
                from
            })
            .unwrap();
        // The turn's new scheduler jobs wake the scheduler, which flushes a
        // frame. Let that happen before the frame these tests measure.
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        from
    }
    #[gpui::test]
    fn composer_uses_react_surface_and_equal_text_padding_with_attachments(
        cx: &mut TestAppContext,
    ) {
        let preferences = crate::settings::Preferences::default();
        crate::theme::configure(&preferences.theme_input(), false);
        cx.update(|cx| {
            cx.set_global(preferences);
            cx.set_reduce_motion(true);
        });
        let mut spacing = None;
        for width in [480., 1000.] {
            let window = window(cx, width);
            let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            for docked in [false, true] {
                for attached in [false, true] {
                    window
                        .update(visual, |c, _, cx| {
                            c.summary.has_messages = docked;
                            c.composer.attachments_mut().paths = if attached {
                                vec![std::path::PathBuf::from("/work/notes.txt")]
                            } else {
                                Vec::new()
                            };
                            c.composer.input().update(cx, |input, cx| {
                                input.set_text(
                                    "First typed line\nSecond typed line\nThird typed line".into(),
                                    cx,
                                );
                            });
                            cx.notify();
                        })
                        .unwrap();
                    visual.run_until_parked();
                    visual.refresh().unwrap();
                    let composer = visual.debug_bounds("composer-box").unwrap();
                    let field = visual.debug_bounds("composer-text-field").unwrap();
                    let toolbar = visual.debug_bounds("composer-toolbar").unwrap();
                    let top = if attached {
                        visual
                            .debug_bounds("composer-attachments")
                            .unwrap()
                            .bottom()
                    } else {
                        composer.top() + px(1.)
                    };
                    let measured = (
                        field.top() - top,
                        toolbar.top() - field.bottom(),
                        field.size.height,
                    );
                    assert!(measured.0 > px(0.) && measured.1 > px(0.));
                    assert_eq!(
                        *spacing.get_or_insert(measured),
                        measured,
                        "the text keeps its padding at width {width}, docked {docked}, attached {attached}"
                    );
                    window
                        .update(visual, |_, window, _| {
                            let scale = window.scale_factor();
                            let surface = window
                                .painted_quads()
                                .into_iter()
                                .find(|quad| {
                                    quad.corner_radii.top_left.0 > 0.
                                        && (quad.bounds.size.width.0 / scale
                                            - f32::from(composer.size.width))
                                        .abs()
                                            <= 2.
                                })
                                .expect("the composer paints a rounded surface");
                            #[cfg(any(target_os = "macos", target_os = "windows"))]
                            assert_eq!(
                                surface.border_color,
                                gpui::backdrop_blur_marker(24. * scale)
                            );
                            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                            let _ = surface;
                        })
                        .unwrap();
                }
            }
        }
    }

    #[gpui::test]
    fn first_submit_moves_the_painted_composer_down_without_resizing_chat(cx: &mut TestAppContext) {
        let window = window(cx, 1000.);
        let from = begin(window, cx);
        let (initial, transcript) = window
            .update(cx, |c, _, cx| {
                (
                    c.composer.anchor_bounds_for_test().unwrap(),
                    c.transcript.read(cx).viewport_bounds(),
                )
            })
            .unwrap();
        assert!(
            (initial.top() - from.top()).abs() < px(1.),
            "the first docked frame must stay at the empty-session slot"
        );
        window
            .update(cx, |c, _, cx| {
                c.composer
                    .advance_motion_for_test(Duration::from_millis(120));
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let middle = window
            .update(cx, |c, w, cx| {
                let bounds = c.composer.anchor_bounds_for_test().unwrap();
                let painted = w
                    .painted_quads()
                    .into_iter()
                    .find(|q| {
                        q.corner_radii.top_left.0 > 0.
                            && (q.bounds.size.width.0 / w.scale_factor()
                                - f32::from(bounds.size.width))
                            .abs()
                                < 2.
                    })
                    .expect("the composer box must be painted at its animated position");
                assert!(
                    (painted.bounds.top().0 / w.scale_factor() - f32::from(bounds.top())).abs()
                        < 1.
                );
                assert!(c.composer.input().focus_handle(cx).is_focused(w));
                c.composer
                    .advance_motion_for_test(Duration::from_millis(480));
                cx.notify();
                bounds
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let docked = window
            .update(cx, |c, _, _| c.composer.anchor_bounds_for_test().unwrap())
            .unwrap();
        assert!(
            middle.top() > from.top() + px(30.),
            "the composer must slide down"
        );
        assert!(
            middle.top() < docked.top() - px(5.),
            "an intermediate frame must not already be docked"
        );
        assert!(
            docked.bottom() <= px(700.),
            "the composer stays in the window"
        );
        assert!(docked.top() > middle.top());
        assert_eq!(
            window
                .update(cx, |c, _, cx| c.transcript.read(cx).viewport_bounds())
                .unwrap(),
            transcript,
            "composer motion must not relayout the transcript"
        );
    }
    #[gpui::test]
    fn narrow_layout_and_opening_history_do_not_slide(cx: &mut TestAppContext) {
        let narrow = window(cx, 820.);
        narrow
            .update(cx, |c, _, cx| c.set_beside_pane(true, cx))
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let from = begin(narrow, cx);
        narrow
            .update(cx, |c, _, _| {
                assert!(
                    (c.composer.anchor_bounds_for_test().unwrap().top() - from.top()).abs()
                        < px(1.)
                );
            })
            .unwrap();
        let history = window(cx, 1000.);
        let from = history
            .update(cx, |c, _, cx| {
                let from = c.composer.anchor_bounds_for_test().unwrap();
                c.summary.has_messages = true;
                cx.notify();
                from
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        history
            .update(cx, |c, _, _| {
                assert!(c.composer.anchor_bounds_for_test().unwrap().top() > from.top() + px(100.));
            })
            .unwrap();
    }
    #[gpui::test]
    fn leaving_the_empty_state_frees_its_canvases_and_hands_back_the_keyboard(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::settings::Preferences::from(
                monocode_core::prefs_schema::Preferences {
                    empty_session: "games".into(),
                    ..Default::default()
                },
            ))
        });
        let window = window(cx, 1000.);
        window
            .update(cx, |c, w, cx| {
                let arcade = c
                    .composer
                    .arcade_for_test()
                    .cloned()
                    .expect("the games canvas is shown");
                arcade.update(cx, |arcade, cx| arcade.take_control(w, cx));
                assert!(arcade.focus_handle(cx).is_focused(w));
                c.summary.has_messages = true;
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |c, w, cx| {
                assert!(!c.composer.empty_canvas_active());
                assert!(c.composer.input().focus_handle(cx).is_focused(w));
            })
            .unwrap();
    }
    #[gpui::test]
    fn a_game_started_with_nothing_focused_hands_the_keyboard_to_the_composer(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::settings::Preferences::from(
                monocode_core::prefs_schema::Preferences {
                    empty_session: "games".into(),
                    ..Default::default()
                },
            ))
        });
        let window = window(cx, 1000.);
        window
            .update(cx, |c, w, cx| {
                w.blur(cx);
                let arcade = c
                    .composer
                    .arcade_for_test()
                    .cloned()
                    .expect("the games canvas is shown");
                arcade.update(cx, |arcade, cx| arcade.take_control(w, cx));
                c.summary.has_messages = true;
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |c, w, cx| {
                assert!(c.composer.input().focus_handle(cx).is_focused(w));
            })
            .unwrap();
    }
    #[gpui::test]
    fn reduced_motion_docks_the_first_submit_immediately(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let window = window(cx, 1000.);
        let from = begin(window, cx);
        window
            .update(cx, |c, _, _| {
                assert!(c.composer.anchor_bounds_for_test().unwrap().top() > from.top() + px(100.));
            })
            .unwrap();
    }
}
impl Render for Conversation {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        let _frame_guard = crate::store::frame_lock_guard();
        if !self.composer.has_input_focus() {
            let focus = self.composer.input().focus_handle(cx);
            self.composer.set_input_focus([
                cx.on_focus(&focus, window, |_, _, cx| cx.notify()),
                cx.on_blur(&focus, window, |this, _, cx| {
                    this.flush_composer_draft(cx);
                    cx.notify();
                }),
            ]);
        }
        if !self.response_menu.has_events() {
            self.response_menu.set_events(cx.subscribe_in(
                &self.transcript,
                window,
                |this, _, request: &ResponseRequest, window, cx| {
                    this.response_request(request, window, cx)
                },
            ));
        }
        if let Some(menu) = self.pending_menu.take() {
            let already_open = if menu == ComposerMenu::Model {
                self.menu_is(ComposerMenu::Model) || self.mono.models_open()
            } else {
                self.menu_is(menu)
            };
            if !already_open {
                self.toggle_menu(menu, window, cx);
            }
        }
        if self.mono.is_active() {
            self.retire_empty_canvases(true, true, window, cx);
            return self.render_mono(window, cx);
        }
        if !self.summary.has_messages {
            return self.empty(window, cx);
        }
        self.retire_empty_canvases(true, true, window, cx);
        self.attachment_drop_target("session-chat", cx)
            .relative()
            .capture_action(cx.listener(|this, _: &crate::ui::DismissMenu, window, cx| {
                if this.close_remote_plan(cx) {
                    cx.stop_propagation();
                    return;
                }
                // Esc anywhere in this pane folds an open /btw sheet away.
                if this.btw.dismiss(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .children(self.response_menu.popover(cx))
            .child({
                let git = self.git_action_pill(cx);
                let changes = self.changes_pill(cx);
                let beside = git.is_some() || changes.is_some();
                let pill = beside.then(|| {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .children(git)
                        .children(changes)
                });
                self.transcript
                    .update(cx, |t, cx| t.set_jump_beside_pill(beside, cx));
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        self.transcript
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    )
                    // Level with the transcript's jump button, which moves to
                    // the column's other end.
                    .children(pill.map(|pill| {
                        div()
                            .absolute()
                            .bottom(px(8.))
                            .left_0()
                            .w_full()
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .w_full()
                                    .max_w(px(COMPOSER_COLUMN))
                                    .px(px(16.))
                                    .flex()
                                    .child(pill),
                            )
                    }))
            })
            .child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(COMPOSER_COLUMN))
                            .opacity(self.btw.home_opacity())
                            .flex()
                            .flex_col()
                            .px(px(10.))
                            .pb(px(6.))
                            .child({
                                let composer = self
                                    .composer
                                    .motion()
                                    .clone()
                                    .wrap(self.composer(window, cx))
                                    .into_any_element();
                                let focus = self.composer.input().focus_handle(cx);
                                let (overlay, card) = self.turn.overlay_front();
                                overlay.wrap(composer, card, &focus, window, cx)
                            }),
                    ),
            )
            .when_some(self.btw.sheet(), |d, sheet| d.child(sheet.clone()))
            .children(self.remote_plan_reader(cx))
            .into_any()
    }
}

// The composer's 26px toolbar pills share the selection fill and its hover.
fn tool_pill(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .group(id)
        .cursor_pointer()
        .relative()
        .flex_shrink_0()
        .h(px(26.))
        .px(px(6.))
        .rounded_md()
        .flex()
        .items_center()
        .gap_1()
        .bg(content(0.1))
        .text_color(content(1.))
        .hover(|s| s.bg(content(0.15)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}
/// `[data-composer-box]::before`: the frosted (or, in light themes, solid)
/// surface inside the composer's border.
fn composer_surface(radius: f32) -> impl IntoElement {
    let blur = composer_blur();
    let fill = composer_fill();
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let surface = if blur > 0. {
                crate::ui::blurred(bounds, fill, blur, fill, window)
            } else {
                gpui::fill(bounds, fill)
            };
            window.paint_quad(surface.corner_radii(px(radius - 1.)));
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}
/// A titled block inside the session meter's popover.
fn meter_section(title: &'static str) -> gpui::Div {
    div().flex().flex_col().child(
        div()
            .mb(px(6.))
            .text_size(px(11.))
            .line_height(px(14.))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(content(0.5))
            .child(title),
    )
}
fn meter_section_bare() -> gpui::Div {
    div().flex().flex_col()
}
/// A label and value, `strong` for the block's headline figure.
fn meter_row(name: String, value: String, strong: bool) -> gpui::Div {
    div()
        .flex()
        .justify_between()
        .gap(px(12.))
        .text_size(px(12.))
        .line_height(px(18.))
        .child(
            div()
                .text_color(if strong { content(1.) } else { content(0.5) })
                .child(name),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(if strong { content(0.5) } else { content(1.) })
                .child(value),
        )
}
// The quiet controls in the bar under the box.
fn bar_trigger(
    id: &'static str,
    path: &'static str,
    label: SharedString,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Button)
        .group(id)
        .cursor_pointer()
        .min_w_0()
        .h(px(24.))
        .ml(px(-6.))
        .px(px(6.))
        .rounded_md()
        .flex()
        .items_center()
        .gap(px(6.))
        .text_size(px(12.))
        .text_color(content(0.55))
        .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            icon(path, 14.)
                .text_color(content(0.55))
                .group_hover(id, |s| s.text_color(content(1.))),
        )
        .child(div().min_w_0().truncate().child(label))
}
fn pill_label(label: impl Into<SharedString>) -> impl IntoElement {
    div()
        .min_w_0()
        .truncate()
        .text_size(px(11.))
        .child(label.into())
}

#[cfg(test)]
mod menu_tests {
    use super::*;
    use gpui::{TestAppContext, WindowHandle, point};
    use monocode_core::store::Store;
    use monocode_core::transcript::Role as RowRole;
    #[gpui::test]
    fn combined_picker_paints_effort_and_beside_mode_moves_it_to_its_own_control(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.summary.provider = "codex".into();
                view.composer.set_model(Some("gpt-6.1-sol".into()));
                view.settings.effort = Some("xhigh".into());
                view.accounts.set_catalog_for_test(vec![Model {
                    alias_target: None,
                    id: "gpt-6.1-sol".into(),
                    name: "GPT-6.1 Sol".into(),
                    efforts: vec!["high".into(), "xhigh".into()],
                    default_effort: Some("high".into()),
                    fast: false,
                    thinking: false,
                    default: true,
                    tiers: Vec::new(),
                    controls: Vec::new(),
                }]);
                cx.set_global(crate::settings::Preferences::default());
                cx.notify();
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        let effort = visual
            .debug_bounds("composer-model-effort")
            .expect("combined model picker includes effort");
        let model = window
            .update(visual, |view, _, _| {
                view.composer.model_anchor().get().unwrap()
            })
            .unwrap();
        assert!(effort.left() > model.left() && effort.right() < model.right());
        window
            .update(visual, |_, _, cx| {
                cx.global_mut::<crate::settings::Preferences>()
                    .model_controls = "beside".into();
                cx.notify();
            })
            .unwrap();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("composer-model-effort").is_none());
        window
            .update(visual, |view, _, _| {
                assert!(
                    view.mono.setting_anchor_set_for_test(0),
                    "beside mode paints its effort control"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_opencode_variant_pick_is_the_sessions_effort(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.summary.provider = "opencode".into();
                view.settings.effort = Some("low".into());
                view.settings
                    .model_settings
                    .insert("reasoning".into(), "low".into());
                view.menu_choice(r#"model-setting:["variant","max"]"#, cx);
                assert_eq!(view.selected_effort(), Some("max"));
                assert_eq!(view.settings.model_settings.len(), 1);
                assert_eq!(view.settings.model_settings["variant"], "max");
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_effort_control_is_named_by_the_provider_table(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, _| {
                for kind in Kind::ALL {
                    view.summary.provider = kind.id().into();
                    assert_eq!(view.effort_setting_label(), kind.facts().effort_noun);
                }
                view.summary.provider = "codex".into();
                assert_eq!(view.effort_setting_label(), "Reasoning");
                view.summary.provider = "claude".into();
                assert_eq!(view.effort_setting_label(), "Effort");
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_monos_access_menu_lists_every_mode_with_the_providers_hint(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, _| {
                let hints = |view: &Conversation| -> Vec<String> {
                    view.mono_access_options()
                        .into_iter()
                        .filter_map(|item| match item {
                            MenuItem::Action(action) => {
                                action.description.as_ref().map(|d| d.to_string())
                            }
                            _ => None,
                        })
                        .collect()
                };
                view.summary.provider = "claude".into();
                assert_eq!(
                    hints(view),
                    AccessMode::ALL.map(|mode| mode.hint().to_owned())
                );
                view.summary.provider = "pi".into();
                let pi = hints(view);
                assert_eq!(pi[0], AccessMode::ReadOnly.hint());
                assert!(pi[1..].iter().all(|hint| hint.contains("extensions")));
            })
            .unwrap();
    }

    #[gpui::test]
    fn composer_labels_use_the_saved_model_effort_and_the_catalog_default(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, _| {
                view.summary.provider = "codex".into();
                view.composer.set_model(Some("gpt-6.1-sol".into()));
                view.settings.effort = Some("xhigh".into());
                view.accounts.clear_catalog();
                assert_eq!(view.model_label(), "GPT-6.1-Sol");
                assert_eq!(view.trigger_effort_label().as_deref(), Some("Extra High"));
                view.accounts.push_catalog_for_test(Model {
                    alias_target: None,
                    id: "gpt-6.1-sol".into(),
                    name: "GPT-6.1 Sol".into(),
                    efforts: vec!["high".into(), "xhigh".into()],
                    default_effort: Some("high".into()),
                    fast: false,
                    thinking: false,
                    default: true,
                    tiers: Vec::new(),
                    controls: Vec::new(),
                });
                assert_eq!(view.model_label(), "GPT-6.1 Sol");
                assert_eq!(view.trigger_effort_label().as_deref(), Some("Extra High"));
                view.composer.set_model(None);
                view.settings.effort = None;
                assert_eq!(view.model_label(), "GPT-6.1 Sol");
                assert_eq!(view.trigger_effort_label().as_deref(), Some("High"));
                view.composer.set_model(Some("gpt-custom-model".into()));
                assert_eq!(view.model_label(), "GPT-custom-model");
                assert!(
                    view.model_info().is_none(),
                    "unknown saved models must not inherit a different model's controls"
                );
                assert!(view.trigger_effort_label().is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn tool_paths_follow_restored_and_transferred_working_copies(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.turn.set_loaded(false);
                view.settings.revision = 0;
                view.restore_worktree(Some("/work/feature".into()), None, cx);
                assert_eq!(
                    view.transcript.read(cx).file_link_base(),
                    Some("/work/feature")
                );
                // History/transfer/workspace refreshes all pass through sync_review.
                view.settings.worktree_cwd = Some("/work/transferred".into());
                view.sync_review(cx);
                assert_eq!(
                    view.transcript.read(cx).file_link_base(),
                    Some("/work/transferred")
                );
                view.settings.worktree_removed = true;
                view.sync_review(cx);
                assert_eq!(
                    view.transcript.read(cx).file_link_base(),
                    Some("/work/monocode")
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn response_target_picker_preserves_model_effort_and_working_copy(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let picked = std::rc::Rc::new(std::cell::RefCell::new(None));
        let result = picked.clone();
        let _subscription = window
            .update(cx, |view, window, cx| {
                let subscription = cx.subscribe(&cx.entity(), move |_, _, event: &Transfer, _| {
                    *result.borrow_mut() = Some(event.clone())
                });
                view.summary.has_messages = true;
                view.settings.worktree_cwd = Some("/work/isolated-copy".into());
                view.transcript.update(cx, |transcript, cx| {
                    transcript.patch(
                        0,
                        vec![
                            monocode_core::transcript::Row {
                                role: RowRole::User,
                                text: "Review the footer".into(),
                                first: true,
                                sent_at: None,
                                action: None,
                            },
                            monocode_core::transcript::Row {
                                role: RowRole::Assistant,
                                text: "The footer is ready.".into(),
                                first: true,
                                sent_at: None,
                                action: None,
                            },
                        ],
                        cx,
                    )
                });
                let model = Model {
                    alias_target: None,
                    id: "gpt-review".into(),
                    name: "Review model".into(),
                    efforts: vec!["low".into(), "high".into()],
                    default_effort: Some("low".into()),
                    fast: false,
                    thinking: false,
                    default: true,
                    tiers: Vec::new(),
                    controls: vec![catalog::ModelControl {
                        id: "context".into(),
                        name: "Context".into(),
                        current: "1m".into(),
                        choices: vec![("1m".into(), "1M".into())],
                    }],
                };
                view.make_response_menu(
                    1,
                    monocode_core::response::TransferKind::Handoff,
                    AnchorSlot::default(),
                    Some(vec![(Kind::Codex, Some(Ok(vec![model])))]),
                    window,
                    cx,
                );
                cx.notify();
                subscription
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "right right down enter");
        cx.run_until_parked();
        let result = picked.borrow();
        let result = result
            .as_ref()
            .expect("a target is picked through provider, model and effort");
        assert_eq!(result.target.provider, "codex");
        assert_eq!(result.target.model.as_deref(), Some("gpt-review"));
        assert_eq!(result.target.effort.as_deref(), Some("low"));
        assert_eq!(
            result.target.settings.get("context").map(String::as_str),
            Some("1m")
        );
        assert_eq!(
            result.settings.worktree_cwd.as_deref(),
            Some("/work/isolated-copy")
        );
        assert_eq!(
            monocode_core::response::request(&result.turn),
            "Review the footer"
        );
    }

    #[gpui::test]
    fn new_tab_shows_its_folders_branch_at_once_and_no_loading_status(cx: &mut TestAppContext) {
        crate::git_status::remember(
            "/work/remembered",
            &monocode_core::git::Snapshot {
                current: Some("main".into()),
                ..Default::default()
            },
        );
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/work/remembered").unwrap();
        let store = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut c = Conversation::new(summary, store, cx);
                    // The first frame of a tab whose history is still loading.
                    c.turn.set_loading(true);
                    c
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |c, _, _| {
                assert_eq!(c.git.branch(), Some("main"));
                assert!(c.git.has_snapshot());
            })
            .unwrap();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("provider-status").is_none());
        // Once loaded, a real status (an error here) still shows.
        window
            .update(visual, |c, _, cx| {
                c.turn.set_loading(false);
                c.turn.set_status("Couldn't load");
                cx.notify();
            })
            .unwrap();
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("provider-status").is_some());
    }

    #[gpui::test]
    fn picked_access_becomes_the_default_for_new_chats(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let first = store.create("codex", "/work").unwrap();
        let second = store.create("codex", "/work").unwrap();
        let store = Database::new(store);
        cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Conversation::new(first, store.clone(), cx))
            })
            .unwrap()
        });
        window
            .update(cx, |c, _, cx| {
                assert_eq!(c.settings.access, AccessMode::Supervised);
                c.menu_choice("access:auto", cx);
            })
            .unwrap();
        cx.update(|cx| {
            assert_eq!(
                cx.global::<crate::settings::Preferences>()
                    .default_access
                    .as_deref(),
                Some("auto")
            );
            let next = cx.new(|cx| Conversation::new(second, store, cx));
            assert_eq!(next.read(cx).settings.access, AccessMode::Auto);
        });
    }

    #[gpui::test]
    fn effort_choices_survive_provider_switches_and_new_projects(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(crate::settings::Preferences::default()));
        let window = conversation(cx);
        window
            .update(cx, |c, _, cx| {
                c.menu_choice("effort:medium", cx);
                c.apply_model_pick(&ModelPicked(Kind::Codex, Some("gpt-6.1-sol".into())), cx);
                c.menu_choice("effort:xhigh", cx);
                c.apply_model_pick(
                    &ModelPicked(Kind::Claude, Some("claude-opus-5-5".into())),
                    cx,
                );
                assert_eq!(c.settings.effort.as_deref(), Some("medium"));
                c.apply_model_pick(&ModelPicked(Kind::Codex, Some("gpt-6.1-sol".into())), cx);
                assert_eq!(c.settings.effort.as_deref(), Some("xhigh"));
                c.menu_choice("access:auto", cx);
                let encoded =
                    serde_json::to_string(cx.global::<crate::settings::Preferences>()).unwrap();
                let restored: crate::settings::Preferences =
                    serde_json::from_str(&encoded).unwrap();
                assert_eq!(restored.provider_efforts["claude"], "medium");
                assert_eq!(restored.provider_efforts["codex"], "xhigh");
                assert_eq!(restored.default_access.as_deref(), Some("auto"));
                let store = Store::open(Path::new(":memory:")).unwrap();
                let summary = store.create("codex", "/different/project").unwrap();
                let next = cx.new(|cx| Conversation::new(summary, Database::new(store), cx));
                assert_eq!(next.read(cx).settings.effort.as_deref(), Some("xhigh"));
                assert_eq!(next.read(cx).settings.access, AccessMode::Auto);
            })
            .unwrap();
    }

    #[gpui::test]
    fn removing_the_last_attachment_releases_its_thumbnail(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |c, _, cx| {
                c.composer.attachments_mut().paths =
                    vec![std::path::PathBuf::from("/work/shot.png")];
                assert!(c.attachment_chips(cx).is_some());
                assert_eq!(c.composer.attachments().photo_count(), 1);
                c.composer.attachments_mut().remove(0);
                assert!(c.attachment_chips(cx).is_none());
                assert_eq!(c.composer.attachments().photo_count(), 0);
            })
            .unwrap();
    }

    fn conversation(cx: &mut TestAppContext) -> WindowHandle<Conversation> {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("claude", "/work/monocode").unwrap();
        let store = Database::new(store);
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Conversation::new(summary, store, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |c, w, cx| {
                w.focus(&c.composer.input().focus_handle(cx), cx)
            })
            .unwrap();
        cx.run_until_parked();
        window
    }
    fn open(window: WindowHandle<Conversation>, kind: ComposerMenu, cx: &mut TestAppContext) {
        window
            .update(cx, |c, w, cx| c.toggle_menu(kind, w, cx))
            .unwrap();
        cx.run_until_parked();
    }
    fn input_focused(window: WindowHandle<Conversation>, cx: &mut TestAppContext) -> bool {
        window
            .update(cx, |c, w, cx| {
                c.composer.input().focus_handle(cx).is_focused(w)
            })
            .unwrap()
    }

    #[gpui::test]
    fn workspace_existing_worktrees_open_as_a_submenu_and_preserve_the_draft(
        cx: &mut TestAppContext,
    ) {
        use monocode_core::git::{Snapshot, Worktree};
        cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.set_reduce_motion(true);
        });
        let cwd = "/nonexistent/monocode-composer-existing-submenu";
        let feature = format!("{cwd}-feature-b");
        crate::git_status::remember(
            cwd,
            &Snapshot {
                current: Some("main".into()),
                worktrees: vec![
                    Worktree {
                        path: cwd.into(),
                        branch: Some("main".into()),
                        main: true,
                        ..Default::default()
                    },
                    Worktree {
                        path: format!("{cwd}-feature-a"),
                        branch: Some("feature-a".into()),
                        ..Default::default()
                    },
                    Worktree {
                        path: feature.clone(),
                        branch: Some("feature-b".into()),
                        ..Default::default()
                    },
                    Worktree {
                        path: format!("{cwd}-missing"),
                        branch: Some("missing".into()),
                        missing: true,
                        ..Default::default()
                    },
                    Worktree {
                        path: format!("{cwd}-detached"),
                        head: "123456789abc".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("claude", cwd).unwrap();
        let store = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Conversation::new(summary, store, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |c, w, cx| {
                c.composer.input().update(cx, |input, cx| {
                    input.set_text("Keep my unsent draft".into(), cx)
                });
                c.settings.new_worktree = true;
                c.toggle_menu(ComposerMenu::Workspace, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_keystrokes("down down right");
        visual.run_until_parked();
        let parent = visual
            .debug_bounds("menu-action-workspace:existing")
            .unwrap();
        let submenu = visual
            .debug_bounds("existing-worktrees-submenu")
            .expect("existing copies open beside the workspace menu");
        assert!(submenu.left() >= parent.right());
        assert!(submenu.size.height > px(0.) && submenu.size.height <= px(320.));
        assert!(
            visual.debug_bounds("git-option-2").is_some(),
            "detached copies remain available"
        );
        assert!(
            visual.debug_bounds("git-option-3").is_none(),
            "main and missing copies are excluded"
        );
        window
            .update(visual, |c, _, _| {
                assert!(c.menu_is(ComposerMenu::Workspace));
                assert!(
                    !c.git.picker_open(),
                    "the submenu never replaces its parent"
                );
            })
            .unwrap();

        visual.simulate_keystrokes("left");
        visual.run_until_parked();
        assert!(visual.debug_bounds("existing-worktrees-submenu").is_none());
        assert!(
            visual
                .debug_bounds("menu-action-workspace:existing")
                .is_some()
        );
        visual.simulate_keystrokes("right escape");
        visual.run_until_parked();
        window
            .update(visual, |c, w, cx| {
                assert!(!c.composer.menu_open());
                assert!(c.composer.input().focus_handle(cx).is_focused(w));
                assert!(
                    c.settings.new_worktree,
                    "dismissal does not change workspace mode"
                );
                c.toggle_menu(ComposerMenu::Workspace, w, cx);
            })
            .unwrap();
        visual.run_until_parked();
        let existing = visual
            .debug_bounds("menu-action-workspace:existing")
            .unwrap();
        visual.simulate_mouse_move(existing.center(), None, Default::default());
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("existing-worktrees-submenu").is_some(),
            "hover also opens the submenu"
        );
        visual.simulate_input("feature-b");
        visual.run_until_parked();
        assert!(visual.debug_bounds("git-option-0").is_some());
        assert!(visual.debug_bounds("git-option-1").is_none());
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        window
            .update(visual, |c, w, cx| {
                assert!(!c.composer.menu_open());
                assert_eq!(c.execution_cwd(), feature);
                assert_eq!(
                    c.transcript.read(cx).file_link_base(),
                    Some(feature.as_str())
                );
                assert!(!c.settings.new_worktree);
                assert!(!c.turn.busy());
                assert_eq!(
                    c.composer.input().read(cx).text().as_ref(),
                    "Keep my unsent draft"
                );
                assert!(c.composer.input().focus_handle(cx).is_focused(w));
                assert_eq!(
                    locked(&c.store)
                        .unwrap()
                        .agent_settings(c.summary.id)
                        .unwrap()
                        .unwrap()
                        .worktree_cwd
                        .as_deref(),
                    Some(feature.as_str())
                );
                c.toggle_menu(ComposerMenu::Workspace, w, cx);
            })
            .unwrap();
        visual.run_until_parked();
        let current = visual
            .debug_bounds("menu-action-workspace:current")
            .unwrap();
        visual.simulate_click(current.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |c, _, cx| {
                assert!(c.settings.worktree_cwd.is_none());
                assert_eq!(c.execution_cwd(), cwd);
                assert_eq!(
                    c.composer.input().read(cx).text().as_ref(),
                    "Keep my unsent draft"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn mode_menu_edits_the_inline_prefix_and_removal_preserves_the_draft(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;
        let window = conversation(cx);
        window
            .update(cx, |c, _, cx| {
                c.composer
                    .input()
                    .update(cx, |i, cx| i.set_text("Review this".into(), cx));
                c.toggle_mode(input::Command::Plan, cx);
                assert_eq!(c.composer.input().read(cx).text(), "/plan Review this");
                c.toggle_mode(input::Command::Operator, cx);
                assert_eq!(c.composer.input().read(cx).text(), "/operator Review this");
                c.toggle_mode(input::Command::Orchestrator, cx);
                assert_eq!(
                    c.composer.input().read(cx).text(),
                    "/orchestrator Review this"
                );
                c.toggle_mode(input::Command::Orchestrator, cx);
                assert_eq!(c.composer.input().read(cx).text(), "Review this");
                c.toggle_mode(input::Command::Plan, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |c, w, cx| {
                c.composer.input().update(cx, |i, cx| {
                    i.select_range(0..i.text().len(), cx);
                    i.replace_text_in_range(None, "/operator New draft", w, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |c, _, cx| {
                assert!(!c.settings.plan);
                assert_eq!(c.composer.input().read(cx).text(), "/operator New draft");
                c.enable_mode(input::Command::Operator, cx);
                c.composer
                    .input()
                    .update(cx, |i, cx| i.select_range(1..1, cx));
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "backspace");
        cx.run_until_parked();
        window
            .update(cx, |c, _, cx| {
                assert!(!c.settings.operator);
                assert_eq!(c.composer.input().read(cx).text(), "operator New draft");
            })
            .unwrap();
    }

    #[gpui::test]
    fn submitted_modes_clear_for_a_started_turn_and_stay_cleared_after_completion(
        cx: &mut TestAppContext,
    ) {
        for mode in [
            input::Command::Operator,
            input::Command::Orchestrator,
            input::Command::Plan,
        ] {
            let window = conversation(cx);
            window
                .update(cx, |view, _, cx| {
                    // An unsupported synthetic provider stops before any CLI I/O.
                    view.summary.provider = "fixture".into();
                    view.turn.set_loaded(true);
                    view.composer
                        .input()
                        .update(cx, |i, cx| i.set_text("check the composer".into(), cx));
                    view.toggle_mode(mode, cx);
                    view.send(cx);
                    assert!(view.turn.busy());
                    assert!(view.composer.input().read(cx).text().is_empty());
                    assert!(
                        !view.settings.plan
                            && !view.settings.operator
                            && !view.settings.orchestrator
                    );
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |view, _, cx| {
                    let saved = locked(&view.store)
                        .unwrap()
                        .agent_settings(view.summary.id)
                        .unwrap()
                        .unwrap();
                    assert!(!saved.plan && !saved.operator && !saved.orchestrator);
                    assert!(view.composer.input().read(cx).text().is_empty());
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn model_menu_picks_by_keyboard_and_returns_focus(cx: &mut TestAppContext) {
        let window = conversation(cx);
        open(window, ComposerMenu::Model, cx);
        assert!(
            !input_focused(window, cx),
            "the menu takes focus while open"
        );
        // Open the Model row's flyout, which focuses its search field with
        // Default highlighted, then take the first catalog model.
        cx.simulate_keystrokes(window.into(), "right down enter");
        cx.run_until_parked();
        window
            .update(cx, |c, _, _| {
                assert!(!c.composer.menu_open());
                assert_eq!(c.composer.model(), Some("sonnet"));
                // The pill drops the catalog's "Claude " prefix.
                assert_eq!(c.model_label(), "Sonnet");
            })
            .unwrap();
        assert!(input_focused(window, cx));

        open(window, ComposerMenu::Model, cx);
        cx.simulate_keystrokes(window.into(), "escape");
        cx.run_until_parked();
        window
            .update(cx, |c, _, _| {
                assert!(!c.composer.menu_open());
                assert_eq!(c.composer.model(), Some("sonnet"));
            })
            .unwrap();
        assert!(input_focused(window, cx));
    }

    #[gpui::test]
    fn recent_models_open_on_right_click_and_pick_by_keyboard(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |c, _, cx| {
                c.composer.set_model(Some("opus".into()));
                let prefs =
                    crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
                        recent_models: [
                            ("codex", Some("gpt-6.1-sol")),
                            ("claude", Some("opus")),
                            ("claude", None),
                            ("codex", Some("gpt-6-luna")),
                        ]
                        .into_iter()
                        .map(|(provider, model)| crate::settings::ModelChoice {
                            provider: provider.into(),
                            model: model.map(Into::into),
                        })
                        .collect(),
                        ..Default::default()
                    });
                cx.set_global(prefs);
                cx.notify();
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let pill = window
            .update(visual, |c, _, _| c.composer.model_anchor().get().unwrap())
            .unwrap()
            .center();
        visual.simulate_event(gpui::MouseDownEvent {
            position: pill,
            button: MouseButton::Right,
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        });
        visual.run_until_parked();
        window
            .update(visual, |c, _, cx| {
                assert!(c.menu_is(ComposerMenu::Recent));
                // Recents with a model, in order; the default is not one.
                let items = c.recent_model_items(cx);
                let labels: Vec<_> = items
                    .iter()
                    .filter_map(|item| match item {
                        MenuItem::Action(a) => Some((a.label.to_string(), a.checked)),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    labels,
                    [
                        ("GPT-6.1-Sol".to_string(), false),
                        ("Opus".to_string(), true),
                        ("GPT-6-luna".to_string(), false),
                    ]
                );
            })
            .unwrap();
        // The current model is highlighted; Down then Enter takes the next.
        visual.simulate_keystrokes("down enter");
        visual.run_until_parked();
        window
            .update(visual, |c, _, cx| {
                assert!(!c.composer.menu_open());
                assert_eq!(c.summary.provider, "codex");
                assert_eq!(c.composer.model(), Some("gpt-6-luna"));
                let recent = &cx.global::<crate::settings::Preferences>().recent_models[0];
                assert_eq!(recent.model.as_deref(), Some("gpt-6-luna"));
                // App: Switch Model toggles the same menu.
            })
            .unwrap();
        window
            .update(visual, |c, w, cx| c.toggle_recent_models(w, cx))
            .unwrap();
        window
            .update(visual, |c, _, _| assert!(c.menu_is(ComposerMenu::Recent)))
            .unwrap();
        window
            .update(visual, |c, w, cx| c.toggle_recent_models(w, cx))
            .unwrap();
        window
            .update(visual, |c, _, _| assert!(!c.composer.menu_open()))
            .unwrap();
        // App: Change Effort toggles the effort menu, and picking sets it.
        window
            .update(visual, |c, _, cx| {
                c.use_catalog_model(Model {
                    alias_target: None,
                    id: "gpt-6-luna".into(),
                    name: "GPT-6-luna".into(),
                    efforts: vec!["low".into(), "high".into()],
                    default_effort: Some("low".into()),
                    fast: false,
                    thinking: false,
                    default: true,
                    tiers: Vec::new(),
                    controls: Vec::new(),
                });
                cx.notify();
            })
            .unwrap();
        window
            .update(visual, |c, w, cx| c.toggle_effort_menu(w, cx))
            .unwrap();
        window
            .update(visual, |c, _, cx| {
                assert!(c.menu_is(ComposerMenu::Setting(0)));
                c.menu_choice("effort:high", cx);
                assert_eq!(c.selected_effort(), Some("high"));
            })
            .unwrap();
        window
            .update(visual, |c, w, cx| c.toggle_effort_menu(w, cx))
            .unwrap();
        window
            .update(visual, |c, _, _| assert!(!c.composer.menu_open()))
            .unwrap();
    }

    #[gpui::test]
    fn change_effort_opens_the_provider_control_the_trigger_shows(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let control = |id: &str, choices: &[&str]| catalog::ModelControl {
            id: id.into(),
            name: id.into(),
            current: choices[0].into(),
            choices: choices
                .iter()
                .map(|c| (c.to_string(), c.to_string()))
                .collect(),
        };
        for id in ["thinking", "variant"] {
            window
                .update(cx, |view, _, cx| {
                    view.summary.provider = "opencode".into();
                    view.settings.effort = None;
                    view.composer.close_menu();
                    view.use_catalog_model(Model {
                        alias_target: None,
                        id: "custom".into(),
                        name: "Custom".into(),
                        efforts: Vec::new(),
                        default_effort: None,
                        fast: false,
                        thinking: false,
                        default: true,
                        tiers: Vec::new(),
                        controls: vec![
                            control("thinking", &["true", "false"]),
                            control(id, &["low", "high"]),
                        ],
                    });
                    cx.set_global(crate::settings::Preferences::default());
                    assert_eq!(view.trigger_effort_label().as_deref(), Some("low"));
                })
                .unwrap();
            window
                .update(cx, |view, window, cx| view.toggle_effort_menu(window, cx))
                .unwrap();
            window
                .update(cx, |view, _, _| {
                    assert!(
                        view.menu_is(ComposerMenu::Setting(2)),
                        "{id} control opens from App: Change Effort"
                    );
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn switch_model_leaves_out_hidden_recents_but_keeps_the_current_one(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let choice = |provider: &str, model: &str| crate::settings::ModelChoice {
            provider: provider.into(),
            model: Some(model.into()),
        };
        window
            .update(cx, |c, _, cx| {
                c.composer.set_model(Some("opus".into()));
                let mut prefs =
                    crate::settings::Preferences::from(monocode_core::prefs_schema::Preferences {
                        recent_models: vec![
                            choice("codex", "gpt-6.1-sol"),
                            choice("claude", "opus"),
                            choice("claude", "sonnet"),
                            choice("codex", "gpt-6-luna"),
                        ],
                        ..Default::default()
                    });
                prefs.hidden_models =
                    vec![choice("codex", "gpt-6.1-sol"), choice("claude", "opus")];
                prefs
                    .project_hidden_models
                    .insert("/work/monocode".into(), vec![choice("claude", "sonnet")]);
                cx.set_global(prefs);
            })
            .unwrap();
        // App: Switch Model (Cmd+.) opens the recents.
        window
            .update(cx, |c, w, cx| c.toggle_recent_models(w, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |c, _, cx| {
                assert!(c.menu_is(ComposerMenu::Recent));
                let ids: Vec<_> = c
                    .recent_model_items(cx)
                    .iter()
                    .filter_map(|item| match item {
                        MenuItem::Action(a) => Some((a.id.to_string(), a.checked)),
                        _ => None,
                    })
                    .collect();
                // Hidden globally or for the project, except the chat's own.
                assert_eq!(
                    ids,
                    [
                        (r#"recent-model:["claude","opus"]"#.to_string(), true),
                        (r#"recent-model:["codex","gpt-6-luna"]"#.to_string(), false),
                    ]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn pressing_outside_dismisses_and_the_trigger_toggles(cx: &mut TestAppContext) {
        let window = conversation(cx);
        open(window, ComposerMenu::Access, cx);
        cx.update_window(window.into(), |_, w, cx| {
            w.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    position: point(px(1.), px(1.)),
                    button: MouseButton::Left,
                    modifiers: Default::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |c, _, _| assert!(!c.composer.menu_open()))
            .unwrap();
        open(window, ComposerMenu::Add, cx);
        open(window, ComposerMenu::Add, cx);
        window
            .update(cx, |c, _, _| assert!(!c.composer.menu_open()))
            .unwrap();
        assert!(input_focused(window, cx));
    }

    #[gpui::test]
    fn the_attach_picker_hands_focus_back_to_the_composer(cx: &mut TestAppContext) {
        let window = conversation(cx);
        let file = std::env::temp_dir().join(format!(
            "monocode-attach-focus-{}.txt",
            monocode_core::util::ids::new_id()
        ));
        std::fs::write(&file, "notes").unwrap();
        for pick in [Some(vec![file.clone()]), None] {
            window
                .update(cx, |c, w, cx| {
                    w.blur(cx);
                    c.choose_attachments(w, cx);
                })
                .unwrap();
            cx.run_until_parked();
            assert!(!input_focused(window, cx));
            let pick = pick.clone();
            cx.simulate_path_prompt_response(move |_| pick);
            cx.run_until_parked();
            // Attaching and cancelling both return to the draft.
            assert!(input_focused(window, cx));
        }
        window
            .update(cx, |c, _, _| {
                assert_eq!(c.composer.attachments().paths, vec![file.clone()])
            })
            .unwrap();
        std::fs::remove_file(file).ok();
        // Focus moved elsewhere while the panel was open (say, to another
        // session) stays where the user put it.
        let other = window.update(cx, |_, _, cx| cx.focus_handle()).unwrap();
        window
            .update(cx, |c, w, cx| c.choose_attachments(w, cx))
            .unwrap();
        cx.run_until_parked();
        window.update(cx, |_, w, cx| w.focus(&other, cx)).unwrap();
        cx.simulate_path_prompt_response(|_| None);
        cx.run_until_parked();
        assert!(!input_focused(window, cx));
        assert!(window.update(cx, |_, w, _| other.is_focused(w)).unwrap());
    }

    #[gpui::test]
    fn loading_regular_conversation_with_receipts_does_not_enable_operator(
        cx: &mut TestAppContext,
    ) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/work/monocode").unwrap();
        let mut transcript = monocode_core::transcript::Transcript::default();
        transcript.begin_prompt(RowRole::User, Some(100), "Normal question");
        transcript.begin(RowRole::Assistant);
        transcript.append("Answer");
        store.write_rows(summary.id, 0, &transcript.rows).unwrap();
        store
            .save_turn_receipts(
                summary.id,
                &monocode_core::agent::TurnReceipts::from([(
                    1,
                    monocode_core::agent::TurnInfo {
                        provider: "codex".into(),
                        model: "GPT-5".into(),
                        duration_ms: 12,
                        duration_known: true,
                        ..Default::default()
                    },
                )]),
            )
            .unwrap();
        let store = Database::new(store);
        let window = cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, store, cx);
                    view.load(cx);
                    view
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        window
            .read_with(cx, |c, _| {
                assert!(c.turn.loaded());
                assert!(!c.turn.receipts().is_empty());
                assert!(!c.settings.operator_enabled);
            })
            .unwrap();
    }

    #[gpui::test]
    fn resolved_claude_alias_update_keeps_catalog_name_and_beside_effort_pill(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.summary.provider = "claude".into();
                view.composer.set_model(None);
                view.accounts.set_catalog_for_test(vec![Model {
                    id: "opus".into(),
                    name: "Claude Opus (Custom)".into(),
                    alias_target: Some("claude-opus-5-5".into()),
                    efforts: vec!["low".into(), "high".into(), "max".into()],
                    default_effort: Some("high".into()),
                    fast: false,
                    thinking: false,
                    default: true,
                    tiers: Vec::new(),
                    controls: Vec::new(),
                }]);
                let mut rows = monocode_core::transcript::Transcript::default();
                rows.begin_prompt(RowRole::User, Some(100), "Hi");
                rows.begin(RowRole::Assistant);
                view.transcript.update(cx, |t, cx| {
                    t.streaming(true, cx);
                    t.patch(0, rows.rows, cx);
                });
                let mut run = Run {
                    generation: view.turn.submission_generation(),
                    source_provider: "claude".into(),
                    source_account: view.settings.account.id.clone(),
                    worktree_message: String::new(),
                    model_id: None,
                };
                view.apply_update(
                    crate::runtime::Update {
                        model: Some("claude-opus-5-5".into()),
                        ..Default::default()
                    },
                    &mut run,
                    cx,
                );
                assert_eq!(
                    view.model_info().map(|m| m.id.as_str()),
                    Some("opus"),
                    "resolved concrete Claude id must still resolve its alias catalog row"
                );
                assert!(
                    !view.model_controls(cx).is_empty(),
                    "Beside effort pill must stay visible after Event::Model resolves alias"
                );
                assert_eq!(view.trigger_effort_label().as_deref(), Some("High"));
                let turns = view.transcript.read(cx).window_turns();
                assert_eq!(
                    turns.values().next().map(|info| info.model.as_str()),
                    Some("Opus (Custom)"),
                    "transcript identity must use the matched alias catalog display name"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn operator_pill_and_add_menu_stay_active_after_first_turn(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, window, cx| {
                let operator_action =
                    |view: &Conversation, window: &mut Window, cx: &mut Context<Conversation>| {
                        let mut events = Vec::new();
                        let (_, items, _, _) =
                            view.menu_items(ComposerMenu::Add, &mut events, window, cx);
                        items
                            .into_iter()
                            .find_map(|item| match item {
                                MenuItem::Action(a) if a.id.as_ref() == "operator" => Some(a),
                                _ => None,
                            })
                            .expect("operator action in + menu")
                    };
                assert!(view.operator_pill().is_none());
                assert!(!operator_action(view, window, cx).checked);

                // Submit a turn with /operator; settings.operator clears while
                // settings.operator_enabled stays true for the rest of the thread.
                view.summary.provider = "fixture".into();
                view.turn.set_loaded(true);
                view.composer
                    .input()
                    .update(cx, |i, cx| i.set_text("check sessions".into(), cx));
                view.toggle_mode(input::Command::Operator, cx);
                view.send(cx);
                assert!(!view.settings.operator);
                assert!(view.settings.operator_enabled);
                assert!(view.operator_pill().is_some());

                let item = operator_action(view, window, cx);
                assert!(item.checked, "+ menu must keep Operator checked");
                assert_eq!(
                    item.description.as_deref(),
                    Some("Operator is on for this thread")
                );

                // Toggling Operator again does nothing once enabled for the thread.
                view.toggle_mode(input::Command::Operator, cx);
                assert!(view.settings.operator_enabled);
                assert!(!view.settings.operator);
                assert!(view.composer.input().read(cx).text().is_empty());

                // Remote sessions never show the persistent Operator pill or checked state.
                view.summary.cwd = "remote://devbox/repo".into();
                assert!(view.operator_pill().is_none());
                let remote_item = operator_action(view, window, cx);
                assert!(remote_item.disabled);
                assert!(!remote_item.checked);
            })
            .unwrap();
    }

    #[gpui::test]
    fn access_menu_and_pill_hide_unsupported_auto_and_step_down_cleanly(cx: &mut TestAppContext) {
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                let ids_and_checked = |view: &Conversation| -> Vec<(String, bool)> {
                    view.mono_access_options()
                        .into_iter()
                        .filter_map(|item| match item {
                            MenuItem::Action(action) => {
                                Some((action.id.to_string(), action.checked))
                            }
                            _ => None,
                        })
                        .collect()
                };

                view.summary.provider = "claude".into();
                view.settings.access = AccessMode::Auto;
                assert_eq!(view.supported_access(), AccessMode::Auto);
                assert!(
                    ids_and_checked(view)
                        .iter()
                        .any(|(id, checked)| id == "access:auto" && *checked),
                    "Claude offers Auto and checks it"
                );

                // Switching to Cursor hides Auto and steps display/check down to Auto-accept edits,
                // while keeping the saved preference untouched if the user switches back.
                view.summary.provider = "cursor".into();
                assert_eq!(view.supported_access(), AccessMode::AutoAcceptEdits);
                let cursor = ids_and_checked(view);
                assert!(
                    !cursor.iter().any(|(id, _)| id == "access:auto"),
                    "Cursor must hide Auto"
                );
                assert!(
                    cursor
                        .iter()
                        .any(|(id, checked)| id == "access:auto-accept-edits" && *checked),
                    "Cursor checks stepped-down Auto-accept edits"
                );
                assert_eq!(view.settings.access, AccessMode::Auto);

                // Pi exposes only Read-only and Supervised, stepping Auto down to Supervised.
                view.summary.provider = "pi".into();
                assert_eq!(view.supported_access(), AccessMode::Supervised);
                let pi = ids_and_checked(view);
                assert_eq!(
                    pi,
                    vec![
                        ("access:read-only".into(), false),
                        ("access:supervised".into(), true),
                    ]
                );

                // Directly invoking an unsupported mode clamps to the provider's supported access.
                view.summary.provider = "opencode".into();
                view.menu_choice("access:auto", cx);
                assert_eq!(view.settings.access, AccessMode::AutoAcceptEdits);
            })
            .unwrap();
    }

    #[gpui::test]
    fn externally_removed_worktree_marks_session_recoverable_and_allows_reattach(
        cx: &mut TestAppContext,
    ) {
        let project = crate::shell::scratch_dir::ScratchDir::new("worktree-recovery");
        let project_cwd = project.to_string_lossy().into_owned();
        let missing_wt = project.join("gone-worktree").to_string_lossy().into_owned();
        let window = conversation(cx);
        window
            .update(cx, |view, _, cx| {
                view.summary.cwd = project_cwd.clone();
                view.summary.has_messages = true;
                view.settings.worktree_cwd = Some(missing_wt.clone());
                view.settings.worktree_removed = false;
                view.turn
                    .set_status("Worktree directory is missing. Select a branch or worktree.");
                view.load_git(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(
                    view.settings.worktree_removed,
                    "missing local worktree on disk must automatically mark worktree_removed"
                );
                assert_eq!(view.execution_cwd(), project_cwd);
                assert!(
                    view.use_existing_worktree(&project_cwd, cx),
                    "started session must unlock worktree reattach once worktree_removed is set"
                );
                assert!(!view.settings.worktree_removed);
                assert!(view.settings.worktree_cwd.is_none());
                assert_eq!(view.turn.status(), "Ready");
            })
            .unwrap();
    }

    #[gpui::test]
    fn orchestration_setup_and_worker_thinking_are_independent_and_persisted(
        cx: &mut TestAppContext,
    ) {
        let window = conversation(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("orchestration-lead-model").is_none());
        window
            .update(visual, |c, _, cx| {
                c.toggle_mode(input::Command::Orchestrator, cx);
                assert!(c.settings.orchestrator);
                assert!(c.turn.orchestration_plan().is_none());
            })
            .unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        let lead = visual.debug_bounds("orchestration-lead-model").unwrap();
        visual.simulate_click(lead.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |c, window, cx| {
                assert!(c.orchestration_menu_is(OrchestrationMenu::Lead));
                c.close_menu(window, cx);
            })
            .unwrap();
        visual.refresh().unwrap();
        let workers = visual.debug_bounds("orchestration-worker-model").unwrap();
        visual.simulate_click(workers.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |c, window, cx| {
                assert!(c.orchestration_menu_is(OrchestrationMenu::Workers));
                c.close_menu(window, cx);
                c.summary.provider = "antigravity".into();
                c.settings.effort = Some("high".into());
                c.apply_orchestration_worker(
                    &ModelPicked(Kind::Antigravity, Some("gemini-4-hydrogen".into())),
                    cx,
                );
                let model = Model {
                    id: "gemini-4-hydrogen".into(),
                    name: "Gemini 4 Hydrogen".into(),
                    alias_target: None,
                    efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
                    default_effort: Some("high".into()),
                    fast: false,
                    thinking: false,
                    default: false,
                    tiers: Vec::new(),
                    controls: Vec::new(),
                };
                c.worker_catalog = Some(model);
                cx.notify();
            })
            .unwrap();
        visual.refresh().unwrap();
        let button = visual
            .debug_bounds("orchestration-worker-thinking")
            .unwrap();
        visual.simulate_click(button.center(), Default::default());
        visual.run_until_parked();
        let item = visual
            .debug_bounds(r#"menu-action-worker-thinking:["effort","xhigh"]"#)
            .unwrap();
        visual.simulate_click(item.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |c, _, cx| {
                assert_eq!(c.summary.provider, "antigravity");
                assert_eq!(c.settings.effort.as_deref(), Some("high"));
                let worker = c.settings.orchestration_worker.as_ref().unwrap();
                assert_eq!(worker.provider, "antigravity");
                assert_eq!(worker.model.as_deref(), Some("gemini-4-hydrogen"));
                assert_eq!(worker.effort.as_deref(), Some("xhigh"));
                let saved = locked(&c.store)
                    .unwrap()
                    .agent_settings(c.summary.id)
                    .unwrap()
                    .unwrap();
                assert_eq!(saved.orchestration_worker, c.settings.orchestration_worker);
                c.menu_choice("inherit-worker-model", cx);
                assert!(c.settings.orchestration_worker.is_none());
            })
            .unwrap();
    }
}

#[cfg(test)]
mod yielded_stop_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use monocode_core::{
        provider::BackgroundTask,
        store::Store,
        transcript::{Role as RowRole, Row},
    };

    #[gpui::test]
    fn stop_stays_available_while_the_reply_waits_on_background_tasks(cx: &mut TestAppContext) {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("claude", "/tmp").unwrap();
        let window = cx.update(|cx| {
            cx.set_reduce_motion(true);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Database::new(store), cx);
                    view.turn.set_loaded(true);
                    view.summary.has_messages = true;
                    view.turn.set_busy(true);
                    view.transcript.update(cx, |t, cx| t.streaming(true, cx));
                    view
                })
            })
            .unwrap()
        });
        let mut run = window
            .read_with(cx, |view, _| Run {
                generation: view.turn.submission_generation(),
                source_provider: "claude".into(),
                source_account: String::new(),
                model_id: None,
                worktree_message: String::new(),
            })
            .unwrap();
        let row = |role: RowRole, text: &str| Row {
            role,
            text: text.into(),
            first: true,
            sent_at: None,
            action: None,
        };
        window
            .update(cx, |view, _, cx| {
                let mut update = crate::runtime::Update::rows(
                    0,
                    &[
                        row(RowRole::User, "serve"),
                        row(RowRole::Assistant, "Serving."),
                    ],
                    "Streaming…",
                );
                update.background = Some(vec![BackgroundTask {
                    id: "dev".into(),
                    description: "dev server".into(),
                    agent: false,
                    command: Some("npm run dev".into()),
                    started_at: monocode_core::time::now_ms(),
                }]);
                update.yielded = Some(true);
                view.apply_update(update, &mut run, cx);
                assert!(view.is_busy() && !view.responding());
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        let button = visual.debug_bounds("send-or-stop").unwrap();
        visual.simulate_click(button.center(), Default::default());
        visual.run_until_parked();
        window
            .read_with(visual, |view, _| {
                assert!(
                    view.turn.stopping() || !view.is_busy(),
                    "the Stop button must end a turn that only waits on background tasks"
                );
                assert!(view.background.is_empty());
            })
            .unwrap();
    }
}
