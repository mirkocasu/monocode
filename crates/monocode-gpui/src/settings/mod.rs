//! Port of src/features/settings/ui/SettingsView.tsx and
//! src/app/shell/SettingsRail.tsx: the Settings pages, their rail and the
//! breadcrumb, search and actions the inset layout puts in its title bar.
mod data;
mod keymap;
#[cfg(test)]
mod layout_tests;
mod management;
mod model;
mod notification_preferences;
mod pages;
mod preferences;
mod skill_document;
pub(crate) mod slider;
pub(crate) use crate::theme::{PALETTES, preset_tint};
pub(crate) use slider::SliderKind;
pub(crate) mod widgets;

pub(crate) use crate::theme::{DiffPalette, ThemeMode};
pub(crate) use keymap::apply as apply_keybindings;
pub(crate) use model::Section;
pub(crate) use pages::{ACCENTS, command_shortcut, swatch};
pub(crate) use preferences::{
    DiffViewMode, EmptySession, FileTabMode, FileViewMode, FollowUpMode, ModelChoice,
    ModelControls, Preferences, TerminalPlacement, TranscriptLayout, UI_SCALE_PERCENTS,
};

use crate::ui::AnchorSlot;
use crate::ui::icon;
use crate::{
    input::{self, Input},
    popover::{Align, Anchor, Side, popover},
    theme::*,
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, MouseButton, Role,
    ScrollHandle, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use std::{cell::RefCell, collections::HashMap, time::Duration};

/// A session the Archive page lists.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ArchivedSession {
    pub id: i64,
    pub title: String,
    pub provider: String,
    pub updated_at: u64,
}

/// What Settings shows about the workspace around it.
#[derive(Clone, Debug, Default)]
pub(crate) struct SettingsContext {
    /// The desktop's shared remote connection and SSH setup service.
    pub remote: Option<std::sync::Arc<monocode_core::remote::Connections>>,
    pub monos: Vec<MonoSetting>,
    pub classic: bool,
    pub new_layout_boxy: bool,
    /// The selected project, or empty outside one.
    pub cwd: String,
    pub project_label: String,
    pub archived: Vec<ArchivedSession>,
    /// Projects archived from the rail, as (path, label).
    pub archived_projects: Vec<(String, String)>,
    /// Projects the Worktrees, Providers and Inbox pages offer.
    pub projects: Vec<(String, String)>,
    pub sessions: Vec<(i64, String, bool)>,
    pub quick_error: Option<String>,
    pub catalogs: HashMap<String, Vec<(String, String)>>,
    pub inbox_connections: HashMap<monocode_core::inbox::Provider, (bool, String)>,
    /// Mobile access, or `None` when this desktop cannot offer it.
    pub mobile: Option<monocode_core::mobile::Status>,
    /// The pairing code on show.
    pub mobile_invite: Option<monocode_core::mobile::Invite>,
}
impl PartialEq for SettingsContext {
    fn eq(&self, other: &Self) -> bool {
        match (&self.remote, &other.remote) {
            (Some(a), Some(b)) if !std::sync::Arc::ptr_eq(a, b) => return false,
            (None, Some(_)) | (Some(_), None) => return false,
            _ => {}
        }
        self.monos == other.monos
            && self.classic == other.classic
            && self.new_layout_boxy == other.new_layout_boxy
            && self.cwd == other.cwd
            && self.project_label == other.project_label
            && self.archived == other.archived
            && self.archived_projects == other.archived_projects
            && self.projects == other.projects
            && self.sessions == other.sessions
            && self.quick_error == other.quick_error
            && self.catalogs == other.catalogs
            && self.inbox_connections == other.inbox_connections
            && self.mobile == other.mobile
            && self.mobile_invite == other.mobile_invite
    }
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MonoSetting {
    pub id: String,
    pub name: String,
    pub mascot: String,
    pub color: u32,
    pub projects: Vec<String>,
    pub show: bool,
    pub folders: bool,
}

pub(crate) enum SettingsEvent {
    WhatsNew,
    CheckAppUpdates,
    CheckHarnessUpdates,
    ManageInboxProvider(monocode_core::inbox::Provider),
    Changed(Box<Preferences>),
    /// A slider on the move: show these preferences, but keep them only
    /// once `Changed` follows on release.
    Preview(Box<Preferences>),
    /// The Appearance page's Layout picker: true for Focused, false for Classic.
    NewLayout(bool),
    NewLayoutBoxy(bool),
    Section(Section),
    OpenSession(i64),
    Archive(i64, bool),
    Delete(i64),
    UnarchiveProject(String),
    DeleteProject(String),
    ChooseBackground,
    RemoveWorktree {
        cwd: String,
        path: String,
        delete_sessions: bool,
    },
    ResetMono(String),
    MonoSidebar(String, bool, bool),
    /// Read mobile access again: the router and pairing change on their own.
    MobileRefresh,
    MobileConfigure {
        enabled: bool,
        open_router: bool,
        remote_address: String,
    },
    /// Start listening when needed, then make a new pairing code.
    MobilePair,
    MobileCancelInvite,
    MobileRevoke(String),
}

pub(crate) struct SettingsView {
    pub(crate) section: Section,
    prefs: Preferences,
    notification_state: notification_preferences::State,
    ctx: SettingsContext,
    focus: FocusHandle,
    scroll: ScrollHandle,
    reveal: Option<Reveal>,
    targets: RefCell<HashMap<&'static str, AnchorSlot>>,
    slider_tracks: RefCell<HashMap<SliderKind, AnchorSlot>>,
    /// The held slider and its value when the drag began.
    slider_drag: Option<(SliderKind, u32)>,
    select_open: Option<&'static str>,
    select_active: usize,
    select_focus: FocusHandle,
    /// Filter field atop long selects, and the open select's list scroll.
    select_filter: Entity<Input>,
    select_query: String,
    select_scroll: ScrollHandle,
    select_anchors: RefCell<HashMap<&'static str, AnchorSlot>>,
    search: Entity<Input>,
    search_query: String,
    /// The query last searched and what it found, reused until it changes.
    search_results: RefCell<(String, Vec<model::SearchResult>)>,
    search_active: usize,
    search_anchor: AnchorSlot,
    /// Where the search last drew, so its text follows the nav rows' size.
    search_in_nav: bool,
    /// Keeps the provider usage fresh while the Providers page shows.
    providers_poll: Option<gpui::Task<()>>,
    keybinding_filter: Entity<Input>,
    keybinding_query: String,
    /// The Keybindings row recording new keys.
    recording: Option<String>,
    recording_preview: String,
    recorder_focus: FocusHandle,
    recording_error: Option<String>,
    management: Option<management::Editor>,
    management_generation: u64,
    binary_anchors: RefCell<HashMap<monocode_core::provider::Kind, AnchorSlot>>,
    mcp_show_all: bool,
    mcp_remove_scopes: HashMap<String, monocode_core::mcp::Scope>,
    mcp_busy: bool,
    mcp_health: Option<Task<()>>,
    mcp_health_cache: Option<pages::McpHealth>,
    discovery: data::Discovery,
    /// The parts found for the selected project since the last refresh.
    discovered: std::collections::HashSet<data::Part>,
    /// The part being found. It runs on after its page is left, so only
    /// that page shows it loading.
    discovering: Option<data::Part>,
    discovery_task: Option<Task<()>>,
    selected_project: String,
    provider_scope: String,
    mcp_filter: String,
    fields: HashMap<&'static str, Entity<Input>>,
    connections: pages::ConnectionsState,
    skill_preview: Option<std::path::PathBuf>,
    skill_preview_text: Option<Result<std::sync::Arc<skill_document::DocumentData>, String>>,
    skill_preview_generation: u64,
    skill_preview_task: Option<Task<()>>,
    skill_documents: HashMap<(std::path::PathBuf, bool), Entity<skill_document::SkillDocument>>,
    skill_source_paths: std::collections::HashSet<std::path::PathBuf>,
    skill_surface: AnchorSlot,
    skill_filter: Entity<Input>,
    skill_query: String,
    /// The query, the `skills_found` count and the matches last filtered.
    skill_matches: RefCell<Option<(String, u64, Vec<usize>)>>,
    accent_custom: Entity<Input>,
    accent_custom_open: bool,
    accent_anchor: AnchorSlot,
    /// The chat background last checked and whether its file was there.
    chat_background_file: RefCell<Option<(String, bool)>>,
    mobile: pages::MobileState,
    _subscriptions: Vec<Subscription>,
}
impl EventEmitter<SettingsEvent> for SettingsView {}

/// How long the row or group search lands on stays highlighted.
const REVEAL_FLASH: Duration = Duration::from_millis(1800);

/// The row or group search just landed on.
struct Reveal {
    setting: &'static str,
    /// Still to be scrolled into view, once it has been laid out.
    scroll: bool,
    _clear: Task<()>,
}
impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SettingsView {
    pub(crate) fn new(
        section: Section,
        prefs: Preferences,
        ctx: SettingsContext,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(center) = crate::accounts::ui(cx) {
            center.update(cx, |center, _| center.hide_emails());
        }
        let search = cx.new(|cx| {
            let mut input = Input::field("Search settings", "Search settings", content(0.35), cx);
            input.set_font_size(14.);
            input
        });
        let keybinding_filter = cx.new(|cx| {
            let mut input = Input::field("Filter keybindings", "Filter", content(0.35), cx);
            input.set_font_size(12.);
            input
        });
        let accent_custom = cx.new(|cx| {
            let mut input = Input::field("Custom accent color", "#4da3f5", content(0.35), cx);
            input.set_font_size(12.);
            input
        });
        let skill_filter = cx.new(|cx| {
            let mut input = Input::field("Filter skills", "Filter", content(0.35), cx);
            input.set_font_size(12.);
            input
        });
        let select_filter = cx.new(|cx| {
            let mut input = Input::field("Filter options", "Search", content(0.35), cx);
            input.set_font_size(12.);
            input
        });
        let mut subscriptions = vec![
            cx.subscribe(&select_filter, |this, input, _: &input::Changed, cx| {
                this.select_query = input.read(cx).text().to_string();
                this.select_active = 0;
                this.select_scroll.scroll_to_item(0);
                cx.notify();
            }),
            cx.subscribe(&skill_filter, |this, input, _: &input::Changed, cx| {
                this.skill_query = input.read(cx).text().to_string();
                cx.notify();
            }),
            cx.subscribe(&search, |this, input, _: &input::Changed, cx| {
                this.search_query = input.read(cx).text().to_string();
                this.search_active = 0;
                cx.notify();
            }),
            cx.subscribe(&search, |this, _, _: &input::Submitted, cx| {
                let results = this.search_results(cx.compositor_name());
                if let Some(result) = results.get(this.search_active).cloned() {
                    this.go(result, cx);
                }
            }),
            cx.subscribe(&keybinding_filter, |this, input, _: &input::Changed, cx| {
                this.keybinding_query = input.read(cx).text().to_string();
                cx.notify();
            }),
            cx.subscribe(&accent_custom, |this, input, _: &input::Changed, cx| {
                if let Some(color) = crate::theme::parse_hex(input.read(cx).text()) {
                    this.update(cx, |p| p.accent_color = Some(format!("#{color:06x}")));
                }
            }),
        ];
        if let Some(center) = crate::accounts::ui(cx) {
            subscriptions.push(cx.observe(&center, |_, _, cx| cx.notify()));
        }
        subscriptions.push(cx.on_release(|this, cx| this.connections.cancel_job(cx)));
        let recorder = cx.weak_entity();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            let _ = recorder.update(cx, |this, cx| {
                if this.recording.is_some() && this.recorder_focus.is_focused(window) {
                    this.record_key(&event.keystroke, cx);
                    if this.recording.is_none() {
                        window.focus(&this.focus, cx);
                    }
                }
            });
        }));
        let selected_project = ctx.cwd.clone();
        let mut this = Self {
            section,
            prefs,
            notification_state: notification_preferences::State::default(),
            ctx,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            reveal: None,
            targets: Default::default(),
            slider_tracks: Default::default(),
            slider_drag: None,
            select_open: None,
            select_active: 0,
            select_focus: cx.focus_handle(),
            select_filter,
            select_query: String::new(),
            select_scroll: ScrollHandle::new(),
            select_anchors: Default::default(),
            search,
            search_query: String::new(),
            search_results: Default::default(),
            search_active: 0,
            search_anchor: AnchorSlot::default(),
            search_in_nav: true,
            providers_poll: None,
            keybinding_filter,
            keybinding_query: String::new(),
            recording: None,
            recording_preview: String::new(),
            recorder_focus: cx.focus_handle(),
            recording_error: None,
            management: None,
            management_generation: 0,
            binary_anchors: RefCell::default(),
            mcp_show_all: false,
            mcp_remove_scopes: HashMap::new(),
            mcp_busy: false,
            mcp_health: None,
            mcp_health_cache: None,
            discovery: data::Discovery::default(),
            discovered: Default::default(),
            discovering: None,
            discovery_task: None,
            selected_project,
            provider_scope: "global".into(),
            mcp_filter: "all".into(),
            fields: HashMap::new(),
            connections: pages::ConnectionsState::default(),
            skill_preview: None,
            skill_preview_text: None,
            skill_preview_generation: 0,
            skill_preview_task: None,
            skill_documents: HashMap::new(),
            skill_source_paths: std::collections::HashSet::new(),
            skill_surface: AnchorSlot::default(),
            skill_filter,
            skill_query: String::new(),
            skill_matches: RefCell::default(),
            accent_custom,
            accent_custom_open: false,
            accent_anchor: AnchorSlot::default(),
            chat_background_file: RefCell::default(),
            mobile: pages::MobileState::default(),
            _subscriptions: subscriptions,
        };
        this.load_providers(cx);
        this.sync_account_display(cx);
        this.enter_page(cx);
        if this.prefs.notifications {
            this.probe_notification_permission(false, cx);
        }
        this.notification_deadline(cx);
        this
    }
    /// Find everything again: after a project change, an edit, or a click
    /// on Refresh. Pages not on show find theirs when they next show.
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load_providers(cx);
        self.discovered.clear();
        self.discovering = None;
        self.discovery_task = None;
        self.mcp_health = None;
        self.mcp_health_cache = None;
        self.chat_background_file.take();
        self.discover_page(cx);
        cx.notify();
    }
    fn load_providers(&mut self, cx: &mut Context<Self>) {
        if self.section == Section::Providers
            && let Some(center) = crate::accounts::get(cx)
        {
            center.update(cx, |center, cx| {
                for kind in monocode_core::accounts::providers() {
                    center.load_provider(kind, true, cx);
                }
            });
        }
    }
    /// Whether the page on show waits for what it lists.
    pub(super) fn discovery_loading(&self) -> bool {
        self.discovering.is_some() && self.discovering == data::Part::of(self.section)
    }
    /// Find what the page on show lists, unless it has been found already.
    pub(super) fn discover_page(&mut self, cx: &mut Context<Self>) {
        let Some(part) = data::Part::of(self.section) else {
            return;
        };
        if self.discovered.contains(&part) || self.discovering == Some(part) {
            return;
        }
        let cwd = self.selected_project.clone();
        let accounts = crate::accounts::mcp_accounts(cx, &cwd);
        self.discovering = Some(part);
        let work = cx
            .background_executor()
            .spawn(async move { data::discover(&cwd, part, &accounts) });
        self.discovery_task = Some(cx.spawn(async move |this, cx| {
            let found = work.await;
            let _ = this.update(cx, |this, cx| {
                this.discovery.store(found);
                this.discovered.insert(part);
                this.discovering = None;
                match part {
                    data::Part::Skills => this.skill_documents.clear(),
                    data::Part::Mcp => this.mcp_health(cx),
                    _ => {}
                }
                cx.notify();
            });
        }));
    }
    pub(crate) fn set_context(&mut self, ctx: SettingsContext, cx: &mut Context<Self>) {
        if self.ctx != ctx {
            let remote_changed = match (&self.ctx.remote, &ctx.remote) {
                (Some(a), Some(b)) => !std::sync::Arc::ptr_eq(a, b),
                (None, None) => false,
                _ => true,
            };
            self.ctx = ctx;
            self.mobile_context_changed(cx);
            if remote_changed {
                self.reset_connections(cx);
                self.watch_connections(cx);
            }
            cx.notify();
        }
    }
    #[cfg(test)]
    pub(crate) fn context(&self) -> &SettingsContext {
        &self.ctx
    }
    #[cfg(test)]
    pub(crate) fn search_text_size(&self, cx: &App) -> f32 {
        self.search.read(cx).text_size()
    }
    pub(crate) fn mobile_status(&self) -> Option<monocode_core::mobile::Status> {
        self.ctx.mobile.clone()
    }
    pub(crate) fn set_preferences(&mut self, prefs: &Preferences, cx: &mut Context<Self>) {
        if &self.prefs != prefs {
            self.prefs = prefs.clone();
            self.sync_account_display(cx);
            self.notification_deadline(cx);
            cx.notify();
        }
    }
    pub(crate) fn select_section(&mut self, section: Section, cx: &mut Context<Self>) {
        if self.section != section {
            if let Some(center) = crate::accounts::ui(cx) {
                center.update(cx, |center, _| center.hide_emails());
            }
            // A form waiting on its job stays, hidden, until the job ends;
            // one left on another page waits there to show its error.
            if self
                .management
                .as_ref()
                .is_some_and(|e| e.section == self.section && !e.busy)
            {
                self.management = None;
                self.management_generation += 1;
            }
            self.leave_page(cx);
            self.section = section;
            self.enter_page(cx);
            self.select_open = None;
            self.recording = None;
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
            cx.notify();
        }
    }
    /// Consume Escape at the innermost Settings surface before the shell closes Settings.
    pub(crate) fn dismiss_transient(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.dismiss_notification_transient(window, cx) {
            return true;
        }
        if self.dismiss_mobile(cx) {
            return true;
        }
        if self.dismiss_connections(cx) {
            return true;
        }
        if self.recording.take().is_some() {
            self.recording_preview.clear();
            window.focus(&self.focus, cx);
            cx.notify();
            return true;
        }
        if self.select_open.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
            return true;
        }
        if !self.search_query.is_empty() {
            self.search_query.clear();
            self.search
                .update(cx, |i, cx| i.set_text(String::new(), cx));
            window.focus(&self.focus, cx);
            cx.notify();
            return true;
        }
        if self
            .management
            .as_ref()
            .is_some_and(|e| e.section == self.section)
        {
            self.close_management(window, cx);
            return true;
        }
        if self.skill_preview.take().is_some() {
            window.focus(&self.skill_filter.read(cx).focus_handle(cx), cx);
            cx.notify();
            return true;
        }
        false
    }
    /// Change preferences and tell the shell to keep them.
    fn update(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Preferences)) {
        change(&mut self.prefs);
        self.notification_deadline(cx);
        cx.emit(SettingsEvent::Changed(Box::new(self.prefs.clone())));
        cx.notify();
    }
    fn restore_defaults(&mut self, cx: &mut Context<Self>) {
        self.accent_custom_open = false;
        self.update(cx, |p| p.restore_appearance());
        // onInsetLayout(INSET_LAYOUT_DEFAULT): React's default is the classic layout.
        cx.emit(SettingsEvent::NewLayout(false));
    }
    /// Jump to a search result, on this page or another.
    fn go(&mut self, result: model::SearchResult, cx: &mut Context<Self>) {
        if result.section != self.section {
            self.select_section(result.section, cx);
            cx.emit(SettingsEvent::Section(result.section));
        }
        self.reveal = result.setting.map(|setting| Reveal {
            setting,
            scroll: true,
            _clear: cx.spawn(async move |this, cx| {
                cx.background_executor().timer(REVEAL_FLASH).await;
                let _ = this.update(cx, |this, cx| {
                    this.reveal = None;
                    cx.notify();
                });
            }),
        });
        self.search_query.clear();
        self.search
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        cx.notify();
    }
    /// Centre the revealed row in the page once it has been laid out.
    fn scroll_to_revealed(&mut self) {
        let Some(reveal) = self.reveal.as_mut().filter(|reveal| reveal.scroll) else {
            return;
        };
        reveal.scroll = false;
        let target = self
            .targets
            .borrow()
            .get(reveal.setting)
            .and_then(|s| s.get());
        let viewport = self.scroll.bounds();
        let Some(target) = target else {
            return;
        };
        let offset = self.scroll.offset();
        let delta = target.center().y - viewport.center().y;
        let max = self.scroll.max_offset().y;
        let y = (offset.y - delta).clamp(-max, px(0.));
        self.scroll.set_offset(gpui::point(offset.x, y));
    }

    /// The breadcrumb and Restore defaults: in the inset title bar, or the
    /// page's own 40px header row in the classic layout. Search joins them
    /// only while the settings nav, its usual home, is collapsed.
    pub(crate) fn header(
        &mut self,
        in_title_bar: bool,
        with_search: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let search = with_search.then(|| self.search_field(false, cx));
        div()
            .id("settings-header")
            .debug_selector(|| "settings-header".into())
            .h_full()
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .child(
                crate::ui::titlebar_drag_area()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(13.))
                    .map(|d| {
                        if in_title_bar {
                            d.pr_3().pl_1()
                        } else {
                            d.px_3()
                        }
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(content(0.45))
                            .child("Settings"),
                    )
                    .child(div().flex_shrink_0().text_color(content(0.25)).child("/"))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(content(1.))
                            .child(self.section.label()),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .map(|d| if in_title_bar { d.pr_4() } else { d.pr_2() })
                    .when(self.section == Section::Appearance, |d| {
                        d.child(
                            div()
                                .id("restore-defaults")
                                .role(Role::Button)
                                .aria_label("Restore defaults")
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(6.))
                                .rounded_md()
                                .px_2()
                                .py_1()
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .text_color(content(0.5))
                                .cursor_pointer()
                                .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                                .child(
                                    icon("rotate-ccw", 14.)
                                        .text_color(gpui::transparent_black())
                                        .map(|i| i.text_color(content(0.5))),
                                )
                                .child("Restore defaults")
                                .on_click(cx.listener(|this, _, _, cx| this.restore_defaults(cx))),
                        )
                    })
                    .children(search),
            )
            .into_any_element()
    }

    /// Moves the highlighted search result; false while no results show.
    fn step_search(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if self.search_query.trim().is_empty() {
            return false;
        }
        let count = self.search_results(cx.compositor_name()).len();
        let last = count.saturating_sub(1);
        self.search_active = self.search_active.saturating_add_signed(delta).min(last);
        cx.notify();
        true
    }

    fn search_results(&self, compositor: &str) -> Vec<model::SearchResult> {
        let mut cache = self.search_results.borrow_mut();
        if cache.0 != self.search_query {
            *cache = (
                self.search_query.clone(),
                model::search(&self.search_query, compositor),
            );
        }
        cache.1.clone()
    }

    #[cfg(test)]
    pub(crate) fn search_state(&self) -> (String, usize) {
        (self.search_query.clone(), self.search_active)
    }

    /// The search sits atop the nav, or in the header while the nav is
    /// collapsed; its text follows the nav rows' size.
    pub(crate) fn set_search_in_nav(&mut self, in_nav: bool, cx: &mut Context<Self>) {
        if self.search_in_nav != in_nav {
            self.search_in_nav = in_nav;
            self.search.update(cx, |i, cx| {
                i.set_font_size(if in_nav { 14. } else { 12. });
                cx.notify();
            });
        }
    }

    /// The settings search: atop the settings nav, or in the header while
    /// the nav is collapsed.
    pub(crate) fn search_field(&self, in_nav: bool, cx: &mut Context<Self>) -> AnyElement {
        let results = self.search_results(cx.compositor_name());
        let open = !self.search_query.trim().is_empty();
        let weak = cx.weak_entity();
        div()
            .id("settings-search")
            .debug_selector(|| "settings-search".into())
            .relative()
            .flex_shrink_0()
            .when(in_nav, |d| d.w_full())
            .child(self.search_anchor.probe())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(content(0.1))
                    .px_2()
                    // In the nav it lines up with its rows; the
                    // border takes one pixel of their inset.
                    .map(|d| {
                        if in_nav {
                            d.w_full().h(px(30.)).pl(px(7.))
                        } else {
                            d.w(px(192.)).h(px(28.))
                        }
                    })
                    .child(
                        icon("search-01", if in_nav { 16. } else { 14. })
                            .flex_shrink_0()
                            .text_color(content(0.45)),
                    )
                    .child(div().min_w_0().flex_1().child(self.search.clone()))
                    .when(!self.search_query.is_empty(), |d| {
                        d.child(
                            div()
                                .id("clear-settings-search")
                                .role(Role::Button)
                                .aria_label("Clear settings search")
                                .size_4()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_sm()
                                .cursor_pointer()
                                .child(icon("x", 12.).text_color(content(0.45)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.search
                                        .update(cx, |i, cx| i.set_text(String::new(), cx));
                                    this.search_query.clear();
                                    window.focus(&this.search.focus_handle(cx), cx);
                                    cx.notify();
                                })),
                        )
                    }),
            )
            // The field binds up/down to its own cursor
            // actions, which run before key listeners, so
            // the results take them first.
            .capture_action(cx.listener(|this, _: &input::Up, _, cx| {
                if this.step_search(-1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &input::Down, _, cx| {
                if this.step_search(1, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.search_query.trim().is_empty() {
                    return;
                }
                if event.keystroke.key == "escape" {
                    this.search_query.clear();
                    this.search
                        .update(cx, |i, cx| i.set_text(String::new(), cx));
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .when(open, |d| {
                let active = self.search_active;
                d.child(
                    popover(
                        "settings-search-results",
                        Anchor::Slot(self.search_anchor.clone()),
                    )
                    .side(Side::Bottom)
                    .align(if in_nav { Align::Start } else { Align::End })
                    .width(300.)
                    .max_height(320.)
                    .padding(4.)
                    .on_dismiss(move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.search_query.clear();
                            this.search
                                .update(cx, |i, cx| i.set_text(String::new(), cx));
                            cx.notify();
                        });
                    })
                    .child(
                        div()
                            .id("settings-search-list")
                            .role(Role::ListBox)
                            .aria_label("Settings search results")
                            .flex()
                            .flex_col()
                            .when(results.is_empty(), |d| {
                                d.child(
                                    div()
                                        .px_2()
                                        .py(px(6.))
                                        .text_size(px(12.))
                                        .line_height(px(16.))
                                        .text_color(content(0.45))
                                        .child("No matching settings"),
                                )
                            })
                            .children(results.into_iter().enumerate().map(|(ix, result)| {
                                let tag = if result.setting.is_some() {
                                    result.section.label()
                                } else {
                                    "Page"
                                };
                                let label = result.label;
                                div()
                                    .id(("settings-result", ix))
                                    .debug_selector(move || format!("settings-result-{ix}"))
                                    .role(Role::ListBoxOption)
                                    .aria_label(label)
                                    .aria_selected(ix == active)
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .rounded_lg()
                                    .px_2()
                                    .py(px(6.))
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .text_color(content(1.))
                                    .cursor_pointer()
                                    .map(|d| {
                                        if ix == active {
                                            d.bg(content(0.1))
                                        } else {
                                            d.hover(|s| s.bg(content(0.05)))
                                        }
                                    })
                                    .child(div().min_w_0().flex_1().truncate().child(label))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(content(0.4))
                                            .child(tag),
                                    )
                                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                                        if this.search_active != ix {
                                            this.search_active = ix;
                                            cx.notify();
                                        }
                                    }))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.go(result.clone(), cx)
                                    }))
                            })),
                    ),
                )
            })
            .into_any_element()
    }
}

/// SettingsNav: the rail body while Settings is open. The search heads it,
/// the pages scroll beneath, and Back to app sits at the bottom.
pub(crate) fn nav(
    section: Section,
    search: AnyElement,
    select: impl Fn(Section, &mut Window, &mut App) + Clone + 'static,
    back: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let row = |id: SharedString, label: &'static str, path: &'static str, active: bool| {
        div()
            .id(id.clone())
            .debug_selector(move || id.to_string())
            .role(Role::Button)
            .aria_label(label)
            .aria_selected(active)
            .w_full()
            .flex()
            .items_center()
            .gap_2()
            .rounded_md()
            .px_2()
            .py(px(6.))
            .cursor_pointer()
            .map(|d| {
                if active {
                    d.bg(content(0.1)).text_color(content(1.))
                } else {
                    d.text_color(content(0.5))
                        .hover(|s| s.bg(content(0.05)).text_color(content(1.)))
                }
            })
            .child(
                gpui::svg()
                    .path(path)
                    .size(px(16.))
                    .flex_shrink_0()
                    .opacity(0.7)
                    .text_color(if active { content(1.) } else { content(0.5) }),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(px(14.))
                    .line_height(px(17.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(label),
            )
    };
    div()
        .id("settings-nav")
        .debug_selector(|| "settings-nav".into())
        .role(Role::Navigation)
        .aria_label("Settings")
        .size_full()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .px_2()
                .pt_2()
                .pb_2()
                .child(search),
        )
        .child(
            div()
                .id("settings-nav-scroll")
                .min_h_0()
                .flex_1()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_5()
                .px_2()
                .pt_2()
                .pb_3()
                .children(model::GROUPS.iter().map(|(group, sections)| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_px()
                        .child(
                            div()
                                .px_2()
                                .pb_1()
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(content(0.35))
                                .child(*group),
                        )
                        .children(sections.iter().map(|&item| {
                            let select = select.clone();
                            row(
                                format!("settings-nav-{}", item.id()).into(),
                                item.label(),
                                item.icon(),
                                item == section,
                            )
                            .on_click(move |_, window, cx| select(item, window, cx))
                        }))
                }))
                .into_any_element(),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .items_start()
                .px_2()
                .pt_1()
                .pb_2()
                .child(
                    div()
                        .id("settings-nav-back")
                        .debug_selector(|| "settings-nav-back".into())
                        .group("settings-nav-back")
                        .role(Role::Button)
                        .aria_label("Back to app")
                        .flex()
                        .items_center()
                        // The nav rows' inset, icon column and gap, so the
                        // chevron and label line up with theirs.
                        .gap_2()
                        .h(px(30.))
                        .px_2()
                        .rounded_full()
                        .text_color(content(0.35))
                        .cursor_pointer()
                        .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
                        .child(
                            div()
                                .size(px(16.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    icon("chevron-left", 14.)
                                        .text_color(content(0.35))
                                        .group_hover("settings-nav-back", |s| {
                                            s.text_color(content(1.))
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .pr_1()
                                .text_size(px(13.))
                                .line_height(px(16.))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .child("Back to app"),
                        )
                        .on_click(move |_, window, cx| back(window, cx)),
                ),
        )
        .into_any_element()
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.reveal.as_ref().is_some_and(|reveal| reveal.scroll) {
            let weak = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.scroll_to_revealed();
                    cx.notify();
                });
            });
        }
        self.notification_window_state(window, cx);
        self.connections_window_state(window, cx);
        let page = self.page(window, cx);
        let width = self.scroll.bounds().size.width.as_f32();
        let narrow = width.is_finite() && width > 0. && width < 560.;
        div()
            .id("settings-view")
            .debug_selector(|| "settings-view".into())
            .role(Role::Region)
            .aria_label("Settings")
            .track_focus(if self.recording.is_some() {
                &self.recorder_focus
            } else {
                &self.focus
            })
            .key_context("SettingsView")
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .text_color(content(1.))
            .child(slider::drag_watch(cx.weak_entity(), Self::drag_slider))
            .children(if self.section == Section::Skills {
                page
            } else {
                vec![
                    div()
                        .id("settings-scroll")
                        .min_h_0()
                        .flex_1()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .child(
                            div()
                                .mx_auto()
                                .w_full()
                                .max_w(px(1024.))
                                .map(|d| {
                                    if narrow {
                                        d.px_5().pt_6().pb_16()
                                    } else {
                                        d.px_8().pt_8().pb_16()
                                    }
                                })
                                .child(widgets::page_header(
                                    self.section.label(),
                                    self.section.description(),
                                ))
                                .children(page),
                        )
                        .into_any_element(),
                ]
            })
            .children(self.management_overlay(window, cx))
            .children(self.notification_overlay(cx))
    }
}
