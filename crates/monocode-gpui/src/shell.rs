mod accounts;
mod actions;
mod app_commands;
mod app_views;
mod archive_undo;
mod automation_runs;
mod classic_surfaces;
mod github_star;
mod idle_agents;
#[cfg(test)]
mod image_lightbox_tests;
mod interrupted_turns;
mod layout;
mod layout_mode;
mod live_agents;
mod mobile_host;
pub(crate) mod monos;
pub(crate) mod new_chat_choice;
#[cfg(test)]
mod new_chat_choice_tests;
mod notifications;
mod orchestration;
mod overlays;
mod panes;
mod project_picker;
mod project_removal;
mod project_settings;
mod quick_composer;
mod quick_open;
mod remote_projects;
mod remote_sessions;
#[cfg(test)]
pub(crate) mod scratch_dir;
mod search;
mod session_loading;
mod session_shortcuts;
mod settings;
mod shortcuts;
mod sidebar;
mod sync;
mod tabs;
mod terminals;
use crate::ui::AnchorSlot;

use crate::ui::{DismissMenu, client_controls_width, corner_controls_width, titlebar_drag_area};
use crate::ui::{icon, icon_button, icon_button_enabled};
use monocode_core::util::paths::is_remote_path;
use panes::{DragSource, PaneDrag, PaneTarget};
use sidebar::{
    SessionPreview, classic_sidebar, project_rail, session_folders, session_groups, sidebar_peek,
};
#[cfg(test)]
use tabs::SELECTED_TAB_MIN_WIDTH;
use terminals::Placement;
mod worktrees;

use crate::{
    commands,
    conversation::{Conversation, SessionChanged, Transfer},
    motion::slide::PaneSlide,
    notes::Notes,
    pane_layout::{Edge, SplitDir},
    pickers::{ProjectPicked, ProjectPicker},
    popover::{
        Align, Anchor, Flyout, Menu, MenuAction, MenuEvent, MenuItem, MenuStyle, Side,
        menu_popover, popover,
    },
    resource_pressure::{ResourceMonitor, StopSession},
    right_panel::{PanelEvent, RightPanel},
    schedule::{self, Next, Rule},
    session_mark::{SessionMark, State as MarkState},
    store::{Database, locked},
    terminal::Terminal,
    theme::*,
    usage_footer::UsageFooter,
    workspace::{DockSide, TitleTab, VisitHistory, Workspace},
};
use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, DispatchPhase, Entity, FocusHandle, Focusable,
    KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathPromptOptions,
    Pixels, Point, Role, SharedString, StyleRefinement, Subscription, Window, canvas, div,
    prelude::*, px,
};
use monocode_core::util::paths::basename;
use monocode_core::{provider::Kind, store::Session};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

pub(crate) use crate::commands::actions::*;

#[derive(Clone, Copy, Debug)]
enum ChromeKind {
    Sidebar,
    Projects,
    Tabs,
}
struct Chrome {
    owner: gpui::WeakEntity<Shell>,
    kind: ChromeKind,
    #[cfg(test)]
    renders: usize,
}
impl Render for Chrome {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let kind = self.kind;
        self.owner
            .update(cx, |shell, cx| match kind {
                ChromeKind::Sidebar => {
                    let sidebar = shell.sidebar(cx);
                    let now = crate::motion::now(cx);
                    if shell.spaces_nudging(now)
                        || shell.sidebar.classic_tabs_animating(now)
                        || shell.rails_moving(now)
                    {
                        window.request_animation_frame();
                    }
                    sidebar
                }
                ChromeKind::Tabs => shell.tabs(window, cx),
                ChromeKind::Projects => {
                    let rail = shell.project_rail(cx);
                    if shell.project_rail_animating(crate::motion::now(cx)) {
                        window.request_animation_frame();
                    }
                    rail
                }
            })
            .unwrap_or_else(|error| {
                log::warn!("{kind:?} chrome rendered without its shell: {error}");
                div().into_any()
            })
    }
}

/// The workspace's own keys; the command table binds the rest.
pub(crate) fn bind_keys(cx: &mut App) {
    session_groups::bind(cx);
    session_folders::bind(cx);
    let context = Some("Workspace");
    let modifier = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    cx.bind_keys([
        // Text fields take Undo first; it reaches the shell only when they pass.
        KeyBinding::new(&format!("{modifier}-z"), crate::input::Undo, context),
        KeyBinding::new("escape", DismissMenu, context),
        KeyBinding::new("tab", FocusNext, context),
        KeyBinding::new("shift-tab", FocusPrevious, context),
    ]);
    crate::commands::bind(crate::commands::Scope::Workspace, cx);
}

/// The next or previous item, wrapping; from outside the list, the first or
/// last.
fn adjacent<T: PartialEq + Clone>(items: &[T], current: Option<&T>, step: isize) -> Option<T> {
    if items.is_empty() {
        return None;
    }
    let len = items.len() as isize;
    match current.and_then(|c| items.iter().position(|item| item == c)) {
        Some(ix) => Some(items[(ix as isize + step.signum()).rem_euclid(len) as usize].clone()),
        None if step < 0 => items.last().cloned(),
        None => items.first().cloned(),
    }
}

#[derive(Clone, PartialEq)]
pub(crate) enum MenuTarget {
    Tab(i64),
    MonoTab(String),
    SearchTab,
    AppTab(app_views::AppView),
    Session(i64),
    Folder(String),
    /// The sidebar project header's menu.
    Header,
    /// The original project rail's local or remote folder menu.
    ProjectRailAdd,
    CompactProjectPicker,
    ProjectRailGroup(String),
    SessionFilter,
    SidebarOptions,
    /// A project's actions; `rail` adds the project rail's grouping and pinning.
    Project {
        path: String,
        rail: bool,
    },
    /// The dock's Move Terminal menu.
    TerminalDock,
    /// A dock terminal tab's context menu.
    TerminalTab(usize),
    /// The footer chip's list of terminals running a process.
    RunningTerminals,
    /// The footer Actions button's list of saved commands.
    Actions,
    /// The title strip's new-tab button, when terminals open in the title bar.
    NewTab,
}
pub(crate) struct ShellMenu {
    pub(crate) target: MenuTarget,
    anchor: Anchor,
    menu: Entity<Menu>,
    side: Option<Side>,
    align: Option<Align>,
    gap: Option<f32>,
    _events: Vec<Subscription>,
}
/// What a target's menu holds and where its popover opens.
struct MenuSpec {
    label: SharedString,
    items: Vec<MenuItem>,
    width: f32,
    style: MenuStyle,
    side: Option<Side>,
    align: Option<Align>,
    gap: Option<f32>,
}
impl MenuSpec {
    fn new(label: SharedString, items: Vec<MenuItem>, width: f32, style: MenuStyle) -> Self {
        Self {
            label,
            items,
            width,
            style,
            side: None,
            align: None,
            gap: None,
        }
    }
    /// Footer menus open upward, flush with their button's end.
    fn above(self) -> Self {
        Self {
            side: Some(Side::Top),
            align: Some(Align::End),
            ..self
        }
    }
    fn beside(self) -> Self {
        Self {
            side: Some(Side::Right),
            ..self
        }
    }
}
/// The gap the traffic lights take in the title bar (78px, or 10px where the
/// window has none, as in macOS fullscreen).
const TRAFFIC_LIGHTS: f32 = if cfg!(target_os = "macos") { 78. } else { 10. };
const NO_TRAFFIC_LIGHTS: f32 = 10.;
const CORNER_TABS_LEAD: f32 = 7.;
const CORNER_CONTROL_GAP: f32 = 4.;
const CORNER_BUTTONS_WIDTH: f32 = 48. + 2. * CORNER_CONTROL_GAP;
/// Something the user resizes by dragging its edge.
#[derive(Clone, PartialEq)]
enum ResizeTarget {
    Sidebar,
    Projects,
    RightPanel,
    Dock(String),
    Sash {
        tab: i64,
        path: Vec<usize>,
        index: usize,
    },
}
/// Per-session remembered focus between the chat composer and the docked terminal (`#1237`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionFocus {
    Composer,
    Terminal,
}

/// Below this a chat column stops being comfortable to read.
const MIN_CHAT_WIDTH: f32 = 420.;

pub(crate) struct Shell {
    monos: Option<Entity<crate::monos::Monos>>,
    quick_open: Option<quick_open::Open>,
    project_picker: Option<project_picker::Open>,
    image_lightbox: Option<(Entity<crate::image_lightbox::ImageLightbox>, Subscription)>,
    link_menus: Entity<crate::link_menu::LinkMenus>,
    app_bridge: Option<monocode_core::mono::bridge::Server>,
    mobile: mobile_host::Mobile,
    app_ledger: monocode_core::app_access::ledger::Ledger,
    usage_footer: Entity<UsageFooter>,
    /// The footer's high-usage chip and its running-work dialog.
    resources: Entity<ResourceMonitor>,
    sidebar_frame: Entity<Chrome>,
    projects_frame: Entity<Chrome>,
    project_resize: Option<(Pixels, f32)>,
    classic_sidebar_tab: classic_sidebar::ClassicSidebarTab,
    sidebar: sidebar::Sidebar,
    sidebar_slide: Option<PaneSlide>,
    sidebar_fraction: f32,
    /// Settings' own nav collapse, apart from the project sidebar's saved
    /// state; every visit to Settings starts with it open.
    settings_nav_visible: bool,
    /// The collapsed inset sidebar peeking out over the workspace.
    sidebar_peek: Option<sidebar_peek::SidebarPeek>,
    peek_animating: bool,
    peek_toggle_bounds: AnchorSlot,
    /// Fullscreen hides the native traffic lights, so the title bar takes their
    /// room back.
    fullscreen: bool,
    /// `corner_controls_width` as of this render, for the corner's layout.
    window_controls: f32,
    /// The narrowest right panel whose header holds the corner's tools
    /// beside client-drawn window controls.
    right_panel_min: f32,
    /// What the window's other columns took as of this render: the card's
    /// inset, the project rail and the session sidebar.
    right_panel_beside: f32,
    #[cfg(target_os = "linux")]
    client_decorations: bool,
    tabs_frame: Entity<Chrome>,
    tabs: tabs::Tabs,
    store: Database,
    remote: Arc<monocode_core::remote::Connections>,
    /// Project appearances; the workspace carries them only to be saved.
    appearances: Entity<crate::appearances::Appearances>,
    remote_project_picker: Option<remote_projects::Open>,
    remote_refreshing: bool,
    remote_poll_job: schedule::JobId,
    remote_poll_active: bool,
    #[cfg(test)]
    remote_poll_ticks: usize,
    sessions: session_loading::SessionRegistry,
    history_clock: u64,
    live_agents_expanded: bool,
    /// Repaints the live agents card when one of its elapsed times changes.
    live_tick: Option<schedule::JobId>,
    /// Milliseconds until the next elapsed label in the live agents card changes.
    live_next_change: u64,
    notification_state: notifications::State,
    github_star: github_star::State,
    quick: crate::quick_composer::Controller,
    archiving: HashSet<i64>,
    archive_shortcut_held: bool,
    archive_undo: Option<archive_undo::ArchiveUndo>,
    /// Editors offered by a project's "Open in editor"; `None` while scanning.
    external_editors: Option<Vec<monocode_core::external_editor::ExternalEditor>>,
    groups: HashMap<String, monocode_core::session_groups::Groups>,
    reminders: Vec<monocode_core::store::Reminder>,
    renaming: Option<session_groups::Renaming>,
    link_dialog: Option<session_groups::LinkDialog>,
    action_dialog: Option<actions::ActionDialog>,
    actions_anchor: AnchorSlot,
    /// The dock terminal each action last ran in, by project and action id.
    action_terminals: HashMap<(String, String), gpui::WeakEntity<Terminal>>,
    deleting: HashSet<i64>,
    selected_sessions: HashSet<i64>,
    selection_anchor: Option<i64>,
    context_selection: bool,
    sidebar_target: Option<session_groups::RenameTarget>,
    sidebar_drop: Option<session_groups::ListDrop>,
    drop_targets: Option<session_groups::DropTargets>,
    folder_drag: Option<session_groups::FolderDrag>,
    folder_picker: Option<session_folders::Open>,
    pending_folder: Option<(i64, AnchorSlot)>,
    notes: Option<Entity<Notes>>,
    /// The sidebar's Notes count; `None` until the store has answered.
    note_count: Option<usize>,
    inbox: Option<Entity<crate::inbox::Inbox>>,
    inbox_connections: Option<Entity<crate::inbox_service::InboxService>>,
    automations: Option<Entity<crate::automations::Automations>>,
    active_app_view: Option<app_views::AppView>,
    app_view_events: Vec<Subscription>,
    automation_state: automation_runs::State,
    settings: Option<Entity<crate::settings::SettingsView>>,
    settings_events: Option<Subscription>,
    settings_nav: Option<Entity<settings::SettingsNav>>,
    app_search: Option<search::Open>,
    saved_search: Option<(String, monocode_core::search::Scope)>,
    order: Vec<i64>,
    pub(crate) workspace: Workspace,
    focus: FocusHandle,
    sidebar_focus: FocusHandle,
    query: String,
    session_preview: Option<SessionPreview>,
    /// A colour blend is waiting for the next frame to step.
    theme_stepping: bool,
    #[cfg(test)]
    probe: sync::Probe,
    shortcuts: Option<shortcuts::Shortcuts>,
    window_active: bool,
    window_glass: Option<bool>,
    /// The project whose colors were last painted; leaving it blends colors.
    theme_project: Option<String>,
    quit_prompted: bool,
    pub(crate) menu: Option<ShellMenu>,
    background_dialog: Option<project_settings::OpenBackground>,
    backgrounds: HashMap<i64, Entity<crate::project_background::ProjectBackground>>,
    global_background: project_settings::GlobalBackground,
    /// The last active chat and whether it drew a background, so arriving
    /// from one without fades the next one in.
    backdrop: Option<(i64, bool)>,
    background_card: AnchorSlot,
    project_anchor: AnchorSlot,
    sidebar_options_anchor: AnchorSlot,
    history: VisitHistory,
    /// User navigation invalidates pending requests that would otherwise
    /// focus a new session in a tab or project the user has already left.
    navigation_revision: u64,
    pending_project_blanks: HashSet<String>,
    new_tab_task: Option<gpui::Task<()>>,
    worktree_focus: HashMap<String, crate::worktree_switcher::WorktreeFocus>,
    worktree_returns: HashMap<(String, String), i64>,
    error: Option<String>,
    resize: Option<(Pixels, f32)>,
    pub(crate) git: Entity<crate::git_status::ProjectGit>,
    pub(crate) right_panel: Option<Entity<RightPanel>>,
    right_resize: Option<(Pixels, f32)>,
    /// Either right-panel handle is hovered; both of its hairlines light up.
    right_resize_hovered: bool,
    right_slide: Option<PaneSlide>,
    reviews: HashMap<i64, Entity<crate::review::ReviewPane>>,
    /// Review panes beside the sessions on screen, as `sync_reviews` last
    /// found them.
    shown_reviews: HashSet<i64>,
    /// A review sliding in or out: its session and pane.
    review_slide: Option<(i64, PaneSlide, Entity<crate::review::ReviewPane>)>,
    /// A session review card's Review, opened beside its pane next frame.
    pending_review: Option<(i64, crate::review::ReviewTab)>,
    pending_composer_focus: Option<i64>,
    session_focus: HashMap<i64, SessionFocus>,
    review_focused: bool,
    review_drag: bool,
    pane_drag: Option<PaneDrag>,
    panes: panes::Panes,
    skip_session_click: bool,
    terminals: terminals::Terminals,
    /// The right panel's drawn width this frame, 0 while it is hidden.
    right_drawn: f32,
    /// Classic: the corner tab opening out and the one folding away.
    corner_reveal: Option<crate::project_tabs::TabReveal>,
    /// The sidebar collapsed itself to make room; it returns with the room.
    sidebar_auto_hidden: bool,
    /// The room the sidebar was last fitted to; a change refits it.
    sidebar_fitted_room: Option<(i32, bool)>,
    viewport_width: f32,
    viewport_height: f32,
    /// Subscriptions that last as long as the window. What belongs to one
    /// terminal or pane is detached instead and goes with its entity.
    observations: Vec<Subscription>,
    generation: Arc<AtomicU64>,
    latest_state: Arc<Mutex<String>>,
    save_debounce: Option<gpui::Task<()>>,
    save_dirty: bool,
    #[cfg(test)]
    save_flushes: usize,
    #[cfg(test)]
    pub(crate) render_passes: usize,
    #[cfg(test)]
    scoped_tab_walks: std::cell::Cell<usize>,
}
impl Shell {
    #[cfg(test)]
    pub(crate) fn new(
        store: Database,
        summaries: Vec<Session>,
        cwd: String,
        saved: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let paths = summaries
            .iter()
            .map(|s| (s.id, s.cwd.clone()))
            .collect::<Vec<_>>();
        let workspace = Workspace::restore(saved.as_deref(), &paths, &cwd);
        let metadata = crate::services::sidebar_metadata(&store, &workspace);
        let services = crate::services::install(&store, &workspace.preferences, None, false, cx);
        Self::new_with_metadata(store, summaries, workspace, metadata, services, window, cx)
    }
    pub(crate) fn new_with_metadata(
        store: Database,
        summaries: Vec<Session>,
        workspace: Workspace,
        sidebar_metadata: monocode_core::store::SessionSidebarMetadata,
        services: crate::services::Services,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let remote = services.remote;
        let remote_poll_job = schedule::every(
            cx,
            std::time::Duration::from_secs(3),
            Rule::Visible,
            |this: &mut Self, tick, cx| {
                #[cfg(test)]
                {
                    this.remote_poll_ticks += 1;
                }
                if !this.needs_remote_poll(cx) {
                    this.remote_poll_active = false;
                    return Next::Idle;
                }
                this.remote_poll_active = true;
                this.remote_poll(tick.visibility.is_visible(), cx);
                Next::Every
            },
        );
        let latest_state = Arc::new(Mutex::new(serde_json::to_string(&workspace).unwrap()));
        let mut workspace = workspace;
        let appearances = crate::appearances::Appearances::install(
            std::mem::take(&mut workspace.project_appearance),
            cx,
        );
        let quit_owner = cx.weak_entity();
        let quit_state = latest_state.clone();
        let quit_store = store.clone();
        // This application-level hook survives the last window/entity being released.
        let app: &mut App = cx;
        app.on_app_quit(move |cx| {
            let snapshot = quit_owner
                .update(cx, |this, cx| {
                    // Typing saves after a short pause; quitting must not wait for it.
                    let views: Vec<_> = this
                        .sessions
                        .live_views()
                        .map(|(_, view)| view.clone())
                        .collect();
                    for view in views {
                        view.update(cx, |view, cx| view.flush_composer_draft(cx));
                    }
                    this.take_dirty_snapshot(cx)
                })
                .ok()
                .flatten();
            let quit_state = quit_state.clone();
            let store = quit_store.clone();
            let queued_writes = store.flush_writes();
            cx.background_executor().spawn(async move {
                queued_writes.await;
                let state = match snapshot {
                    Some(snapshot) => {
                        let Ok(state) = serde_json::to_string(&snapshot) else {
                            return;
                        };
                        *quit_state.lock().unwrap_or_else(|e| e.into_inner()) = state.clone();
                        state
                    }
                    None => quit_state.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                };
                let _ = locked(&store).and_then(|s| s.save_ui_state(&state));
            })
        })
        .detach();
        let owner = cx.weak_entity();
        let sidebar_frame = cx.new(|_| Chrome {
            owner: owner.clone(),
            kind: ChromeKind::Sidebar,
            #[cfg(test)]
            renders: 0,
        });
        let tabs_frame = cx.new(|_| Chrome {
            owner: owner.clone(),
            kind: ChromeKind::Tabs,
            #[cfg(test)]
            renders: 0,
        });
        let projects_frame = cx.new(|_| Chrome {
            owner,
            kind: ChromeKind::Projects,
            #[cfg(test)]
            renders: 0,
        });
        let active_kind = summaries
            .iter()
            .find(|s| Some(s.id) == workspace.active)
            .map(|s| Kind::from_id(&s.provider))
            .unwrap_or(Kind::Codex);
        schedule::every(
            cx,
            std::time::Duration::from_secs(30),
            Rule::Always,
            |this: &mut Self, tick, cx| {
                this.session_tick(tick.visibility.is_visible(), cx);
                Next::Every
            },
        );
        let git_project = workspace.project.clone();
        let git = cx.new(|cx| crate::git_status::ProjectGit::new(git_project, cx));
        let git_observation = cx.observe(&git, |this, _, cx| {
            // The title bar's dot and the panel's tab label follow its stats.
            this.sync_project_rail_git_stats(cx);
            if this.layout_mode().is_classic() {
                this.sidebar_frame.update(cx, |_, cx| cx.notify());
            }
            cx.notify();
        });
        // A real change, such as a discard from the Changes panel: chats in
        // this checkout reread their recorded changes, which drops reverted
        // files from the changes pill and its card.
        let git_changes = cx.subscribe(
            &git,
            |this, git, changed: &crate::git_status::GitChanged, cx| {
                if !(changed.project || changed.status || changed.refs) {
                    return;
                }
                let cwd = git.read(cx).project().to_owned();
                for (_, view) in this.sessions.live_views() {
                    view.update(cx, |view, cx| view.git_changed(&cwd, cx));
                }
            },
        );
        let resources = cx.new(ResourceMonitor::new);
        let resource_observation = cx.observe(&resources, |_, _, cx| cx.notify());
        let resource_stops = cx.subscribe(&resources, |this, _, StopSession(id), cx| {
            if let Some(session) = this.sessions.view(*id) {
                session.update(cx, |session, cx| session.stop_if_busy(cx));
            } else if let Some(m) = this.monos.clone() {
                m.update(cx, |m, cx| m.stop_session(*id, cx));
            }
        });
        let worktree_focus = workspace.worktree_focus.clone();
        let (sessions, groups, reminders) =
            session_loading::SessionRegistry::from_metadata(sidebar_metadata);
        let notification_state = notifications::State::new(&workspace, store.clone(), cx);
        let classic_session_search = classic_sidebar::session_search(cx);
        let classic_search_subscription =
            classic_sidebar::bind_session_search(&classic_session_search, cx);
        let classic_sidebar_tab = workspace
            .classic_sidebar_tabs
            .get(&workspace.project)
            .map(|id| classic_sidebar::ClassicSidebarTab::from_id(id))
            .unwrap_or_default();
        let mut this = Self {
            monos: None,
            quick_open: None,
            project_picker: None,
            image_lightbox: None,
            link_menus: cx.new(|_| crate::link_menu::LinkMenus::default()),
            app_bridge: None,
            mobile: mobile_host::Mobile::default(),
            app_ledger: monocode_core::app_access::ledger::Ledger::new(
                256,
                monocode_core::store::keys::operator_receipt,
            ),
            usage_footer: cx.new(|cx| UsageFooter::new(active_kind, cx)),
            resources,
            sidebar_frame,
            projects_frame,
            project_resize: None,
            classic_sidebar_tab,
            sidebar: sidebar::Sidebar::new(classic_session_search, cx),
            sidebar_slide: None,
            sidebar_fraction: if workspace.sidebar_visible { 1. } else { 0. },
            settings_nav_visible: true,
            sidebar_peek: None,
            peek_animating: false,
            peek_toggle_bounds: AnchorSlot::default(),
            fullscreen: false,
            window_controls: 0.,
            right_panel_min: crate::right_panel::WIDTH_MIN,
            right_panel_beside: 0.,
            #[cfg(target_os = "linux")]
            client_decorations: false,
            tabs_frame,
            tabs: tabs::Tabs::new(),
            store,
            remote,
            remote_project_picker: None,
            remote_refreshing: false,
            remote_poll_job,
            remote_poll_active: true,
            #[cfg(test)]
            remote_poll_ticks: 0,
            sessions,
            history_clock: 0,
            live_agents_expanded: false,
            live_tick: None,
            live_next_change: 1000,
            notification_state,
            github_star: Default::default(),
            quick: Default::default(),
            archiving: HashSet::new(),
            archive_shortcut_held: false,
            archive_undo: None,
            external_editors: None,
            groups,
            reminders,
            renaming: None,
            link_dialog: None,
            action_dialog: None,
            actions_anchor: AnchorSlot::default(),
            action_terminals: HashMap::new(),
            deleting: HashSet::new(),
            selected_sessions: HashSet::new(),
            selection_anchor: None,
            context_selection: false,
            sidebar_target: None,
            sidebar_drop: None,
            drop_targets: None,
            folder_drag: None,
            folder_picker: None,
            pending_folder: None,
            notes: None,
            note_count: None,
            inbox: None,
            inbox_connections: None,
            automations: None,
            active_app_view: None,
            app_view_events: Vec::new(),
            automation_state: Default::default(),
            settings: None,
            settings_events: None,
            settings_nav: None,
            app_search: None,
            saved_search: None,
            order: Vec::new(),
            workspace,
            appearances,
            focus: cx.focus_handle(),
            sidebar_focus: cx.focus_handle(),
            query: String::new(),
            session_preview: None,
            theme_stepping: false,
            #[cfg(test)]
            probe: Default::default(),
            shortcuts: None,
            window_active: false,
            window_glass: None,
            theme_project: None,
            quit_prompted: false,
            menu: None,
            background_dialog: None,
            backgrounds: HashMap::new(),
            global_background: Default::default(),
            backdrop: None,
            background_card: AnchorSlot::default(),
            project_anchor: AnchorSlot::default(),
            sidebar_options_anchor: AnchorSlot::default(),
            history: VisitHistory::default(),
            navigation_revision: 0,
            pending_project_blanks: HashSet::new(),
            new_tab_task: None,
            worktree_focus,
            worktree_returns: HashMap::new(),
            error: None,
            resize: None,
            git,
            right_panel: None,
            right_resize: None,
            right_resize_hovered: false,
            right_slide: None,
            reviews: HashMap::new(),
            shown_reviews: HashSet::new(),
            review_slide: None,
            pending_review: None,
            pending_composer_focus: None,
            session_focus: HashMap::new(),
            review_focused: false,
            review_drag: false,
            pane_drag: None,
            panes: panes::Panes::default(),
            skip_session_click: false,
            sidebar_auto_hidden: false,
            sidebar_fitted_room: None,
            terminals: Default::default(),
            right_drawn: 0.,
            corner_reveal: None,
            viewport_width: 1200.,
            viewport_height: 800.,
            observations: vec![
                git_observation,
                git_changes,
                resource_observation,
                resource_stops,
                classic_search_subscription,
            ],
            generation: Arc::new(AtomicU64::new(0)),
            latest_state,
            save_debounce: None,
            save_dirty: false,
            #[cfg(test)]
            save_flushes: 0,
            #[cfg(test)]
            render_passes: 0,
            #[cfg(test)]
            scoped_tab_walks: std::cell::Cell::new(0),
        };
        if crate::outside::live(cx) {
            this.scan_external_editors(cx);
        }
        this.observe_accounts(cx);
        this.load_note_count(cx);
        this.observe_preferences(cx);
        let mono_owner = cx.weak_entity();
        let mono_active = this
            .workspace
            .scope_focus(&this.tab_scope())
            .and_then(|tab| match tab {
                TitleTab::Mono { id, .. } => Some(id.clone()),
                _ => None,
            });
        let monos = cx.new(|cx| {
            crate::monos::Monos::new(
                this.store.clone(),
                mono_owner,
                this.workspace.preferences.clone(),
                mono_active,
                this.notification_state.region.clone(),
                cx,
            )
        });
        this.observations.push(cx.subscribe(
            &monos,
            |this, _, change: &crate::monos::Changed, cx| {
                match change {
                    crate::monos::Changed::Roster => {
                        this.arm_mobile_watches(cx);
                        this.sync_mono_search(cx);
                        this.update_usage_provider(cx);
                    }
                    crate::monos::Changed::Chat(view) => {
                        this.sync_search_view(view, cx);
                        this.update_usage_provider(cx);
                    }
                    crate::monos::Changed::Label => {}
                }
                this.invalidate_chrome(cx);
                cx.notify();
            },
        ));
        this.observations.push(cx.subscribe(
            &monos,
            |this, _, opened: &crate::monos::TabOpened, cx| {
                this.mono_opened(opened.0.clone(), cx);
            },
        ));
        this.observations.push(cx.subscribe(
            &monos,
            |_, _, request: &crate::monos::ShowDetails, cx| {
                let id = request.0.clone();
                cx.spawn(async move |this, cx| {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this
                            .monos
                            .as_ref()
                            .is_some_and(|m| m.read(cx).is_active(&id))
                        {
                            this.set_right_panel_open(true, window, cx);
                        }
                    });
                })
                .detach();
            },
        ));
        let mut mono_chrome = monos.read(cx).overview_chrome();
        let mut mono_error = monos.read(cx).error().map(str::to_owned);
        let mut mono_session = monos.read(cx).routed_session();
        let mut mono_shown = monos.read(cx).has_active();
        this.observations
            .push(cx.observe(&monos, move |this, monos, cx| {
                let shown = monos.read(cx).has_active();
                if shown != mono_shown {
                    mono_shown = shown;
                    this.sync_git_polling(cx);
                }
                let session = monos.read(cx).routed_session();
                if session != mono_session {
                    mono_session = session;
                    this.update_chat_visibility(cx);
                }
                let chrome = monos.read(cx).overview_chrome();
                if chrome != mono_chrome {
                    mono_chrome = chrome;
                    this.invalidate_chrome(cx);
                    cx.notify();
                }
                let error = monos.read(cx).error();
                if error != mono_error.as_deref() {
                    mono_error = error.map(str::to_owned);
                    cx.notify();
                }
            }));
        this.monos = Some(monos);
        this.bind_notices(cx);
        this.init_app_bridge(cx);
        for summary in summaries {
            if this
                .monos
                .as_ref()
                .is_some_and(|m| m.read(cx).is_mono_session(summary.id))
            {
                continue;
            }
            this.order.push(summary.id);
            this.sessions.register_summary(summary);
        }
        this.restore_usage_continuations(cx);
        this.init_mobile_host(cx);
        if let Some(id) = this.workspace.active {
            this.ensure_session(this.workspace.session_for_pane(id), cx);
            this.record_worktree_session(id, cx);
        }
        if let Some(id) = this.workspace.active {
            this.history.record(id);
        }
        this.reveal_active_tab(cx);
        this.update_chat_visibility(cx);
        this.update_usage_provider(cx);
        this.apply_preferences(None, cx);
        this.poll_reminders(cx);
        this.initialize_automations(cx);
        this.resume_interrupted_turns(cx);
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |this, cx| this.resume_remote_launches(cx));
        })
        .detach();
        if crate::outside::live(cx) && crate::inbox::used_before(&this.store) {
            this.ensure_background_inbox(window, cx);
        }
        if this.workspace.active.is_none() {
            cx.spawn(async move |this, cx| {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.ensure_project_session(window, cx);
                    this.save(cx);
                });
            })
            .detach();
        }
        this.install_window(window, cx);
        this
    }
    fn update_chat_visibility(&mut self, cx: &mut Context<Self>) {
        if let Some(inbox) = &self.inbox {
            let active = self.active_app_view == Some(app_views::AppView::Inbox)
                && self.settings.is_none()
                && !self.search_page();
            inbox.update(cx, |inbox, cx| inbox.set_active(active, cx));
        }
        // Every pane of the active tab is on screen, not just the focused one.
        let mut shown: HashSet<i64> = match self.workspace.active_tab() {
            Some(tab) if !self.workspace_covered(cx) => {
                self.workspace.iter_tab_leaf_ids(tab).collect()
            }
            _ => HashSet::new(),
        };
        // A session opened in the Mono details panel is on screen too. Left
        // out, it was trimmed as inactive and the panel showed it empty.
        if self.mono_active(cx) && self.workspace.right_panel_open && !self.page_open() {
            shown.extend(
                self.monos
                    .as_ref()
                    .and_then(|m| m.read(cx).routed_session()),
            );
        }
        // Hidden tabs keep their prepared image and any in-flight load. Only
        // closing a tab/pane should discard its background.
        let open: HashSet<i64> = self.workspace.iter_open_sessions().collect();
        self.backgrounds.retain(|id, _| open.contains(id));
        for &id in &shown {
            self.ensure_session(id, cx);
            self.history_clock += 1;
            self.sessions.mark_recency(id, self.history_clock);
        }
        let live: Vec<_> = self
            .sessions
            .live_views()
            .map(|(id, view)| (id, view.clone()))
            .collect();
        for (id, view) in live {
            view.update(cx, |v, cx| {
                if shown.contains(&id) {
                    v.load(cx);
                }
                v.set_shown(shown.contains(&id), cx);
                v.transcript()
                    .update(cx, |t, cx| t.visible(shown.contains(&id), cx))
            });
        }
        self.trim_session_histories(&shown, cx);
    }
    fn add(&mut self, summary: Session, cx: &mut Context<Self>) {
        self.workspace.add_project(&summary.cwd);
        self.add_loaded(summary, cx);
    }
    /// Loading history must not turn every session directory into a rail project.
    fn add_loaded(&mut self, summary: Session, cx: &mut Context<Self>) {
        let id = summary.id;
        if self.sessions.is_live(id) {
            return;
        }
        self.sessions.register_summary(summary.clone());
        let appearance = self.appearance(&summary.cwd, cx);
        let worktree = self.sessions.worktree(id).flatten().map(str::to_owned);
        let draft_hint = self.sessions.is_draft(id);
        let composer_draft = self
            .sessions
            .has_composer_draft(id)
            .then(|| {
                locked(&self.store)
                    .and_then(|s| s.composer_draft(id))
                    .ok()
                    .flatten()
            })
            .flatten();
        let usage_limit = self.sessions.usage_limit(id).cloned();
        let view = cx.new(|cx| Conversation::new(summary, self.store.clone(), cx));
        view.update(cx, |view, cx| {
            // Events may arrive before the first asynchronous agent load. Seed
            // the indexed working directory so those events cannot erase it.
            view.restore_worktree(worktree, None, cx);
            view.use_remote_connections(self.remote.clone());
            view.set_draft_hint(draft_hint);
            if let Some(draft) = composer_draft {
                view.restore_composer_draft(draft, cx);
            }
            if let Some(limit) = usage_limit {
                view.seed_usage_limit(limit, cx);
            }
            if let Some(bridge) = &self.app_bridge {
                view.set_app_environment(bridge.environment(id));
            }
            view.set_project_appearance(&appearance, cx);
            view.apply_preferences(&self.workspace.preferences, cx);
        });
        self.wire_session(view, cx);
    }
    pub(super) fn wire_session(&mut self, view: Entity<Conversation>, cx: &mut Context<Self>) {
        let summary = view.read(cx).summary().clone();
        let id = summary.id;
        if self.sessions.is_live(id) {
            return;
        }
        self.sessions.register_summary(summary.clone());
        let marks = session_loading::SessionMarks {
            sidebar: cx.new(|_| SessionMark::new(summary.provider.clone())),
            tab: cx.new(|_| SessionMark::tab(summary.provider.clone())),
        };
        let mut subscriptions = vec![
            cx.subscribe(&view, move |this, _, change: &SessionChanged, cx| {
                this.session_changed(id, *change, cx)
            }),
            cx.subscribe(&view, |this, _, transfer: &Transfer, cx| {
                this.transfer_response(transfer.clone(), cx)
            }),
            cx.subscribe(
                &view,
                move |this, _, event: &crate::conversation::OpenSessionChanges, cx| {
                    let tab = event.0.clone();
                    // The card's pane takes focus, so its review opens beside it.
                    this.pending_review = Some((id, tab));
                    cx.notify();
                },
            ),
            cx.observe(&view, move |this, _, cx| {
                this.track_background_work(id, cx);
                if this
                    .session_preview
                    .as_ref()
                    .is_some_and(|preview| preview.id == id)
                {
                    this.sidebar_frame.update(cx, |_, cx| cx.notify());
                }
            }),
        ];
        self.observe_orchestration(&view, id, cx, &mut subscriptions);
        self.observe_session_folders(&view, id, cx, &mut subscriptions);
        self.sessions.wire_view(id, view, marks, subscriptions);
        self.ensure_remote_polling(cx);
        self.refresh_session_mark(id, cx);
        self.arm_mobile_watches_for_session(id, cx);
        if !self.order.contains(&id) {
            self.order.push(id);
        }
        self.notification_session_changed(id, cx);
    }
    fn session_changed(&mut self, id: i64, change: SessionChanged, cx: &mut Context<Self>) {
        let Some(view) = self.sessions.view(id) else {
            return;
        };
        match change {
            // The shell shows nothing of the queue; the conversation draws it.
            SessionChanged::Queue => {}
            SessionChanged::Title => {
                self.sync_search_session(id, cx);
                self.notification_session_changed(id, cx);
                self.invalidate_chrome(cx);
            }
            SessionChanged::Marks => {
                self.refresh_session_mark(id, cx);
                self.notification_session_changed(id, cx);
                self.invalidate_chrome(cx);
                cx.notify();
            }
            SessionChanged::Busy | SessionChanged::Summary | SessionChanged::Worktree => {
                let (worktree, usage_limit, composer_draft) = {
                    let chat = view.read(cx);
                    let settings = chat.settings();
                    (
                        settings.worktree_cwd.clone(),
                        settings.usage_limit.clone(),
                        chat.composer_has_draft(),
                    )
                };
                self.sessions.set_worktree(id, worktree);
                self.sessions.set_usage_limit(id, usage_limit);
                self.sessions.set_composer_draft(id, composer_draft);
                // A finished turn may have edited files or moved to a worktree.
                if self.active_session() == Some(id) {
                    self.sync_git(cx);
                    self.git.update(cx, |git, cx| git.nudge(cx));
                }
                self.sync_search_session(id, cx);
                self.orchestration_session_changed(id, cx);
                self.automation_session_changed(id, cx);
                self.sync_review_locks(cx);
                self.refresh_session_mark(id, cx);
                self.notification_session_changed(id, cx);
                self.update_usage_provider(cx);
                self.update_chat_visibility(cx);
                self.invalidate_chrome(cx);
                cx.notify();
            }
        }
    }
    /// Locks a review's undo while another running session shares the checkout.
    fn sync_review_locks(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.probe.review_locks += 1;
        }
        let running: Vec<(i64, String)> = self
            .sessions
            .live_views()
            .filter(|(_, view)| view.read(cx).is_busy())
            .map(|(id, view)| (id, view.read(cx).review_checkout(cx)))
            .collect();
        let views: Vec<_> = self
            .sessions
            .live_views()
            .map(|(id, view)| (id, view.clone()))
            .collect();
        for (id, view) in views {
            let cwd = view.read(cx).review_checkout(cx);
            let locked = running
                .iter()
                .any(|(other, path)| *other != id && *path == cwd);
            view.update(cx, |view, cx| view.set_review_undo_locked(locked, cx));
        }
    }
    fn refresh_session_mark(&mut self, id: i64, cx: &mut Context<Self>) {
        let id = self.workspace.session_for_pane(id);
        let Some(view) = self.sessions.view(id) else {
            return;
        };
        let session = view.read(cx);
        let busy = session.responding();
        let focused = !self.app_view_open() && self.active_session() == Some(id);
        if busy {
            self.sessions.set_busy(id, true);
            if self.sessions.is_unseen_finished(id) {
                self.notification_state.resumed_unseen.insert(id);
            }
            self.sessions.set_unseen_finished(id, false);
        } else if session.is_busy()
            && (session.notification_was_cancelled() || !session.background_yielded())
        {
            // Explicit cancellation is already idle in the UI. The worker is
            // only finishing its save, so it must not announce a completed turn.
            // A turn yielded to background tasks is not this: its answer is
            // finished, so it falls through and counts as done.
            self.sessions.set_busy(id, false);
            self.sessions.set_unseen_finished(id, false);
            self.notification_state.resumed_unseen.remove(&id);
        } else if self.sessions.set_busy(id, false)
            && !focused
            && !session.summary().archived
            && (!self.answer_announced(id, cx)
                || self.notification_state.resumed_unseen.contains(&id))
        {
            self.sessions.set_unseen_finished(id, true);
            self.notification_state.resumed_unseen.remove(&id);
        }
        if focused || session.summary().archived || session.settings().usage_limit.is_some() {
            self.sessions.set_unseen_finished(id, false);
            self.notification_state.resumed_unseen.remove(&id);
        }
        let state = if busy {
            MarkState::Working
        } else if self.sessions.is_unseen_finished(id) {
            MarkState::Done
        } else {
            MarkState::Idle
        };
        // A blocked turn is still busy, but the tab asks for attention first.
        let attention = session.needs_approval();
        let tab_state = if attention {
            MarkState::Attention
        } else {
            state
        };
        let provider = session.summary().provider.clone();
        if let Some(marks) = self.sessions.marks(id) {
            let (sidebar, tab) = (marks.sidebar.clone(), marks.tab.clone());
            sidebar.update(cx, |mark, cx| mark.set(&provider, state, cx));
            tab.update(cx, |mark, cx| mark.set(&provider, tab_state, cx));
        }
    }
    fn toggle_archive(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(archived) = self
            .session_metadata(id, cx)
            .map(|meta| !meta.summary.archived)
        else {
            return;
        };
        if archived && let Some((cwd, wt_path)) = self.unused_worktree_for_archive(id, cx) {
            self.archive_with_worktree_check(id, cwd, wt_path, cx);
            return;
        }
        self.set_archived(id, archived, false, cx);
    }
    /// `reopen` brings the thread back into a tab once it is unarchived.
    pub(super) fn set_archived(
        &mut self,
        id: i64,
        archived: bool,
        reopen: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.archiving.insert(id) {
            return;
        }
        self.close_preview(cx);
        let store = self.store.clone();
        let work = cx
            .background_executor()
            .spawn(async move { store.remote().set_archived(id, archived) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.archiving.remove(&id);
                match result {
                    Ok(()) => {
                        this.apply_archived_state(id, archived, reopen, true, window, cx);
                    }
                    Err(error) => {
                        this.finish_linked_cleanup(id, false, cx);
                        this.error = Some(format!("Could not update archive: {error}"));
                        this.invalidate_chrome(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        self.invalidate_chrome(cx);
    }
    pub(super) fn apply_archived_state(
        &mut self,
        id: i64,
        archived: bool,
        reopen: bool,
        offer_undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(summary) = self.sessions.summary_mut(id) {
            summary.archived = archived;
        }
        if let Some(view) = self.sessions.view(id).cloned() {
            view.update(cx, |session, cx| {
                session.set_archived(archived);
                if archived {
                    session.stop_if_busy(cx);
                    session.cancel_usage_resume(cx);
                }
            });
        }
        self.refresh_session_mark(id, cx);
        // Archiving hides the session without a render here, and
        // the badge would keep counting it until the next event.
        self.reconcile_dock_badge(cx);
        if archived {
            self.finish_linked_cleanup(id, true, cx);
        } else if self
            .sessions
            .summary(id)
            .is_some_and(crate::notifications::github_activity::has_linked_item)
        {
            self.ensure_linked_polling(cx);
        }
        let had_tab = self.workspace.tab_of(id).is_some();
        if archived && had_tab {
            self.close_pane(id, window, cx);
        } else if reopen {
            self.open(id, window, cx);
        } else {
            self.invalidate_chrome(cx);
            cx.notify();
        }
        self.remember_archive(id, archived && offer_undo, had_tab, window, cx);
    }
    fn transfer_response(&mut self, transfer: Transfer, cx: &mut Context<Self>) {
        use monocode_core::{
            agent::{Handoff, Settings},
            response::{self, TransferKind},
        };
        let navigation_revision = self.navigation_revision;
        let store = self.store.clone();
        let target_kind = Kind::from_id(&transfer.target.provider);
        let account = crate::accounts::get(cx)
            .map(|center| center.read(cx).selected(target_kind, &transfer.cwd))
            .unwrap_or_default();
        let work = cx.background_executor().spawn(async move {
            let mut settings = Settings {
                account,
                revision: monocode_core::time::now_ms() * 1_000_000,
                model: transfer.target.model.clone(),
                effort: transfer.target.effort.clone(),
                model_settings: transfer.target.settings.clone(),
                access: transfer.settings.access,
                worktree_cwd: transfer.settings.worktree_cwd.clone(),
                ..Settings::default()
            };
            let prompt = if transfer.kind == TransferKind::SecondOpinion {
                Some(response::second_opinion(&transfer.from, &transfer.turn))
            } else {
                settings.handoff = Some(Handoff {
                    from: transfer.from.clone(),
                    brief: response::handoff(&transfer.through),
                });
                None
            };
            let mut summary = locked(&store)?.create(&transfer.target.provider, &transfer.cwd)?;
            summary.title = if transfer.kind == TransferKind::SecondOpinion {
                "Second opinion".into()
            } else {
                transfer.title
            };
            locked(&store)?.title(summary.id, &summary.title)?;
            locked(&store)?.configure_agent(summary.id, &summary.provider, &settings)?;
            Ok::<_, String>((summary, settings, prompt))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((summary, settings, prompt)) => {
                    let id = summary.id;
                    this.add(summary, cx);
                    if let Some(view) = this.sessions.view(id).cloned() {
                        view.update(cx, |view, cx| view.install_transfer(settings, prompt, cx));
                    }
                    this.order.retain(|s| *s != id);
                    this.order.insert(0, id);
                    if this.navigation_revision == navigation_revision {
                        this.activate_session(id, window, cx);
                    }
                }
                Err(error) => {
                    this.error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }
    /// Reminders and automations are due whether or not anyone is looking;
    /// the display work waits for a window that can be seen.
    fn session_tick(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.poll_reminders(cx);
        self.poll_automations(cx);
        if !visible {
            return;
        }
        self.update_chat_visibility(cx);
        self.refresh_project_rail_stats(cx);
        // Ages and the time filter list the rows again once a minute, see
        // `refresh_sidebar_structure`.
        if self.workspace.sidebar_visible {
            self.repaint_sidebar(cx);
        }
        self.tick_app_view(cx);
    }
    /// The sidebar's sessions, folders, order or filters changed: list its
    /// rows again before drawing it.
    fn notify_sidebar(&self, cx: &mut Context<Self>) {
        self.sidebar.invalidate_structure();
        self.repaint_sidebar(cx);
    }
    /// Draws the sidebar again with the rows it lists, for what its cards
    /// read as they draw: hover, menus, drags, clocks and motion.
    fn repaint_sidebar(&self, cx: &mut Context<Self>) {
        self.sidebar_frame.update(cx, |_, cx| cx.notify());
    }
    fn invalidate_chrome(&self, cx: &mut Context<Self>) {
        self.sidebar.invalidate_structure();
        self.repaint_chrome(cx);
    }
    /// [`Self::repaint_sidebar`] for the sidebar, tab strip and project rail.
    fn repaint_chrome(&self, cx: &mut Context<Self>) {
        self.repaint_sidebar(cx);
        self.tabs_frame.update(cx, |_, cx| cx.notify());
        if self.layout_mode().is_classic() {
            self.projects_frame.update(cx, |_, cx| cx.notify());
        }
    }
    fn reveal_active_tab(&self, cx: &App) {
        if self.layout_mode().is_classic() {
            self.reveal_active_project_rail();
        }
        if let Some(ix) = self
            .visible_tabs(cx)
            .iter()
            .position(|tab| Some(tab) == self.active_title_tab(cx).as_ref())
        {
            self.tabs.reveal(ix);
        }
    }
    pub(super) fn sync_classic_sidebar_tab(&mut self) {
        self.classic_sidebar_tab = self
            .workspace
            .classic_sidebar_tabs
            .get(&self.workspace.project)
            .map(|id| classic_sidebar::ClassicSidebarTab::from_id(id))
            .unwrap_or_default();
    }
    /// Points the git model at the active session's worktree or folder.
    fn sync_git(&mut self, cx: &mut Context<Self>) {
        let session = self
            .active_session()
            .and_then(|id| self.sessions.view(id))
            .map(|view| {
                let view = view.read(cx);
                (
                    view.working_copy().to_owned(),
                    Kind::from_id(&view.summary().provider),
                )
            });
        let (project, provider) = match session {
            Some((cwd, kind)) => (cwd, Some(kind)),
            None => (self.working_copy().to_owned(), None),
        };
        self.hide_offscreen_reviews(cx);
        self.git.update(cx, |git, cx| git.set_project(project, cx));
        if let (Some(panel), Some(kind)) = (&self.right_panel, provider) {
            let changes = panel.read(cx).changes.clone();
            changes.update(cx, |c, _| c.text_provider = kind);
        }
        self.sync_right_panel(cx);
    }
    /// Whether the right panel is drawn: open (or sliding shut), over a
    /// project, and not covered by an app view.
    fn right_panel_shown(&self, cx: &App) -> bool {
        (self.workspace.right_panel_open || self.right_slide.is_some())
            && (!self.layout_mode().is_classic() || self.mono_active(cx))
            && !self.page_open()
            && (self.mono_active(cx) || self.git.read(cx).available())
    }
    fn sync_right_panel(&mut self, cx: &mut Context<Self>) {
        let opening = self.right_slide.as_ref().is_some_and(PaneSlide::opening);
        let shown = !self.mono_active(cx)
            && !self.layout_mode().is_classic()
            && self.workspace.right_panel_open
            && !self.page_open()
            && !opening;
        if let Some(panel) = &self.right_panel {
            let sidebar_tab = (self.layout_mode().is_classic()
                && self.session_sidebar_available(cx)
                && self.workspace.sidebar_visible
                && self.settings.is_none())
            .then(|| self.classic_sidebar_tab.tool_tab())
            .flatten();
            let terminal_tab = self.terminal_placement(cx) == Placement::Panel;
            panel.update(cx, |p, cx| {
                p.set_shown(shown, cx);
                p.set_sidebar_tab(sidebar_tab, cx);
                p.set_terminal_tab(terminal_tab, cx);
            });
        }
    }
    fn select_classic_sidebar_tab(
        &mut self,
        tab: classic_sidebar::ClassicSidebarTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_right_panel(window, cx);
        self.leave_app_views(cx);
        self.close_app_search(window, cx);
        if let Some(monos) = self.monos.clone() {
            monos.update(cx, |monos, cx| monos.close(cx));
        }
        self.classic_sidebar_tab = tab;
        self.workspace
            .classic_sidebar_tabs
            .insert(self.workspace.project.clone(), tab.id().into());
        self.close_preview(cx);
        self.sidebar_auto_hidden = false;
        self.set_sidebar_visible(true, cx);
        self.sync_right_panel(cx);
        self.notify_sidebar(cx);
        self.save(cx);
        cx.notify();
    }
    fn classic_tool_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(panel) = &self.right_panel else {
            return div().into_any_element();
        };
        let panel = panel.read(cx);
        match self.classic_sidebar_tab {
            classic_sidebar::ClassicSidebarTab::Files => panel
                .explorer
                .clone()
                .cached(StyleRefinement::default().size_full())
                .into_any_element(),
            classic_sidebar::ClassicSidebarTab::Changes => panel
                .changes
                .clone()
                .cached(StyleRefinement::default().size_full())
                .into_any_element(),
            classic_sidebar::ClassicSidebarTab::Sessions => div().into_any_element(),
        }
    }
    fn toggle_right_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_right_panel_open(!self.workspace.right_panel_open, window, cx);
    }
    fn set_right_panel_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.app_view_open()
            || (!self.mono_active(cx) && !self.git.read(cx).available())
            || self.workspace.right_panel_open == open
        {
            return;
        }
        let details_focus =
            if let Some(monos) = self.monos.as_ref().filter(|m| m.read(cx).has_active()) {
                Some(monos.read(cx).details_focus_handle(cx))
            } else {
                self.right_panel.as_ref().map(|p| p.focus_handle(cx))
            };
        if !open
            && details_focus
                .as_ref()
                .is_some_and(|focus| focus.contains_focused(window, cx))
        {
            self.focus_active(window, cx);
        }
        let full = self.right_panel_width();
        let to = if open { full } else { 0. };
        self.workspace.right_panel_open = open;
        self.reconcile_dock_badge(cx);
        if !open && let Some(monos) = &self.monos {
            monos.update(cx, |monos, cx| monos.pause_changes(cx));
        }
        let previous = self.right_slide.take();
        let now = crate::motion::now(cx);
        self.right_slide = (!cx.reduce_motion())
            .then(|| PaneSlide::toward(previous, if open { 0. } else { full }, to, full, now));
        self.sync_right_panel(cx);
        if open
            && !self.mono_active(cx)
            && let Some(panel) = self.right_panel.clone()
        {
            panel.update(cx, |p, cx| p.focus_pane(window, cx));
        }
        self.fit_sidebar(cx);
        self.repaint_chrome(cx);
        self.save(cx);
        cx.notify();
    }
    fn ensure_right_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.right_panel.is_some() {
            return;
        }
        let git = self.git.clone();
        let (tab, order, view) = (
            self.workspace.right_panel_tab,
            self.workspace.right_panel_tabs().to_vec(),
            self.workspace.changes_view,
        );
        let terminal_tab = self.terminal_placement(cx) == Placement::Panel;
        let panel = cx.new(|cx| {
            let mut panel = RightPanel::new(git, tab, order, window, cx);
            panel.set_terminal_tab(terminal_tab, cx);
            panel
        });
        let explorer = panel.read(cx).explorer.clone();
        self.observations.push(cx.subscribe(
            &explorer,
            |this, _, event: &crate::explorer::FileActionError, cx| {
                this.notification_state.file_error = event.0.clone();
                cx.notify();
            },
        ));
        self.observations.push(cx.subscribe_in(
            &explorer,
            window,
            |this, _, event: &crate::explorer::OpenFile, window, cx| {
                this.open_review(
                    crate::review::ReviewTab::File {
                        cwd: this.git.read(cx).project().into(),
                        path: event.0.clone(),
                    },
                    window,
                    cx,
                );
            },
        ));
        self.observations.push(cx.subscribe_in(
            &explorer,
            window,
            |this, _, event: &crate::explorer::OpenSearchMatch, window, cx| {
                this.open_review_with_preview(
                    crate::review::ReviewTab::File {
                        cwd: event.cwd.clone(),
                        path: event.matched.path.clone(),
                    },
                    Some(event.pin),
                    window,
                    cx,
                );
                if let Some(pane) = this.active_review(cx) {
                    pane.update(cx, |pane, cx| {
                        pane.navigate_file(
                            event.matched.line as usize,
                            event.matched.column as usize,
                            cx,
                        )
                    });
                }
            },
        ));
        let changes = panel.read(cx).changes.clone();
        changes.update(cx, |c, cx| c.set_view(view, cx));
        self.observations
            .push(cx.subscribe(&panel, |this, _, event: &PanelEvent, cx| {
                match event {
                    PanelEvent::Tab(tab) => {
                        this.workspace.right_panel_tab = *tab;
                        if *tab == crate::right_panel::RightTab::Terminal {
                            this.ensure_panel_terminal(cx);
                        }
                        // The panel's tab decides whether its terminal is drawn.
                        cx.notify();
                    }
                    PanelEvent::Reordered(order) => this.workspace.set_right_panel_tabs(order),
                }
                this.save(cx);
            }));
        self.observations.push(cx.subscribe_in(
            &changes,
            window,
            |this, _, event: &crate::changes::ChangesEvent, window, cx| match event {
                crate::changes::ChangesEvent::View(view) => {
                    this.workspace.changes_view = *view;
                    this.save(cx);
                }
                crate::changes::ChangesEvent::OpenDiff { cwd, path, staged } => {
                    this.open_review(
                        crate::review::ReviewTab::Changes {
                            cwd: cwd.clone(),
                            path: path.clone(),
                            staged: Some(*staged),
                        },
                        window,
                        cx,
                    );
                }
            },
        ));
        let history = panel.read(cx).history.clone();
        self.observations.push(cx.subscribe_in(
            &history,
            window,
            |this, _, event: &crate::history::HistoryEvent, window, cx| {
                let crate::history::HistoryEvent::OpenCommit {
                    cwd,
                    sha,
                    short_sha,
                    subject,
                } = event;
                this.open_review(
                    crate::review::ReviewTab::Commit {
                        cwd: cwd.clone(),
                        sha: sha.clone(),
                        short_sha: short_sha.clone(),
                        subject: subject.clone(),
                    },
                    window,
                    cx,
                );
            },
        ));
        self.right_panel = Some(panel);
        self.sync_git(cx);
    }
    /// Whether any open review pane holds unsaved edits.
    fn unsaved_files(&self, cx: &App) -> bool {
        self.reviews
            .values()
            .any(|pane| pane.read(cx).unsaved_files(cx))
    }
    /// Steps the interface scale one notch up or down, or resets it with 0.
    fn step_ui_scale(&mut self, step: i32, cx: &mut Context<Self>) {
        use crate::settings::UI_SCALE_PERCENTS;
        let current = self.workspace.preferences.ui_scale;
        let next = match step {
            0 => Some(100),
            1 => UI_SCALE_PERCENTS.into_iter().find(|&p| p > current),
            _ => UI_SCALE_PERCENTS.into_iter().rev().find(|&p| p < current),
        }
        .unwrap_or(current);
        if next == current {
            return;
        }
        self.update_preferences(cx, |p| p.ui_scale = next);
        self.sync_settings(cx);
        self.save(cx);
        cx.notify();
    }
    /// The interface scale as a window zoom, applied after the frame that
    /// noticed it so layout never runs against a viewport that changes mid-draw.
    fn sync_ui_scale(&self, window: &mut Window, cx: &mut Context<Self>) {
        let zoom = self.workspace.preferences.zoom_scale();
        if (window.content_zoom() - zoom).abs() < f32::EPSILON {
            return;
        }
        window.defer(cx, move |window, cx| {
            window.set_content_zoom(zoom, cx);
            #[cfg(target_os = "macos")]
            {
                let height = crate::theme::TITLE_BAR_HEIGHT;
                window.set_traffic_light_position(crate::appkit::position(zoom, height));
                crate::appkit::pin(window, height);
            }
        });
    }
    /// The native stand-in for the web app's Reload: restart the process.
    /// Unlike a webview reload this stops running agents and terminals, so it
    /// always asks first.
    fn request_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quit_prompted {
            return;
        }
        self.quit_prompted = true;
        let detail = if self.unsaved_files(cx) {
            "Running agents and terminals will stop, and unsaved file edits will be lost."
        } else {
            "Running agents and terminals will stop."
        };
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            &format!("Reload {}?", crate::app_menu::APP_NAME),
            Some(detail),
            &["Reload", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.quit_prompted = false;
                if matches!(answer, Ok(0)) {
                    crate::restart(cx);
                }
            });
        })
        .detach();
    }
    fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.unsaved_files(cx) {
            crate::quit(cx);
            return;
        }
        if self.quit_prompted {
            return;
        }
        self.quit_prompted = true;
        let answer = window.prompt(
            gpui::PromptLevel::Critical,
            "Quit with unsaved file edits?",
            Some("Save your files before quitting to keep your changes."),
            &["Quit Without Saving", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.quit_prompted = false;
                if matches!(answer, Ok(0)) {
                    crate::quit(cx);
                }
            });
        })
        .detach();
    }
    /// Opens `path` in the active session's file pane, at `location`.
    fn open_path(
        &mut self,
        cwd: String,
        path: String,
        location: Option<(usize, usize)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mono_active(cx)
            && self.workspace.active.is_none_or(|id| {
                !matches!(
                    self.workspace.pane_kind(id),
                    crate::workspace::PaneKind::Session | crate::workspace::PaneKind::Review
                )
            })
        {
            if let Some(session) = self
                .order
                .iter()
                .copied()
                .find(|id| self.sessions.contains(*id) && !self.deleting.contains(id))
            {
                self.workspace.open(session);
            } else {
                self.ensure_project_session(window, cx);
            }
        }
        self.open_review(crate::review::ReviewTab::File { cwd, path }, window, cx);
        // Monos render above the session pane tree. Give its file
        // an independent visible tab using the normal navigation
        // path, which retains the Mono tab and live conversation.
        if self.mono_active(cx)
            && let Some(owner) = self.workspace.active
            && let Some(pane) = self.independent_file_pane(owner, cx)
        {
            self.open_file_pane(pane, window, cx);
        }
        if let Some((line, column)) = location
            && let Some(pane) = self.active_review(cx)
        {
            pane.update(cx, |pane, cx| pane.navigate_file(line, column, cx));
        }
    }
    /// The folders a file link was resolved against, the active session's
    /// before the project's, and the session rows that mention other folders.
    fn link_context(
        &self,
        project: &str,
        cx: &App,
    ) -> (Vec<std::path::PathBuf>, Vec<monocode_core::transcript::Row>) {
        let transcript = self
            .active_session()
            .and_then(|id| self.sessions.view(id))
            .map(|session| session.read(cx).transcript().read(cx));
        let mut bases: Vec<std::path::PathBuf> = transcript
            .and_then(|transcript| transcript.file_link_base())
            .map(Into::into)
            .into_iter()
            .collect();
        if !bases
            .iter()
            .any(|base| base.as_path() == std::path::Path::new(project))
        {
            bases.push(project.into());
        }
        let rows = transcript.map_or_else(Vec::new, |transcript| transcript.link_hint_rows());
        (bases, rows)
    }
    fn active_review(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<Entity<crate::review::ReviewPane>> {
        let id = self.workspace.active?;
        self.review_for(id, cx)
    }
    /// Appended to the tab's draft as its own paragraph.
    fn add_to_chat(&mut self, id: i64, text: &str, cx: &mut Context<Self>) {
        let Some(view) = self.ensure_session(id, cx) else {
            return;
        };
        if !view.update(cx, |view, cx| view.append_to_draft(text, cx)) {
            return;
        }
        self.chat_hidden_off(id, cx);
        self.pending_composer_focus = Some(id);
        cx.notify();
    }
    fn chat_hidden_off(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Some(review) = self.reviews.get(&id) {
            review.update(cx, |r, cx| r.set_chat_hidden(false, cx));
        }
    }
    /// The narrowest chat column the active tab would have, with or without
    /// the sidebar: each pane's share of the card, less its review.
    fn narrowest_chat(&self, sidebar: bool, cx: &App) -> f32 {
        // The card's inset and border.
        let mut main = self.viewport_width - 10. - self.project_rail_drawn_width();
        if sidebar && self.session_sidebar_available(cx) {
            main -= self.workspace.sidebar_width();
        }
        if self.right_panel_shown(cx) {
            main -= self.right_panel_width();
        }
        if self.mono_active(cx) {
            return main;
        }
        if let Some(dock) = self.workspace.dock(&self.workspace.project)
            && dock.open
            && !dock.side.vertical()
        {
            main -= dock.size();
        }
        let Some(tab) = self
            .workspace
            .active_tab()
            .filter(|_| !self.app_view_open())
        else {
            return main;
        };
        let mut narrowest = f32::INFINITY;
        self.workspace.visit_layout_leaves(tab, &mut |leaf| {
            let width = leaf.rect.w * main;
            let leaf_width = match self.non_empty_review_state(leaf.id, cx) {
                Some(r) if r.chat_hidden => f32::INFINITY,
                Some(r) => width * (1. - r.ratio),
                None => width,
            };
            narrowest = narrowest.min(leaf_width);
        });
        narrowest
    }
    /// A panel or pane that would squeeze a chat below a readable width
    /// collapses the sidebar as it opens. A sidebar collapsed that way comes
    /// back once there is room again; one the user hid stays hidden.
    fn fit_sidebar(&mut self, cx: &mut Context<Self>) {
        if !self.session_sidebar_available(cx) {
            return;
        }
        // Callers fit right after changing the layout, before the next render.
        self.refresh_right_panel_beside(cx);
        if self.workspace.sidebar_visible {
            if self.narrowest_chat(true, cx) < MIN_CHAT_WIDTH {
                self.set_sidebar_visible(false, cx);
                self.sidebar_auto_hidden = true;
            }
        } else if self.sidebar_auto_hidden && self.narrowest_chat(true, cx) >= MIN_CHAT_WIDTH {
            self.set_sidebar_visible(true, cx);
            self.sidebar_auto_hidden = false;
        }
    }
    /// Refit the sidebar whenever the room around the chats changes, however
    /// it changed: a window resize, a tab or project switch, a review or pane
    /// closed from inside, a panel's slide settling. Room is measured without
    /// the sidebar so showing or hiding it by hand never counts as a change,
    /// and drags refit once they let go.
    fn refit_sidebar_to_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.resize.is_some()
            || self.right_resize.is_some()
            || self.review_drag
            || self.panes.resizing()
            || self.terminals.resizing()
            || self.project_resize.is_some()
        {
            return;
        }
        self.refresh_right_panel_beside(cx);
        let room = (
            self.narrowest_chat(false, cx).round() as i32,
            self.session_sidebar_available(cx),
        );
        if self.sidebar_fitted_room.replace(room) == Some(room) {
            return;
        }
        let this = cx.entity();
        window.defer(cx, move |_, cx| {
            this.update(cx, |this, cx| {
                let visible = this.workspace.sidebar_visible;
                this.fit_sidebar(cx);
                if visible != this.workspace.sidebar_visible {
                    this.repaint_chrome(cx);
                    this.save(cx);
                    cx.notify();
                }
            });
        });
    }
    /// The range the target rests in.
    fn resize_limits(&self, target: &ResizeTarget) -> Option<(f32, f32)> {
        Some(match target {
            ResizeTarget::Projects => (
                crate::workspace::PROJECT_RAIL_WIDTH_MIN,
                crate::workspace::PROJECT_RAIL_WIDTH_MAX,
            ),
            ResizeTarget::Sidebar => {
                let min = crate::workspace::SIDEBAR_WIDTH_MIN;
                (
                    min,
                    (self.viewport_width * 0.5).clamp(min, crate::workspace::SIDEBAR_WIDTH_MAX),
                )
            }
            ResizeTarget::RightPanel => (self.right_panel_min, self.right_panel_max()),
            ResizeTarget::Dock(project) => {
                let dock = self.workspace.dock(project)?;
                dock.side
                    .limits((self.viewport_width, self.viewport_height))
            }
            ResizeTarget::Sash { tab, path, index } => {
                let (_, min, max) = self.workspace.sash_range(*tab, path, *index)?;
                (min, max)
            }
        })
    }
    fn set_resize(&mut self, target: &ResizeTarget, value: f32) {
        match target {
            ResizeTarget::Projects => self.workspace.set_project_rail_width(value),
            ResizeTarget::Sidebar => self.workspace.set_sidebar_width(value),
            ResizeTarget::RightPanel => self.workspace.set_right_panel_width_raw(value),
            ResizeTarget::Dock(project) => {
                self.workspace.dock_set_size(project, value);
            }
            ResizeTarget::Sash { tab, path, index } => {
                self.workspace.place_sash(*tab, path, *index, value)
            }
        }
    }
    /// Follows the pointer to `value`, stopping at the target's limits.
    fn drag_resize(&mut self, target: ResizeTarget, value: f32, cx: &mut Context<Self>) {
        let Some((min, max)) = self.resize_limits(&target) else {
            return;
        };
        let clamped = value.clamp(min, max);
        let to = if matches!(target, ResizeTarget::Sash { .. }) {
            clamped
        } else {
            clamped.round()
        };
        self.set_resize(&target, to);
        cx.notify();
    }
    /// Ends every resize in progress; true if one was.
    fn release_resizes(&mut self, cx: &mut Context<Self>) -> bool {
        let any = [
            self.panes.end_resize(),
            self.resize.take().is_some(),
            self.project_resize.take().is_some(),
            self.right_resize.take().is_some(),
            self.terminals.end_resize(),
        ]
        .contains(&true);
        if any {
            self.invalidate_chrome(cx);
            self.save(cx);
            cx.notify();
        }
        any
    }
    /// The shared status reads changes as they come while the window has
    /// focus and no Mono covers the sessions. Review panes reading another
    /// checkout follow the same rule.
    pub(super) fn sync_git_polling(&mut self, cx: &mut Context<Self>) {
        let shown = self.window_active && !self.mono_active(cx);
        self.git.update(cx, |git, cx| git.set_polling(shown, cx));
        for review in self.reviews.values() {
            review.update(cx, |review, cx| review.set_window_active(shown, cx));
        }
    }
    fn resume_git(&mut self, cx: &mut Context<Self>) {
        self.git.update(cx, |git, cx| git.resume(cx));
        if let Some(panel) = &self.right_panel {
            let panel = panel.read(cx);
            let (explorer, changes, history) = (
                panel.explorer.clone(),
                panel.changes.clone(),
                panel.history.clone(),
            );
            explorer.update(cx, |e, cx| e.resume(cx));
            changes.update(cx, |c, cx| c.resume(cx));
            history.update(cx, |h, cx| h.resume(cx));
        }
    }
    pub(super) fn reconcile_navigation(&mut self, cx: &mut Context<Self>) {
        // A terminal pane closed with its tab or pane stops its shell.
        self.prune_terminal_panes();
        if let Some(id) = self.workspace.active {
            self.refresh_session_mark(id, cx);
        }
        self.workspace.normalize_title_order();
        self.sync_classic_sidebar_tab();
        self.sync_git(cx);
        self.ensure_remote_polling(cx);
        self.update_chat_visibility(cx);
        self.update_usage_provider(cx);
        self.sync_right_panel(cx);
        self.reconcile_dock_badge(cx);
        self.invalidate_chrome(cx);
        self.save(cx);
    }
    fn save_window_state(&mut self, window: &Window, cx: &mut Context<Self>) {
        let bounds = window.inner_window_bounds();
        // X11 can report Windowed bounds while tracking fullscreen separately.
        let bounds = if window.is_fullscreen() {
            gpui::WindowBounds::Fullscreen(bounds.get_bounds())
        } else {
            bounds
        };
        if self.workspace.window.update(bounds) {
            self.save(cx);
        }
    }
    pub(super) const SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(250);

    fn workspace_snapshot(&self, cx: &App) -> Workspace {
        let mut snapshot = self.workspace.clone();
        snapshot.project_appearance = self.appearances.read(cx).all().clone();
        for (id, review) in &self.reviews {
            let state = review.read(cx).state();
            if state.tabs.is_empty() {
                snapshot.remove_review(*id);
            } else {
                snapshot.set_review(*id, state.clone());
            }
        }
        snapshot
    }
    pub(super) fn save(&mut self, cx: &mut Context<Self>) {
        self.save_dirty = true;
        let revision = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let generation = self.generation.clone();
        let store = self.store.clone();
        let latest_state = self.latest_state.clone();
        self.save_debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Self::SAVE_DEBOUNCE).await;
            let snapshot = match this.update(cx, |this, cx| {
                this.save_dirty = false;
                #[cfg(test)]
                {
                    this.save_flushes += 1;
                }
                this.workspace_snapshot(cx)
            }) {
                Ok(snapshot) => snapshot,
                Err(_) => return,
            };
            let result = cx
                .background_executor()
                .spawn(async move {
                    let state =
                        serde_json::to_string(&snapshot).map_err(|error| error.to_string())?;
                    let store = locked(&store)?;
                    if generation.load(Ordering::SeqCst) == revision {
                        *latest_state.lock().unwrap_or_else(|e| e.into_inner()) = state.clone();
                        store.save_ui_state(&state)?;
                    }
                    Ok::<_, String>(())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.save_debounce = None;
                if let Err(error) = result {
                    this.error = Some(format!("Could not save workspace: {error}"));
                    cx.notify();
                }
            });
        }));
    }
    pub(super) fn take_dirty_snapshot(&mut self, cx: &App) -> Option<Workspace> {
        let pending = self.save_debounce.take().is_some();
        if !self.save_dirty && !pending {
            return None;
        }
        self.save_dirty = false;
        self.generation.fetch_add(1, Ordering::SeqCst);
        Some(self.workspace_snapshot(cx))
    }
    pub(super) fn flush_save(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.take_dirty_snapshot(cx) else {
            return;
        };
        #[cfg(test)]
        {
            self.save_flushes += 1;
        }
        let state = serde_json::to_string(&snapshot).unwrap();
        *self.latest_state.lock().unwrap_or_else(|e| e.into_inner()) = state.clone();
        if let Err(error) = locked(&self.store).and_then(|store| store.save_ui_state(&state)) {
            self.error = Some(format!("Could not save workspace: {error}"));
            cx.notify();
        }
    }
    pub(super) fn active_session(&self) -> Option<i64> {
        self.workspace
            .active
            .filter(|id| !self.workspace.is_mono_pane(*id))
            .map(|id| self.workspace.session_for_pane(id))
    }
    pub(super) fn active_chat(&self, cx: &App) -> Option<Entity<Conversation>> {
        if let Some(monos) = self.monos.as_ref().filter(|m| m.read(cx).has_active()) {
            return monos.read(cx).chat();
        }
        let active = self.workspace.active?;
        if let Some(mono_id) = self.mono_pane_id(active) {
            return self.monos.as_ref()?.read(cx).open_chat(mono_id);
        }
        self.sessions
            .view(self.workspace.session_for_pane(active))
            .cloned()
    }
    /// The composer the model and effort shortcuts act on: the open Mono's
    /// chat, otherwise the active session.
    pub(crate) fn shortcut_conversation(&self, cx: &App) -> Option<Entity<Conversation>> {
        if self.mono_active(cx) {
            return self.monos.as_ref()?.read(cx).workspace_chat(cx);
        }
        self.active_session()
            .and_then(|id| self.sessions.view(id))
            .cloned()
    }
    fn update_usage_provider(&self, cx: &mut Context<Self>) {
        let view = self.active_chat(cx);
        if let Some(view) = view {
            let view = view.read(cx);
            let kind = Kind::from_id(&view.summary().provider);
            let profile = view.settings().account.clone();
            let model = view.account_model().map(str::to_owned);
            let project = view.summary().cwd.clone();
            let session = Some(view.summary().id);
            self.usage_footer.update(cx, |footer, cx| {
                footer.context(kind, profile, model.as_deref(), project, session, cx)
            });
        }
    }
    pub(super) fn remember_session_focus(&mut self, window: &Window, cx: &App) {
        let Some(id) = self.active_session() else {
            return;
        };
        if self.dock_focused(window, cx).is_some() {
            self.session_focus.insert(id, SessionFocus::Terminal);
        } else if self.sessions.view(id).is_some_and(|view| {
            view.read(cx)
                .composer_focus(cx)
                .contains_focused(window, cx)
        }) {
            self.session_focus.insert(id, SessionFocus::Composer);
        }
    }
    pub(super) fn clear_session_terminal_focus(&mut self, id: i64) {
        let session = self.workspace.session_for_pane(id);
        if self.session_focus.get(&session) == Some(&SessionFocus::Terminal) {
            self.session_focus.insert(session, SessionFocus::Composer);
        }
    }
    pub(crate) fn focus_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_visible_idle_agents(cx);
        if let Some(search) = &self.app_search {
            window.focus(&search.view.focus_handle(cx), cx);
            return;
        }
        if self.focus_app_view(window, cx) {
            return;
        }
        if let Some(monos) = self.monos.clone().filter(|m| m.read(cx).has_active()) {
            monos.update(cx, |m, cx| m.focus_active(window, cx));
            return;
        }
        if self.focus_mono_pane(window, cx) || self.focus_terminal_pane(window, cx) {
            return;
        }
        if let Some(review) = self
            .active_review(cx)
            .filter(|review| review.read(cx).state.chat_hidden)
        {
            review.update(cx, |r, cx| r.focus_active(window, cx));
            return;
        }
        if let Some(id) = self.active_session() {
            if self.session_focus.get(&id) == Some(&SessionFocus::Terminal)
                && self.dock_terminal_visible(cx)
            {
                self.focus_terminal(window, cx);
                return;
            }
            if let Some(view) = self.sessions.view(id) {
                window.focus(&view.read(cx).composer_focus(cx), cx);
                return;
            }
        }
        window.focus(&self.focus, cx);
    }
    pub(crate) fn open(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_side_pane(id, window, cx) {
            return;
        }
        if !self.sessions.contains(id) || self.deleting.contains(&id) {
            return;
        }
        self.navigation_revision += 1;
        self.replace_blank_pane(id, cx);
        self.activate_session(id, window, cx);
    }
    /// Opening a conversation that has no tab takes over a blank pane in the
    /// active tab instead of adding a tab.
    fn replace_blank_pane(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.workspace.tab_of(id).is_some()
            || !self
                .session_metadata(id, cx)
                .is_some_and(|meta| meta.summary.has_messages)
        {
            return;
        }
        let Some(tab) = self.workspace.active_tab() else {
            return;
        };
        let Some(cwd) = self
            .session_metadata(id, cx)
            .map(|meta| meta.summary.cwd.clone())
        else {
            return;
        };
        let working_copy = monocode_core::files::path_key(self.session_working_copy(id, cx));
        let blank = |pane: i64| {
            if self.workspace.is_review_pane(pane) {
                return false;
            }
            let Some(s) = self.session_metadata(pane, cx) else {
                return false;
            };
            s.summary.cwd == cwd
                && monocode_core::files::path_key(self.session_working_copy(pane, cx))
                    == working_copy
                && self.is_blank_session(pane, cx)
        };
        let focused = self.workspace.tab_focus(tab);
        let Some(pane) = std::iter::once(focused)
            .chain(self.workspace.iter_tab_leaf_ids(tab))
            .find(|pane| blank(*pane))
        else {
            return;
        };
        self.workspace.swap_session(pane, id);
        if let Some(next) = self.workspace.tab_of(id) {
            self.replace_title_tab_key(tab, next);
        }
    }
    fn activate_session(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_side_pane(id, window, cx) {
            return;
        }
        self.remember_session_focus(window, cx);
        if let Some(monos) = &self.monos {
            monos.update(cx, |m, cx| m.close(cx));
        }
        self.leave_app_views(cx);
        self.leave_app_search(cx);
        self.close_preview(cx);
        self.dismiss_due_reminder(id, cx);
        let Some(view) = self.ensure_session(id, cx) else {
            return;
        };
        self.history.record(id);
        self.workspace.open(id);
        self.workspace.project = view.read(cx).summary().cwd.clone();
        self.workspace
            .project_focus
            .insert(self.workspace.project.clone(), id);
        self.workspace.collapsed.remove(&self.workspace.project);
        view.update(cx, |v, cx| v.load(cx));
        self.record_worktree_session(id, cx);
        self.remember_title_tab(TitleTab::Session(self.workspace.tab_of(id).unwrap()));
        self.reveal_active_tab(cx);
        self.review_focused = self
            .review_state(id, cx)
            .is_some_and(|review| review.chat_hidden);
        self.focus_active(window, cx);
        self.reconcile_navigation(cx);
        cx.notify();
    }
    pub(crate) fn close(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tab_can_close(id, cx) {
            return;
        }
        self.close_menu(cx);
        self.close_tabs(&[id], None, window, cx);
    }
    /// Apply a close operation to one snapshot. Intermediate neighbours must
    /// never change the project used for the final selection or blank tab.
    fn close_tabs(
        &mut self,
        ids: &[i64],
        preferred: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = ids
            .iter()
            .filter_map(|id| self.workspace.tab_of(*id))
            .map(TitleTab::Session)
            .collect::<Vec<_>>();
        let preferred = preferred
            .and_then(|id| self.workspace.tab_of(id))
            .map(TitleTab::Session);
        self.close_title_tabs(&tabs, preferred, window, cx);
    }
    fn visit(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        // Settings sit over the history: Back leaves them, and Forward
        // leaves them on its way to the next visit.
        if self.settings.is_some() {
            self.close_settings(window, cx);
            if step < 0 {
                return;
            }
        }
        if let Some(id) = self.history.step(step) {
            self.open(id, window, cx);
        }
    }
    fn cycle(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = self.visible_tabs(cx);
        if tabs.is_empty() {
            return;
        }
        let active = self.active_title_tab(cx);
        let current = tabs.iter().position(|tab| Some(tab) == active.as_ref());
        let next = current.map_or(if step < 0 { tabs.len() - 1 } else { 0 }, |index| {
            (index as isize + step).rem_euclid(tabs.len() as isize) as usize
        });
        self.open_title_tab(&tabs[next], window, cx);
    }
    fn focus_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(settings) = &self.settings {
            window.focus(&settings.focus_handle(cx), cx);
            return;
        }
        window.focus(&self.focus, cx);
        if self.focus_app_view(window, cx) {
            return;
        }
        if self.review_focused
            && let Some(review) = self.active_review(cx)
        {
            review.update(cx, |r, cx| r.focus_active(window, cx));
        } else {
            self.focus_active(window, cx);
        }
    }
    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_preview(cx);
        if self.workspace.sidebar_visible && self.sidebar_focus.contains_focused(window, cx) {
            self.focus_workspace(window, cx);
        }
        if self.settings.is_some() {
            let visible = !self.settings_nav_visible;
            self.slide_sidebar(visible, cx);
            self.settings_nav_visible = visible;
            // Search moves between the nav and the title bar.
            self.invalidate_chrome(cx);
            cx.notify();
            return;
        }
        self.sidebar_auto_hidden = false;
        self.set_sidebar_visible(!self.workspace.sidebar_visible, cx);
        self.invalidate_chrome(cx);
        self.save(cx);
        cx.notify();
    }
    fn set_sidebar_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if visible == self.workspace.sidebar_visible {
            return;
        }
        self.slide_sidebar(visible, cx);
        self.workspace.sidebar_visible = visible;
        self.sync_right_panel(cx);
    }
    /// Starts (or retargets) the sidebar's slide toward `visible`.
    fn slide_sidebar(&mut self, visible: bool, cx: &mut Context<Self>) {
        let to = if visible { 1. } else { 0. };
        self.sidebar_slide = if cx.reduce_motion() {
            None
        } else {
            Some(PaneSlide::toward(
                self.sidebar_slide.take(),
                1. - to,
                to,
                self.workspace.sidebar_width(),
                crate::motion::now(cx),
            ))
        };
        self.resize = None;
        self.drop_peek();
    }

    pub(super) fn select_project(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_sessions.clear();
        self.selection_anchor = None;
        self.sidebar_target = None;
        self.navigation_revision += 1;
        self.leave_app_views(cx);
        self.leave_app_search(cx);
        self.close_preview(cx);
        if let Some(monos) = self.monos.clone() {
            monos.update(cx, |m, cx| m.close(cx));
        }
        self.workspace.project = path.clone();
        self.ensure_remote_polling(cx);
        self.workspace.active = None;
        self.reveal_space(&path);
        self.workspace.collapsed.remove(&path);
        // Original-layout project buttons leave the standalone Mono/app view.
        // The new layout restores each project's selected tab, including Monos.
        let remembered_session = self
            .workspace
            .scope_focus(&self.tab_scope())
            .is_some_and(|tab| matches!(tab, TitleTab::Session(_)));
        if (!self.layout_mode().is_classic() || remembered_session)
            && self.restore_scope_tab(window, cx)
        {
            return;
        }
        self.workspace.active = self
            .workspace
            .project_focus
            .get(&path)
            .copied()
            .filter(|id| {
                self.workspace.tab_of(*id).is_some() && self.pane_in_project_scope(*id, &path, cx)
            })
            .or_else(|| {
                self.workspace
                    .tabs()
                    .iter()
                    .rev()
                    .find(|id| {
                        self.pane_in_project_scope(self.workspace.scope_pane(**id), &path, cx)
                    })
                    .map(|tab| self.workspace.tab_focus(*tab))
            });
        if let Some(id) = self.workspace.active {
            self.activate_session(id, window, cx);
        } else {
            self.ensure_project_session(window, cx);
        }
        self.focus_active(window, cx);
        self.reconcile_navigation(cx);
        cx.notify();
    }
    fn ensure_project_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.active.is_some() || self.mono_active(cx) {
            return;
        }
        if let Some(id) = self.order.iter().copied().find(|id| {
            self.workspace.tab_of(*id).is_none()
                && self.pane_in_project_scope(*id, &self.workspace.project, cx)
                && self.is_blank_session(*id, cx)
        }) {
            self.activate_session(id, window, cx);
        } else {
            self.create_session_target(self.default_choice(), true, None, cx);
        }
    }
    fn open_project(&mut self, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open project".into()),
        });
        cx.spawn(async move |this, cx| match picker.await {
            Ok(Ok(Some(paths))) => {
                if let Some(path) = paths.first() {
                    let path = path.to_string_lossy().into_owned();
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.workspace.add_project(&path);
                        this.select_project(path, window, cx);
                    });
                }
            }
            Ok(Ok(None)) => {}
            error => {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(format!("Could not open folder: {error:?}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }
    pub(super) fn new_chat(&mut self, cx: &mut Context<Self>) {
        self.create_session_target(self.default_choice(), false, None, cx);
    }
    fn create(&mut self, kind: Kind, cx: &mut Context<Self>) {
        self.create_session_target(self.explicit_choice(kind), false, None, cx);
    }
    fn create_in_folder(&mut self, folder: String, cx: &mut Context<Self>) {
        self.create_session_target(self.default_choice(), false, Some(folder), cx);
    }
    fn create_session_target(
        &mut self,
        choice: new_chat_choice::NewChatChoice,
        only_if_empty: bool,
        folder: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let cwd = self.workspace.project.clone();
        let focus = self.worktree_focus.get(&cwd).cloned();
        // The project folder as a selected checkout is not a separate worktree.
        let copy = focus.clone().filter(|f| {
            monocode_core::files::path_key(&f.path) != monocode_core::files::path_key(&cwd)
        });
        let blank_key = format!("{cwd}\0{}", focus.as_ref().map_or("", |f| f.path.as_str()));
        if only_if_empty && !self.pending_project_blanks.insert(blank_key.clone()) {
            return;
        }
        let navigation_revision = self.navigation_revision;
        let defaults = session_loading::NewSessionDefaults::read(choice, &cwd, cx);
        let work = cx.background_executor().spawn({
            let cwd = cwd.clone();
            let worktree_cwd = copy.as_ref().map(|f| f.path.clone());
            async move { defaults.create(&*locked(&store)?, &cwd, worktree_cwd) }
        });
        let previous = self.new_tab_task.take();
        self.new_tab_task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            if let Some(previous) = previous {
                previous.await;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if only_if_empty {
                    this.pending_project_blanks.remove(&blank_key);
                }
                match result {
                    Ok((summary, settings)) => {
                        let id = summary.id;
                        this.add(summary, cx);
                        if let Some(folder) = &folder {
                            this.update_project_groups(&cwd, cx, |groups| {
                                groups.add_to_folder(folder, id)
                            });
                        }
                        if let Some(view) = this.sessions.view(id).cloned() {
                            view.update(cx, |view, cx| view.seed_new_settings(settings, cx));
                        }
                        this.seed_worktree(id, copy.as_ref(), cx);
                        // A pending blank belongs to the copy that requested it;
                        // navigation to another copy must never redirect that request.
                        if this.workspace.project != cwd
                            || this.worktree_focus.get(&cwd).map(|f| &f.path)
                                != focus.as_ref().map(|f| &f.path)
                            || if only_if_empty {
                                this.workspace.active.is_some()
                                    || this.mono_active(cx)
                                    || this.app_view_open()
                                    || this.settings.is_some()
                            } else {
                                this.navigation_revision != navigation_revision
                            }
                        {
                            this.invalidate_chrome(cx);
                            cx.notify();
                            return;
                        }
                        this.order.retain(|s| *s != id);
                        this.order.insert(0, id);
                        this.activate_session(id, window, cx);
                    }
                    Err(error) => {
                        this.error = Some(error);
                        cx.notify();
                    }
                }
            });
        }));
        cx.notify();
    }
    /// Classic: the strip's room before its tabs, wherever the navigation
    /// overhangs the sidebar.
    fn strip_lead(&self, cx: &App) -> f32 {
        (self.navigation_width() - self.left_sidebar_width(cx)).max(0.)
    }
    /// The traffic lights, sidebar toggle and visit arrows, spanning the
    /// open sidebar so the arrows sit at its edge.
    fn navigation(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .w(px(self.navigation_width()))
            .h(px(TITLE_BAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .pr(px(self.navigation_pad()))
            .child(
                // Fixed, so the toggle holds still as the sidebar opens
                // and closes.
                titlebar_drag_area()
                    .w(px(self.traffic_lights()))
                    .flex_shrink_0(),
            )
            .child(self.sidebar_toggle(cx))
            .child(titlebar_drag_area().flex_1())
            .child(
                icon_button_enabled(
                    "visit-back",
                    self.titled("Back", &commands::VISIT_BACK),
                    "chevron-left",
                    self.settings.is_some()
                        || (self.layout_mode().is_classic() && self.mono_active(cx))
                        || !self.history.back.is_empty(),
                )
                .debug_selector(|| "visit-back".into())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| this.visit_back(window, cx))),
            )
            .child(
                icon_button_enabled(
                    "visit-forward",
                    self.titled("Forward", &commands::VISIT_FORWARD),
                    "chevron-right",
                    !self.history.forward.is_empty(),
                )
                .debug_selector(|| "visit-forward".into())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| this.visit(1, window, cx))),
            )
    }
    /// The classic layout's settings fill the project rail, so its toggle
    /// steps aside. Its slot stays, so nothing beside it moves.
    fn sidebar_toggle(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        if self.settings.is_some() && self.layout_mode().is_classic() {
            return div()
                .id("toggle-sidebar")
                .debug_selector(|| "toggle-sidebar".into())
                .flex_shrink_0()
                .size(px(24.))
                .child(self.peek_toggle_bounds.probe());
        }
        icon_button("toggle-sidebar", self.toggle_sidebar_label(), "sidebar")
            .debug_selector(|| "toggle-sidebar".into())
            .child(self.peek_toggle_bounds.probe())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // Hovering the toggle peeks a collapsed sidebar out.
            .on_hover(cx.listener(|this, hovered, _, cx| {
                if !this.layout_mode().is_classic() {
                    this.hover_peek_toggle(*hovered, cx)
                }
            }))
            .on_click(cx.listener(|this, _, window, cx| this.toggle_primary_sidebar(window, cx)))
    }
    /// Part of the card: the project tools beside the workspace, behind a
    /// hairline. Its contents keep their full width while it slides.
    fn right_panel_frame(
        &mut self,
        panel: Entity<RightPanel>,
        width: f32,
        full: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let content = if let Some(monos) = self.monos.as_ref().filter(|m| m.read(cx).has_active()) {
            let manager = monos.read(cx);
            let details = manager.details_view();
            let html = manager.native_detail_content(cx);
            // Native artifact views must update their frames and clipping
            // on every paint; replaying cached GPU quads skips that work.
            if html {
                details.into_any_element()
            } else {
                details
                    .cached(StyleRefinement::default().size_full())
                    .into_any_element()
            }
        } else if self.terminal_placement(cx) == Placement::Panel
            && panel.read(cx).tab(cx) == crate::right_panel::RightTab::Terminal
        {
            self.panel_terminal(window, cx)
        } else {
            panel
                .cached(StyleRefinement::default().size_full())
                .into_any_element()
        };
        div()
            .id("right-panel-frame")
            .debug_selector(|| "right-panel-frame".into())
            .relative()
            .h_full()
            .flex_shrink_0()
            .w(px(width))
            .border_l_1()
            .border_color(crate::ui::stroke())
            // The full-width contents travel with the leading edge instead of
            // reflowing into the growing clip on every animation frame.
            .child(
                div().relative().size_full().overflow_hidden().child(
                    div()
                        .id("right-panel-content")
                        .debug_selector(|| "right-panel-content".into())
                        .absolute()
                        .top_0()
                        .left_0()
                        .h_full()
                        .w(px(full - 1.))
                        .child(content),
                ),
            )
            .child(
                self.right_panel_resize_handle("right-panel-resize", cx)
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(-3.5))
                    .child(resize_border(
                        true,
                        self.right_resize.is_some() || self.right_resize_hovered,
                    )),
            )
            .into_any_element()
    }

    fn right_panel_resize_handle(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .debug_selector(move || id.into())
            .group("resize-handle")
            .role(Role::Splitter)
            .aria_label("Resize right sidebar")
            .w(px(6.))
            .cursor(CursorStyle::ResizeLeftRight)
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.right_resize_hovered != *hovered {
                    this.right_resize_hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.right_resize = Some((event.position.x, this.right_panel_width()));
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                if event.click_count() == 2 {
                    this.right_resize = None;
                    this.workspace.reset_right_panel_width();
                    this.invalidate_chrome(cx);
                    this.save(cx);
                    cx.notify();
                }
            }))
    }
    /// Mono detail layers occlude the shell's ordinary mouse handlers. An
    /// active resize must keep receiving moves and release over those layers.
    fn right_panel_resize_watch(&self, cx: &Context<Self>) -> AnyElement {
        let shell = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let moves = shell.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = moves.update(cx, |this, cx| {
                            if this.drag_right_panel(event, cx) {
                                cx.stop_propagation();
                            }
                        });
                    }
                });
                let release = shell.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        let _ = release.update(cx, |this, cx| {
                            if this.right_resize.is_some() {
                                this.release_resizes(cx);
                            }
                        });
                    }
                });
            },
        )
        .absolute()
        .size_0()
        .into_any_element()
    }

    fn drag_right_panel(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) -> bool {
        let Some((start, width)) = self.right_resize else {
            return false;
        };
        if event.pressed_button == Some(MouseButton::Left) {
            let width = width - (event.position.x - start).as_f32();
            self.drag_resize(ResizeTarget::RightPanel, width, cx);
        } else {
            self.release_resizes(cx);
        }
        true
    }

    /// The panel's width as drawn: the user's width, widened while Windows'
    /// controls need room beside the corner's tools. The stored width stays
    /// as the user set it, so closing a Mono gives it back.
    /// It also narrows to what the window has room for, so the main area
    /// keeps `MIN_CHAT_WIDTH`; widening the window gives the width back.
    pub(super) fn right_panel_width(&self) -> f32 {
        self.workspace
            .right_panel_width()
            .min(self.right_panel_max())
            .max(self.right_panel_min)
    }
    /// Measures what the window's other columns take: the card's inset and
    /// border, as `narrowest_chat` counts them, the project rail, and the
    /// sidebar at its settled width so its slide never resizes the panel
    /// frame by frame.
    fn refresh_right_panel_beside(&mut self, cx: &App) {
        let sidebar = if self.workspace.sidebar_visible && self.session_sidebar_available(cx) {
            self.workspace.sidebar_width()
        } else {
            0.
        };
        self.right_panel_beside = 10. + self.project_rail_drawn_width() + sidebar;
    }
    /// The widest the panel may be in this window.
    fn right_panel_max(&self) -> f32 {
        crate::right_panel::max_width(
            self.viewport_width,
            self.right_panel_beside,
            MIN_CHAT_WIDTH,
            self.right_panel_min,
        )
    }
    /// Client-decorated Linux: the bar ends left of the window controls.
    fn titlebar_controls_space(&self, bar: AnyElement, window: &Window) -> AnyElement {
        let room = client_controls_width(window) - corner_controls_width(window);
        if room == 0. {
            return bar;
        }
        div()
            .w_full()
            .h(px(TITLE_BAR_HEIGHT))
            .pr(px(room))
            .child(bar)
            .into_any_element()
    }
    fn titlebar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let bar = self.titlebar_content(window, cx);
        self.titlebar_controls_space(bar, window)
    }
    fn titlebar_content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // Window navigation and session tabs share the outer shell, above the
        // rounded workspace card. Windows' controls sit in the settings
        // header's padding, so its bottom rule still runs beneath them. Session
        // bars leave them to the corner (`toggle_room`, `corner_room`).
        let controls = px(self.window_controls);
        if let Some(settings) = self.settings.clone() {
            let squared = self.layout_mode().squared();
            let lead = if squared {
                self.strip_lead(cx)
            } else {
                self.navigation_width() + 6.
            };
            let search = !self.layout_mode().is_classic() && !self.settings_nav_visible;
            let header = settings.update(cx, |v, cx| v.header(!squared, search, cx));
            return div()
                .h(px(TITLE_BAR_HEIGHT))
                .flex_shrink_0()
                .flex()
                .items_center()
                .pr(controls)
                .when(squared, |d| d.border_b_1().border_color(content(0.1)))
                .child(if squared {
                    titlebar_drag_area()
                        .w(px(lead))
                        .flex_shrink_0()
                        .into_any_element()
                } else {
                    self.navigation(cx).into_any_element()
                })
                .child(header)
                .into_any_element();
        }
        let tabs_width = px(self.tabs_width(window, cx));
        let squared = self.layout_mode().squared();
        div()
            .h(px(TITLE_BAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .when(self.layout_mode().is_classic(), |d| d.items_start())
            // Classic: the strip heads the workspace column, above a rule.
            .when(squared, |d| {
                d.border_b_1().border_color(crate::ui::stroke())
            })
            .child(if self.titlebar_holds_navigation(cx) {
                self.navigation(cx).into_any_element()
            } else {
                // The navigation floats over the sidebar's header
                // (classic_body); the strip keeps only the part it uncovers.
                titlebar_drag_area()
                    .w(px(self.strip_lead(cx)))
                    .flex_shrink_0()
                    .into_any_element()
            })
            .child(
                self.tabs_frame.clone().cached(
                    StyleRefinement::default()
                        .w(tabs_width)
                        .h(px(TITLE_BAR_HEIGHT)),
                ),
            )
            .child(if self.titlebar_holds_panel_toggle() {
                self.panel_toggle(window, cx)
            } else {
                // The toggle holds the window's corner (classic_body); the
                // strip keeps only the part an open panel leaves uncovered.
                titlebar_drag_area()
                    .w(px(self.strip_trail(cx)))
                    .flex_shrink_0()
                    .into_any_element()
            })
            .into_any()
    }

    /// The right panel toggle, padded clear of the window edge.
    fn panel_toggle(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mono = self.mono_active(cx);
        let toggle = mono || self.git.read(cx).available();
        let panel_off = self.app_view_open();
        let dot = !mono && !panel_off && self.git.read(cx).has_changes();
        let panel_active = self.workspace.right_panel_open && !panel_off;
        let tabs = if mono && panel_active {
            self.monos.clone().map(|m| {
                m.update(cx, |m, cx| {
                    m.overview_controls(
                        self.right_panel_width() >= 312. + self.window_controls,
                        window,
                        cx,
                    )
                })
            })
        } else {
            self.right_panel
                .as_ref()
                .filter(|_| panel_active && !mono)
                .map(|panel| {
                    panel
                        .read(cx)
                        .tabs
                        .clone()
                        .cached(
                            StyleRefinement::default()
                                .w(px(self.project_tabs_width(cx)))
                                .h(px(TITLE_BAR_HEIGHT)),
                        )
                        .into_any_element()
                })
        };
        let show_tabs = tabs.is_some();
        div()
            .relative()
            .w(px(self.toggle_room(cx)))
            .h(px(TITLE_BAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .map(|d| {
                if !toggle {
                    return d
                        .pl_1p5()
                        .pr(px(12. + self.window_controls))
                        .child(self.file_search_button(cx));
                }
                let ink = if panel_off {
                    content(0.25)
                } else if panel_active && !self.layout_mode().squared() {
                    content(1.)
                } else {
                    content(0.5)
                };
                d.child(
                    div()
                        .h_full()
                        .w_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .pl(px(if show_tabs && !self.layout_mode().squared() {
                            CORNER_TABS_LEAD
                        } else {
                            6.
                        }))
                        .pr(px(12. + self.window_controls))
                        .when_some(tabs, |d, tabs| {
                            d.child(tabs)
                                .when(!mono, |d| d.child(titlebar_drag_area().flex_1().min_w_0()))
                        })
                        .children(self.project_diff_stat(cx))
                        .child(self.file_search_button(cx).mx(px(CORNER_CONTROL_GAP)))
                        .child(
                            div()
                                .id("toggle-right-panel")
                                .debug_selector(|| "toggle-right-panel".into())
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .role(Role::Button)
                                .aria_label(self.toggle_right_panel_label(dot))
                                .aria_toggled(if panel_active {
                                    gpui::Toggled::True
                                } else {
                                    gpui::Toggled::False
                                })
                                .group("toggle-right-panel")
                                .cursor_pointer()
                                .size(px(24.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_md()
                                .when(!panel_off, |d| d.hover(|s| s.bg(content(0.1))))
                                .child(
                                    div()
                                        .relative()
                                        .size(px(14.))
                                        .child(icon("sidebar-right", 14.).text_color(ink).when(
                                            !panel_off,
                                            |i| {
                                                i.group_hover("toggle-right-panel", |s| {
                                                    s.text_color(content(1.))
                                                })
                                            },
                                        ))
                                        .when(dot, |d| {
                                            d.child(
                                                div()
                                                    .absolute()
                                                    .top(px(-2.))
                                                    .right(px(-2.))
                                                    .size(px(6.))
                                                    .rounded_full()
                                                    .bg(accent_color()),
                                            )
                                        }),
                                )
                                .when(!panel_off, |d| {
                                    d.on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_right_panel(window, cx)
                                    }))
                                }),
                        ),
                )
            })
            .when(show_tabs && !self.layout_mode().squared(), |d| {
                // The card has 6px of outer padding and a 1px right border.
                // Keep the rule on its divider even during the opening slide.
                let offset = self.toggle_room(cx) - (self.right_drawn + 7.);
                d.child(
                    self.right_panel_resize_handle("titlebar-right-panel-resize", cx)
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(offset - 2.5))
                        .child(
                            div()
                                .id("project-tabs-separator")
                                .debug_selector(|| "project-tabs-separator".into())
                                .absolute()
                                .left(px(2.5))
                                .top(px((TITLE_BAR_HEIGHT - 16.) / 2.))
                                .w(px(1.))
                                .h(px(16.))
                                .bg(crate::ui::stroke())
                                .when(
                                    self.right_resize.is_some() || self.right_resize_hovered,
                                    |d| d.bg(content(0.16)),
                                )
                                .group_hover("resize-handle", |s| s.bg(content(0.16))),
                        ),
                )
            })
            .into_any()
    }
    fn project_diff_stat(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let width = self.diff_stat_room(cx);
        // With no Changes tab, the stat marks the open Changes pane.
        let selected = self.workspace.right_panel_open
            && !self.app_view_open()
            && self
                .right_panel
                .as_ref()
                .is_some_and(|p| p.read(cx).tab(cx) == crate::right_panel::RightTab::Changes);
        (width > 0.).then(|| {
            crate::ui::diff_stat(self.git.read(cx).stats().as_ref(), width)
                .when(selected, |d| d.bg(content(0.1)))
                .when(!self.app_view_open(), |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(content(0.1)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.ensure_right_panel(window, cx);
                            let panel = this.right_panel.clone().unwrap();
                            let previous = panel.read(cx).tab(cx);
                            let changes = crate::right_panel::RightTab::Changes;
                            if previous != changes {
                                this.corner_reveal = Some(crate::project_tabs::TabReveal::new(
                                    changes,
                                    previous,
                                    crate::motion::now(cx),
                                ));
                            }
                            panel.update(cx, |panel, cx| panel.select(changes, cx));
                            this.set_right_panel_open(true, window, cx);
                            panel.update(cx, |panel, cx| panel.focus_pane(window, cx));
                            this.invalidate_chrome(cx);
                            cx.notify();
                        }))
                })
                .into_any_element()
        })
    }
    /// `text (keys)` with the command's shortcut in effect, if any.
    fn titled(&self, text: &str, command: &commands::Command) -> String {
        command.titled(text, &self.workspace.preferences.keybindings)
    }
    fn hinted(&self, action: MenuAction, command: &commands::Command) -> MenuAction {
        match command.label(&self.workspace.preferences.keybindings) {
            Some(keys) => action.shortcut(keys),
            None => action,
        }
    }
    fn toggle_sidebar_label(&self) -> String {
        self.titled("Toggle Sidebar", &commands::TOGGLE_SIDEBAR)
    }
    fn toggle_right_panel_label(&self, dot: bool) -> String {
        let keys = commands::TOGGLE_RIGHT_PANEL.label(&self.workspace.preferences.keybindings);
        let detail = keys
            .into_iter()
            .chain(dot.then(|| "uncommitted changes".to_owned()))
            .collect::<Vec<_>>();
        if detail.is_empty() {
            "Toggle right sidebar".into()
        } else {
            format!("Toggle right sidebar ({})", detail.join(", "))
        }
    }
    fn file_search_button(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let label = self.titled("Search files", &commands::GO_TO_FILE);
        icon_button("titlebar-file-search", label, "search")
            .debug_selector(|| "titlebar-file-search".into())
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| this.open_quick_open(false, window, cx)))
    }
    fn diff_stat_room(&self, cx: &App) -> f32 {
        if self.mono_active(cx) || !self.git.read(cx).available() {
            return 0.;
        }
        let natural = crate::ui::diff_stat_width(self.git.read(cx).stats().as_ref());
        if !self.workspace.right_panel_open || self.app_view_open() {
            return natural;
        }
        let controls = crate::right_panel::tab_icons_width(self.right_tab_count(cx))
            + 6.
            + CORNER_BUTTONS_WIDTH
            + 12.
            + self.window_controls;
        natural.min((self.right_panel_width() - controls).max(48.))
    }
    fn project_tabs_width(&self, cx: &App) -> f32 {
        let padding = if self.layout_mode().squared() {
            24.
        } else {
            12.
        };
        (self.right_panel_width()
            - self.diff_stat_room(cx)
            - CORNER_BUTTONS_WIDTH
            - padding
            - self.window_controls)
            .clamp(
                crate::right_panel::tab_icons_width(self.right_tab_count(cx)),
                crate::right_panel::tabs_width(self.right_tab_count(cx)),
            )
    }
    /// Explorer and History, and Terminal when it lives in the panel. Changes
    /// opens from the diff stat instead.
    fn right_tab_count(&self, cx: &App) -> usize {
        2 + usize::from(self.terminal_placement(cx) == Placement::Panel)
    }
    /// The toggle's room at the end of the strip: 6px, the button, 12px.
    fn toggle_room(&self, cx: &App) -> f32 {
        if self.layout_mode().squared() {
            return self.corner_room(cx);
        }
        // Client-drawn window controls hold the corner's right end.
        let controls = self.window_controls;
        if self.mono_active(cx) || self.git.read(cx).available() {
            if self.workspace.right_panel_open && !self.app_view_open() {
                if self.mono_active(cx) {
                    let minimum = if self.right_panel_width() >= 312. + controls {
                        312.
                    } else {
                        252.
                    };
                    return (self.right_drawn + 7.).max(minimum + controls);
                }
                // Follow the rounded panel's left edge, including the card's
                // right inset, while keeping room for all controls when narrow.
                (self.right_drawn + 7.).max(
                    CORNER_TABS_LEAD
                        + self.project_tabs_width(cx)
                        + self.diff_stat_room(cx)
                        + CORNER_BUTTONS_WIDTH
                        + 12.
                        + controls,
                )
            } else {
                6. + self.diff_stat_room(cx) + CORNER_BUTTONS_WIDTH + 12. + controls
            }
        } else {
            6. + 24. + 12. + controls
        }
    }
    /// Classic: the strip's room after its tabs, wherever the toggle
    /// overhangs an open right panel.
    fn strip_trail(&self, cx: &App) -> f32 {
        (self.toggle_room(cx) - self.right_drawn).max(0.)
    }
    fn menu_open(&self, target: &MenuTarget) -> bool {
        self.menu
            .as_ref()
            .is_some_and(|open| open.target == *target)
    }
    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            self.clear_context_selection();
            self.repaint_chrome(cx);
            cx.notify();
        }
    }
    pub(crate) fn open_menu(
        &mut self,
        target: MenuTarget,
        anchor: Anchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_preview(cx);
        // Close the previous menu first, so the new one remembers the focus
        // that was there before either opened.
        self.menu = None;
        let mut events = Vec::new();
        let spec = self.menu_items(&target, &mut events, window, cx);
        let menu = cx.new(|cx| {
            Menu::new(spec.label, spec.items, window, cx)
                .width(spec.width)
                .style(spec.style)
        });
        events.push(
            cx.subscribe_in(&menu, window, |this, _, event: &MenuEvent, window, cx| {
                // A pick that keeps its menu open updates the menu in place.
                if let MenuEvent::Picked(id, row) = event
                    && let Some(open) = this.menu.as_ref()
                    && open.menu.read(cx).keeps_open(id)
                {
                    let (menu, target) = (open.menu.clone(), open.target.clone());
                    this.run_menu(target.clone(), id, *row, window, cx);
                    let items = this.menu_items(&target, &mut Vec::new(), window, cx).items;
                    menu.update(cx, |menu, cx| menu.replace_items(items, cx));
                    return;
                }
                let Some(open) = this.menu.take() else {
                    return;
                };
                let target = open.target.clone();
                let picked = matches!(event, MenuEvent::Picked(..));
                if let MenuEvent::Picked(id, row) = event {
                    this.run_menu(target, id, *row, window, cx);
                }
                this.clear_context_selection();
                if picked {
                    this.invalidate_chrome(cx);
                } else {
                    this.repaint_chrome(cx);
                }
                cx.notify();
            }),
        );
        self.menu = Some(ShellMenu {
            target,
            anchor,
            menu,
            side: spec.side,
            align: spec.align,
            gap: spec.gap,
            _events: events,
        });
        self.repaint_chrome(cx);
        cx.notify();
    }
    fn menu_items(
        &self,
        target: &MenuTarget,
        events: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> MenuSpec {
        let title = |id: &i64| {
            self.session_metadata(*id, cx)
                .map(|m| m.display_title())
                .unwrap_or_default()
        };
        match target {
            MenuTarget::TerminalTab(ix) => MenuSpec::new(
                "Terminal tab actions".into(),
                self.terminal_tab_menu(*ix),
                160.,
                MenuStyle::Explorer,
            ),
            MenuTarget::RunningTerminals => MenuSpec::new(
                "Running terminals".into(),
                self.running_terminals_menu(cx),
                192.,
                MenuStyle::Explorer,
            )
            .above(),
            MenuTarget::Actions => MenuSpec::new(
                "Actions".into(),
                self.actions_menu(),
                200.,
                MenuStyle::Explorer,
            )
            .above(),
            MenuTarget::NewTab => MenuSpec::new(
                "New tab".into(),
                vec![
                    self.hinted(
                        MenuAction::new("session", "New Session").icon("plus"),
                        &commands::NEW_SESSION,
                    )
                    .into(),
                    self.hinted(
                        MenuAction::new("terminal", "New Terminal").icon("terminal"),
                        &commands::TOGGLE_TERMINAL,
                    )
                    .into(),
                ],
                200.,
                MenuStyle::Explorer,
            ),
            MenuTarget::Tab(_)
            | MenuTarget::MonoTab(_)
            | MenuTarget::SearchTab
            | MenuTarget::AppTab(_) => {
                let tab = match target {
                    MenuTarget::Tab(id) => TitleTab::Session(*id),
                    MenuTarget::MonoTab(id) => self.mono_tab(id.clone()),
                    MenuTarget::SearchTab => TitleTab::Search,
                    MenuTarget::AppTab(view) => TitleTab::App(*view),
                    _ => unreachable!(),
                };
                let tabs = self.visible_tabs(cx);
                let ix = tabs.iter().position(|entry| *entry == tab).unwrap_or(0);
                let count = tabs.len();
                let closable = tab.session().is_none_or(|id| self.tab_can_close(id, cx));
                let pinned = self.tab_pinned(&tab);
                let mut items = vec![
                    MenuAction::new(
                        if pinned { "unpin" } else { "pin" },
                        if pinned { "Unpin Tab" } else { "Pin Tab" },
                    )
                    .into(),
                    MenuItem::Separator,
                    self.hinted(
                        MenuAction::new("close", "Close Tab").disabled(!closable),
                        &commands::CLOSE_PANE,
                    )
                    .into(),
                    MenuItem::Separator,
                    MenuAction::new("others", "Close Other Tabs")
                        .disabled(count < 2)
                        .into(),
                    MenuAction::new("right", "Close Tabs to the Right")
                        .disabled(ix + 1 >= count)
                        .into(),
                    MenuAction::new("left", "Close Tabs to the Left")
                        .disabled(ix == 0)
                        .into(),
                    self.hinted(
                        MenuAction::new("all", "Close All Tabs").disabled(count < 2 && !closable),
                        &commands::CLOSE_ALL_TABS,
                    )
                    .into(),
                ];
                // Closing a tab keeps its session; archive also hides it from
                // the active history while preserving everything on disk.
                if let Some((_id, meta)) = tab
                    .session()
                    .and_then(|id| self.session_metadata(id, cx).map(|m| (id, m)))
                    .filter(|(_, m)| m.summary.has_messages)
                {
                    let archived = meta.summary.archived;
                    items.extend([
                        MenuItem::Separator,
                        MenuAction::new("archive", if archived { "Unarchive" } else { "Archive" })
                            .into(),
                        MenuAction::new("delete", "Delete").danger().into(),
                    ]);
                }
                MenuSpec::new(
                    format!(
                        "Tab actions for {}",
                        match &tab {
                            TitleTab::Session(id) => title(id),
                            TitleTab::Search => "Search".into(),
                            TitleTab::App(view) => view.label().into(),
                            TitleTab::Mono { id, .. } => self
                                .monos
                                .as_ref()
                                .and_then(|m| m.read(cx).label(id))
                                .unwrap_or_default(),
                        }
                    )
                    .into(),
                    items,
                    244.,
                    MenuStyle::Explorer,
                )
            }
            MenuTarget::Session(id) => MenuSpec::new(
                format!("Session actions for {}", title(id)).into(),
                self.session_menu_items(*id, cx),
                228.,
                MenuStyle::Explorer,
            ),
            MenuTarget::Folder(folder) => MenuSpec::new(
                "Folder actions".into(),
                self.folder_menu_items(folder, events, cx),
                228.,
                MenuStyle::Explorer,
            ),
            MenuTarget::TerminalDock => {
                let side = self
                    .workspace
                    .dock(&self.workspace.project)
                    .map_or(DockSide::Bottom, |d| d.side);
                MenuSpec::new(
                    "Move terminal".into(),
                    [
                        ("bottom", "Dock Bottom", DockSide::Bottom),
                        ("top", "Dock Top", DockSide::Top),
                        ("left", "Dock Left", DockSide::Left),
                        ("right", "Dock Right", DockSide::Right),
                    ]
                    .into_iter()
                    .map(|(id, label, s)| MenuAction::new(id, label).checked(s == side).into())
                    .collect(),
                    160.,
                    MenuStyle::Explorer,
                )
            }
            MenuTarget::SessionFilter => {
                let spec = MenuSpec::new(
                    "Filter sessions".into(),
                    self.filter_menu_items(cx),
                    228.,
                    MenuStyle::Filter,
                );
                if self.layout_mode().is_classic() {
                    MenuSpec {
                        align: Some(Align::End),
                        gap: Some(2.),
                        ..spec
                    }
                } else {
                    spec
                }
            }
            MenuTarget::SidebarOptions => MenuSpec {
                align: Some(Align::Start),
                ..MenuSpec::new(
                    "Sidebar options".into(),
                    self.sidebar_options_menu_items(),
                    184.,
                    MenuStyle::Filter,
                )
            },
            MenuTarget::ProjectRailAdd => MenuSpec::new(
                "Open project".into(),
                vec![
                    MenuAction::new("open-project", "Open folder…")
                        .icon("folder-add")
                        .into(),
                    MenuAction::new("open-remote-project", "Open folder on a machine…")
                        .icon("globe")
                        .into(),
                ],
                230.,
                MenuStyle::Explorer,
            ),
            MenuTarget::CompactProjectPicker => {
                let (monos, active) = self
                    .monos
                    .as_ref()
                    .filter(|_| self.layout_mode().is_classic() && self.workspace.preferences.monos)
                    .map(|manager| {
                        let manager = manager.read(cx);
                        (
                            manager.picker_monos(),
                            manager.active_id().map(str::to_owned),
                        )
                    })
                    .unwrap_or_default();
                let picker = cx.new(|cx| {
                    ProjectPicker::new(self.workspace.projects(), &self.workspace.project, cx)
                        .appearance(self.appearances.read(cx).all().clone())
                        .allow_remote()
                        .monos(monos, active, cx)
                });
                events.push(cx.subscribe_in(
                    &picker,
                    window,
                    |this, _, picked: &ProjectPicked, window, cx| {
                        this.close_menu(cx);
                        match picked {
                            ProjectPicked::Project(path) => {
                                this.select_project(path.clone(), window, cx)
                            }
                            ProjectPicked::Mono(id) => {
                                if let Some(monos) = this.monos.clone() {
                                    monos.update(cx, |m, cx| m.open(id, window, cx));
                                }
                            }
                            ProjectPicked::New => this.open_project(cx),
                            ProjectPicked::Remote => {
                                this.open_remote_project(window, cx);
                                return;
                            }
                        }
                        this.focus_active(window, cx);
                        this.invalidate_chrome(cx);
                        cx.notify();
                    },
                ));
                let focus = picker.read(cx).search_focus(cx);
                MenuSpec::new(
                    "Switch project".into(),
                    vec![MenuItem::Custom(picker.into(), focus)],
                    286.,
                    MenuStyle::Switcher,
                )
            }
            // The worktree switcher's menu under the project header.
            MenuTarget::Header => {
                let picker = cx.new(|cx| {
                    ProjectPicker::new(self.workspace.projects(), &self.workspace.project, cx)
                        .appearance(self.appearances.read(cx).all().clone())
                        .allow_remote()
                });
                events.push(cx.subscribe_in(
                    &picker,
                    window,
                    |this, _, picked: &ProjectPicked, window, cx| {
                        this.close_menu(cx);
                        match picked {
                            ProjectPicked::Project(path) if *path != this.workspace.project => {
                                this.select_project(path.clone(), window, cx)
                            }
                            ProjectPicked::Project(_) | ProjectPicked::Mono(_) => {}
                            ProjectPicked::New => this.open_project(cx),
                            ProjectPicked::Remote => {
                                this.open_remote_project(window, cx);
                                return;
                            }
                        }
                        this.focus_active(window, cx);
                        this.invalidate_chrome(cx);
                        cx.notify();
                    },
                ));
                let focus = picker.read(cx).search_focus(cx);
                let branch = self
                    .worktree_focus
                    .get(&self.workspace.project)
                    .and_then(|focus| focus.branch.clone())
                    .or_else(|| {
                        monocode_core::git::Checkout::find(std::path::Path::new(
                            &self.workspace.project,
                        ))?
                        .branch()
                    });
                let worktree = MenuAction::new("switch-worktree", "Switch worktree")
                    .icon("folder-tree")
                    .flyout(self.worktree_flyout(events, window, cx));
                MenuSpec::new(
                    format!("{} menu", self.project_label(&self.workspace.project, cx)).into(),
                    vec![
                        match branch {
                            Some(branch) => worktree.value(branch),
                            None => worktree,
                        }
                        .into(),
                        MenuItem::Separator,
                        MenuAction::new("switch-project", "Switch project")
                            .icon("folder")
                            .flyout(Flyout {
                                view: picker.into(),
                                width: 286.,
                                padding: 0.,
                                height: None,
                                max_height: Some(380.),
                                focus: Some(focus),
                                surface: None,
                            })
                            .into(),
                        MenuAction::new("project-settings", "Project settings")
                            .icon("sliders")
                            .flyout(self.project_settings_flyout(events, window, cx))
                            .into(),
                        MenuAction::new("open-remote-project", "Open folder on a machine…")
                            .icon("globe")
                            .into(),
                        self.hinted(
                            MenuAction::new("settings", "Settings").icon("settings"),
                            &commands::SETTINGS,
                        )
                        .into(),
                    ],
                    240.,
                    MenuStyle::Switcher,
                )
            }
            MenuTarget::ProjectRailGroup(id) => {
                let controls = self.project_rail_group_controls(id, events, window, cx);
                MenuSpec::new(
                    "Project group actions".into(),
                    vec![
                        MenuItem::Custom(controls.clone().into(), controls.read(cx).focus(cx)),
                        MenuItem::Separator,
                        MenuAction::new("delete-project-group", "Delete group")
                            .icon("trash")
                            .description("Projects will become ungrouped")
                            .danger()
                            .into(),
                    ],
                    260.,
                    MenuStyle::Group,
                )
            }
            // The project's appearance controls and actions.
            MenuTarget::Project { path, rail } => {
                let controls = self.project_appearance_controls(path, events, window, cx);
                let mut items: Vec<MenuItem> = vec![
                    MenuItem::Custom(controls.clone().into(), controls.read(cx).focus(cx)),
                    MenuItem::Separator,
                    MenuAction::new("project-theme", "Theme colors")
                        .icon("palette")
                        .into(),
                    MenuAction::new("background", "Background image")
                        .icon("image-add")
                        .into(),
                ];
                if *rail {
                    let mut groups = vec![MenuAction::new("project-group:new", "New group…")];
                    if self.workspace.project_rail_assignments().contains_key(path) {
                        groups.push(MenuAction::new("project-group:", "No group"));
                    }
                    groups.extend(self.workspace.project_rail_groups().iter().map(|group| {
                        MenuAction::new(format!("project-group:{}", group.id), group.name.clone())
                            .checked(
                                self.workspace.project_rail_assignments().get(path)
                                    == Some(&group.id),
                            )
                    }));
                    let pinned = self.workspace.project_rail_pinned().contains(path);
                    items.extend([
                        MenuAction::new("project-group", "Move to group")
                            .icon("folder-tree")
                            .submenu(groups)
                            .into(),
                        MenuAction::new(
                            "pin",
                            if pinned {
                                "Unpin project"
                            } else {
                                "Pin project"
                            },
                        )
                        .icon(if pinned { "pin-off" } else { "pin" })
                        .into(),
                    ]);
                }
                let peers = self.workspace.project_peers(path);
                if peers.len() > 1 {
                    let ix = peers.iter().position(|p| p == path).unwrap_or(0);
                    let (first, last) = (ix == 0, ix + 1 == peers.len());
                    let (back, forward) = if self.layout_mode().is_classic() {
                        ("Move up", "Move down")
                    } else {
                        ("Move left", "Move right")
                    };
                    let step = |id, label, command, disabled| {
                        self.hinted(MenuAction::new(id, label).disabled(disabled), command)
                    };
                    items.push(
                        MenuAction::new("move", "Move")
                            .icon("chevrons-up-down")
                            .submenu(vec![
                                step("move:back", back, &commands::MOVE_PROJECT_BACK, first),
                                step(
                                    "move:forward",
                                    forward,
                                    &commands::MOVE_PROJECT_FORWARD,
                                    last,
                                ),
                                MenuAction::new("move:start", "Move to start").disabled(first),
                                MenuAction::new("move:end", "Move to end").disabled(last),
                            ])
                            .into(),
                    );
                }
                items.extend([
                    MenuAction::new("reveal", commands::REVEAL_LABEL)
                        .icon("folder-open")
                        .into(),
                    self.external_editor_menu(path).into(),
                    MenuItem::Separator,
                    self.project_notification_menu(path).into(),
                    MenuItem::Separator,
                    MenuAction::new("archive", "Archive").icon("archive").into(),
                    MenuAction::new("delete", "Delete")
                        .icon("trash")
                        .danger()
                        .into(),
                ]);
                MenuSpec::new(
                    format!("Project actions for {}", basename(path)).into(),
                    items,
                    260.,
                    MenuStyle::Group,
                )
                .beside()
            }
        }
    }
    fn run_menu(
        &mut self,
        target: MenuTarget,
        action: &str,
        row: Option<Bounds<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            MenuTarget::TerminalTab(ix) => self.run_terminal_tab_menu(ix, action, window, cx),
            MenuTarget::RunningTerminals => self.run_running_terminals_menu(action, window, cx),
            MenuTarget::Actions => self.run_actions_menu(action, window, cx),
            MenuTarget::NewTab => match action {
                "terminal" => self.new_title_terminal(window, cx),
                _ => self.new_chat(cx),
            },
            MenuTarget::TerminalDock => {
                let side = match action {
                    "top" => DockSide::Top,
                    "left" => DockSide::Left,
                    "right" => DockSide::Right,
                    _ => DockSide::Bottom,
                };
                self.set_dock_side(side, cx);
            }
            MenuTarget::SessionFilter => self.change_session_filter(action, cx),
            MenuTarget::SidebarOptions => self.change_sidebar_option(action, cx),
            MenuTarget::Tab(id) => match action {
                "archive" => self.toggle_archive(id, cx),
                "delete" => self.confirm_delete_sessions(vec![id], window, cx),
                _ => self.run_title_tab_menu(TitleTab::Session(id), action, window, cx),
            },
            MenuTarget::MonoTab(id) => {
                self.run_title_tab_menu(self.mono_tab(id), action, window, cx)
            }
            MenuTarget::SearchTab => self.run_title_tab_menu(TitleTab::Search, action, window, cx),
            MenuTarget::AppTab(view) => {
                self.run_title_tab_menu(TitleTab::App(view), action, window, cx)
            }
            MenuTarget::Session(id) => self.run_session_menu(id, action, window, cx),
            MenuTarget::Folder(folder) => self.run_folder_menu(folder, action, window, cx),
            MenuTarget::ProjectRailAdd => match action {
                "open-project" => self.open_project(cx),
                "open-remote-project" => self.open_remote_project(window, cx),
                _ => {}
            },
            MenuTarget::CompactProjectPicker => {}
            MenuTarget::ProjectRailGroup(id) => {
                if action == "delete-project-group" {
                    self.workspace.delete_project_rail_group(&id);
                    self.save(cx);
                    self.projects_frame.update(cx, |_, cx| cx.notify());
                }
            }
            MenuTarget::Header => {
                // "Project settings" opens the project's menu beside its row.
                if action == "settings" {
                    self.open_settings(crate::settings::Section::General, window, cx);
                } else if action == "open-remote-project" {
                    self.open_remote_project(window, cx);
                } else if action == "project-settings" {
                    let at = row
                        .map_or_else(Point::default, |r| Point::new(r.right(), r.top() - px(8.)));
                    let target = MenuTarget::Project {
                        path: self.workspace.project.clone(),
                        rail: false,
                    };
                    self.open_menu(target, Anchor::Point(at), window, cx);
                }
            }
            MenuTarget::Project { path, .. } => {
                if action == "pin" {
                    self.toggle_project_rail_pin(&path, cx);
                } else if action == "project-group:new" {
                    let id = self.create_project_rail_group(Some(&path), cx);
                    let at = row.map_or_else(Point::default, |r| Point::new(r.left(), r.top()));
                    self.open_menu(
                        MenuTarget::ProjectRailGroup(id),
                        Anchor::Point(at),
                        window,
                        cx,
                    );
                } else if let Some(group) = action.strip_prefix("project-group:") {
                    self.assign_project_rail_group(&path, group, cx);
                } else if let Some(direction) = action.strip_prefix("move:") {
                    let moved = match direction {
                        "back" => self.workspace.step_project_order(&path, -1),
                        "forward" => self.workspace.step_project_order(&path, 1),
                        "start" => self.workspace.move_project_to_end(&path, -1),
                        _ => self.workspace.move_project_to_end(&path, 1),
                    };
                    if moved {
                        self.project_order_changed(&path, cx);
                    }
                } else if action == "reveal" {
                    if is_remote_path(&path) {
                        self.error = Some("Remote folders stay on their host machine.".into());
                        cx.notify();
                    } else {
                        crate::file_editor::reveal(std::path::Path::new(&path), cx).detach();
                    }
                } else if action == "project-theme" {
                    self.open_project_theme(path, window, cx);
                } else if action == "background" {
                    self.open_background_dialog(path, window, cx);
                } else if action == "archive" {
                    self.archive_project(&path, window, cx);
                } else if action == "delete" {
                    self.confirm_delete_project(path, window, cx);
                } else if let Some(editor) = action
                    .strip_prefix("external-editor:")
                    .filter(|editor| *editor != "none")
                {
                    self.open_in_external_editor(editor, &path, cx);
                } else if action.starts_with("mute:") {
                    self.run_project_notification_menu(&path, action, window, cx);
                }
            }
        }
    }
    fn move_current_project(&mut self, step: isize, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            return;
        }
        let path = self.workspace.project.clone();
        if self.workspace.step_project_order(&path, step) {
            self.project_order_changed(&path, cx);
        }
    }
    /// Saves a new project order and keeps the moved project in view.
    fn project_order_changed(&mut self, path: &str, cx: &mut Context<Self>) {
        self.reveal_space(path);
        self.save(cx);
        self.invalidate_chrome(cx);
        self.projects_frame.update(cx, |_, cx| cx.notify());
        cx.notify();
    }
    /// `Project: Previous/Next` along the project rail.
    fn step_project(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            return;
        }
        let projects = self.workspace.visible_project_order();
        if let Some(next) = adjacent(&projects, Some(&self.workspace.project), step)
            && next != self.workspace.project
        {
            self.select_project(next, window, cx);
        }
    }
    fn close_other_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active_title_tab(cx) else {
            return;
        };
        // Pins survive the bulk closes, as in the tab menu.
        let tabs = self
            .strip_tabs(cx)
            .into_iter()
            .filter(|tab| *tab != active)
            .collect::<Vec<_>>();
        self.close_title_tabs(&tabs, Some(active), window, cx);
    }
    fn activate_tab(&mut self, slot: isize, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = self.visible_tabs(cx);
        let index = if slot < 0 {
            tabs.len().saturating_sub(1)
        } else {
            slot as usize
        };
        if let Some(tab) = tabs.get(index) {
            self.open_title_tab(tab, window, cx);
        }
    }
}
/// Highlight only the existing hairline; its parent keeps the wider, transparent
/// grab area centered on that line. The wash brightens the underlying border.
fn resize_border(vertical: bool, dragging: bool) -> gpui::Div {
    div()
        .absolute()
        .bg(content(0.12))
        .opacity(if dragging { 1. } else { 0. })
        .group_hover("resize-handle", |s| s.opacity(1.))
        .map(|d| {
            if vertical {
                d.top_0()
                    .h_full()
                    .left(gpui::relative(0.5))
                    .ml(px(-0.5))
                    .w(px(1.))
            } else {
                d.left_0()
                    .w_full()
                    .top(gpui::relative(0.5))
                    .mt(px(-0.5))
                    .h(px(1.))
            }
        })
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        let _frame_guard = crate::store::frame_lock_guard();
        self.render_frame(window, cx)
    }
}
impl Shell {
    fn render_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(id) = self.pending_composer_focus.take()
            && self.active_session() == Some(id)
            && let Some(focus) = self
                .sessions
                .view(id)
                .map(|view| view.read(cx).composer_focus(cx))
        {
            self.review_focused = false;
            self.clear_session_terminal_focus(id);
            window.focus(&focus, cx);
        }
        if let Some(m) = &self.monos {
            m.read(cx).hide_html(cx);
        }
        #[cfg(test)]
        {
            self.render_passes += 1;
        }
        self.read_window_facts(window, cx);
        self.refresh_right_panel_beside(cx);
        // State settled while drawing gets no notify, so it syncs after the frame.
        let mut settled = false;
        if let Some((id, tab)) = self.pending_review.take()
            && self.workspace.tab_of(id).is_some()
        {
            self.focus_pane(id, window, cx);
            self.open_review(tab, window, cx);
            settled = true;
        }
        // A pane that left the screen mid-slide would keep its review alive.
        if self.review_slide.as_ref().is_some_and(|(id, _, _)| {
            let tab = self.workspace.tab_of(*id);
            tab.is_none() || tab != self.workspace.active_tab()
        }) {
            self.review_slide = None;
        }
        if cx.reduce_motion()
            && (self.sidebar_slide.is_some()
                || self.right_slide.is_some()
                || self.review_slide.is_some())
        {
            self.sidebar_slide = None;
            self.right_slide = None;
            self.review_slide = None;
            self.sync_right_panel(cx);
            settled = true;
        }
        self.sidebar_fraction = match &self.sidebar_slide {
            Some(slide) => {
                let (fraction, done) = slide.at(crate::motion::now(cx));
                if done {
                    self.sidebar_slide = None;
                    settled = true;
                } else {
                    window.request_animation_frame();
                }
                fraction
            }
            None => {
                let visible = if self.settings.is_some() {
                    self.settings_nav_visible
                } else {
                    self.workspace.sidebar_visible
                };
                if visible { 1. } else { 0. }
            }
        };
        // The classic layout's settings nav is the project rail, which stays.
        if self.settings.is_some() && self.layout_mode().is_classic() {
            self.sidebar_fraction = 1.;
        }
        let sidebar_width = self.workspace.sidebar_width() * self.sidebar_fraction;
        let full = self.right_panel_width();
        let right_width = match &self.right_slide {
            Some(slide) => {
                let (width, done) = slide.at(crate::motion::now(cx));
                if done {
                    self.right_slide = None;
                    settled = true;
                    self.sync_right_panel(cx);
                    if self.workspace.right_panel_open
                        && !self.mono_active(cx)
                        && let Some(panel) = self.right_panel.clone()
                    {
                        panel.update(cx, |p, cx| p.finish_opening(window, cx));
                    }
                } else {
                    window.request_animation_frame();
                }
                width
            }
            None => full,
        };
        let right_shown = self.right_panel_shown(cx);
        self.right_drawn = if right_shown { right_width } else { 0. };
        if settled {
            cx.defer_in(window, |this, window, cx| this.sync(window, cx));
        }
        crate::link_menu::LinkMenus::attach(div(), &self.link_menus)
            .id("monocode-workspace")
            .relative()
            .role(Role::Application)
            .aria_label(crate::app_menu::APP_NAME)
            .key_context("Workspace")
            .track_focus(&self.focus)
            .capture_key_up(cx.listener(|this, _, _, _| this.archive_shortcut_held = false))
            .on_action(cx.listener(|this, _: &ArchiveSession, window, cx| {
                this.archive_active_session(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &crate::input::Undo, window, cx| {
                    this.undo_archive(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, open: &crate::image_lightbox::Open, window, cx| {
                    let view = cx.new(|cx| {
                        crate::image_lightbox::ImageLightbox::new(open.clone(), window, cx)
                    });
                    let closed =
                        cx.subscribe(&view, |this, _, _: &crate::image_lightbox::Closed, cx| {
                            this.image_lightbox = None;
                            cx.notify();
                        });
                    this.image_lightbox = Some((view, closed));
                    cx.notify();
                }),
            )
            .flex()
            .flex_col()
            .size_full()
            .bg(shell_fill())
            .text_color(content(1.))
            .font_family(crate::fonts::UI)
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                if this.session_preview.as_ref().is_some_and(|preview| {
                    !preview
                        .surface
                        .get()
                        .is_some_and(|bounds| bounds.contains(&event.position))
                }) {
                    this.close_preview(cx);
                }
            }))
            .on_action(
                cx.listener(|this, event: &crate::inbox::OpenWorkLink, window, cx| {
                    this.open_work_link(&event.0, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, event: &crate::file_editor::OpenPath, window, cx| {
                    this.open_path_link(&event.0, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::Quit, window, cx| this.request_quit(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &GoToFile, window, cx| {
                    this.open_quick_open(false, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_quick_open(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings(crate::settings::Section::General, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenInbox, window, cx| this.open_inbox(window, cx)))
            .on_action(cx.listener(|this, _: &OpenNotes, window, cx| this.open_notes(window, cx)))
            .on_action(cx.listener(|this, _: &CheckForUpdates, _, cx| {
                this.notification_state
                    .updater
                    .update(cx, |updater, cx| updater.check(true, cx));
            }))
            .on_action(|_: &MinimizeWindow, window, _| window.minimize_window())
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.step_ui_scale(1, cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.step_ui_scale(-1, cx)))
            .on_action(cx.listener(|this, _: &ResetZoom, _, cx| this.step_ui_scale(0, cx)))
            .on_action(cx.listener(|this, _: &Reload, window, cx| this.request_reload(window, cx)))
            .on_action(cx.listener(|this, _: &SidebarAppearance, window, cx| {
                this.open_settings(crate::settings::Section::Appearance, window, cx)
            }))
            .on_action(|_: &About, window, cx| {
                let detail = format!("Version {}", crate::notifications::updater::version());
                drop(window.prompt(
                    gpui::PromptLevel::Info,
                    crate::app_menu::APP_NAME,
                    Some(&detail),
                    &["OK"],
                    cx,
                ));
            })
            .on_action(|_: &ZoomWindow, window, _| window.zoom_window())
            .on_action(
                cx.listener(|this, _: &session_groups::RenameSidebarItem, window, cx| {
                    this.rename_sidebar_item(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &NewCodex, window, cx| {
                // ⌘T in the focused dock opens another terminal there.
                if this.dock_focused(window, cx).is_some() {
                    this.new_terminal(window, cx);
                } else {
                    this.new_chat(cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &crate::file_editor::ToggleAutosave, _, cx| {
                    this.update_preferences(cx, |p| p.autosave = !p.autosave);
                    this.save(cx);
                    cx.notify();
                }),
            )
            .on_action(cx.listener(|this, _: &NewClaude, _, cx| this.create(Kind::Claude, cx)))
            .on_action(cx.listener(|this, _: &NewInProject, window, cx| {
                this.open_project_picker(window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenProject, _, cx| this.open_project(cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                // A pinned tab stays put: ⌘W only closes what sits inside
                // it, a dock terminal, a review file or one pane of a split.
                let pinned = this.active_title_tab(cx).filter(|tab| this.tab_pinned(tab));
                if pinned
                    .as_ref()
                    .is_some_and(|tab| !matches!(tab, TitleTab::Session(_)))
                {
                    return;
                }
                if let Some(view) = this.active_app_view.filter(|_| this.settings.is_none()) {
                    if this.layout_mode().is_classic() {
                        this.close_app_view(window, cx);
                    } else {
                        this.close_title_tabs(&[TitleTab::App(view)], None, window, cx);
                    }
                    return;
                }
                if this.search_page() {
                    this.close_search_tab(window, cx);
                    return;
                }
                if this.app_search.is_some() {
                    this.close_app_search(window, cx);
                    return;
                }
                if let Some(TitleTab::Mono { id, .. }) = this.active_title_tab(cx) {
                    this.close_mono_tab(&id, window, cx);
                    return;
                }
                // ⌘W in the focused dock closes its terminal.
                if let Some(ix) = this.dock_focused(window, cx) {
                    this.close_terminal(ix, window, cx);
                    return;
                }
                // A focused review closes its tab first, as a focused file pane does.
                if this.review_focused
                    && let Some(review) = this.active_review(cx)
                {
                    review.update(cx, |r, cx| r.close_active(cx));
                    return;
                }
                if let Some(id) = this.workspace.active {
                    if pinned.is_some()
                        && !this
                            .workspace
                            .tab_of(id)
                            .is_some_and(|tab| this.workspace.layout(tab).is_split())
                    {
                        return;
                    }
                    // Close Pane (⌘W) in a split; the whole tab otherwise.
                    this.close_pane(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle(1, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousTab, window, cx| this.cycle(-1, window, cx)))
            .on_action(cx.listener(|this, _: &VisitBack, window, cx| this.visit(-1, window, cx)))
            .on_action(cx.listener(|this, _: &VisitForward, window, cx| this.visit(1, window, cx)))
            .on_action(cx.listener(|this, _: &CloseAllTabs, window, cx| {
                // An empty strip can still have a new-tab request in flight.
                this.navigation_revision += 1;
                // Pins survive the bulk closes, as in the tab menu.
                this.close_title_tabs(&this.strip_tabs(cx), None, window, cx);
                if !this.mono_active(cx) {
                    this.ensure_project_session(window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &CloseOtherTabs, window, cx| {
                    this.close_other_tabs(window, cx)
                }),
            )
            .on_action(cx.listener(|this, action: &ActivateTab, window, cx| {
                this.activate_tab(action.0, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousSession, window, cx| {
                this.step_session(-1, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextSession, window, cx| {
                this.step_session(1, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousSessionInTab, window, cx| {
                this.step_session(-1, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextSessionInTab, window, cx| {
                this.step_session(1, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousProject, window, cx| {
                this.step_project(-1, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &NextProject, window, cx| this.step_project(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &MoveProjectBack, _, cx| this.move_current_project(-1, cx)),
            )
            .on_action(
                cx.listener(|this, _: &MoveProjectForward, _, cx| this.move_current_project(1, cx)),
            )
            .on_action(cx.listener(|this, _: &SwitchModel, window, cx| {
                if let Some(view) = this.shortcut_conversation(cx) {
                    view.update(cx, |v, cx| v.toggle_recent_models(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ChangeEffort, window, cx| {
                if let Some(view) = this.shortcut_conversation(cx) {
                    view.update(cx, |v, cx| v.toggle_effort_menu(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &DismissMenu, window, cx| {
                if this.cancel_project_rail_drag(cx) || this.cancel_space_drag(cx) {
                    return;
                }
                if this.cancel_classic_sidebar_tab(cx) {
                    return;
                }
                if this.remote_project_picker.is_some() {
                    this.close_remote_project(window, cx);
                    return;
                }
                if this.quick_open.is_some() {
                    this.close_quick_open(window, cx);
                    return;
                }
                if this.project_picker.is_some() {
                    this.close_project_picker(window, cx);
                    return;
                }
                if this.app_search.is_some() {
                    this.close_app_search(window, cx);
                    return;
                }
                if this.link_dialog.is_some() {
                    this.close_link_dialog(window, cx);
                    return;
                }
                if this.action_dialog.is_some() {
                    this.close_action_dialog(window, cx);
                    return;
                }
                if let Some(settings) = this.settings.clone() {
                    if !settings.update(cx, |s, cx| s.dismiss_transient(window, cx)) {
                        this.close_settings(window, cx);
                    }
                    return;
                }
                if let Some(monos) = this.monos.clone()
                    && monos.update(cx, |m, cx| m.dismiss_settings(window, cx))
                {
                    return;
                }
                if this.app_view_open() {
                    this.close_app_view(window, cx);
                    return;
                }
                if this.session_preview.is_some() {
                    this.close_preview(cx);
                    return;
                }
                if this.peek_open() && this.menu.is_none() {
                    this.set_peek(false, cx);
                    return;
                }
                if this.menu.is_none()
                    && this.right_panel_shown(cx)
                    && !this.mono_active(cx)
                    && let Some(panel) = &this.right_panel
                    && panel.read(cx).tab(cx) == crate::right_panel::RightTab::Files
                {
                    let explorer = panel.read(cx).explorer.clone();
                    if explorer.update(cx, |explorer, cx| explorer.close_search(window, cx)) {
                        cx.stop_propagation();
                        return;
                    }
                }
                // `Session: Stop` when no menu is open to close.
                if this.menu.is_none()
                    && let Some(view) = this
                        .active_session()
                        .and_then(|id| this.sessions.view(id))
                        .cloned()
                {
                    view.update(cx, |v, cx| v.stop_if_busy(cx));
                }
                this.close_menu(cx);
                this.tabs.cancel_drag();
                this.folder_drag = None;
                this.cancel_pane_drag(cx);
                this.panes.end_resize();
                this.invalidate_chrome(cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, window, cx| {
                this.toggle_primary_sidebar(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleRightPanel, window, cx| {
                this.toggle_secondary_sidebar(window, cx)
            }))
            .on_action(cx.listener(|this, _: &SearchFiles, window, cx| {
                if this.file_search_blocked(cx) {
                    return;
                }
                this.close_app_search(window, cx);
                this.ensure_right_panel(window, cx);
                if this.layout_mode().is_classic() {
                    this.select_classic_sidebar_tab(
                        classic_sidebar::ClassicSidebarTab::Files,
                        window,
                        cx,
                    );
                    let explorer = this.right_panel.as_ref().unwrap().read(cx).explorer.clone();
                    explorer.update(cx, |explorer, cx| explorer.open_search(window, cx));
                    return;
                }
                this.set_right_panel_open(true, window, cx);
                if let Some(panel) = &this.right_panel {
                    let explorer = panel.read(cx).explorer.clone();
                    panel.update(cx, |panel, cx| {
                        panel.select(crate::right_panel::RightTab::Files, cx)
                    });
                    explorer.update(cx, |explorer, cx| explorer.open_search(window, cx));
                }
            }))
            .on_action(
                cx.listener(|this, _: &FocusSearch, window, cx| this.open_app_search(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleTerminal, window, cx| {
                    this.toggle_terminal(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &NewTerminal, window, cx| this.new_terminal(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SplitTerminal, window, cx| this.split_terminal(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleLayout, _, cx| this.toggle_layout(cx)))
            .on_action(
                cx.listener(|this, _: &ToggleWorkspaceStyle, _, cx| {
                    this.toggle_workspace_style(cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &SplitRight, _, cx| this.split_session(SplitDir::Right, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SplitDown, _, cx| this.split_session(SplitDir::Down, cx)),
            )
            .on_action(cx.listener(|this, _: &FocusPaneLeft, window, cx| {
                this.focus_neighbor(Edge::Left, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FocusPaneRight, window, cx| {
                this.focus_neighbor(Edge::Right, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FocusPaneUp, window, cx| {
                this.focus_neighbor(Edge::Top, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FocusPaneDown, window, cx| {
                this.focus_neighbor(Edge::Bottom, window, cx)
            }))
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrevious, window, cx| window.focus_prev(cx))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if let Some(monos) = &this.monos {
                    monos.update(cx, |m, cx| m.move_rail_drag(event, cx));
                }
                this.move_tab_drag(event, cx);
                this.move_dock_drag(event, cx);
                this.move_pane_drag(event, cx);
                this.move_folder_drag(event, cx);
                this.move_project_rail_drag(event, cx);
                this.move_space_drag(event, window, cx);
                this.move_classic_sidebar_tab(event, cx);
                this.drag_sash(event, cx);
                this.drag_dock(event, cx);
                this.drag_review(event, cx);
                if let Some((start, width)) = this.project_resize {
                    if event.pressed_button == Some(MouseButton::Left) {
                        this.drag_resize(
                            ResizeTarget::Projects,
                            width + (event.position.x - start).as_f32(),
                            cx,
                        );
                    } else {
                        this.release_resizes(cx);
                    }
                }
                if let Some((start, width)) = this.resize {
                    if event.pressed_button == Some(MouseButton::Left) {
                        let width = width + (event.position.x - start).as_f32();
                        this.drag_resize(ResizeTarget::Sidebar, width, cx);
                    } else {
                        this.release_resizes(cx);
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.finish_tab_drag(window, cx);
                    this.finish_dock_drag(cx);
                    this.finish_pane_drag(window, cx);
                    this.finish_folder_drag(cx);
                    this.finish_project_rail_drag(cx);
                    this.finish_space_drag(cx);
                    this.end_classic_sidebar_tab(cx);
                    if let Some(m) = this.monos.clone() {
                        m.update(cx, |m, cx| m.finish_reorder(cx));
                    }
                    this.release_resizes(cx);
                    if std::mem::take(&mut this.review_drag)
                        && let Some(review) = this.active_review(cx)
                    {
                        review.update(cx, |r, cx| r.commit_state(cx));
                    }
                }),
            )
            .relative()
            .child(self.right_panel_resize_watch(cx))
            .children(self.layout_body(sidebar_width, right_shown, right_width, full, window, cx))
            .children(self.peek_watch(window, cx))
            .child(self.notices_overlay(cx))
            .children(self.menu.as_ref().map(|open| {
                let point = matches!(open.anchor, Anchor::Point(_));
                // Context menus open at the pointer, with their top-left corner
                // there.
                menu_popover(&open.menu, open.anchor.clone(), cx)
                    .when_some(open.gap, |p, gap| p.gap(gap))
                    .when(point, |p| p.gap(0.))
                    .when_some(open.side, |p, side| p.side(side))
                    .when_some(open.align, |p, align| p.align(align))
            }))
            .children(self.drag_ghost(cx))
            .children(self.background_modal(window, cx))
            .children(self.link_modal(window, cx))
            .children(self.action_modal(window, cx))
            .children(self.resource_modal(window, cx))
            .children(self.quick_open_modal(window, cx))
            .children(self.project_picker_modal(window, cx))
            .children(self.search_modal(window, cx))
            .children(self.remote_project_modal(window, cx))
            .children(self.notice_modals(window, cx))
            .children(self.folder_picker_popover(cx))
            .children(crate::accounts::ui(cx))
            .children(
                self.settings
                    .clone()
                    .and_then(|view| view.update(cx, |view, cx| view.mobile_overlay(window, cx))),
            )
            .children(
                self.image_lightbox
                    .as_ref()
                    .map(|(view, _)| crate::image_lightbox::overlay(view)),
            )
            .child(self.link_menus.clone())
            .map(|root| {
                #[cfg(target_os = "linux")]
                let caption = self.client_decorations;
                // `resize_handles` stays empty on Windows: GPUI reports server
                // decorations and the native frame does the resizing.
                #[cfg(target_os = "windows")]
                let caption = crate::ui::WINDOWS_CONTROLS;
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                let root = root
                    .when(caption && !self.fullscreen, |root| {
                        root.child(crate::ui::window_chrome::controls(
                            window,
                            cx.listener(|this, _, window, cx| this.request_quit(window, cx)),
                        ))
                    })
                    .children(crate::ui::window_chrome::resize_handles(window));
                root
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input;
    use crate::pane_layout::Rect;
    use gpui::{EntityInputHandler, TestAppContext, WindowHandle};
    use monocode_core::store::Store;
    use monocode_core::transcript::Role as RowRole;
    use panes::PANE_DROP_PULL;
    use tabs::TAB_CLOSE_MIN_WIDTH;
    #[gpui::test]
    fn window_state_is_saved_on_resize_and_restored_with_the_workspace(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.refresh().unwrap();
        cx.run_until_parked();
        let dimensions = gpui::size(px(1440.), px(900.));
        cx.simulate_window_resize(window.into(), dimensions);
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                assert_eq!(*shell.latest_state.lock().unwrap(), saved);
                let restored = Workspace::restore(Some(&saved), &[], "/work/monocode");
                assert_eq!(restored.window.bounds(cx).get_bounds().size, dimensions);
            })
            .unwrap();
    }
    #[gpui::test]
    fn quitting_waits_for_writes_queued_off_the_main_thread(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let store = window
            .read_with(cx, |shell, _| shell.store.clone())
            .unwrap();
        cx.update(|cx| {
            for step in 0..30 {
                store
                    .write(cx, move |store| {
                        store.save_setting("queued-before-quit", &step.to_string())
                    })
                    .detach();
            }
        });
        cx.update(|cx| cx.shutdown());
        assert_eq!(
            locked(&store)
                .unwrap()
                .setting("queued-before-quit")
                .unwrap()
                .as_deref(),
            Some("29")
        );
    }
    #[gpui::test]
    fn window_state_preserves_fullscreen_when_backend_bounds_report_windowed(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        let normal_size = gpui::size(px(1440.), px(900.));
        cx.simulate_window_resize(window.into(), normal_size);
        cx.run_until_parked();
        window
            .update(cx, |_, window, _| window.toggle_fullscreen())
            .unwrap();
        cx.simulate_window_resize(window.into(), gpui::size(px(1920.), px(1080.)));
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                // The test backend reproduces X11: fullscreen is tracked separately from bounds.
                assert!(window.is_fullscreen());
                assert!(matches!(
                    window.inner_window_bounds(),
                    gpui::WindowBounds::Windowed(_)
                ));
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                assert_eq!(*shell.latest_state.lock().unwrap(), saved);
                let restored = Workspace::restore(Some(&saved), &[], "/work/monocode");
                let bounds = restored.window.bounds(cx);
                assert!(matches!(bounds, gpui::WindowBounds::Fullscreen(_)));
                assert_eq!(bounds.get_bounds().size, normal_size);
            })
            .unwrap();
    }
    #[gpui::test]
    fn hovering_archive_preserves_history_and_does_not_select_the_row(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&a].update(cx, |session, _| {
                    session.summary_mut().cwd = "/work/monocode".into();
                    session.summary_mut().has_messages = true;
                });
                shell.sessions[&b]
                    .update(cx, |session, _| session.summary_mut().has_messages = true);
                shell.invalidate_chrome(cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let row = visual
            .debug_bounds(Box::leak(format!("sidebar-session-{a}").into_boxed_str()))
            .unwrap();
        visual.simulate_mouse_move(row.center(), None, Default::default());
        visual.run_until_parked();
        visual.refresh().unwrap();
        let archive = visual
            .debug_bounds(Box::leak(format!("archive-session-{a}").into_boxed_str()))
            .expect("hover reveals Archive");
        visual.simulate_click(archive.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, window, cx| {
                assert_eq!(
                    shell.workspace.active,
                    Some(b),
                    "the archive click must not select its row"
                );
                assert!(!shell.workspace.tabs().contains(&a));
                assert!(shell.sessions[&a].read(cx).summary().archived);
                assert!(!shell.sidebar_session_ids(cx).contains(&a));
                assert!(
                    !locked(&shell.store)
                        .unwrap()
                        .load(a)
                        .unwrap()
                        .rows
                        .is_empty()
                );
                shell.run_menu(MenuTarget::SessionFilter, "archived", None, window, cx);
                assert!(shell.sidebar_session_ids(cx).contains(&a));
                shell.toggle_archive(a, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, window, cx| {
                assert!(!shell.sessions[&a].read(cx).summary().archived);
                shell.run_menu(MenuTarget::SessionFilter, "clear", None, window, cx);
                assert!(shell.sidebar_session_ids(cx).contains(&a));
                assert_eq!(shell.workspace.active, Some(b));
            })
            .unwrap();
    }
    #[gpui::test]
    fn working_marks_animate_independently_and_completed_replies_clear_when_seen(
        cx: &mut TestAppContext,
    ) {
        let (window, a, b) = window(cx);
        let transcript = window
            .update(cx, |shell, _, cx| {
                shell.sessions[&a].update(cx, |session, cx| {
                    session.set_busy_for_test(true);
                    session.summary_mut().cwd = "/work/monocode".into();
                    session.summary_mut().has_messages = true;
                    cx.emit(SessionChanged::Busy);
                });
                shell.sessions[&b].read(cx).transcript().clone()
            })
            .unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        let before = transcript.read_with(cx, |view, _| view.render_passes());
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(160));
        cx.run_until_parked();
        assert_eq!(
            before,
            transcript.read_with(cx, |view, _| view.render_passes())
        );
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&a].update(cx, |session, cx| {
                    session.set_busy_for_test(false);
                    cx.emit(SessionChanged::Busy);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                assert!(
                    shell.sessions.is_unseen_finished(a),
                    "a reply completed in the background"
                );
                shell.open(a, window, cx);
                assert!(
                    !shell.sessions.is_unseen_finished(a),
                    "opening it restores the provider mark"
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn hover_preview_waits_and_never_materializes_a_conversation(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let (id, count) = window
            .update(cx, |shell, window, cx| {
                // Classic previews remain available without loading a conversation.
                shell.workspace.set_classic_layout(true);
                let mut summary = locked(&shell.store)
                    .unwrap()
                    .create("codex", "/work/monocode")
                    .unwrap();
                summary.has_messages = true;
                let id = summary.id;
                shell.order.push(id);
                shell.sessions.register_summary(summary);
                let anchor = AnchorSlot::default();
                anchor.set(Some(Bounds::new(
                    window.mouse_position() - gpui::point(px(5.), px(5.)),
                    gpui::size(px(20.), px(20.)),
                )));
                let count = shell.sessions.live_count();
                shell.hover_session(id, anchor, true, true, window, cx);
                assert!(shell.session_preview.is_none());
                (id, count)
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(130));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(
                    shell.session_preview.as_ref().map(|preview| preview.id),
                    Some(id)
                );
                assert_eq!(shell.sessions.live_count(), count);
                assert!(!shell.sessions.is_live(id));
            })
            .unwrap();
    }

    #[gpui::test]
    fn sidebar_rows_have_a_gap_and_preview_survives_crossing_into_the_card(
        cx: &mut TestAppContext,
    ) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&a].update(cx, |session, _| {
                    session.summary_mut().cwd = "/work/monocode".into();
                    session.summary_mut().has_messages = true;
                });
                shell.sessions[&b]
                    .update(cx, |session, _| session.summary_mut().has_messages = true);
                shell.invalidate_chrome(cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let mut rows = [a, b].map(|id| {
            let bounds = visual
                .debug_bounds(Box::leak(format!("sidebar-session-{id}").into_boxed_str()))
                .unwrap();
            (id, bounds)
        });
        rows.sort_by_key(|(_, bounds)| bounds.top());
        let [(first_id, first), (second_id, second)] = rows;
        assert!(
            second.top() > first.bottom(),
            "rows keep a gap between them"
        );
        let move_to = |position, cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.simulate_mouse_move(position, cx)
            })
            .unwrap();
            cx.run_until_parked();
            cx.refresh().unwrap();
        };
        move_to(first.origin + gpui::point(px(20.), px(16.)), cx);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(130));
        cx.run_until_parked();
        cx.refresh().unwrap();
        let (first, surface) = window
            .update(cx, |shell, _, _| {
                let preview = shell
                    .session_preview
                    .as_ref()
                    .expect("hover opens a preview");
                assert_eq!(preview.id, first_id);
                (
                    preview.anchor.get().unwrap(),
                    preview.surface.get().unwrap(),
                )
            })
            .unwrap();
        // The close timer lets the pointer cross the 8px gap into the preview.
        move_to(
            gpui::point(first.right() + px(4.), first.top() + px(16.)),
            cx,
        );
        move_to(surface.center(), cx);
        window
            .update(cx, |shell, _, _| {
                assert!(shell.session_preview.is_some());
                assert!(
                    !shell.sidebar.preview_closing(),
                    "entering the card cancels the close timer"
                );
            })
            .unwrap();
        move_to(second.origin + gpui::point(px(20.), px(16.)), cx);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(130));
        cx.run_until_parked();
        cx.refresh().unwrap();
        window
            .update(cx, |shell, window, cx| {
                let preview = shell.session_preview.as_ref().unwrap();
                assert_eq!(
                    preview.id, second_id,
                    "another row replaces the old preview"
                );
                assert!(preview.anchor.get().unwrap().top() >= first.bottom());
                shell.open(second_id, window, cx);
                assert!(
                    shell.session_preview.is_none(),
                    "selection dismisses the card"
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn high_usage_chip_opens_running_work_and_escape_closes_it(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(crate::popover::bind);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("resource-pressure-chip").is_none());
        window
            .update(visual, |shell, _, cx| {
                shell
                    .resources
                    .update(cx, |monitor, cx| monitor.saturate(cx));
            })
            .unwrap();
        visual.run_until_parked();
        let chip = visual.debug_bounds("resource-pressure-chip").unwrap();
        let viewport = window.update(visual, |_, w, _| w.viewport_size()).unwrap();
        assert!(
            viewport.height - chip.bottom() < px(10.),
            "the chip sits in the footer"
        );
        visual.simulate_click(chip.center(), Default::default());
        visual.run_until_parked();
        let dialog = visual.debug_bounds("resource-dialog").unwrap();
        assert!(dialog.size.width > px(0.) && dialog.size.height > px(0.));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(visual.debug_bounds("resource-dialog").is_none());
        assert!(visual.debug_bounds("resource-pressure-chip").is_some());
    }
    #[gpui::test]
    fn usage_footer_follows_active_tabs_and_provider_changes(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.usage_footer.read(cx).kind(), Kind::Claude);
                shell.open(a, w, cx);
                assert_eq!(shell.usage_footer.read(cx).kind(), Kind::Codex);
                shell.close(a, w, cx);
                assert_eq!(shell.workspace.project, "/work/another-project");
                assert_eq!(shell.workspace.active, None);
                shell.open(b, w, cx);
                assert_eq!(shell.usage_footer.read(cx).kind(), Kind::Claude);
                shell.sessions[&b].update(cx, |conversation, cx| {
                    conversation.summary_mut().provider = "codex".into();
                    cx.emit(SessionChanged::Summary);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.usage_footer.read(cx).kind(), Kind::Codex);
            })
            .unwrap();
    }
    #[gpui::test]
    fn context_menu_click_does_not_activate_the_tab_beneath_it(cx: &mut TestAppContext) {
        let (window, a, b) = same_project_window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(a, w, cx);
                let anchor = Anchor::Point(gpui::point(px(600.), px(5.)));
                shell.open_menu(MenuTarget::Tab(b), anchor, w, cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        // The first action overlaps the tab strip. Pin it without selecting it.
        let pin = visual.debug_bounds("menu-action-pin").unwrap();
        visual.simulate_click(pin.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.workspace.tabs(), [a, b]);
                assert_eq!(shell.workspace.pinned_tabs(), [TitleTab::Session(b)]);
                assert_eq!(shell.workspace.active, Some(a));
                assert!(shell.menu.is_none());
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_close_all_stays_in_the_selected_project(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(a, w, cx);
                shell.run_menu(MenuTarget::Tab(a), "all", None, w, cx);
            })
            .unwrap();
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.workspace.project, "/work/another-project");
                assert_eq!(shell.visible_tabs(cx).len(), 1);
                assert_eq!(shell.workspace.tabs().len(), 2);
                let active = shell.workspace.active.unwrap();
                assert!(![a, b].contains(&active));
                assert!(!shell.sessions[&active].read(cx).summary().has_messages);
                assert!(shell.sessions.is_live(a) && shell.sessions.is_live(b));
                assert!(shell.history.back.iter().all(|id| *id == b));
                assert!(shell.history.forward.is_empty());
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                let saved: Workspace = serde_json::from_str(&saved).unwrap();
                assert_eq!(saved.project, shell.workspace.project);
                assert_eq!(saved.tabs(), shell.workspace.tabs());
                assert_eq!(saved.active, shell.workspace.active);
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_new_and_split_requests_do_not_undo_project_navigation(
        cx: &mut TestAppContext,
    ) {
        let (window, a, b) = window(cx);
        for split in [false, true] {
            window
                .update(cx, |shell, w, cx| {
                    shell.open(b, w, cx);
                    if split {
                        shell.split_session(SplitDir::Right, cx);
                    } else {
                        shell.create(Kind::Codex, cx);
                    }
                    shell.select_project("/work/another-project".into(), w, cx);
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |shell, _, _| {
                    assert_eq!(shell.workspace.project, "/work/another-project");
                    assert_eq!(shell.workspace.active, Some(a));
                    assert_eq!(shell.workspace.tabs(), [a, b]);
                    assert!(!shell.workspace.is_split(a) && !shell.workspace.is_split(b));
                })
                .unwrap();
        }
    }
    #[gpui::test]
    fn tab_lifecycle_closing_an_inactive_tab_keeps_notes_and_focus(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_notes(w, cx);
                shell.close(a, w, cx);
                assert!(shell.notes.is_some());
                assert_eq!(shell.workspace.active, Some(b));
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_closing_an_inactive_split_pane_keeps_notes(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                let summary = locked(&shell.store)
                    .unwrap()
                    .create("codex", "/work/another-project")
                    .unwrap();
                let c = summary.id;
                shell.add(summary, cx);
                shell.open(a, w, cx);
                shell.workspace.split(c, SplitDir::Right);
                shell.open(b, w, cx);
                shell.open_notes(w, cx);
                shell.close_pane(a, w, cx);
                assert!(shell.notes.is_some());
                assert_eq!(shell.workspace.active, Some(b));
                assert_eq!(shell.workspace.tabs(), [c, b]);
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_pending_project_blanks_are_not_duplicated(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                for _ in 0..5 {
                    shell.select_project("/work/empty".into(), w, cx);
                }
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.workspace.project, "/work/empty");
                assert_eq!(
                    shell
                        .sessions
                        .live_views()
                        .filter(|(_, s)| s.read(cx).summary().cwd == "/work/empty")
                        .count(),
                    1
                );
                assert!(shell.workspace.active.is_some());
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_close_all_shortcut_keeps_the_project(cx: &mut TestAppContext) {
        let (window, a, _) = window(cx);
        cx.update(bind_keys);
        window
            .update(cx, |shell, w, cx| shell.open(a, w, cx))
            .unwrap();
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        cx.simulate_keystrokes(window.into(), &format!("{modifier}-shift-w"));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.workspace.project, "/work/another-project");
                assert_eq!(shell.visible_tabs(cx).len(), 1);
                assert_eq!(shell.workspace.tabs().len(), 2);
                let active = shell.workspace.active.unwrap();
                assert!(!shell.sessions[&active].read(cx).summary().has_messages);
            })
            .unwrap();
    }
    #[gpui::test]
    fn bulk_close_shortcuts_keep_pinned_tabs(cx: &mut TestAppContext) {
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        for keys in ["shift-w", "alt-t"] {
            let (window, a, b) = same_project_window(cx);
            cx.update(bind_keys);
            window
                .update(cx, |shell, w, cx| {
                    shell.toggle_pin_tab(TitleTab::Session(b), cx);
                    shell.open(a, w, cx);
                })
                .unwrap();
            cx.simulate_keystrokes(window.into(), &format!("{modifier}-{keys}"));
            cx.run_until_parked();
            window
                .update(cx, |shell, _, cx| {
                    assert!(shell.workspace.tabs().contains(&b), "{keys} closed the pin");
                    assert_eq!(shell.workspace.pinned_tabs(), [TitleTab::Session(b)]);
                    assert!(shell.visible_tabs(cx).contains(&TitleTab::Session(b)));
                })
                .unwrap();
        }
    }
    #[gpui::test]
    fn tab_lifecycle_close_stays_in_project_and_keeps_running_drafts(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.sessions[&b].update(cx, |s, cx| {
                    s.set_busy_for_test(true);
                    s.input().update(cx, |i, cx| {
                        i.replace_text_in_range(None, "Keep this draft", w, cx)
                    });
                });
                shell.close(b, w, cx);
                assert!(shell.focus.is_focused(w));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.workspace.project, "/work/monocode");
                let blank = shell.workspace.active.unwrap();
                assert_ne!(blank, b);
                assert_eq!(shell.workspace.tabs(), [a, blank]);
                assert!(!shell.sessions[&blank].read(cx).summary().has_messages);
                assert!(shell.sessions[&b].read(cx).is_busy());
                shell.open(b, w, cx);
                assert_eq!(
                    shell.sessions[&b].read(cx).input().read(cx).text().as_ref(),
                    "Keep this draft"
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_opening_a_conversation_replaces_the_blank_tab(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.sessions[&b].update(cx, |s, _| s.summary_mut().has_messages = true);
                shell.close(b, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                let blank = shell.workspace.active.unwrap();
                assert_eq!(shell.workspace.tabs(), [a, blank]);
                shell.open(b, w, cx);
                assert_eq!(shell.workspace.tabs(), [a, b]);
                assert_eq!(shell.workspace.active, Some(b));
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_close_prefers_right_then_left_in_the_same_project(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                let mut extra = Vec::new();
                for _ in 0..2 {
                    let summary = locked(&shell.store)
                        .unwrap()
                        .create("codex", "/work/monocode")
                        .unwrap();
                    extra.push(summary.id);
                    shell.add(summary, cx);
                    shell.open(*extra.last().unwrap(), w, cx);
                }
                let (c, d) = (extra[0], extra[1]);
                shell.open(c, w, cx);
                shell.close(c, w, cx);
                assert_eq!(shell.workspace.active, Some(d));
                shell.close(b, w, cx);
                assert_eq!(shell.workspace.active, Some(d));
                let before = shell.workspace.tabs().to_vec();
                shell.close(c, w, cx);
                shell.run_menu(MenuTarget::Tab(c), "others", None, w, cx);
                shell.run_menu(MenuTarget::Tab(d), "unknown", None, w, cx);
                assert_eq!(shell.workspace.tabs(), before.as_slice());
                assert_eq!(shell.workspace.active, Some(d));
                shell.run_menu(MenuTarget::Tab(a), "others", None, w, cx);
                assert_eq!(shell.workspace.tabs(), [a, d]);
                assert_eq!(shell.workspace.active, Some(d));
                assert_eq!(shell.workspace.project, "/work/monocode");
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_project_switches_remember_the_last_focused_tab(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                let summary = locked(&shell.store)
                    .unwrap()
                    .create("codex", "/work/monocode")
                    .unwrap();
                let c = summary.id;
                shell.add(summary, cx);
                shell.open(c, w, cx);
                shell.open(b, w, cx);
                shell.select_project("/work/another-project".into(), w, cx);
                assert_eq!(shell.workspace.active, Some(a));
                shell.select_project("/work/monocode".into(), w, cx);
                assert_eq!(shell.workspace.active, Some(b));
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                let summaries: Vec<_> = shell
                    .sessions
                    .live_views()
                    .map(|(id, s)| (id, s.read(cx).summary().cwd.clone()))
                    .collect();
                let restored = Workspace::restore(Some(&saved), &summaries, "/work/monocode");
                assert_eq!(restored.project_focus["/work/monocode"], b);
                assert_eq!(restored.project_focus["/work/another-project"], a);
                assert_eq!(restored.active, Some(b));
            })
            .unwrap();
    }
    #[gpui::test]
    fn tab_lifecycle_closing_a_file_only_tab_restores_the_project_chat(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_review(
                    crate::review::ReviewTab::Commit {
                        cwd: "/work/monocode".into(),
                        sha: "abcdef1".into(),
                        short_sha: "abcdef1".into(),
                        subject: "Fix".into(),
                    },
                    w,
                    cx,
                );
                let review = shell.reviews[&b].clone();
                review.update(cx, |r, cx| {
                    r.state.chat_hidden = true;
                    r.close_active(cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.workspace.project, "/work/monocode");
                assert!(shell.workspace.tabs().contains(&a));
                assert!(!shell.reviews.contains_key(&b));
                let active = shell.workspace.active.unwrap();
                assert_eq!(
                    shell.sessions[&active].read(cx).summary().cwd,
                    "/work/monocode"
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn projects_without_tabs_land_on_one_reusable_blank_session(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        let blank = |shell: &Shell, cx: &App| {
            let id = shell
                .workspace
                .active
                .expect("a project always has an active session");
            let summary = shell.sessions[&id].read(cx).summary();
            assert_eq!(summary.cwd, "/work/empty");
            assert!(!summary.has_messages);
            id
        };
        window
            .update(cx, |shell, w, cx| {
                shell.workspace.add_project("/work/empty");
                shell.select_project("/work/empty".into(), w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let (first, count) = window
            .update(cx, |shell, w, cx| {
                let id = blank(shell, cx);
                // Close its tab, leave, and come back: the same blank returns.
                shell.close(id, w, cx);
                shell.open(b, w, cx);
                shell.select_project("/work/empty".into(), w, cx);
                (id, shell.sessions.live_count())
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(blank(shell, cx), first);
                assert_eq!(shell.sessions.live_count(), count);
                assert!(shell.workspace.tabs().contains(&first));
            })
            .unwrap();
    }
    #[gpui::test]
    fn header_menu_switches_projects_from_its_picker_flyout(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
        });
        let before = window
            .update(cx, |shell, w, cx| {
                let anchor = Anchor::Slot(shell.project_anchor.clone());
                shell.open_menu(MenuTarget::Header, anchor, w, cx);
                shell.workspace.project.clone()
            })
            .unwrap();
        cx.run_until_parked();
        // Switch worktree is first; skip the separator to Switch project, open
        // its picker (which focuses the search field), and take the next project.
        cx.simulate_keystrokes(window.into(), "down right down enter");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.menu.is_none());
                assert_ne!(shell.workspace.project, before);
            })
            .unwrap();
    }
    #[gpui::test]
    fn project_appearance_menu_edits_and_background_dialog_persist_per_project(
        cx: &mut TestAppContext,
    ) {
        use monocode_core::project_appearance::{Background, COLORS, Effect, Scope};
        let (window, _, active) = window(cx);
        cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.set_reduce_motion(true);
        });
        window
            .update(cx, |shell, w, cx| {
                let anchor = Anchor::Slot(shell.project_anchor.clone());
                shell.open_menu(MenuTarget::Header, anchor, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        // The settings flyout opens beside the header menu and focuses its name.
        cx.simulate_keystrokes(window.into(), "down down right");
        cx.run_until_parked();
        cx.simulate_input(window.into(), "Small");
        cx.simulate_keystrokes(window.into(), "space");
        cx.simulate_input(window.into(), "Studio");
        cx.run_until_parked();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let flyout = window
            .update(visual, |shell, _, cx| {
                shell
                    .menu
                    .as_ref()
                    .unwrap()
                    .menu
                    .read(cx)
                    .submenu_region()
                    .get()
                    .unwrap()
            })
            .unwrap();
        let controls = visual.debug_bounds("project-appearance-controls").unwrap();
        let name = visual.debug_bounds("project-appearance-name").unwrap();
        let logo = visual.debug_bounds("choose-project-logo").unwrap();
        // The inset belongs to the whole card, including its actions.
        let inset = controls.left() - flyout.left();
        assert!(inset > px(0.));
        for edge in [flyout.right() - controls.right(), name.top() - flyout.top()] {
            assert_eq!(edge, inset);
        }
        assert_eq!(name.left(), controls.left());
        assert!(logo.left() >= controls.left());
        assert!(logo.top() >= name.bottom());
        let background = visual.debug_bounds("menu-action-background").unwrap();
        assert_eq!(background.left() - flyout.left(), inset);
        assert_eq!(flyout.right() - background.right(), inset);
        let color = visual
            .debug_bounds("project-color-4")
            .expect("appearance controls in the flyout");
        visual.simulate_click(color.center(), Default::default());
        visual.run_until_parked();
        let mascot = visual.debug_bounds("project-mascot-3").unwrap();
        visual.simulate_click(mascot.center(), Default::default());
        visual.run_until_parked();
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                assert!(shell.menu.is_none());
                assert_eq!(shell.project_label("/work/monocode", cx), "Small Studio");
                let mut appearance = shell
                    .appearances
                    .read(cx)
                    .get("/work/monocode")
                    .unwrap()
                    .clone();
                assert_eq!(appearance.color, Some(COLORS[4]));
                assert_eq!(appearance.mascot.as_deref(), Some("cat"));
                appearance.background = Some(Background {
                    path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/monocode.png").into(),
                    ..Default::default()
                });
                shell.appearances.update(cx, |appearances, cx| {
                    appearances.set("/work/monocode".into(), appearance, cx)
                });
                assert!(
                    shell
                        .appearances
                        .read(cx)
                        .get("/work/another-project")
                        .is_none()
                );
                shell.open_menu(
                    MenuTarget::Project {
                        path: "/work/monocode".into(),
                        rail: false,
                    },
                    Anchor::Point(gpui::point(px(300.), px(60.))),
                    w,
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        let card = window
            .update(visual, |shell, _, cx| {
                let menu = shell.menu.as_ref().unwrap().menu.read(cx);
                menu.surface_region().get().unwrap()
            })
            .unwrap();
        let background_row = visual.debug_bounds("menu-action-background").unwrap();
        let last_row = visual.debug_bounds("menu-action-delete").unwrap();
        let card_inset = background_row.left() - card.left();
        assert!(card_inset > px(0.));
        assert_eq!(card.right() - background_row.right(), card_inset);
        assert_eq!(card.bottom() - last_row.bottom(), card_inset);
        visual.simulate_click(background_row.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("project-background-dialog").is_some());
        let dialog = visual.debug_bounds("project-background-dialog").unwrap();
        let header = visual.debug_bounds("background-dialog-header").unwrap();
        let preview = visual.debug_bounds("background-dialog-preview").unwrap();
        let change = visual
            .debug_bounds("project-settings-Change image")
            .unwrap();
        let effect = visual.debug_bounds("background-effect-row").unwrap();
        let scope = visual.debug_bounds("background-scope-row").unwrap();
        let scope_control = visual.debug_bounds("background-scope-control").unwrap();
        let empty_row = visual.debug_bounds("background-empty-row").unwrap();
        let session_row = visual.debug_bounds("background-session-row").unwrap();
        let remove = visual
            .debug_bounds("project-settings-Remove background image")
            .unwrap();
        let margin = preview.left() - dialog.left();
        assert!(margin > px(0.));
        assert_eq!(dialog.right() - preview.right(), margin);
        assert_eq!(preview.top() - header.bottom(), margin);
        assert_eq!(dialog.bottom() - remove.bottom(), margin);
        assert!(change.top() >= preview.bottom());
        assert!(effect.top() >= change.bottom());
        assert!(scope_control.right() <= dialog.right() - margin);
        let section_gap = scope.top() - effect.bottom();
        assert!(section_gap > px(0.));
        for (before, after) in [
            (scope, empty_row),
            (empty_row, session_row),
            (session_row, remove),
        ] {
            assert_eq!(after.top() - before.bottom(), section_gap);
        }
        window
            .update(visual, |_, w, _| {
                assert_eq!(
                    w.painted_quads()
                        .iter()
                        .filter(|q| q.background == content(0.15).into()
                            && q.bounds.size.width.0 == 172. * w.scale_factor()
                            && q.bounds.size.height.0 == 4. * w.scale_factor())
                        .count(),
                    2
                );
            })
            .unwrap();
        let effect_trigger = visual.debug_bounds("project-background-effect").unwrap();
        assert_eq!(effect_trigger.right(), preview.right());
        visual.simulate_click(effect_trigger.center(), Default::default());
        visual.run_until_parked();
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(visual.debug_bounds("project-background-dialog").is_some());
        assert!(visual.debug_bounds("project-settings-Haze").is_none());
        visual.simulate_click(effect_trigger.center(), Default::default());
        visual.run_until_parked();
        for selector in ["project-settings-Haze", "project-settings-Empty only"] {
            let bounds = visual.debug_bounds(selector).unwrap();
            visual.simulate_click(bounds.center(), Default::default());
            visual.run_until_parked();
        }
        let opacity = visual.debug_bounds("empty-background-opacity").unwrap();
        visual.simulate_click(opacity.center(), Default::default());
        visual.simulate_keystrokes("right");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                let appearances = shell.appearances.read(cx);
                let background = appearances
                    .get("/work/monocode")
                    .unwrap()
                    .background
                    .as_ref()
                    .unwrap();
                assert_eq!(background.effect, Effect::GradientBlur);
                assert_eq!(background.scope, Scope::Empty);
                assert!((background.empty_opacity - 0.36).abs() < 0.001);
                let restored = Workspace::restore(
                    Some(&serde_json::to_string(&shell.workspace_snapshot(cx)).unwrap()),
                    &[(active, "/work/monocode".into())],
                    "/work/monocode",
                );
                assert_eq!(&restored.project_appearance, appearances.all());
            })
            .unwrap();
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.background_dialog.is_none())
            })
            .unwrap();
        assert!(visual.debug_bounds("project-chat-background").is_some());
        // Empty-only backgrounds disappear once a conversation has messages.
        window
            .update(visual, |shell, _, cx| {
                shell.sessions[&active].update(cx, |session, cx| {
                    session.summary_mut().has_messages = true;
                    cx.notify();
                });
                cx.notify();
            })
            .unwrap();
        visual.run_until_parked();
        assert!(visual.debug_bounds("project-chat-background").is_none());
        visual.simulate_resize(gpui::size(px(820.), px(520.)));
        window
            .update(visual, |shell, w, cx| {
                shell.open_background_dialog("/work/monocode".into(), w, cx);
            })
            .unwrap();
        visual.run_until_parked();
        let compact = visual.debug_bounds("project-background-dialog").unwrap();
        let body = visual.debug_bounds("background-dialog-body").unwrap();
        assert!(compact.top() >= px(16.));
        assert!(compact.bottom() <= px(504.));
        assert!(body.bottom() <= compact.bottom());
    }
    #[gpui::test]
    fn theme_colors_dialog_saves_a_project_theme_and_can_return_to_app_colors(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        cx.update(|cx| {
            input::bind(cx);
            crate::popover::bind(cx);
            cx.set_reduce_motion(true);
        });
        let project = window
            .update(cx, |shell, w, cx| {
                let project = shell.workspace.project.clone();
                shell.open_project_theme(project.clone(), w, cx);
                project
            })
            .unwrap();
        cx.run_until_parked();
        let theme = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, cx| shell.appearance(&project, cx).theme)
                .unwrap()
        };
        assert_eq!(theme(cx), None, "opening the dialog alone changes nothing");
        // The modal centers itself once its height is measured.
        cx.refresh().unwrap();
        cx.run_until_parked();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let dialog = visual.debug_bounds("project-theme-dialog").unwrap();
        assert!(dialog.top() >= px(16.));
        let harbor = visual.debug_bounds("project-theme-palette-harbor").unwrap();
        visual.simulate_click(harbor.center(), gpui::Modifiers::none());
        let red = visual.debug_bounds("project-theme-accent-4").unwrap();
        visual.simulate_click(red.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        let saved = theme(visual).expect("the first pick gives the project its colors");
        assert_eq!(saved.workspace_theme, "harbor");
        assert_eq!(saved.accent_color.as_deref(), Some("#ef4444"));
        assert_eq!(crate::theme::accent_color(), gpui::rgb(0xef4444).into());
        let reset = visual
            .debug_bounds("project-settings-Use app colors")
            .unwrap();
        visual.simulate_click(reset.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        assert_eq!(theme(visual), None);
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.background_dialog.is_none())
            })
            .unwrap();
    }
    #[gpui::test]
    fn backgrounds_survive_tab_and_notes_switches_until_the_tab_closes(cx: &mut TestAppContext) {
        use monocode_core::project_appearance::{Background, Effect, ProjectAppearance};
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                for path in ["/work/another-project", "/work/monocode"] {
                    let appearance = ProjectAppearance {
                        background: Some(Background {
                            path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/monocode.png")
                                .into(),
                            effect: Effect::Dither,
                            ..Default::default()
                        }),
                        ..Default::default()
                    };
                    shell.appearances.update(cx, |appearances, cx| {
                        appearances.set(path.into(), appearance, cx)
                    });
                }
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let background_b = window
            .update(cx, |shell, _, _| shell.backgrounds[&b].clone())
            .unwrap();
        let image_b =
            background_b.read_with(cx, |background, _| background.prepared_image().unwrap());
        window
            .update(cx, |shell, w, cx| shell.open(a, w, cx))
            .unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let background_a = window
            .update(cx, |shell, _, _| shell.backgrounds[&a].clone())
            .unwrap();
        let image_a =
            background_a.read_with(cx, |background, _| background.prepared_image().unwrap());
        assert!(
            Arc::ptr_eq(&image_a, &image_b),
            "projects using the same artwork share its texture"
        );
        for _ in 0..3 {
            window
                .update(cx, |shell, w, cx| {
                    shell.open(b, w, cx);
                    shell.create(Kind::Codex, cx);
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |shell, w, cx| {
                    let new = shell.workspace.active.unwrap();
                    assert_ne!(new, b);
                    let prepared = shell.backgrounds[&new].read(cx).prepared_image().unwrap();
                    assert!(
                        Arc::ptr_eq(&prepared, &image_b),
                        "new tabs must reuse the already decoded artwork"
                    );
                    shell.close(new, w, cx);
                })
                .unwrap();
            cx.run_until_parked();
        }
        for id in [b, a, b, a, b] {
            window
                .update(cx, |shell, w, cx| shell.open(id, w, cx))
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |shell, _, cx| {
                    for (id, background, image) in
                        [(a, &background_a, &image_a), (b, &background_b, &image_b)]
                    {
                        assert_eq!(
                            shell.backgrounds[&id].entity_id(),
                            background.entity_id(),
                            "hidden tabs retain the original background view"
                        );
                        let prepared = shell.backgrounds[&id].read(cx).prepared_image().unwrap();
                        assert!(
                            Arc::ptr_eq(&prepared, image),
                            "switching tabs must not regenerate the texture"
                        );
                    }
                })
                .unwrap();
        }
        window
            .update(cx, |shell, w, cx| shell.open_notes(w, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.backgrounds.len(), 2);
                shell.open(b, w, cx);
                shell.close(a, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(
                    !shell.backgrounds.contains_key(&a),
                    "closing a tab releases its background"
                );
                assert_eq!(shell.backgrounds[&b].entity_id(), background_b.entity_id());
                assert!(Arc::ptr_eq(
                    &shell.backgrounds[&b].read(cx).prepared_image().unwrap(),
                    &image_b
                ));
            })
            .unwrap();
    }
    #[gpui::test]
    fn sidebar_shortcut_keeps_working_after_hiding_focused_search(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| {
            input::bind(cx);
            bind_keys(cx);
        });
        window
            .update(cx, |shell, w, cx| shell.open_app_search(w, cx))
            .unwrap();
        cx.refresh().unwrap();
        let m = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        for visible in [false, true, false, true] {
            cx.simulate_keystrokes(window.into(), &format!("{m}-b"));
            cx.run_until_parked();
            window
                .update(cx, |shell, _, _| {
                    assert_eq!(shell.workspace.sidebar_visible, visible)
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn right_panel_shortcut_keeps_working_after_hiding_focused_history(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            bind_keys(cx);
        });
        window
            .update(cx, |shell, w, cx| {
                shell.toggle_right_panel(w, cx);
                let panel = shell.right_panel.clone().unwrap();
                panel.update(cx, |p, cx| {
                    p.select(crate::right_panel::RightTab::Graph, cx)
                });
                let history = panel.read(cx).history.clone();
                w.focus(&history.focus_handle(cx), cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        let m = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        for open in [false, true, false, true] {
            cx.simulate_keystrokes(window.into(), &format!("{m}-shift-b"));
            cx.run_until_parked();
            window
                .update(cx, |shell, _, _| {
                    assert_eq!(shell.workspace.right_panel_open, open)
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn layout_shortcut_toggles_from_the_focused_composer(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            bind_keys(cx);
            crate::input::bind(cx);
        });
        window
            .update(cx, |shell, w, cx| shell.focus_active(w, cx))
            .unwrap();
        cx.refresh().unwrap();
        let m = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        for classic in [true, false] {
            cx.simulate_keystrokes(window.into(), &format!("{m}-shift-l"));
            cx.run_until_parked();
            window
                .update(cx, |shell, _, _| {
                    assert_eq!(shell.layout_mode().is_classic(), classic);
                    assert!(!shell.workspace.right_panel_open);
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn title_tabs_draw_their_own_session_marks(cx: &mut TestAppContext) {
        let (window, a, _) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&a].update(cx, |session, cx| {
                    session.set_busy_for_test(true);
                    cx.emit(SessionChanged::Busy);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                // One entity drawn in both the sidebar and the cached tab strip
                // only repaints along one path, freezing the tab's spinner.
                let marks = shell.sessions.marks(a).unwrap();
                assert_ne!(marks.tab.entity_id(), marks.sidebar.entity_id());
                assert!(marks.tab.read(cx).state() == MarkState::Working);
                assert!(marks.sidebar.read(cx).state() == MarkState::Working);
            })
            .unwrap();
    }
    /// Redrawing through sidebar toggles and layout switches with a working
    /// session must not replay stale cached paint indices, which panics in draw.
    #[gpui::test]
    fn switching_layout_with_working_session_marks_keeps_cached_paint_valid(
        cx: &mut TestAppContext,
    ) {
        use std::time::Duration;
        let (window, a, b) = window(cx);
        cx.update(|cx| {
            bind_keys(cx);
            crate::input::bind(cx);
        });
        window
            .update(cx, |shell, w, cx| {
                for id in [a, b] {
                    shell.sessions[&id].update(cx, |session, cx| {
                        session.summary_mut().cwd = "/work/monocode".into();
                        session.summary_mut().has_messages = true;
                        cx.emit(SessionChanged::Summary);
                    });
                }
                shell.sessions[&a].update(cx, |session, cx| {
                    session.set_busy_for_test(true);
                    cx.emit(SessionChanged::Busy);
                });
                shell.focus_active(w, cx);
                shell.toggle_right_panel(w, cx);
                crowd_tabs(shell, 60, cx);
                shell.invalidate_chrome(cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, w, cx| {
                w.simulate_next_frame(cx);
                w.draw(cx).clear(cx);
            })
            .unwrap();
        };
        draw(cx);
        // Reusing the sidebar after an earlier sibling shrinks relocates its
        // text cache. A subsequent uncached slide must not replay old indices.
        window
            .update(cx, |shell, w, cx| {
                trim_tabs(shell, 2, w, cx);
                shell.tabs_frame.update(cx, |_, cx| cx.notify());
                cx.notify();
            })
            .unwrap();
        draw(cx);
        window
            .update(cx, |shell, w, cx| shell.toggle_sidebar(w, cx))
            .unwrap();
        draw(cx);
        for step in 0..20 {
            for _ in 0..5 {
                cx.executor().advance_clock(Duration::from_millis(20));
                cx.run_until_parked();
                cx.update_window(window.into(), |_, w, cx| {
                    w.simulate_next_frame(cx);
                    w.draw(cx).clear(cx);
                })
                .unwrap();
            }
            window
                .update(cx, |shell, w, cx| {
                    if step % 3 == 0 {
                        shell.toggle_sidebar(w, cx);
                    }
                    shell.toggle_layout(cx);
                })
                .unwrap();
            cx.run_until_parked();
        }
        window
            .update(cx, |shell, _, cx| {
                let marks = shell.sessions.marks(a).unwrap();
                assert!(marks.tab.read(cx).state() == MarkState::Working);
                assert!(marks.sidebar.read(cx).state() == MarkState::Working);
            })
            .unwrap();
    }

    #[gpui::test]
    fn titlebar_panel_buttons_keep_window_bounds_for_single_and_double_clicks(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        window
            .update(cx, |shell, w, cx| shell.focus_active(w, cx))
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let original = window.update(cx, |_, w, _| w.window_bounds()).unwrap();
        for selector in ["toggle-sidebar", "toggle-right-panel"] {
            for click_count in [1, 2, 1, 2] {
                let position = cx.debug_bounds(selector).unwrap().center();
                cx.simulate_mouse_move(position, None, Default::default());
                cx.run_until_parked();
                let before = window
                    .update(cx, |shell, _, _| {
                        (
                            shell.workspace.sidebar_visible,
                            shell.workspace.right_panel_open,
                        )
                    })
                    .unwrap();
                cx.simulate_event(MouseDownEvent {
                    position,
                    button: MouseButton::Left,
                    click_count,
                    first_mouse: false,
                    modifiers: Default::default(),
                });
                cx.simulate_event(gpui::MouseUpEvent {
                    position,
                    button: MouseButton::Left,
                    click_count,
                    modifiers: Default::default(),
                });
                cx.run_until_parked();
                window
                    .update(cx, |shell, w, _| {
                        assert_eq!(w.window_bounds(), original);
                        if selector == "toggle-sidebar" {
                            assert_eq!(shell.workspace.sidebar_visible, !before.0);
                        } else {
                            assert_eq!(shell.workspace.right_panel_open, !before.1);
                        }
                    })
                    .unwrap();
            }
        }
    }

    #[gpui::test]
    fn right_panel_grows_with_a_wide_window_and_narrows_when_it_shrinks(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        cx.simulate_window_resize(window.into(), gpui::size(px(3440.), px(1440.)));
        window
            .update(cx, |shell, w, cx| {
                shell.focus_active(w, cx);
                shell.toggle_right_panel(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let main_min = |cx: &mut gpui::VisualTestContext| {
            window
                .update(cx, |shell, _, _| {
                    shell.viewport_width - shell.right_panel_beside - shell.right_panel_width()
                })
                .unwrap()
        };
        // Dragging the edge far left stops well past the old 640px cap, at
        // 60% of an ultrawide window.
        let start = cx
            .debug_bounds("titlebar-right-panel-resize")
            .unwrap()
            .center();
        let end = gpui::point(px(10.), start.y);
        cx.simulate_event(MouseDownEvent {
            position: start,
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
            modifiers: Default::default(),
        });
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Default::default());
        cx.simulate_event(gpui::MouseUpEvent {
            position: end,
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Default::default(),
        });
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(
                    shell.workspace.right_panel_width(),
                    (3440. * 0.6_f32).floor()
                );
                assert!(shell.right_resize.is_none());
            })
            .unwrap();
        assert_eq!(
            cx.debug_bounds("right-panel-frame").unwrap().size.width,
            px((3440. * 0.6_f32).floor())
        );
        assert!(main_min(cx) >= MIN_CHAT_WIDTH);
        // A smaller window draws it narrower, keeping the chat's room, and
        // the stored width comes back when the window widens again.
        for viewport in [1440., 1100., 3440.] {
            cx.simulate_resize(gpui::size(px(viewport), px(900.)));
            cx.run_until_parked();
            let (stored, drawn) = window
                .update(cx, |shell, _, _| {
                    (
                        shell.workspace.right_panel_width(),
                        shell.right_panel_width(),
                    )
                })
                .unwrap();
            assert_eq!(stored, (3440. * 0.6_f32).floor());
            assert_eq!(
                cx.debug_bounds("right-panel-frame").unwrap().size.width,
                px(drawn)
            );
            assert!(main_min(cx) >= MIN_CHAT_WIDTH, "{viewport}: {drawn}");
            if viewport < 3440. {
                assert!(drawn < stored);
            } else {
                assert_eq!(drawn, stored);
            }
        }
        // Double-clicking the edge still resets to the default width.
        let handle = cx
            .debug_bounds("titlebar-right-panel-resize")
            .unwrap()
            .center();
        cx.simulate_event(MouseDownEvent {
            position: handle,
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
            modifiers: Default::default(),
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position: handle,
            button: MouseButton::Left,
            click_count: 2,
            modifiers: Default::default(),
        });
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(
                    shell.workspace.right_panel_width(),
                    crate::right_panel::WIDTH_DEFAULT
                )
            })
            .unwrap();
    }

    #[gpui::test]
    fn fitting_the_sidebar_measures_the_layout_it_was_called_for(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        cx.simulate_window_resize(window.into(), gpui::size(px(1440.), px(900.)));
        window
            .update(cx, |shell, w, cx| {
                shell.focus_active(w, cx);
                shell.toggle_right_panel(w, cx);
                shell.workspace.set_right_panel_width(2000.);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.right_panel_shown(cx));
                assert!(shell.workspace.sidebar_visible);
                // A wider sidebar, fitted before any render: the panel narrows
                // to make room rather than squeezing the sidebar out.
                shell.workspace.set_sidebar_width(400.);
                shell.fit_sidebar(cx);
                assert!(shell.workspace.sidebar_visible);
                assert!(shell.narrowest_chat(true, cx) >= MIN_CHAT_WIDTH);
            })
            .unwrap();
    }

    #[gpui::test]
    fn panel_tab_switches_and_animated_reversals_keep_shortcuts_live(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            bind_keys(cx);
        });
        window
            .update(cx, |shell, w, cx| {
                shell.focus_active(w, cx);
                shell.toggle_right_panel(w, cx);
                shell.open_review(
                    crate::review::ReviewTab::File {
                        cwd: "/work/monocode".into(),
                        path: "README.md".into(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        for width in [
            crate::right_panel::WIDTH_MIN,
            420.,
            crate::right_panel::WIDTH_DEFAULT,
        ] {
            window
                .update(cx, |shell, _, cx| {
                    shell.workspace.set_right_panel_width(width);
                    cx.notify();
                })
                .unwrap();
            cx.run_until_parked();
            assert_eq!(
                cx.debug_bounds("project-tabs-separator").unwrap().left(),
                cx.debug_bounds("right-panel-frame").unwrap().left(),
                "the title-bar rule follows the panel's divider"
            );
        }
        let handle = cx.debug_bounds("titlebar-right-panel-resize").unwrap();
        let start = handle.center();
        let end = start - gpui::point(px(40.), px(0.));
        cx.simulate_event(MouseDownEvent {
            position: start,
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
            modifiers: Default::default(),
        });
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Default::default());
        cx.simulate_event(gpui::MouseUpEvent {
            position: end,
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Default::default(),
        });
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(
                    shell.workspace.right_panel_width(),
                    crate::right_panel::WIDTH_DEFAULT + 40.
                );
                assert!(shell.right_resize.is_none());
            })
            .unwrap();
        assert_eq!(
            cx.debug_bounds("project-tabs-separator").unwrap().left(),
            cx.debug_bounds("right-panel-frame").unwrap().left()
        );
        for (selector, header) in [
            ("right-panel-tab-History", "history-toolbar"),
            ("project-diff-stat", "changes-header"),
            ("right-panel-tab-Explorer", "explorer-header"),
        ] {
            let tab = cx.debug_bounds(selector).unwrap();
            cx.simulate_click(tab.center(), Default::default());
            cx.run_until_parked();
            assert_eq!(
                cx.debug_bounds(header).unwrap().bottom(),
                cx.debug_bounds("review-tab-strip").unwrap().bottom(),
                "tool headers align with the open-file tabs"
            );
            window
                .update(cx, |shell, w, cx| {
                    assert!(
                        shell
                            .right_panel
                            .as_ref()
                            .unwrap()
                            .focus_handle(cx)
                            .contains_focused(w, cx)
                    );
                })
                .unwrap();
        }
        cx.update(|_, cx| cx.set_reduce_motion(false));
        let m = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        for open in [false, true, false, true, false] {
            cx.simulate_keystrokes(&format!("{m}-shift-b"));
            cx.run_until_parked();
            window
                .update(cx, |shell, w, cx| {
                    assert_eq!(shell.workspace.right_panel_open, open);
                    assert!(shell.focus.contains_focused(w, cx));
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn monos_and_session_title_tabs_share_width_spacing_and_scroll_slots(cx: &mut TestAppContext) {
        let (window, a, b) = same_project_window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let mono = window
            .update(cx, |shell, w, cx| {
                let manager = shell.mono_manager();
                manager.update(cx, |m, cx| m.create(Vec::new(), w, cx));
                manager.read(cx).active_id().unwrap().to_owned()
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let mono = cx
            .debug_bounds(Box::leak(format!("mono-title-tab-{mono}").into_boxed_str()))
            .unwrap();
        let first = cx
            .debug_bounds(Box::leak(format!("title-tab-{a}").into_boxed_str()))
            .unwrap();
        let second = cx
            .debug_bounds(Box::leak(format!("title-tab-{b}").into_boxed_str()))
            .unwrap();
        assert_eq!(mono.left() - second.right(), px(2.));
        assert_eq!(second.left() - first.right(), px(2.));
        assert_eq!(mono.size, first.size);
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.visible_tabs(cx).len(), 3);
                assert_eq!(shell.tabs.scroll().bounds_for_item(2), Some(mono));
                assert_eq!(shell.tabs.scroll().bounds_for_item(0), Some(first));
            })
            .unwrap();
    }

    #[gpui::test]
    fn crowded_tabs_fit_and_hold_the_new_tab_button_still_while_one_opens(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.preferences.tab_animations = true;
                for _ in 0..12 {
                    shell.create(Kind::Codex, cx);
                }
            })
            .unwrap();
        let settle = |cx: &mut gpui::VisualTestContext| {
            cx.executor().advance_clock(
                crate::motion::tab_strip::DURATION + std::time::Duration::from_millis(20),
            );
            window
                .update(cx, |shell, _, cx| {
                    shell.tabs_frame.update(cx, |_, cx| cx.notify())
                })
                .unwrap();
            cx.run_until_parked();
        };
        // Once to start the motions a render notices, once to finish them.
        settle(cx);
        settle(cx);
        let strip = cx.debug_bounds("title-tab-strip").unwrap();
        let first_control = cx
            .debug_bounds("project-diff-stat")
            .or_else(|| cx.debug_bounds("titlebar-file-search"))
            .unwrap();
        // Keep the strip's 6px gap before the trailing controls.
        assert_eq!(strip.right(), first_control.left() - px(6.));
        let settled = cx.debug_bounds("new-tab").unwrap();
        assert!(settled.right() <= strip.right(), "every tab fits");
        let last = window
            .update(cx, |shell, _, cx| {
                shell.visible_tabs(cx).last().and_then(|t| t.session())
            })
            .unwrap()
            .unwrap();
        let last = cx
            .debug_bounds(Box::leak(format!("title-tab-{last}").into_boxed_str()))
            .unwrap();
        // The strip's 2px gap and the button's 2px margin, as when it has room.
        assert!(
            settled.left() - last.right() <= px(4.5),
            "a full strip keeps the usual gap before the new-tab button: {:?}",
            settled.left() - last.right()
        );
        let (selected, other) = window
            .update(cx, |shell, _, cx| {
                let tabs = shell.visible_tabs(cx);
                let selected = shell
                    .active_title_tab(cx)
                    .and_then(|t| t.session())
                    .unwrap();
                let other = tabs
                    .iter()
                    .filter_map(|t| t.session())
                    .find(|id| *id != selected);
                (selected, other.unwrap())
            })
            .unwrap();
        let bounds = |cx: &mut gpui::VisualTestContext, id: i64| {
            cx.debug_bounds(Box::leak(format!("title-tab-{id}").into_boxed_str()))
                .unwrap()
        };
        assert_eq!(
            bounds(cx, selected).size.width,
            px(SELECTED_TAB_MIN_WIDTH),
            "the selected tab shrinks only down to its floor"
        );
        assert!(bounds(cx, other).size.width < px(SELECTED_TAB_MIN_WIDTH));
        let close = |cx: &mut gpui::VisualTestContext, id: i64| {
            cx.debug_bounds(Box::leak(format!("close-title-tab-{id}").into_boxed_str()))
        };
        assert!(close(cx, selected).is_some(), "the selected tab can close");
        if bounds(cx, other).size.width < px(TAB_CLOSE_MIN_WIDTH) {
            assert!(close(cx, other).is_none(), "a collapsed tab only selects");
        }
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(
                    shell.tabs.scroll().max_offset().x,
                    px(0.),
                    "nothing scrolls"
                );
                shell.create(Kind::Codex, cx);
            })
            .unwrap();
        let mut seen = Vec::new();
        for _ in 0..16 {
            cx.executor().advance_clock(crate::motion::FRAME_60);
            window
                .update(cx, |shell, _, cx| {
                    shell.tabs_frame.update(cx, |_, cx| cx.notify())
                })
                .unwrap();
            cx.run_until_parked();
            seen.push(cx.debug_bounds("new-tab").unwrap().left());
        }
        assert!(
            seen.iter().all(|x| (*x - settled.left()).abs() < px(0.5)),
            "the new-tab button holds still while a crowded strip makes room: {settled:?} {seen:?}"
        );
        window
            .update(cx, |shell, w, cx| {
                let first = shell.visible_tabs(cx)[0].session().unwrap();
                shell.close(first, w, cx);
            })
            .unwrap();
        let mut closing = Vec::new();
        for _ in 0..16 {
            cx.executor().advance_clock(crate::motion::FRAME_60);
            window
                .update(cx, |shell, _, cx| {
                    shell.tabs_frame.update(cx, |_, cx| cx.notify())
                })
                .unwrap();
            cx.run_until_parked();
            closing.push(cx.debug_bounds("new-tab").unwrap().left());
        }
        assert!(
            closing
                .iter()
                .all(|x| (*x - settled.left()).abs() < px(0.5)),
            "and while a closed tab collapses: {closing:?}"
        );
    }
    #[gpui::test]
    fn sidebar_toggle_holds_still_and_history_follows_the_sidebar(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let width = window
            .update(cx, |shell, _, _| {
                assert!(shell.workspace.sidebar_visible);
                shell.workspace.sidebar_width()
            })
            .unwrap();
        let open_toggle = cx.debug_bounds("toggle-sidebar").unwrap();
        let open_forward = cx.debug_bounds("visit-forward").unwrap();
        window
            .update(cx, |shell, window, cx| shell.toggle_sidebar(window, cx))
            .unwrap();
        cx.run_until_parked();
        let closed_toggle = cx.debug_bounds("toggle-sidebar").unwrap();
        let closed_back = cx.debug_bounds("visit-back").unwrap();
        let closed_forward = cx.debug_bounds("visit-forward").unwrap();
        // The toggle sits just past the traffic lights either way.
        assert_eq!(open_toggle.origin, closed_toggle.origin);
        assert_eq!(open_toggle.left(), px(TRAFFIC_LIGHTS));
        // Open, history rides the sidebar's edge, inside its 6px padding.
        assert_eq!(open_forward.right(), px(width - 6.));
        // Closed, it follows the toggle directly.
        assert_eq!(closed_back.left(), closed_toggle.right());
        assert_eq!(closed_forward.right(), px(TRAFFIC_LIGHTS + 72.));
        // Fullscreen hides the native buttons, and the toggle takes their room.
        window
            .update(cx, |_, window, _| window.toggle_fullscreen())
            .unwrap();
        cx.run_until_parked();
        window.update(cx, |_, window, _| window.refresh()).unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("toggle-sidebar").unwrap().left(),
            px(NO_TRAFFIC_LIGHTS)
        );
        assert_eq!(
            cx.debug_bounds("visit-forward").unwrap().right(),
            px(NO_TRAFFIC_LIGHTS + 72.)
        );
    }
    #[gpui::test]
    fn collapsed_sidebar_peeks_from_the_edge_and_the_toggle(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| shell.toggle_sidebar(window, cx))
            .unwrap();
        cx.run_until_parked();
        let width = window
            .update(cx, |shell, _, _| shell.workspace.sidebar_width())
            .unwrap();
        let open = |cx: &mut gpui::VisualTestContext| {
            window.update(cx, |shell, _, _| shell.peek_open()).unwrap()
        };
        assert!(cx.debug_bounds("sidebar-peek").is_none());
        // The window's left edge peeks it out, below the title bar.
        cx.simulate_mouse_move(gpui::point(px(2.), px(20.)), None, Default::default());
        assert!(!open(cx));
        cx.simulate_mouse_move(gpui::point(px(2.), px(300.)), None, Default::default());
        cx.run_until_parked();
        assert!(open(cx));
        let panel = cx.debug_bounds("sidebar-peek").unwrap();
        assert_eq!(panel.left(), px(6.));
        assert_eq!(panel.top(), px(TITLE_BAR_HEIGHT));
        assert_eq!(panel.size.width, px(width));
        // Crossing onto the panel keeps it out; leaving it puts it away after
        // a grace period.
        cx.simulate_mouse_move(gpui::point(px(100.), px(300.)), None, Default::default());
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        assert!(open(cx));
        cx.simulate_mouse_move(
            gpui::point(px(width + 200.), px(300.)),
            None,
            Default::default(),
        );
        cx.run_until_parked();
        assert!(open(cx));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        assert!(!open(cx));
        assert!(cx.debug_bounds("sidebar-peek").is_none());
        // Hovering the toggle peeks it too, and a click elsewhere dismisses it.
        let toggle = cx.debug_bounds("toggle-sidebar").unwrap();
        cx.simulate_mouse_move(toggle.center(), None, Default::default());
        cx.run_until_parked();
        assert!(open(cx));
        cx.simulate_click(gpui::point(px(width + 200.), px(300.)), Default::default());
        cx.run_until_parked();
        assert!(!open(cx));
        // Docking the sidebar drops the peek, and an open sidebar never peeks.
        cx.simulate_mouse_move(toggle.center(), None, Default::default());
        cx.run_until_parked();
        assert!(open(cx));
        cx.simulate_click(toggle.center(), Default::default());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.workspace.sidebar_visible);
                assert!(shell.sidebar_peek.is_none());
            })
            .unwrap();
        cx.simulate_mouse_move(gpui::point(px(2.), px(300.)), None, Default::default());
        cx.run_until_parked();
        assert!(!open(cx));
    }
    #[gpui::test]
    fn the_peek_closes_when_the_pointer_leaves_the_window_or_focus_is_lost(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| shell.toggle_sidebar(window, cx))
            .unwrap();
        cx.run_until_parked();
        let open = |cx: &mut gpui::VisualTestContext| {
            window.update(cx, |shell, _, _| shell.peek_open()).unwrap()
        };
        let grace = std::time::Duration::from_millis(200);
        cx.simulate_mouse_move(gpui::point(px(2.), px(300.)), None, Default::default());
        cx.run_until_parked();
        assert!(open(cx));
        cx.simulate_event(gpui::MouseExitEvent {
            position: gpui::point(px(-4.), px(300.)),
            ..Default::default()
        });
        cx.executor().advance_clock(grace);
        cx.run_until_parked();
        assert!(!open(cx), "no move arrives once the pointer is outside");
        cx.simulate_mouse_move(gpui::point(px(2.), px(300.)), None, Default::default());
        cx.run_until_parked();
        assert!(open(cx));
        cx.update(|window, _| window.activate_window());
        cx.deactivate_window();
        cx.executor().advance_clock(grace);
        cx.run_until_parked();
        assert!(!open(cx), "the peek does not outlive the window's focus");
    }
    #[gpui::test]
    fn boxy_collapsed_sidebar_peeks_too(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                shell.workspace.set_boxy_frame(true);
                shell.layout_changed(cx);
                shell.toggle_sidebar(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let open = |cx: &mut gpui::VisualTestContext| {
            window.update(cx, |shell, _, _| shell.peek_open()).unwrap()
        };
        cx.simulate_mouse_move(gpui::point(px(2.), px(300.)), None, Default::default());
        cx.run_until_parked();
        assert!(open(cx));
        assert!(cx.debug_bounds("sidebar-peek").is_some());
        // The classic layout never peeks.
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.layout_changed(cx);
            })
            .unwrap();
        cx.simulate_mouse_move(gpui::point(px(300.), px(300.)), None, Default::default());
        cx.simulate_mouse_move(gpui::point(px(2.), px(300.)), None, Default::default());
        cx.run_until_parked();
        assert!(!open(cx));
    }
    #[gpui::test]
    fn original_sidebar_geometry_matches_the_chrome_spec(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1500.), px(900.)));
        window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.project_rail_open = true;
                shell.classic_sidebar_tab = classic_sidebar::ClassicSidebarTab::Sessions;
                shell.layout_changed(cx);
            })
            .unwrap();
        visual.run_until_parked();

        let projects = visual.debug_bounds("project-rail-frame").unwrap();
        let sidebar = visual.debug_bounds("sidebar-frame").unwrap();
        let header = visual.debug_bounds("classic-workspace-header").unwrap();
        let tabs = visual.debug_bounds("classic-workspace-tabs").unwrap();
        let search = visual.debug_bounds("classic-conversation-search").unwrap();
        assert_eq!(projects.size.width, px(220.));
        assert_eq!(sidebar.size.width, px(260.));
        assert_eq!(projects.top(), px(0.));
        assert_eq!(sidebar.top(), px(0.));
        assert_eq!(sidebar.left(), projects.right());
        assert_eq!(header.top(), sidebar.top());
        assert_eq!(header.size.height, px(40.));
        assert_eq!(tabs.top(), header.bottom());
        assert_eq!(tabs.size.height, px(36.));
        assert_eq!(search.top(), tabs.bottom());
        assert_eq!(search.size.height, px(36.));
        assert_eq!(
            visual.debug_bounds("sidebar-sessions").unwrap().top(),
            search.bottom()
        );
        assert_eq!(
            visual.debug_bounds("main-pane-frame").unwrap().left(),
            sidebar.right()
        );

        let back = visual.debug_bounds("visit-back").unwrap();
        let forward = visual.debug_bounds("visit-forward").unwrap();
        let toggle = visual.debug_bounds("toggle-sidebar").unwrap();
        assert_eq!(back.right(), forward.left());
        assert_eq!(toggle.left(), px(TRAFFIC_LIGHTS));
        assert!(toggle.right() <= back.left());
        assert_eq!(forward.right(), projects.right() - px(6.));
        assert_eq!(toggle.center().y, header.center().y);
        assert!(visual.debug_bounds("sidebar-project-button").is_none());
    }

    #[gpui::test]
    fn original_sidebar_tools_replace_sessions_in_the_left_column(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1500.), px(900.)));
        window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.project_rail_open = true;
                shell.layout_changed(cx);
            })
            .unwrap();
        visual.run_until_parked();
        let sidebar = visual.debug_bounds("sidebar-frame").unwrap();
        let tabs = visual.debug_bounds("classic-workspace-tabs").unwrap();

        for (id, selector) in [("files", "explorer-header"), ("changes", "changes-header")] {
            let tab = visual
                .debug_bounds(if id == "files" {
                    "classic-workspace-tab-files"
                } else {
                    "classic-workspace-tab-changes"
                })
                .unwrap();
            visual.simulate_click(tab.center(), Default::default());
            visual.run_until_parked();
            let tool = visual.debug_bounds(selector).unwrap();
            assert_eq!(tool.top(), tabs.bottom());
            assert_eq!(tool.left(), sidebar.left());
            assert!(tool.right() <= sidebar.right());
            assert!(visual.debug_bounds("right-panel-frame").is_none());
            assert!(visual.debug_bounds("classic-conversation-search").is_none());
            window
                .update(visual, |shell, _, _| {
                    assert_eq!(shell.classic_sidebar_tab.id(), id);
                    assert_eq!(
                        shell
                            .workspace
                            .classic_sidebar_tabs
                            .get(&shell.workspace.project)
                            .map(String::as_str),
                        Some(id)
                    );
                })
                .unwrap();
        }
        let sessions = visual
            .debug_bounds("classic-workspace-tab-sessions")
            .unwrap();
        visual.simulate_click(sessions.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("classic-conversation-search").is_some());
        assert!(visual.debug_bounds("explorer-header").is_none());
        assert!(visual.debug_bounds("changes-header").is_none());
    }

    #[gpui::test]
    fn original_sidebar_compact_rail_uses_vertical_workspace_tabs(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1500.), px(900.)));
        window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.project_rail_open = true;
                shell.layout_changed(cx);
            })
            .unwrap();
        visual.run_until_parked();
        let toggle = visual.debug_bounds("toggle-sidebar").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();

        let projects = visual.debug_bounds("project-rail-frame").unwrap();
        let sidebar = visual.debug_bounds("sidebar-frame").unwrap();
        let header = visual.debug_bounds("classic-workspace-header").unwrap();
        assert_eq!(projects.size.width, px(48.));
        assert_eq!(sidebar.left(), projects.right());
        assert_eq!(sidebar.size.width, px(260.));
        assert!(visual.debug_bounds("classic-workspace-tabs").is_none());
        assert!(visual.debug_bounds("rail-workspace-sessions").is_some());
        assert!(visual.debug_bounds("rail-workspace-files").is_some());
        assert!(visual.debug_bounds("rail-workspace-changes").is_some());
        assert_eq!(
            visual
                .debug_bounds("classic-conversation-search")
                .unwrap()
                .top(),
            header.bottom()
        );
        #[cfg(target_os = "macos")]
        {
            let strip = visual.debug_bounds("title-tab-strip").unwrap();
            assert_eq!(strip.top(), px(0.));
            assert_eq!(strip.size.height, px(40.));
            assert_eq!(projects.top(), px(40.));
            assert_eq!(header.top(), px(40.));
        }

        let expand = visual.debug_bounds("toggle-sidebar").unwrap();
        assert_eq!(expand.origin, toggle.origin);
        assert!(visual.debug_bounds("rail-expand-projects").is_none());
        assert_eq!(
            visual.debug_bounds("visit-back").unwrap().left(),
            expand.right(),
            "collapsed history follows the toggle, independent of the sessions sidebar"
        );
        assert_eq!(
            visual.debug_bounds("visit-forward").unwrap().right(),
            px(TRAFFIC_LIGHTS + 72.)
        );
        visual.simulate_click(expand.center(), Default::default());
        visual.run_until_parked();
        assert_eq!(
            visual
                .debug_bounds("project-rail-frame")
                .unwrap()
                .size
                .width,
            px(220.)
        );
        assert!(visual.debug_bounds("classic-workspace-tabs").is_some());
    }

    #[gpui::test]
    fn original_sidebar_workspace_tabs_reorder_and_persist(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1500.), px(900.)));
        window
            .update(visual, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.project_rail_open = true;
                shell.layout_changed(cx);
            })
            .unwrap();
        visual.run_until_parked();
        let sessions = visual
            .debug_bounds("classic-workspace-tab-sessions")
            .unwrap();
        let changes = visual
            .debug_bounds("classic-workspace-tab-changes")
            .unwrap();
        visual.simulate_mouse_down(sessions.center(), MouseButton::Left, Default::default());
        visual.simulate_mouse_move(changes.center(), MouseButton::Left, Default::default());
        visual.simulate_mouse_up(changes.center(), MouseButton::Left, Default::default());
        visual.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        let files = visual.debug_bounds("classic-workspace-tab-files").unwrap();
        let changes = visual
            .debug_bounds("classic-workspace-tab-changes")
            .unwrap();
        let sessions = visual
            .debug_bounds("classic-workspace-tab-sessions")
            .unwrap();
        assert!(files.left() < changes.left() && changes.left() < sessions.left());
        window
            .update(visual, |shell, _, _| {
                assert_eq!(
                    shell.workspace.classic_sidebar_tab_order,
                    ["files", "changes", "sessions"]
                );
                assert_eq!(
                    shell.classic_sidebar_tab,
                    classic_sidebar::ClassicSidebarTab::Sessions
                );
                let saved = shell.latest_state.lock().unwrap().clone();
                let restored = Workspace::restore(Some(&saved), &[], "/work/monocode");
                assert_eq!(
                    restored.classic_sidebar_tab_order,
                    ["files", "changes", "sessions"]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn new_boxy_layout_runs_the_sidebar_and_workspace_full_height(cx: &mut TestAppContext) {
        crate::theme::configure(
            &crate::settings::Preferences::default().theme_input(),
            false,
        );
        let (window, _, _) = window(cx);
        let frames = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, w, cx| {
                w.simulate_next_frame(cx);
                w.draw(cx).clear(cx);
            })
            .unwrap();
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            window
                .update(cx, |_, w, _| {
                    let (blur, radius) = (24., 11.);
                    let marker = gpui::backdrop_blur_marker(blur * w.scale_factor());
                    assert!(
                        w.painted_quads().iter().any(|q| q.border_color == marker
                            && q.corner_radii.top_left.0 == radius * w.scale_factor()),
                        "composer frosting keeps the same blur and radius in both layouts"
                    );
                })
                .unwrap();
            let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            (
                visual.debug_bounds("sidebar-frame"),
                visual.debug_bounds("main-pane-frame").unwrap(),
                visual.debug_bounds("title-tab-strip").unwrap(),
            )
        };
        let (sidebar, main, tabs) = frames(cx);
        let sidebar = sidebar.unwrap();
        // Inset: the title bar spans the window above the sidebar and card.
        assert_eq!(sidebar.top(), px(TITLE_BAR_HEIGHT));
        assert_eq!(main.top(), px(TITLE_BAR_HEIGHT));
        assert!(tabs.bottom() <= main.top());
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.set_boxy_frame(true);
                shell.layout_changed(cx)
            })
            .unwrap();
        let (sidebar, main, tabs) = frames(cx);
        let sidebar = sidebar.unwrap();
        assert_eq!(sidebar.top(), px(0.));
        assert_eq!(main.top(), px(0.));
        assert_eq!(main.left(), sidebar.right());
        // The strip lives in the workspace column, beside the sidebar.
        assert!(tabs.left() >= main.left());
        // The right panel toggle holds the window's corner, and the strip
        // runs up to it.
        let corner = |cx: &mut TestAppContext| {
            gpui::VisualTestContext::from_window(window.into(), cx)
                .debug_bounds("toggle-right-panel")
                .unwrap()
        };
        let closed_corner = corner(cx);
        assert_eq!(closed_corner.top(), px(TITLE_BAR_HEIGHT / 2. - 12.));
        assert!(tabs.right() <= closed_corner.left());
        window
            .update(cx, |shell, w, cx| {
                cx.set_reduce_motion(true);
                shell.toggle_right_panel(w, cx);
            })
            .unwrap();
        let (_, main_open, _) = frames(cx);
        assert_eq!(corner(cx), closed_corner);
        assert!(main_open.right() < main.right());
        // Open, the tools start at the panel's left edge as it is resized;
        // the toggle stays at the window's right edge.
        for width in [crate::right_panel::WIDTH_MIN, 420., 640.] {
            window
                .update(cx, |shell, _, cx| {
                    shell.workspace.set_right_panel_width(width);
                    cx.notify();
                })
                .unwrap();
            let (_, main, tabs) = frames(cx);
            let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            let explorer = visual.debug_bounds("right-panel-explorer").unwrap();
            assert!(visual.debug_bounds("right-panel-changes").is_none());
            let history = visual.debug_bounds("right-panel-history").unwrap();
            assert_eq!(explorer.left(), main.right() + px(6.));
            assert_eq!(explorer.center().y, closed_corner.center().y);
            assert_eq!(history.top(), explorer.top());
            assert!(explorer.right() <= history.left());
            assert!(history.right() <= closed_corner.left());
            assert!(tabs.right() <= explorer.left());
            assert_eq!(corner(cx), closed_corner);
        }
        let history = gpui::VisualTestContext::from_window(window.into(), cx)
            .debug_bounds("right-panel-history")
            .expect("the panel's pane buttons show beside the toggle");
        assert!(history.right() <= closed_corner.left());
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_click(history.center(), Default::default());
        visual.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let panel = shell.right_panel.clone().unwrap();
                assert_eq!(panel.read(cx).tab(cx), crate::right_panel::RightTab::Graph);
                assert_eq!(
                    shell.workspace.right_panel_tab,
                    crate::right_panel::RightTab::Graph
                );
            })
            .unwrap();
        window
            .update(cx, |shell, w, cx| {
                shell.toggle_right_panel(w, cx);
                cx.set_reduce_motion(false);
            })
            .unwrap();
        frames(cx);
        assert!(
            gpui::VisualTestContext::from_window(window.into(), cx)
                .debug_bounds("right-panel-history")
                .is_none(),
            "closed, the corner holds only the toggle"
        );
        // The visit arrows stay at the open sidebar's edge, not in the strip.
        let forward = gpui::VisualTestContext::from_window(window.into(), cx)
            .debug_bounds("visit-forward")
            .unwrap();
        assert!(forward.right() <= sidebar.right());
        assert!(forward.right() > sidebar.right() - px(16.));
        // The sidebar toggle holds still as the sidebar closes and reopens.
        let toggle = |cx: &mut TestAppContext| {
            gpui::VisualTestContext::from_window(window.into(), cx)
                .debug_bounds("toggle-sidebar")
                .unwrap()
        };
        let open = toggle(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        for visible in [false, true] {
            window
                .update(cx, |shell, w, cx| {
                    shell.toggle_sidebar(w, cx);
                    assert_eq!(shell.workspace.sidebar_visible, visible);
                })
                .unwrap();
            let (_, main, _) = frames(cx);
            assert_eq!(main.left() == px(0.), !visible);
            assert_eq!(toggle(cx), open);
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.workspace.boxy_frame());
                let saved = serde_json::to_string(&shell.workspace).unwrap();
                assert!(Workspace::restore(Some(&saved), &[], "/work/monocode").boxy_frame());
                shell
                    .workspace
                    .set_boxy_frame(!shell.workspace.boxy_frame());
                shell.layout_changed(cx);
                assert!(!shell.workspace.boxy_frame());
            })
            .unwrap();
    }
    #[gpui::test]
    fn toggling_the_sidebar_after_its_cached_frames_does_not_replay_stale_paint(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, w, cx| {
                w.simulate_next_frame(cx);
                w.draw(cx).clear(cx);
            })
            .unwrap();
        };
        // The sidebar's search records its paint behind a long tab strip.
        window
            .update(cx, |shell, _, cx| {
                crowd_tabs(shell, 60, cx);
                shell.invalidate_chrome(cx);
                cx.notify();
            })
            .unwrap();
        draw(cx);
        // The strip shrinks while the sidebar replays its cached frame.
        window
            .update(cx, |shell, w, cx| {
                trim_tabs(shell, 2, w, cx);
                shell.tabs_frame.update(cx, |_, cx| cx.notify());
                cx.notify();
            })
            .unwrap();
        draw(cx);
        // Sliding paints the sidebar uncached; its search must not replay
        // the indices it recorded two frames ago.
        window
            .update(cx, |shell, w, cx| shell.toggle_sidebar(w, cx))
            .unwrap();
        draw(cx);
        draw(cx);
    }
    #[gpui::test]
    fn main_pane_covers_a_fixed_sidebar_with_a_clipped_fade(cx: &mut TestAppContext) {
        use std::time::Duration;
        let (window, _, active) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&active].update(cx, |session, _| {
                    session.summary_mut().has_messages = true;
                });
                shell.invalidate_chrome(cx);
                cx.notify();
            })
            .unwrap();
        cx.update_window(window.into(), |_, w, cx| {
            w.simulate_next_frame(cx);
            w.draw(cx).clear(cx);
        })
        .unwrap();
        let row = window
            .update(cx, |shell, w, _| {
                w.painted_quads()
                    .into_iter()
                    .find(|q| {
                        q.background == content(0.1).into()
                            && q.bounds.size.height.0 == 32. * w.scale_factor()
                            && q.bounds.size.width.0
                                > shell.workspace.sidebar_width() / 2. * w.scale_factor()
                            && q.bounds.right().0
                                < shell.workspace.sidebar_width() * w.scale_factor()
                    })
                    .expect("selected session has a painted background")
                    .bounds
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let toggle = visual.debug_bounds("toggle-sidebar").unwrap();
        for visible in [false, true] {
            window
                .update(visual, |shell, w, cx| {
                    shell.toggle_sidebar(w, cx);
                    assert_eq!(shell.workspace.sidebar_visible, visible);
                })
                .unwrap();
            let mut previous = if visible { 0. } else { 1. };
            for ms in [30, 65, 110, 170] {
                window
                    .update(visual, |shell, _, cx| {
                        shell
                            .sidebar_slide
                            .as_ref()
                            .unwrap()
                            .freeze_elapsed(Duration::from_millis(ms));
                        cx.notify();
                    })
                    .unwrap();
                visual
                    .update_window(window.into(), |_, w, cx| {
                        w.simulate_next_frame(cx);
                        w.draw(cx).clear(cx);
                    })
                    .unwrap();
                let clip = visual.debug_bounds("sidebar-frame").unwrap();
                let content = visual.debug_bounds("sidebar-content").unwrap();
                let main = visual.debug_bounds("main-pane-frame").unwrap();
                assert_eq!(
                    visual.debug_bounds("toggle-sidebar").unwrap().origin,
                    toggle.origin
                );
                assert_eq!(content.left(), px(0.));
                assert!((clip.right() - main.left()).abs() < px(1.));
                window
                    .update(visual, |shell, w, _| {
                        let fraction = shell.sidebar_fraction;
                        assert!(if visible {
                            fraction > previous
                        } else {
                            fraction < previous
                        });
                        previous = fraction;
                        assert_eq!(content.size.width, px(shell.workspace.sidebar_width()));
                        let quad = w.painted_quads().into_iter().find(|q| q.bounds == row);
                        if clip.right().as_f32() * w.scale_factor() <= row.left().0 {
                            assert!(quad.is_none(), "fully covered rows are culled");
                            return;
                        }
                        let quad = quad.expect("exposed sidebar row paints at its full size");
                        let alpha = quad.background.as_solid().unwrap().a;
                        assert!(
                            (alpha - 0.1 * fraction).abs() < 0.0001,
                            "painted alpha {alpha} follows {fraction}"
                        );
                        assert!(
                            (quad.content_mask.bounds.right().0
                                - main.left().as_f32() * w.scale_factor())
                            .abs()
                                < w.scale_factor()
                        );
                    })
                    .unwrap();
            }
            window
                .update(visual, |shell, _, cx| {
                    shell
                        .sidebar_slide
                        .as_ref()
                        .unwrap()
                        .elapsed(Duration::from_secs(1));
                    cx.notify();
                })
                .unwrap();
            visual
                .update_window(window.into(), |_, w, cx| {
                    w.simulate_next_frame(cx);
                    w.draw(cx).clear(cx);
                })
                .unwrap();
            window
                .update(visual, |shell, _, _| {
                    assert!(shell.sidebar_slide.is_none());
                    assert_eq!(shell.sidebar_fraction, if visible { 1. } else { 0. });
                })
                .unwrap();
        }
        // Reopening the sidebar reverses its closing motion without jumping its edge.
        window
            .update(visual, |shell, w, cx| {
                shell.toggle_sidebar(w, cx);
                shell
                    .sidebar_slide
                    .as_ref()
                    .unwrap()
                    .elapsed(Duration::from_millis(65));
                let before = shell
                    .sidebar_slide
                    .as_ref()
                    .unwrap()
                    .at(crate::motion::now(cx))
                    .0;
                shell.toggle_sidebar(w, cx);
                assert!(shell.workspace.sidebar_visible);
                let after = shell
                    .sidebar_slide
                    .as_ref()
                    .unwrap()
                    .at(crate::motion::now(cx))
                    .0;
                assert!((after - before).abs() < 0.01);
            })
            .unwrap();
        visual.update(|_, cx| cx.set_reduce_motion(true));
        visual
            .update_window(window.into(), |_, w, cx| {
                w.simulate_next_frame(cx);
                w.draw(cx).clear(cx);
            })
            .unwrap();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.sidebar_slide.is_none());
                assert_eq!(shell.sidebar_fraction, 1.);
            })
            .unwrap();
    }
    #[gpui::test]
    fn switching_session_in_current_tab_keeps_its_slot_and_selection_settled(
        cx: &mut TestAppContext,
    ) {
        let (window, first, current) = same_project_window(cx);
        cx.update(|cx| {
            cx.set_reduce_motion(false);
            input::bind(cx);
            bind_keys(cx);
        });
        let next = window
            .update(cx, |shell, w, cx| {
                let mut summary = locked(&shell.store)
                    .unwrap()
                    .create("codex", &shell.workspace.project)
                    .unwrap();
                summary.has_messages = true;
                summary.updated_at = 3;
                let next = summary.id;
                shell.add(summary, cx);
                for (id, updated_at) in [(first, 1), (current, 2)] {
                    shell.sessions[&id].update(cx, |session, _| {
                        session.summary_mut().has_messages = true;
                        session.summary_mut().updated_at = updated_at;
                    });
                }
                shell.open(current, w, cx);
                next
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let original_button = visual.debug_bounds("new-tab").unwrap();
        for (step, expected) in [(-1, next), (1, current), (-1, next), (1, current)] {
            window
                .update(visual, |shell, w, cx| {
                    shell.workspace.preferences.tab_animations = true;
                    shell.step_session(step, true, w, cx);
                    assert_eq!(shell.workspace.active, Some(expected));
                    let tabs = shell.visible_tabs(cx);
                    assert_eq!(
                        tabs,
                        [TitleTab::Session(first), TitleTab::Session(expected)]
                    );
                    let (slots, moving) = shell.tabs.motion_mut().sync(
                        tabs.into_iter().map(|tab| (tab, ())).collect(),
                        true,
                        std::time::Instant::now(),
                    );
                    assert!(
                        !moving,
                        "replacing a session must not open or close a tab slot"
                    );
                    assert!(slots.iter().all(|slot| matches!(
                        slot,
                        crate::motion::tab_strip::Slot::Live { open, .. } if *open == 1.
                    )));
                    assert_eq!(shell.tabs.selection().1, Some(TitleTab::Session(expected)));
                    assert!(
                        shell.tabs.selection().0.is_none(),
                        "the selected slot did not change"
                    );
                })
                .unwrap();
            visual.run_until_parked();
            assert_eq!(visual.debug_bounds("new-tab").unwrap(), original_button);
        }
        // Also exercise the actual shortcuts from the focused composer.
        let modifier = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        for (key, expected) in [("up", next), ("down", current)] {
            visual.simulate_keystrokes(&format!("{modifier}-{key}"));
            visual.run_until_parked();
            window
                .update(visual, |shell, _, _| {
                    assert_eq!(shell.workspace.active, Some(expected));
                    assert_eq!(shell.workspace.tabs().len(), 2);
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn tab_project_and_session_keys_follow_monocode(cx: &mut TestAppContext) {
        let (window, a, b) = same_project_window(cx);
        cx.update(|cx| {
            input::bind(cx);
            bind_keys(cx);
        });
        let m = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        let active = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, _| shell.workspace.active)
                .unwrap()
        };
        let keys = |keys: String, cx: &mut TestAppContext| {
            cx.simulate_keystrokes(window.into(), &keys);
            cx.run_until_parked();
        };
        window
            .update(cx, |shell, w, cx| shell.focus_active(w, cx))
            .unwrap();
        // Tabs are [a, b]: slots, the last slot, and wrapping next/previous.
        keys(format!("{m}-1"), cx);
        assert_eq!(active(cx), Some(a));
        keys(format!("{m}-9"), cx);
        assert_eq!(active(cx), Some(b));
        keys(format!("{m}-}}"), cx);
        assert_eq!(active(cx), Some(a));
        keys(format!("{m}-shift-["), cx);
        assert_eq!(active(cx), Some(b));
        keys("ctrl-tab".into(), cx);
        assert_eq!(active(cx), Some(a));

        // An empty composer hands Cmd+Shift+Right to project navigation...
        let project = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, _| shell.workspace.project.clone())
                .unwrap()
        };
        let before = project(cx);
        keys(format!("{m}-shift-right"), cx);
        let after = project(cx);
        assert_ne!(after, before);
        // ...but with a draft it selects text, as in any field.
        window
            .update(cx, |shell, w, cx| {
                let id = shell.workspace.active.unwrap();
                let input = shell.sessions[&id].read(cx).input().clone();
                w.focus(&input.focus_handle(cx), cx);
                input.update(cx, |i, cx| i.replace_text_in_range(None, "draft", w, cx));
            })
            .unwrap();
        keys(format!("{m}-shift-right"), cx);
        assert_eq!(project(cx), after);

        // Close the other tabs, keeping the active one.
        keys(format!("{m}-alt-t"), cx);
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(
                    shell.visible_tabs(cx),
                    [TitleTab::Session(shell.workspace.active_tab().unwrap())]
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn session_menu_copies_ids_through_its_submenu(cx: &mut TestAppContext) {
        let (window, a, _) = window(cx);
        cx.update(crate::popover::bind);
        window
            .update(cx, |shell, w, cx| {
                let anchor = Anchor::Point(gpui::point(px(40.), px(120.)));
                shell.open_menu(MenuTarget::Session(a), anchor, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        // Pin → Rename → Copy session ID, open it, then skip the harness ID
        // (this session has none) for the MonoCode one.
        cx.simulate_keystrokes(window.into(), "down down right down enter");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.menu.is_none()))
            .unwrap();
        let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|c| c.text()));
        let original = window
            .update(cx, |shell, _, _| {
                locked(&shell.store)
                    .unwrap()
                    .persisted_session_id(a)
                    .unwrap()
            })
            .unwrap();
        assert_eq!(copied, Some(original));
    }
    #[gpui::test]
    fn desktop_database_sessions_load_and_copy_their_original_ids(cx: &mut TestAppContext) {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/work/monocode").unwrap();
        let id = summary.id;
        let original = store.persisted_session_id(id).unwrap();
        store
            .write_rows(
                id,
                0,
                &[monocode_core::transcript::Row {
                    role: RowRole::User,
                    text: "Existing desktop history".into(),
                    first: true,
                    sent_at: Some(123),
                    action: None,
                }],
            )
            .unwrap();
        let summaries = store.sessions().unwrap();
        let mut state = Workspace::default();
        state.open(id);
        let saved = serde_json::to_string(&state).unwrap();
        let database = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(
                        database,
                        summaries,
                        "/work/monocode".into(),
                        Some(saved),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(crate::popover::bind);
        window
            .update(cx, |shell, w, cx| {
                assert_eq!(shell.workspace.active, Some(id));
                let transcript = shell.sessions[&id].read(cx).transcript().read(cx);
                assert_eq!(transcript.source_rows()[0].text, "Existing desktop history");
                shell.open_menu(
                    MenuTarget::Session(id),
                    Anchor::Point(gpui::point(px(40.), px(120.))),
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "down down right down enter");
        cx.run_until_parked();
        let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|c| c.text()));
        assert_eq!(copied, Some(original));
    }
    #[gpui::test]
    fn sidebar_hover_does_not_rebuild_the_chat(cx: &mut TestAppContext) {
        let (window, _, active) = window(cx);
        let root = window.root(cx).unwrap();
        let transcript = root.read_with(cx, |s, cx| {
            s.sessions[&active].read(cx).transcript().clone()
        });
        let before = transcript.read_with(cx, |t, _| t.render_passes());
        for y in [133., 166.] {
            cx.update_window(window.into(), |_, w, cx| {
                w.simulate_mouse_move(gpui::point(px(40.), px(y)), cx)
            })
            .unwrap();
            cx.run_until_parked();
        }
        assert_eq!(transcript.read_with(cx, |t, _| t.render_passes()), before);
    }
    #[gpui::test]
    fn many_blank_tabs_fit_without_creating_sidebar_conversations(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                for _ in 0..18 {
                    let summary = locked(&shell.store)
                        .unwrap()
                        .create("codex", "/work/monocode")
                        .unwrap();
                    let id = summary.id;
                    assert!(!summary.has_messages);
                    shell.add(summary, cx);
                    shell.workspace.open(id);
                }
                shell.invalidate_chrome(cx);
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                // The tabs share the strip instead of scrolling it.
                assert_eq!(
                    shell.tabs.scroll().max_offset().x,
                    px(0.),
                    "viewport {:?}, strip {:?}, children {}, first {:?}, last {:?}",
                    w.viewport_size(),
                    shell.tabs.scroll().bounds(),
                    shell.tabs.scroll().children_count(),
                    shell.tabs.scroll().bounds_for_item(0),
                    shell
                        .tabs
                        .scroll()
                        .bounds_for_item(shell.workspace.tabs().len() - 1)
                );
                let id = shell.workspace.active.unwrap();
                let anchor = Anchor::Point(gpui::point(px(400.), px(30.)));
                shell.open_menu(MenuTarget::Tab(id), anchor, w, cx);
                // Closing every tab preserves one fresh blank tab, as in Monocode.
                for id in shell.workspace.tabs().to_vec() {
                    shell.close(id, w, cx);
                }
                assert_eq!(shell.workspace.tabs().len(), 1);
                assert!(!shell.tab_can_close(shell.workspace.tabs()[0], cx));
            })
            .unwrap();
        cx.run_until_parked();
    }
    pub(super) fn same_project_window(cx: &mut TestAppContext) -> (WindowHandle<Shell>, i64, i64) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&a].update(cx, |s, _| s.summary_mut().cwd = "/work/monocode".into());
                shell.invalidate_chrome(cx);
            })
            .unwrap();
        cx.run_until_parked();
        (window, a, b)
    }
    #[gpui::test]
    fn selected_file_reference_preserves_the_live_draft_and_requests_focus(
        cx: &mut TestAppContext,
    ) {
        let (window, _, active) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&active].update(cx, |chat, cx| {
                    chat.input().update(cx, |input, cx| {
                        input.set_text("Existing draft\n".into(), cx)
                    });
                });
                shell.add_to_chat(active, "@src/main.rs (lines 2-4)", cx);
                let chat = shell.sessions[&active].read(cx);
                assert_eq!(
                    chat.input().read(cx).text(),
                    "Existing draft\n\n@src/main.rs (lines 2-4)\n\n"
                );
                assert_eq!(shell.pending_composer_focus, Some(active));
            })
            .unwrap();
    }
    /// The restored workspace as production opens it: only the active tab's
    /// session is built, the other waits until its tab is shown.
    pub(super) fn restored_window(cx: &mut TestAppContext) -> (WindowHandle<Shell>, i64, i64) {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut a = store.create("codex", "/work/another-project").unwrap();
        let b = store.create("claude", "/work/monocode").unwrap();
        store
            .write_rows(
                a.id,
                0,
                &[monocode_core::transcript::Row {
                    role: RowRole::Assistant,
                    text: "History loaded when the adjacent tab becomes active".into(),
                    first: true,
                    sent_at: None,
                    action: None,
                }],
            )
            .unwrap();
        a.has_messages = true;
        let ids = (a.id, b.id);
        // Layout tests start from the rounded frame and opt into boxy.
        let mut state = Workspace::default();
        state.set_boxy_frame(false);
        state.add_project("/work/another-project");
        state.add_project("/work/monocode");
        state.open(a.id);
        state.open(b.id);
        let saved = serde_json::to_string(&state).unwrap();
        let store = Database::new(store);
        cx.update(|cx| {
            assert!(
                crate::outside::get(cx).is_none() && !crate::outside::live(cx),
                "shell tests reach no provider CLI, git or network"
            );
        });
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(
                        store,
                        vec![b, a],
                        "/work/monocode".into(),
                        Some(saved),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        (window, ids.0, ids.1)
    }
    /// Opens new chats until the strip is crowded.
    fn crowd_tabs(shell: &mut Shell, count: usize, cx: &mut Context<Shell>) {
        for _ in 0..count {
            shell.create(Kind::Codex, cx);
        }
    }

    /// Closes the visible tabs after the first `keep`.
    fn trim_tabs(shell: &mut Shell, keep: usize, window: &mut Window, cx: &mut Context<Shell>) {
        let extra: Vec<i64> = shell
            .visible_tabs(cx)
            .iter()
            .filter_map(|tab| tab.session())
            .skip(keep)
            .collect();
        for id in extra {
            shell.close(id, window, cx);
        }
    }

    /// `restored_window` with the other tab's session built too, for the
    /// interaction tests that drive both.
    pub(super) fn window(cx: &mut TestAppContext) -> (WindowHandle<Shell>, i64, i64) {
        let (window, other, active) = restored_window(cx);
        window
            .update(cx, |shell, _, cx| shell.ensure_session(other, cx))
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        (window, other, active)
    }
    #[gpui::test]
    fn a_restored_shell_builds_only_the_active_tabs_session(cx: &mut TestAppContext) {
        let (window, other, active) = restored_window(cx);
        window
            .update(cx, |shell, _, _| {
                assert!(shell.sessions.view(active).is_some());
                assert!(shell.sessions.view(other).is_none());
                assert!(shell.workspace.tab_of(other).is_some());
            })
            .unwrap();
    }
    #[gpui::test]
    fn leaving_the_original_layout_defaults_to_boxy_only_before_the_notice(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.set_classic_layout(true);
                shell.workspace.set_boxy_frame(false);
                shell.workspace.new_layout_prompt_dismissed = false;
                shell.toggle_layout(cx);
                assert!(!shell.layout_mode().is_classic());
                assert!(shell.workspace.boxy_frame());
                assert!(shell.workspace.new_layout_prompt_dismissed);

                shell.workspace.set_classic_layout(true);
                shell.workspace.set_boxy_frame(false);
                shell.toggle_layout(cx);
                assert!(!shell.workspace.boxy_frame());
            })
            .unwrap();
    }
    #[gpui::test]
    fn workspace_style_shortcut_only_switches_the_focused_layout(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.set_classic_layout(false);
                shell.workspace.set_boxy_frame(false);
                shell.toggle_workspace_style(cx);
                assert!(shell.workspace.boxy_frame());
                shell.toggle_workspace_style(cx);
                assert!(!shell.workspace.boxy_frame());

                shell.workspace.set_classic_layout(true);
                shell.toggle_workspace_style(cx);
                assert!(!shell.workspace.boxy_frame());
            })
            .unwrap();
    }
    #[gpui::test]
    fn slash_menu_stays_below_tabs_with_centered_and_docked_input(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, id) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        for boxy in [false, true] {
            for height in [700., 500.] {
                visual.simulate_resize(gpui::size(px(1200.), px(height)));
                for has_messages in [false, true] {
                    window
                        .update(visual, |shell, window, cx| {
                            shell.workspace.set_boxy_frame(boxy);
                            shell.layout_changed(cx);
                            shell.open(id, window, cx);
                            shell.sessions[&id].update(cx, |view, cx| {
                                view.summary_mut().has_messages = has_messages;
                                window.focus(&view.input().focus_handle(cx), cx);
                                view.input()
                                    .update(cx, |input, cx| input.set_text("/".into(), cx));
                                cx.notify();
                            });
                        })
                        .unwrap();
                    visual.run_until_parked();
                    visual.refresh().unwrap();
                    let tabs = visual.debug_bounds("title-tab-strip").unwrap();
                    let menu = visual.debug_bounds("composer-completion-list").unwrap();
                    let composer = visual.debug_bounds("composer-box").unwrap();
                    assert!(
                        menu.top() >= tabs.bottom(),
                        "slash menu must leave the tabs visible"
                    );
                    assert!(menu.bottom() <= composer.top() - px(6.));
                    assert!((menu.left() - composer.left()).abs() <= px(2.));
                    assert!((menu.right() - composer.right()).abs() <= px(2.));
                }
            }
        }
    }

    #[gpui::test]
    fn leaving_a_sliding_review_releases_its_pane(cx: &mut TestAppContext) {
        let (window, a, b) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(false));
        let review = window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::Changes {
                        cwd: "/work/monocode".into(),
                        path: None,
                        staged: None,
                    },
                    w,
                    cx,
                );
                shell.close_review(b, cx);
                let review = shell
                    .review_slide
                    .as_ref()
                    .expect("the review slides out")
                    .2
                    .downgrade();
                shell.open(a, w, cx);
                review
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.review_slide.is_none()))
            .unwrap();
        assert!(review.upgrade().is_none());
    }

    #[gpui::test]
    fn an_expired_spaces_nudge_stops_the_sidebar_frames(cx: &mut TestAppContext) {
        let (window, _, id) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(false));
        window
            .update(cx, |shell, w, cx| {
                shell.open(id, w, cx);
                shell.workspace.set_classic_layout(true);
                shell.sidebar.set_spaces_nudge(Some((
                    1.,
                    crate::motion::Tween::new(
                        0.,
                        1.,
                        crate::motion::now(cx) - std::time::Duration::from_secs(1),
                        sidebar::SPACES_NUDGE,
                    ),
                )));
                shell.invalidate_chrome(cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            assert_eq!(
                window.simulate_next_frame(cx),
                0,
                "the sidebar asked for another frame after the nudge ended"
            );
        })
        .unwrap();
        window
            .update(cx, |shell, _, _| assert!(!shell.sidebar.spaces_nudging()))
            .unwrap();
    }

    #[gpui::test]
    fn pane_surfaces_follow_the_edge_at_a_constant_width(cx: &mut TestAppContext) {
        use std::time::Duration;
        let (window, _, id) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(id, w, cx);
                shell.toggle_right_panel(w, cx);
            })
            .unwrap();
        for ms in [30, 65, 110, 170] {
            window
                .update(cx, |shell, _, cx| {
                    shell
                        .right_slide
                        .as_ref()
                        .unwrap()
                        .freeze_elapsed(Duration::from_millis(ms));
                    cx.notify();
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            })
            .unwrap();
            let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            let clip = visual.debug_bounds("right-panel-frame").unwrap();
            let content = visual.debug_bounds("right-panel-content").unwrap();
            assert!((content.left() - clip.left()).abs() < px(2.));
            let full = window
                .update(visual, |shell, _, _| shell.workspace.right_panel_width())
                .unwrap();
            assert!((content.size.width - px(full - 1.)).abs() < px(1.));
            assert!(content.size.width > clip.size.width);
        }
        window
            .update(cx, |shell, w, cx| {
                shell
                    .right_slide
                    .as_ref()
                    .unwrap()
                    .elapsed(Duration::from_secs(1));
                shell.open_review(
                    crate::review::ReviewTab::Changes {
                        cwd: "/work/monocode".into(),
                        path: None,
                        staged: None,
                    },
                    w,
                    cx,
                );
                shell
                    .review_slide
                    .as_ref()
                    .unwrap()
                    .1
                    .freeze_elapsed(Duration::ZERO);
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        let mut settled_width = None;
        for ms in [30, 65, 110, 170] {
            window
                .update(cx, |shell, _, cx| {
                    shell
                        .review_slide
                        .as_ref()
                        .unwrap()
                        .1
                        .freeze_elapsed(Duration::from_millis(ms));
                    cx.notify();
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            })
            .unwrap();
            let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            let clip = visual.debug_bounds("review-frame").unwrap();
            let content = visual.debug_bounds("review-content").unwrap();
            assert!((content.left() - clip.left()).abs() < px(2.));
            let expected = *settled_width.get_or_insert(content.size.width);
            assert!((content.size.width - expected).abs() < px(1.));
            assert!(content.size.width > clip.size.width);
        }
        cx.update(|cx| cx.set_reduce_motion(true));
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.right_slide.is_none());
                assert!(shell.review_slide.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn explorer_files_share_the_review_pane_and_dirty_close_can_cancel_or_save(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| cx.set_reduce_motion(true));
        use gpui::EntityInputHandler;
        let scratch = scratch_dir::ScratchDir::new("file-pane");
        let path = scratch.join("main.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let (window, _, id) = window(cx);
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(id, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::File {
                        cwd: "/tmp".into(),
                        path: path.to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                let pane = shell.reviews[&id].clone();
                pane.update(cx, |pane, cx| {
                    pane.navigate_file(1, 4, cx);
                    let editor = pane.active_editor().unwrap();
                    let input = editor.read(cx).input.clone();
                    input.update(cx, |i, cx| i.replace_text_in_range(None, " edited", w, cx));
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.unsaved_files(cx));
                shell.reviews[&id].update(cx, |pane, cx| pane.close_active(cx));
            })
            .unwrap();
        cx.refresh().unwrap();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.reviews[&id].read(cx).state.tabs.len(), 1);
                assert!(shell.unsaved_files(cx));
                shell.reviews[&id].update(cx, |pane, cx| pane.close_active(cx));
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_prompt_answer("Save");
        cx.run_until_parked();
        assert!(std::fs::read_to_string(&path).unwrap().contains(" edited"));
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.reviews.contains_key(&id));
                assert!(!shell.unsaved_files(cx));
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_file_pane_hides_its_editors_while_another_session_has_the_window(cx: &mut TestAppContext) {
        let scratch = scratch_dir::ScratchDir::new("hidden-pane");
        let path = scratch.join("main.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let (window, a, b) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(a, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::File {
                        cwd: "/tmp".into(),
                        path: path.to_string_lossy().into_owned(),
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..3 {
                cx.run_until_parked();
                cx.refresh().unwrap();
            }
            cx.run_until_parked();
        };
        settle(cx);
        let editor = window
            .update(cx, |shell, _, cx| {
                shell.reviews[&a].read(cx).active_editor().unwrap()
            })
            .unwrap();
        assert!(editor.read_with(cx, |editor, _| editor.is_visible()));
        // Another session takes the window: the pane stays open, unseen.
        window
            .update(cx, |shell, w, cx| shell.open(b, w, cx))
            .unwrap();
        settle(cx);
        window
            .update(cx, |shell, _, _| assert!(shell.reviews.contains_key(&a)))
            .unwrap();
        assert!(!editor.read_with(cx, |editor, _| editor.is_visible()));
        window
            .update(cx, |shell, w, cx| shell.open(a, w, cx))
            .unwrap();
        settle(cx);
        assert!(editor.read_with(cx, |editor, _| editor.is_visible()));
    }

    #[gpui::test]
    fn a_file_link_relative_to_another_folder_opens_the_file_it_means(cx: &mut TestAppContext) {
        let temp = scratch_dir::ScratchDir::new("link");
        let repo = temp.join("repo");
        let file = repo.join("crates/app/src/shell.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let (window, _, b) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(cx, |shell, w, cx| shell.open(b, w, cx))
            .unwrap();
        cx.run_until_parked();
        let link = window
            .update(cx, |shell, w, cx| {
                // The agent moved into the repository, then cited a path
                // relative to it, which the session folder doesn't hold.
                let mut tool = monocode_core::tool::ToolCall::new("t1", "Bash");
                tool.input = serde_json::json!({
                    "command": format!("cd {} && cargo test", repo.display())
                })
                .to_string();
                tool.state = monocode_core::tool::ToolState::Completed;
                let transcript = shell.sessions[&b].read(cx).transcript().clone();
                let base = transcript.update(cx, |transcript, cx| {
                    transcript.patch(
                        0,
                        vec![monocode_core::transcript::Row {
                            role: RowRole::Tool,
                            text: serde_json::to_string(&tool).unwrap(),
                            first: true,
                            sent_at: None,
                            action: None,
                        }],
                        cx,
                    );
                    transcript.file_link_base().map(str::to_owned)
                });
                let base = base.unwrap_or_else(|| shell.git.read(cx).project().to_owned());
                let link = format!("{base}/crates/app/src/shell.rs");
                assert!(!std::path::Path::new(&link).exists());
                w.dispatch_action(
                    Box::new(crate::file_editor::OpenPath(format!("{link}:2"))),
                    cx,
                );
                link
            })
            .unwrap();
        for _ in 0..3 {
            cx.run_until_parked();
            cx.refresh().unwrap();
        }
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let editor = shell.reviews[&b].read(cx).active_editor().unwrap();
                assert_eq!(editor.read(cx).path, file.to_string_lossy());
                assert_ne!(editor.read(cx).path, link);
                assert_eq!(
                    editor.read(cx).input.read(cx).selection_range(),
                    4..4,
                    "the line survives the lookup"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn panes_split_resize_and_take_drops_from_panes_tabs_and_the_sidebar(cx: &mut TestAppContext) {
        use gpui::{Modifiers, point};
        let (window, a, b) = window(cx);
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        window
            .update(cx, |shell, w, cx| {
                shell.sessions[&b].update(cx, |chat, _| chat.summary_mut().has_messages = true);
                shell.open(b, w, cx);
                shell.focus_active(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let count_selector: &'static str =
            Box::leak(format!("title-tab-pane-count-{b}").into_boxed_str());
        let close_selector: &'static str =
            Box::leak(format!("close-title-tab-{b}").into_boxed_str());
        assert!(
            cx.debug_bounds(close_selector).is_some(),
            "a single pane can still be closed"
        );
        assert!(
            cx.debug_bounds(count_selector).is_none(),
            "a single pane has no count badge"
        );
        cx.simulate_keystrokes("cmd-d");
        cx.run_until_parked();
        let new = window
            .update(cx, |shell, _, _| {
                let new = shell.workspace.active.unwrap();
                assert_eq!(shell.workspace.tabs(), [a, b]);
                assert_eq!(shell.workspace.layout(b).leaf_ids(), [b, new]);
                new
            })
            .unwrap();
        window
            .update(cx, |shell, _, cx| {
                // Two sessions, one line each; the new pane has focus.
                let copy = shell.tab_copy(b, cx);
                let keys: Vec<_> = copy.panes.iter().map(|p| p.key).collect();
                assert_eq!(keys, [(b, false), (new, false)]);
                assert_eq!(copy.focus, 1);
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            cx.debug_bounds(count_selector).is_some(),
            "split tabs show their pane count"
        );
        let left = cx
            .debug_bounds(Box::leak(format!("pane-{b}").into_boxed_str()))
            .unwrap();
        let right = cx
            .debug_bounds(Box::leak(format!("pane-{new}").into_boxed_str()))
            .unwrap();
        assert!((left.right() - right.left()).abs() < px(1.));
        assert!((left.size.width - right.size.width).abs() < px(2.));

        // The sash between them drags the split.
        let sash = point(left.right(), left.center().y);
        cx.simulate_mouse_down(sash, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            sash - point(px(100.), px(0.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            sash - point(px(100.), px(0.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                let leaves = shell.workspace.layout(b).leaves();
                assert!(leaves[0].rect.w < 0.45, "{leaves:?}");
            })
            .unwrap();

        // A sidebar session dropped on a pane's lower half stacks under it,
        // and the tab that held it closes.
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&a].update(cx, |s, _| {
                    s.summary_mut().cwd = "/work/monocode".into();
                    s.summary_mut().has_messages = true;
                });
                shell.invalidate_chrome(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let row = cx
            .debug_bounds(Box::leak(format!("sidebar-session-{a}").into_boxed_str()))
            .unwrap()
            .center();
        let below = point(right.center().x, right.bottom() - px(20.));
        cx.simulate_mouse_down(row, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            row + point(px(20.), px(0.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_move(below, MouseButton::Left, Modifiers::default());
        window
            .update(cx, |shell, _, _| {
                let drag = shell.pane_drag.as_ref().unwrap();
                assert_eq!(drag.over, Some((PaneTarget::Pane(new), Edge::Bottom)));
            })
            .unwrap();
        cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.tabs(), [b]);
                assert_eq!(shell.workspace.layout(b).leaf_ids(), [b, new, a]);
                assert_eq!(shell.workspace.active, Some(a));
                assert!(shell.pane_drag.is_none());
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();

        // Its header drags it up onto the title strip: a tab of its own.
        let grip = cx
            .debug_bounds(Box::leak(format!("drag-session-pane-{a}").into_boxed_str()))
            .unwrap()
            .center();
        let strip = cx
            .debug_bounds(Box::leak(format!("title-tab-{b}").into_boxed_str()))
            .unwrap();
        let before_b = point(strip.left() + px(10.), strip.center().y);
        cx.simulate_mouse_down(grip, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            grip + point(px(0.), px(-20.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_move(before_b, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(before_b, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.tabs(), [a, b]);
                assert_eq!(shell.workspace.layout(b).leaf_ids(), [b, new]);
                assert_eq!(shell.workspace.active, Some(a));
            })
            .unwrap();

        // A tab press whose release the title bar swallowed stays inert:
        // dragging a pane below never drags that tab.
        let pressed = cx
            .debug_bounds(Box::leak(format!("title-tab-{b}").into_boxed_str()))
            .unwrap()
            .center();
        window
            .update(cx, |shell, _, cx| {
                let event = MouseDownEvent {
                    position: pressed,
                    button: MouseButton::Left,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                };
                shell.start_tab_drag(TitleTab::Session(b), &event, cx);
                assert!(shell.tabs.dragging());
            })
            .unwrap();
        cx.simulate_mouse_move(
            pressed + point(px(0.), px(300.)),
            None,
            Modifiers::default(),
        );
        window
            .update(cx, |shell, _, _| assert!(!shell.tabs.dragging()))
            .unwrap();
        // A title tab pulled down onto a pane's left half moves in beside it.
        window
            .update(cx, |shell, w, cx| shell.open(b, w, cx))
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let tab = cx
            .debug_bounds(Box::leak(format!("title-tab-{a}").into_boxed_str()))
            .unwrap()
            .center();
        let pane = cx
            .debug_bounds(Box::leak(format!("pane-{b}").into_boxed_str()))
            .unwrap();
        let left_half = point(pane.left() + px(20.), pane.center().y);
        cx.simulate_mouse_down(tab, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            point(tab.x, px(TITLE_BAR_HEIGHT + PANE_DROP_PULL + 10.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        // Pulled out of the strip, sideways motion no longer slides the tab.
        cx.simulate_mouse_move(
            point(
                tab.x + px(300.),
                px(TITLE_BAR_HEIGHT + PANE_DROP_PULL + 10.),
            ),
            MouseButton::Left,
            Modifiers::default(),
        );
        window
            .update(cx, |shell, _, _| {
                let drag = shell.tabs.drag().unwrap();
                assert!(drag.armed);
                assert_eq!(
                    (drag.reorder.offset, drag.reorder.to),
                    (px(0.), drag.reorder.from)
                );
                assert!(shell.pane_drag.is_some());
            })
            .unwrap();
        cx.simulate_mouse_move(left_half, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(left_half, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.tabs(), [b]);
                assert_eq!(shell.workspace.layout(b).leaf_ids(), [a, b, new]);
                assert_eq!(shell.workspace.active, Some(a));
            })
            .unwrap();

        // ⌘W closes the focused pane only; its neighbour takes focus.
        cx.simulate_keystrokes("cmd-w");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.tabs(), [b]);
                assert_eq!(shell.workspace.layout(b).leaf_ids(), [b, new]);
                assert_eq!(shell.workspace.active, Some(b));
            })
            .unwrap();
    }
    #[gpui::test]
    fn a_split_pane_slides_in_from_its_edge_then_settles(cx: &mut TestAppContext) {
        let (window, new, b) = same_project_window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.focus_active(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                // Freeze before the first paint: keyboard simulation can draw
                // enough slow frames for the animation to finish on CI. The
                // shortcut itself is covered by the split-and-drag test above.
                let before = shell.active_leaves();
                shell.workspace.split(new, SplitDir::Right);
                shell.begin_pane_motion(before, cx);
                shell
                    .panes
                    .motion()
                    .unwrap()
                    .slide
                    .freeze_elapsed(std::time::Duration::from_millis(16));
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        let new = window
            .update(cx, |shell, _, _| {
                let new = shell.workspace.active.unwrap();
                let motion = shell.panes.motion().expect("the split animates");
                assert_eq!(motion.entering.get(&new), Some(&Edge::Right));
                assert_eq!(motion.from[&b].w, 1.);
                new
            })
            .unwrap();
        let entering = cx
            .debug_bounds(Box::leak(format!("pane-{new}").into_boxed_str()))
            .unwrap();
        let pane = cx
            .debug_bounds(Box::leak(format!("pane-{b}").into_boxed_str()))
            .unwrap();
        // Mid-slide: the chat still holds most of the width.
        assert!(
            entering.size.width < pane.size.width,
            "{entering:?} {pane:?}"
        );
        window
            .update(cx, |shell, _, cx| {
                shell
                    .panes
                    .motion()
                    .unwrap()
                    .slide
                    .elapsed(std::time::Duration::from_secs(1));
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.panes.motion().is_none()))
            .unwrap();
        let entering = cx
            .debug_bounds(Box::leak(format!("pane-{new}").into_boxed_str()))
            .unwrap();
        let pane = cx
            .debug_bounds(Box::leak(format!("pane-{b}").into_boxed_str()))
            .unwrap();
        assert!((entering.size.width - pane.size.width).abs() < px(2.));
    }
    #[gpui::test]
    fn a_closed_pane_slides_out_to_its_edge_while_its_neighbour_grows(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.focus_active(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-d");
        cx.run_until_parked();
        cx.update(|_, cx| cx.set_reduce_motion(false));
        let new = window
            .update(cx, |shell, w, cx| {
                let new = shell.workspace.active.unwrap();
                shell.close_pane(new, w, cx);
                let motion = shell.panes.motion().expect("closing animates");
                assert_eq!(motion.header, Some(false));
                assert_eq!(motion.leaving.len(), 1);
                assert_eq!(
                    (motion.leaving[0].0.id, motion.leaving[0].1),
                    (new, Edge::Right)
                );
                assert_eq!(shell.workspace.layout(b).leaf_ids(), [b]);
                new
            })
            .unwrap();
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds(Box::leak(format!("split-header-{new}").into_boxed_str()))
                .is_some(),
            "still painted while it slides out"
        );
        window
            .update(cx, |shell, _, _| {
                // Midway it has slid half its width toward the right edge,
                // and the lone pane has grown over the same distance.
                let motion = shell.panes.motion().unwrap();
                let (leaf, _, to) = motion.leaving[0];
                let mid = leaf.rect.lerp(to, 0.5);
                let grown = motion.from[&b].lerp(Rect::FULL, 0.5);
                assert!((mid.x - (grown.x + grown.w)).abs() < 1e-5);
                assert!((mid.w - 0.25).abs() < 1e-5);
            })
            .unwrap();
        window
            .update(cx, |shell, _, cx| {
                let motion = shell.panes.motion().unwrap();
                motion.slide.elapsed(std::time::Duration::from_secs(1));
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.panes.motion().is_none()))
            .unwrap();
        assert!(
            cx.debug_bounds(Box::leak(format!("pane-{new}").into_boxed_str()))
                .is_none()
        );
    }
    #[gpui::test]
    fn closing_session_header_stays_hidden_on_the_settling_frame(cx: &mut TestAppContext) {
        assert_closed_header_stays_hidden(cx, false);
    }

    #[gpui::test]
    fn closing_file_header_stays_hidden_on_the_settling_frame(cx: &mut TestAppContext) {
        assert_closed_header_stays_hidden(cx, true);
    }

    fn assert_closed_header_stays_hidden(cx: &mut TestAppContext, file: bool) {
        use std::time::Duration;
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, session, other) = same_project_window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open(session, w, cx);
                if file {
                    shell.open_review(
                        crate::review::ReviewTab::File {
                            cwd: "/work/monocode".into(),
                            path: "/tmp/header-close.rs".into(),
                        },
                        w,
                        cx,
                    );
                } else {
                    shell.workspace.place(other, session, Edge::Right);
                    shell.open(session, w, cx);
                }
            })
            .unwrap();
        cx.run_until_parked();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let header = Box::leak(format!("split-header-{session}").into_boxed_str());
        assert!(visual.debug_bounds(header).is_some());
        visual.update(|_, cx| cx.set_reduce_motion(false));
        window
            .update(visual, |shell, w, cx| {
                if file {
                    shell.close_review(session, cx);
                } else {
                    shell.close_pane(other, w, cx);
                }
            })
            .unwrap();

        // Inspect the exact frame that consumes the finished animation. A
        // later refresh would hide a one-frame return of the full header.
        visual
            .update_window(window.into(), |_, w, cx| {
                let root = w.root::<Shell>().flatten().unwrap();
                root.update(cx, |shell, _| {
                    if file {
                        shell
                            .review_slide
                            .as_ref()
                            .unwrap()
                            .1
                            .elapsed(Duration::from_secs(1));
                    } else {
                        shell
                            .panes
                            .motion()
                            .unwrap()
                            .slide
                            .elapsed(Duration::from_secs(1));
                    }
                });
                w.refresh();
                w.draw(cx).clear(cx);
            })
            .unwrap();
        assert!(
            visual.debug_bounds(header).is_none(),
            "the settled frame must already omit the disappearing header"
        );
        let transcript = window
            .update(visual, |shell, _, cx| {
                shell.sessions[&session].read(cx).transcript().clone()
            })
            .unwrap();
        let settled = transcript.read_with(visual, |t, _| t.viewport_bounds());
        visual
            .update_window(window.into(), |_, w, cx| {
                w.refresh();
                w.draw(cx).clear(cx);
            })
            .unwrap();
        assert!(visual.debug_bounds(header).is_none());
        assert_eq!(
            transcript.read_with(visual, |t, _| t.viewport_bounds()),
            settled,
            "the transcript must not jump after the closing animation settles"
        );
    }

    #[gpui::test]
    fn a_crowding_pane_collapses_the_sidebar_and_its_room_brings_it_back(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        cx.simulate_window_resize(window.into(), gpui::size(px(1000.), px(800.)));
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.focus_active(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.workspace.sidebar_visible);
                assert_eq!(shell.viewport_width, 1000.);
            })
            .unwrap();
        cx.simulate_keystrokes("cmd-d");
        cx.run_until_parked();
        let new = window
            .update(cx, |shell, _, cx| {
                // Two panes beside a 260px sidebar would be ~365px each.
                assert!(!shell.workspace.sidebar_visible);
                assert!(shell.narrowest_chat(false, cx) >= MIN_CHAT_WIDTH);
                shell.workspace.active.unwrap()
            })
            .unwrap();
        window
            .update(cx, |shell, w, cx| shell.close_pane(new, w, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.workspace.sidebar_visible))
            .unwrap();
        // A sidebar the user hid stays hidden when room comes back.
        cx.simulate_keystrokes("cmd-d");
        cx.run_until_parked();
        // Collapsed for the split; shown, then hidden again by hand.
        cx.simulate_keystrokes("cmd-b cmd-b");
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                assert!(!shell.workspace.sidebar_visible);
                let pane = shell.workspace.active.unwrap();
                shell.close_pane(pane, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(!shell.workspace.sidebar_visible))
            .unwrap();
    }
    #[gpui::test]
    fn a_split_session_starts_with_the_default_access(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
            cx.set_global(crate::settings::Preferences::default());
            crate::pickers::remember_access(monocode_core::agent::AccessMode::from_id("auto"), cx);
        });
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.focus_active(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        for keys in ["cmd-d", "cmd-shift-d"] {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
            window
                .update(cx, |shell, _, cx| {
                    let new = shell.workspace.active.unwrap();
                    assert_ne!(new, b, "{keys} opens a new pane");
                    let saved = locked(&shell.store)
                        .unwrap()
                        .agent_settings(new)
                        .unwrap()
                        .expect("the split session saves its settings");
                    assert_eq!(saved.access.id(), "auto", "{keys} keeps the default access");
                    let live = shell.sessions[&new].read(cx).settings().access;
                    assert_eq!(live.id(), "auto", "{keys} shows the default access");
                })
                .unwrap();
        }
    }
    #[gpui::test]
    fn a_split_beside_an_unknown_provider_session_starts_a_runnable_one(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
            cx.set_global(crate::settings::Preferences::default());
        });
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.sessions[&b].update(cx, |conversation, _| {
                    conversation.summary_mut().provider = "newer-provider".into();
                });
                shell.focus_active(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-d");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let new = shell.workspace.active.unwrap();
                assert_ne!(new, b);
                let provider = &shell.sessions[&new].read(cx).summary().provider;
                assert_eq!(provider, "codex");
            })
            .unwrap();
    }
    #[gpui::test]
    fn the_sidebar_follows_the_room_however_it_changes(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        cx.update(|cx| {
            bind_keys(cx);
            cx.set_reduce_motion(true);
        });
        cx.simulate_window_resize(window.into(), gpui::size(px(1400.), px(800.)));
        window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.focus_active(w, cx);
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        // Wide enough for two panes beside the sidebar.
        cx.simulate_keystrokes("cmd-d");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.workspace.sidebar_visible))
            .unwrap();
        // Narrowing the window crowds the panes; the sidebar makes room.
        cx.simulate_resize(gpui::size(px(1000.), px(800.)));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(!shell.workspace.sidebar_visible))
            .unwrap();
        // Widening it again brings the sidebar back.
        cx.simulate_resize(gpui::size(px(1400.), px(800.)));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.workspace.sidebar_visible))
            .unwrap();
        // Shown by hand while crowded, it stays until the room changes again.
        cx.simulate_resize(gpui::size(px(1000.), px(800.)));
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-b");
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(shell.workspace.sidebar_visible))
            .unwrap();
        // Hidden by hand, it stays hidden however wide the window grows.
        cx.simulate_keystrokes("cmd-b");
        cx.simulate_resize(gpui::size(px(1600.), px(800.)));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(!shell.workspace.sidebar_visible))
            .unwrap();
    }
    #[gpui::test]
    fn reordered_tabs_slide_into_place_instead_of_jumping(cx: &mut TestAppContext) {
        use gpui::{Modifiers, point};
        let (window, a, b) = same_project_window(cx);
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let first = cx
            .debug_bounds(Box::leak(format!("title-tab-{a}").into_boxed_str()))
            .unwrap();
        let second = cx
            .debug_bounds(Box::leak(format!("title-tab-{b}").into_boxed_str()))
            .unwrap();
        let slot = (second.left() - first.left()).as_f32();
        let grab = first.center();
        cx.simulate_mouse_down(grab, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            grab + point(px(slot * 0.8), px(0.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                // The neighbour makes room by easing toward the vacated slot.
                let shift = *shell.tabs.shift(&TitleTab::Session(b)).unwrap();
                assert_eq!(shift.to, -slot);
                assert!(shift.at(shift.start()).0 == 0.);
                let (later, _) = shift.at(shift.start() + std::time::Duration::from_millis(80));
                assert!(later < 0. && later > -slot);
            })
            .unwrap();
        cx.simulate_mouse_up(
            grab + point(px(slot * 0.8), px(0.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.workspace.tabs(), [b, a]);
                // Released short of its slot, the tab glides the rest of
                // the way rather than snapping there.
                let shift = *shell.tabs.shift(&TitleTab::Session(a)).unwrap();
                assert!((shift.from - (-slot * 0.2)).abs() < 2., "{}", shift.from);
                assert_eq!(shift.to, 0.);
                let end = shift.start() + std::time::Duration::from_millis(200);
                assert_eq!(shift.at(end), (0., true));
            })
            .unwrap();
    }
    #[gpui::test]
    fn a_tab_opening_mid_drag_cancels_the_reorder_instead_of_dropping_off_by_one(
        cx: &mut TestAppContext,
    ) {
        use gpui::{Modifiers, point};
        let (window, a, b) = same_project_window(cx);
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let first = cx
            .debug_bounds(Box::leak(format!("title-tab-{a}").into_boxed_str()))
            .unwrap();
        let second = cx
            .debug_bounds(Box::leak(format!("title-tab-{b}").into_boxed_str()))
            .unwrap();
        let slot = (second.left() - first.left()).as_f32();
        let grab = first.center();
        cx.simulate_mouse_down(grab, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(
            grab + point(px(slot), px(0.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        window
            .update(cx, |shell, _, _| {
                let drag = shell.tabs.drag().expect("the press started a drag");
                assert_eq!((drag.reorder.from, drag.reorder.to), (0, 1));
                assert_eq!(shell.workspace.tabs(), [a, b]);
            })
            .unwrap();
        // An automation, transfer or phone adds a tab while the pointer is down.
        window
            .update(cx, |shell, _, cx| shell.create(Kind::Codex, cx))
            .unwrap();
        cx.run_until_parked();
        let tabs = window
            .update(cx, |shell, _, _| shell.workspace.tabs().to_vec())
            .unwrap();
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[..2], [a, b]);
        cx.simulate_mouse_up(
            grab + point(px(slot), px(0.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        window
            .update(cx, |shell, _, _| {
                assert!(!shell.tabs.dragging());
                assert_eq!(
                    shell.workspace.tabs(),
                    tabs.as_slice(),
                    "the order stays as it was"
                );
                assert!(shell.tabs.shift(&TitleTab::Session(a)).is_none());
            })
            .unwrap();
    }
    #[gpui::test]
    fn drawing_a_review_leaves_its_visibility_to_the_shells_sync(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let review = window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::Commit {
                        cwd: "/work/monocode".into(),
                        sha: "abcdef1".into(),
                        short_sha: "abcdef1".into(),
                        subject: "Fix".into(),
                    },
                    w,
                    cx,
                );
                shell.reviews[&b].clone()
            })
            .unwrap();
        cx.run_until_parked();
        assert!(review.read_with(cx, |r, _| r.visible()));
        review.update(cx, |r, cx| r.set_visible(false, cx));
        for _ in 0..2 {
            cx.refresh().unwrap();
            cx.run_until_parked();
        }
        assert!(
            !review.read_with(cx, |r, _| r.visible()),
            "a drawn frame changes no pane's visibility"
        );
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();
        assert!(review.read_with(cx, |r, _| r.visible()));

        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(crate::settings::Section::General, w, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            !window
                .update(cx, |shell, _, _| shell.shown_reviews.contains(&b))
                .unwrap(),
            "a page over the workspace leaves no review on screen"
        );
    }

    #[gpui::test]
    fn the_status_and_a_reviews_own_checkout_read_changes_only_while_the_window_has_focus(
        cx: &mut TestAppContext,
    ) {
        let (window, _, b) = window(cx);
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let (git, review) = window
            .update(cx, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::Changes {
                        cwd: "/work/elsewhere".into(),
                        path: None,
                        staged: None,
                    },
                    w,
                    cx,
                );
                (shell.git.clone(), shell.reviews[&b].clone())
            })
            .unwrap();
        cx.run_until_parked();
        let polling = |cx: &mut gpui::VisualTestContext| {
            let foreign = review
                .read_with(cx, |r, _| r.foreign_git())
                .expect("the tab reads its own checkout");
            (
                git.read_with(cx, |git, _| git.polling()),
                foreign.read_with(cx, |git, _| git.polling()),
            )
        };
        assert_eq!(polling(cx), (true, true));
        cx.deactivate_window();
        assert_eq!(polling(cx), (false, false), "out of focus nothing reads");
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert_eq!(polling(cx), (true, true));
    }

    #[gpui::test]
    fn hidden_reviews_stop_foreign_polling_and_skip_git_reloads(cx: &mut TestAppContext) {
        let init_repo = |label: &str, file: &str| {
            let dir = scratch_dir::ScratchDir::new(label);
            let run = |args: &[&str]| {
                let output = std::process::Command::new("git")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args([
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.com",
                        "-c",
                        "commit.gpgsign=false",
                    ])
                    .args(args)
                    .current_dir(&*dir)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            run(&["init"]);
            std::fs::write(dir.join(file), "base\n").unwrap();
            run(&["add", "."]);
            run(&["commit", "-m", "base"]);
            std::fs::write(dir.join(file), "edit1\n").unwrap();
            dir
        };
        let repo_a = init_repo("hidden-review-a", "a.txt");
        let repo_b = init_repo("hidden-review-b", "b.txt");
        let cwd_a = repo_a.to_string_lossy().into_owned();
        let cwd_b = repo_b.to_string_lossy().into_owned();

        let (window, a, b) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(true));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();

        // Point both sessions at repo_a so switching between them keeps shell.git on repo_a.
        let review_foreign = window
            .update(cx, |shell, w, cx| {
                for id in [a, b] {
                    if let Some(summary) = shell.sessions.summary_mut(id) {
                        summary.cwd = cwd_a.clone();
                    }
                    if let Some(chat) = shell.sessions.view(id).cloned() {
                        chat.update(cx, |chat, _| chat.summary_mut().cwd = cwd_a.clone());
                    }
                }
                shell.workspace.add_project(&cwd_a);
                shell.workspace.project = cwd_a.clone();
                shell.open(a, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::Changes {
                        cwd: cwd_b.clone(),
                        path: None,
                        staged: None,
                    },
                    w,
                    cx,
                );
                shell.reviews[&a].clone()
            })
            .unwrap();
        cx.run_until_parked();
        assert!(review_foreign.read_with(cx, |r, _| r.visible()));
        let foreign = review_foreign
            .read_with(cx, |r, _| r.foreign_git())
            .expect("foreign checkout spawns its own ProjectGit while shown");
        assert!(foreign.read_with(cx, |g, _| g.polling()));

        // Hiding the tab drops its foreign ProjectGit and marks it invisible.
        window
            .update(cx, |shell, w, cx| shell.open(b, w, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(
            !review_foreign.read_with(cx, |r, _| r.visible()),
            "an off-screen review pane must be marked invisible"
        );
        assert!(
            review_foreign.read_with(cx, |r, _| r.foreign_git().is_none()),
            "an off-screen review pane must stop foreign ProjectGit polling"
        );

        // Returning restores visibility and polling; opening a Mono pauses both.
        window
            .update(cx, |shell, w, cx| shell.open(a, w, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(review_foreign.read_with(cx, |r, _| r.visible()));
        assert!(
            review_foreign
                .read_with(cx, |r, _| r.foreign_git())
                .is_some_and(|git| git.read_with(cx, |g, _| g.polling()))
        );
        window
            .update(cx, |shell, w, cx| {
                shell
                    .mono_manager()
                    .update(cx, |m, cx| m.create(Vec::new(), w, cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.mono_active(cx));
                assert!(!shell.git.read(cx).polling());
                assert!(!review_foreign.read(cx).visible());
                assert!(review_foreign.read(cx).foreign_git().is_none());
                // Even if made visible while covered by a Mono, sync_git_polling
                // must have paused its foreign polling.
                review_foreign.update(cx, |r, cx| r.set_visible(true, cx));
                let foreign = review_foreign
                    .read(cx)
                    .foreign_git()
                    .expect("visible foreign tab recreates foreign ProjectGit");
                assert!(
                    !foreign.read(cx).polling(),
                    "foreign ProjectGit must stay paused under an active Mono"
                );
                review_foreign.update(cx, |r, cx| r.set_visible(false, cx));
            })
            .unwrap();

        // Now verify a hidden shared-repo Changes tab skips GitChanged reloads
        // and does not spawn a foreign ProjectGit on project switches, then
        // catches up when shown again.
        let view = window
            .update(cx, |shell, w, cx| {
                shell.open(a, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::Changes {
                        cwd: cwd_a.clone(),
                        path: None,
                        staged: None,
                    },
                    w,
                    cx,
                );
                shell.reviews[&a].read(cx).active_diff_view().unwrap()
            })
            .unwrap();
        cx.run_until_parked();
        assert!(review_foreign.read_with(cx, |r, _| r.visible()));
        assert!(review_foreign.read_with(cx, |r, _| r.foreign_git().is_none()));
        assert_eq!(view.read_with(cx, |v, _| v.totals), Some((1, 1)));

        let rebuilds = std::rc::Rc::new(std::cell::Cell::new(0));
        let _counting = cx.update(|_, cx| {
            let rebuilds = rebuilds.clone();
            cx.observe(&view, move |_, _| rebuilds.set(rebuilds.get() + 1))
        });

        window
            .update(cx, |shell, w, cx| shell.open(b, w, cx))
            .unwrap();
        cx.run_until_parked();
        rebuilds.set(0);

        std::fs::write(repo_a.join("extra.txt"), "added1\nadded2\n").unwrap();
        window
            .update(cx, |shell, _, cx| {
                shell.git.update(cx, |g, cx| g.reload(cx));
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            rebuilds.get(),
            0,
            "GitChanged must not reload or rebuild diffs for hidden review panes"
        );
        assert_eq!(view.read_with(cx, |v, _| v.totals), Some((1, 1)));

        window
            .update(cx, |shell, _, cx| {
                shell
                    .git
                    .update(cx, |g, cx| g.set_project(cwd_b.clone(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            review_foreign.read_with(cx, |r, _| r.foreign_git().is_none()),
            "switching projects must not spawn a foreign ProjectGit for a hidden review pane"
        );
        assert_eq!(rebuilds.get(), 0);

        window
            .update(cx, |shell, w, cx| shell.open(a, w, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(review_foreign.read_with(cx, |r, _| r.visible()));
        assert!(rebuilds.get() > 0);
        assert_eq!(
            view.read_with(cx, |v, _| v.totals),
            Some((3, 1)),
            "returning to the tab loads changes that happened while it was hidden"
        );

        // Switching directly from a visible Changes tab to a session in another
        // project must hide the review before GitChanged { project: true } runs.
        rebuilds.set(0);
        window
            .update(cx, |shell, w, cx| {
                if let Some(summary) = shell.sessions.summary_mut(b) {
                    summary.cwd = cwd_b.clone();
                }
                if let Some(chat) = shell.sessions.view(b).cloned() {
                    chat.update(cx, |chat, _| chat.summary_mut().cwd = cwd_b.clone());
                }
                shell.open(b, w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!review_foreign.read_with(cx, |r, _| r.visible()));
        assert!(review_foreign.read_with(cx, |r, _| r.foreign_git().is_none()));
        assert_eq!(rebuilds.get(), 0);
    }

    #[gpui::test]
    fn closing_the_last_review_tab_removes_the_pane(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(cx, |shell, window, cx| {
                shell.open(b, window, cx);
                shell.open_review(
                    crate::review::ReviewTab::Commit {
                        cwd: "/work/monocode".into(),
                        sha: "abcdef1".into(),
                        short_sha: "abcdef1".into(),
                        subject: "Fix".into(),
                    },
                    window,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.reviews.contains_key(&b));
                assert_eq!(shell.review_state(b, cx).unwrap().tabs.len(), 1);
                // A chat with a file beside it: the chat's line, then the
                // file's, which heads the tab while it has focus.
                let label = shell.review_state(b, cx).unwrap().tabs[0].label();
                let copy = shell.tab_copy(b, cx);
                assert_eq!(copy.headline, label);
                let keys: Vec<_> = copy.panes.iter().map(|p| p.key).collect();
                assert_eq!((keys, copy.focus), (vec![(b, false), (b, true)], 1));
                shell.review_focused = false;
                shell.sessions[&b].update(cx, |s, _| s.summary_mut().title = "Fix login".into());
                let copy = shell.tab_copy(b, cx);
                assert_eq!(copy.headline, "Fix login");
                assert_eq!((copy.panes[0].title.as_str(), copy.focus), ("Fix login", 0));
                let review = shell.reviews[&b].clone();
                review.update(cx, |r, cx| r.close_active(cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(!shell.reviews.contains_key(&b));
                assert!(shell.review_state(b, cx).is_none());
                // Rendering again never rebuilds an empty pane.
                assert!(shell.review_for(b, cx).is_none());
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| assert!(!shell.reviews.contains_key(&b)))
            .unwrap();
    }
    #[gpui::test]
    fn closing_and_reopening_tabs_preserves_busy_session_draft_and_history(
        cx: &mut TestAppContext,
    ) {
        let (window, a, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.sessions[&b].update(cx, |v, cx| {
                    v.set_busy_for_test(true);
                    v.input().update(cx, |i, cx| {
                        i.replace_text_in_range(None, "A retained draft 🙂", w, cx)
                    });
                });
                shell.close(b, w, cx);
                assert_eq!(shell.workspace.active, None);
                assert_eq!(shell.workspace.project, "/work/monocode");
                assert!(shell.sessions[&b].read(cx).is_busy());
                shell.open(a, w, cx);
                shell.open(b, w, cx);
                assert_eq!(shell.workspace.active, Some(b));
                assert_eq!(
                    shell.sessions[&b].read(cx).input().read(cx).text().as_ref(),
                    "A retained draft 🙂"
                );
                shell.close(a, w, cx);
                shell.close(b, w, cx);
                assert!(shell.workspace.tabs().is_empty());
                assert!(shell.workspace.active.is_none());
                assert_eq!(shell.sessions.live_count(), 2);
                shell.open(b, w, cx);
                assert_eq!(shell.workspace.tabs(), vec![b]);
            })
            .unwrap();
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                let saved: Workspace = serde_json::from_str(&saved).unwrap();
                assert_eq!(saved.tabs(), vec![b]);
                assert_eq!(
                    shell.sessions[&a]
                        .read(cx)
                        .transcript()
                        .read(cx)
                        .list_item_count(),
                    4,
                    "reopening a closed session must load its receipt, answer, actions and footer"
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn the_tab_strip_lists_its_tabs_a_fixed_number_of_times(cx: &mut TestAppContext) {
        let (window, _, _) = same_project_window(cx);
        let tabs = window
            .read_with(cx, |shell, _| shell.tabs_frame.clone())
            .unwrap();
        let mut walks = Vec::new();
        for extra in [0, 4] {
            window
                .update(cx, |shell, _, cx| {
                    for _ in 0..extra {
                        let summary = locked(&shell.store)
                            .unwrap()
                            .create("codex", &shell.workspace.project)
                            .unwrap();
                        let id = summary.id;
                        shell.add(summary, cx);
                        shell.workspace.open(id);
                    }
                    shell.invalidate_chrome(cx);
                })
                .unwrap();
            cx.run_until_parked();
            let renders = tabs.read_with(cx, |view, _| view.renders);
            window
                .update(cx, |shell, _, cx| {
                    shell.scoped_tab_walks.set(0);
                    shell.tabs_frame.update(cx, |_, cx| cx.notify());
                })
                .unwrap();
            cx.run_until_parked();
            assert_eq!(tabs.read_with(cx, |view, _| view.renders), renders + 1);
            walks.push(
                window
                    .read_with(cx, |shell, _| shell.scoped_tab_walks.get())
                    .unwrap(),
            );
        }
        assert_eq!(walks[0], walks[1], "more tabs, no more walks of the order");
    }

    #[gpui::test]
    fn shell_redraws_reuse_the_open_app_view(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_automations(w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let automations = window
            .read_with(cx, |shell, _| shell.automations.clone().unwrap())
            .unwrap();
        let renders = automations.read_with(cx, |view, _| view.renders);
        assert!(renders > 0);
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();
        assert_eq!(automations.read_with(cx, |view, _| view.renders), renders);
        window
            .update(cx, |shell, _, cx| shell.session_tick(true, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            automations.read_with(cx, |view, _| view.renders),
            renders + 1,
            "the session clock keeps its relative times current"
        );
    }

    #[gpui::test]
    fn a_title_change_redraws_only_the_sidebar_and_tabs(cx: &mut TestAppContext) {
        let (window, a, _) = window(cx);
        let root = window.root(cx).unwrap();
        let frames = root.read_with(cx, |s, _| {
            (
                s.sidebar_frame.clone(),
                s.tabs_frame.clone(),
                s.projects_frame.clone(),
            )
        });
        let renders = |cx: &mut TestAppContext| {
            (
                frames.0.read_with(cx, |v, _| v.renders),
                frames.1.read_with(cx, |v, _| v.renders),
                frames.2.read_with(cx, |v, _| v.renders),
                root.read_with(cx, |s, _| (s.render_passes, s.probe.review_locks)),
            )
        };
        let before = renders(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&a].update(cx, |v, cx| v.rename("Renamed elsewhere".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        let after = renders(cx);
        assert_eq!(after.0, before.0 + 1, "the sidebar row shows the title");
        assert_eq!(after.1, before.1 + 1, "the tab shows the title");
        assert_eq!(after.2, before.2, "the project rail shows no titles");
        assert_eq!(after.3.1, before.3.1, "a title is not a checkout change");
        assert_eq!(
            root.read_with(cx, |s, cx| s
                .session_metadata(a, cx)
                .unwrap()
                .summary
                .title
                .clone()),
            "Renamed elsewhere"
        );
    }

    #[gpui::test]
    fn an_appearance_edit_reaches_an_open_notes_view(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let notes = window
            .update(cx, |shell, w, cx| {
                shell.open_notes(w, cx);
                shell.notes.clone().unwrap()
            })
            .unwrap();
        cx.run_until_parked();
        let redrawn = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = redrawn.clone();
        let _observe = cx.update(|cx| cx.observe(&notes, move |_, _| count.set(count.get() + 1)));
        window
            .update(cx, |shell, _, cx| {
                let mut appearance = shell.appearance("/work/monocode", cx);
                appearance.name = "Renamed".into();
                shell.save_project_appearance("/work/monocode".into(), appearance, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(redrawn.get(), 1, "Notes draws the new label");
        assert_eq!(
            cx.update(|cx| crate::appearances::Appearances::global(cx)
                .read(cx)
                .label("/work/monocode")),
            "Renamed"
        );
    }

    #[gpui::test]
    fn a_saved_follow_up_queue_runs_none_of_the_session_syncs(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        let root = window.root(cx).unwrap();
        let sidebar = root.read_with(cx, |s, _| s.sidebar_frame.clone());
        let counts = |cx: &mut TestAppContext| {
            (
                root.read_with(cx, |s, _| s.probe.review_locks),
                sidebar.read_with(cx, |v, _| v.renders),
            )
        };
        let before = counts(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&b].update(cx, |_, cx| cx.emit(SessionChanged::Queue));
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(counts(cx), before);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&b].update(cx, |_, cx| cx.emit(SessionChanged::Busy));
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(counts(cx).0, before.0 + 1, "a turn's end still syncs");
    }

    #[gpui::test]
    fn typing_and_streaming_do_not_rebuild_sidebar_or_tabs(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        let root = window.root(cx).unwrap();
        let chrome = root.read_with(cx, |s, _| (s.sidebar_frame.clone(), s.tabs_frame.clone()));
        let before = (
            chrome.0.read_with(cx, |v, _| v.renders),
            chrome.1.read_with(cx, |v, _| v.renders),
        );
        assert!(
            before.0 > 0 && before.1 > 0,
            "the cached surfaces must have actually rendered"
        );
        window
            .update(cx, |shell, w, cx| {
                shell.sessions[&b].update(cx, |v, cx| {
                    v.input().update(cx, |i, cx| {
                        i.replace_text_in_range(None, "Local keystrokes", w, cx)
                    });
                    v.transcript().update(cx, |t, cx| {
                        t.patch(
                            0,
                            vec![monocode_core::transcript::Row {
                                role: RowRole::Assistant,
                                text: "Streaming output".into(),
                                first: true,
                                sent_at: None,
                                action: None,
                            }],
                            cx,
                        )
                    });
                    cx.notify();
                })
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(
            chrome.0.read_with(cx, |v, _| v.renders),
            before.0,
            "chat changes must reuse the sidebar"
        );
        assert_eq!(
            chrome.1.read_with(cx, |v, _| v.renders),
            before.1,
            "chat changes must reuse the tabs"
        );
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn title_particle_frames_only_invalidate_the_sidebar(cx: &mut TestAppContext) {
        let (window, _, id) = window(cx);
        cx.update(|cx| cx.set_reduce_motion(false));
        // Blank tabs deliberately have no sidebar card. Mount a conversation
        // before changing its title, so this exercises an existing label.
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&id].update(cx, |session, cx| {
                    session.summary_mut().has_messages = true;
                    session.rename("Original session title".into(), cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&id].update(cx, |session, cx| {
                    session.rename("Matching the generated title effect".into(), cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        // Deliver the title-change frame's deferred layout/hover work before
        // measuring the subsequent decorative animation frames in isolation.
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();
        let (sidebar, tabs, transcript) = window
            .read_with(cx, |shell, cx| {
                (
                    shell.sidebar_frame.clone(),
                    shell.tabs_frame.clone(),
                    shell.sessions[&id].read(cx).transcript().clone(),
                )
            })
            .unwrap();
        let before = (
            sidebar.read_with(cx, |view, _| view.renders),
            tabs.read_with(cx, |view, _| view.renders),
            transcript.read_with(cx, |view, _| view.render_passes()),
        );
        for _ in 0..3 {
            cx.update_window(window.into(), |_, window, cx| {
                assert!(
                    window.simulate_next_frame(cx) > 0,
                    "title requested its next frame"
                );
                window.draw(cx).clear(cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
        assert!(sidebar.read_with(cx, |view, _| view.renders) > before.0);
        assert_eq!(tabs.read_with(cx, |view, _| view.renders), before.1);
        assert_eq!(
            transcript.read_with(cx, |view, _| view.render_passes()),
            before.2
        );
    }

    #[gpui::test]
    fn dragging_review_sash_without_mouse_up_saves_new_ratio(cx: &mut TestAppContext) {
        use gpui::{Modifiers, point};
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, b) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |shell, w, cx| {
                shell.open(b, w, cx);
                shell.open_review(
                    crate::review::ReviewTab::Changes {
                        cwd: "/work/monocode".into(),
                        path: None,
                        staged: None,
                    },
                    w,
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        let start = window
            .read_with(visual, |shell, cx| {
                let bounds = shell.panes.split_bounds(b).get().unwrap();
                let ratio = shell.review_state(b, cx).unwrap().ratio;
                point(
                    bounds.left() + bounds.size.width * (1. - ratio),
                    bounds.center().y,
                )
            })
            .unwrap();
        let dragged = start + point(px(120.), px(0.));
        visual.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        visual.simulate_mouse_move(dragged, Some(MouseButton::Left), Modifiers::default());
        let expected_ratio = window
            .read_with(visual, |shell, cx| {
                assert!(shell.review_drag);
                shell.review_state(b, cx).unwrap().ratio
            })
            .unwrap();
        assert!((expected_ratio - 0.5).abs() > 0.05);
        // Pointer move after release outside the window has no pressed button.
        visual.simulate_mouse_move(dragged + point(px(40.), px(0.)), None, Modifiers::default());
        window
            .read_with(visual, |shell, _| assert!(!shell.review_drag))
            .unwrap();
        visual.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                let restored = Workspace::restore(
                    Some(&saved),
                    &[(b, "/work/monocode".into())],
                    "/work/monocode",
                );
                let saved_ratio = restored.review_state(b).unwrap().ratio;
                assert!((saved_ratio - expected_ratio).abs() < 0.001);
            })
            .unwrap();
    }

    #[gpui::test]
    fn window_bounds_and_toggle_updates_debounce_persistence_and_skip_reconcile(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        cx.refresh().unwrap();
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        let flushes_before = window.read_with(cx, |shell, _| shell.save_flushes).unwrap();
        for w in [1100., 1200., 1300., 1400., 1440.] {
            cx.simulate_window_resize(window.into(), gpui::size(px(w), px(880.)));
        }
        cx.run_until_parked();
        let (tabs_frame, sidebar_frame, tabs_before, sidebar_before) = window
            .read_with(cx, |shell, cx| {
                (
                    shell.tabs_frame.clone(),
                    shell.sidebar_frame.clone(),
                    shell.tabs_frame.read(cx).renders,
                    shell.sidebar_frame.read(cx).renders,
                )
            })
            .unwrap();
        window
            .update(cx, |_, w, cx| {
                w.dispatch_action(Box::new(crate::file_editor::ToggleAutosave), cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        // Rapid resizes + small toggle queue one deferred flush without rebuilding chrome.
        window
            .read_with(cx, |shell, _| {
                assert!(shell.save_dirty);
                assert_eq!(shell.save_flushes, flushes_before);
            })
            .unwrap();
        assert_eq!(tabs_frame.read_with(cx, |v, _| v.renders), tabs_before);
        assert_eq!(
            sidebar_frame.read_with(cx, |v, _| v.renders),
            sidebar_before
        );
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.save_flushes, flushes_before + 1);
                assert!(!shell.save_dirty);
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                let restored = Workspace::restore(Some(&saved), &[], "/work/monocode");
                assert_eq!(
                    restored.window.bounds(cx).get_bounds().size,
                    gpui::size(px(1440.), px(880.))
                );
                assert_eq!(
                    restored.preferences.autosave,
                    shell.workspace.preferences.autosave
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn project_appearance_keystrokes_update_live_and_debounce_persistence(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        let flushes_before = window.read_with(cx, |shell, _| shell.save_flushes).unwrap();
        let path = "/work/monocode".to_owned();
        window
            .update(cx, |shell, _, cx| {
                for ch in ["M", "Mo", "Mon", "Mono"] {
                    let mut appearance = shell.appearance(&path, cx);
                    appearance.name = ch.into();
                    shell.save_project_appearance(path.clone(), appearance, cx);
                }
                assert_eq!(shell.project_label(&path, cx), "Mono");
                assert_eq!(shell.save_flushes, flushes_before);
                assert!(shell.save_dirty);
            })
            .unwrap();
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.save_flushes, flushes_before + 1);
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                let restored = Workspace::restore(Some(&saved), &[], "/work/monocode");
                assert_eq!(restored.project_appearance[&path].name, "Mono");
            })
            .unwrap();
    }

    #[gpui::test]
    fn sync_git_preserves_classic_sidebar_tab(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.workspace.set_classic_layout(true);
                shell.layout_changed(cx);
                shell.select_classic_sidebar_tab(
                    crate::shell::classic_sidebar::ClassicSidebarTab::Files,
                    w,
                    cx,
                );
                assert_eq!(
                    shell.classic_sidebar_tab,
                    crate::shell::classic_sidebar::ClassicSidebarTab::Files
                );
                shell.sync_git(cx);
                assert_eq!(
                    shell.classic_sidebar_tab,
                    crate::shell::classic_sidebar::ClassicSidebarTab::Files
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn flush_save_persists_pending_changes_without_waiting_for_debounce(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.executor().advance_clock(Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        let flushes_before = window.read_with(cx, |shell, _| shell.save_flushes).unwrap();
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.sidebar_visible = false;
                shell.save(cx);
                assert!(shell.save_dirty);
                assert_eq!(shell.save_flushes, flushes_before);
                shell.flush_save(cx);
                assert!(!shell.save_dirty);
                assert_eq!(shell.save_flushes, flushes_before + 1);
                let saved = locked(&shell.store).unwrap().ui_state().unwrap().unwrap();
                let restored = Workspace::restore(Some(&saved), &[], "/work/monocode");
                assert!(!restored.sidebar_visible);
            })
            .unwrap();
    }

    #[gpui::test]
    fn brand_new_chat_draft_save_and_clear_updates_sidebar_visibility(cx: &mut TestAppContext) {
        let (window, _, b) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                assert!(!shell.sessions[&b].read(cx).summary().has_messages);
                assert!(
                    !shell.sidebar_session_ids(cx).contains(&b),
                    "empty brand-new chat starts hidden from sidebar"
                );
                shell.sessions[&b].update(cx, |v, cx| {
                    v.input().update(cx, |i, cx| {
                        i.replace_text_in_range(None, "Unsent brand-new draft", w, cx)
                    });
                });
            })
            .unwrap();
        // Once the draft save debounce settles, the brand-new chat appears in the sidebar.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        cx.refresh().unwrap();
        window
            .update(cx, |shell, _, cx| {
                assert!(
                    shell.sidebar_session_ids(cx).contains(&b),
                    "brand-new chat with saved composer draft must appear in sidebar"
                );
                assert!(shell.sessions.has_composer_draft(b));
                shell.sessions[&b].update(cx, |v, cx| {
                    v.input().update(cx, |i, cx| i.set_text(String::new(), cx));
                });
            })
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        cx.refresh().unwrap();
        window
            .update(cx, |shell, _, cx| {
                assert!(
                    !shell.sidebar_session_ids(cx).contains(&b),
                    "clearing the brand-new chat draft must remove it from sidebar"
                );
                assert!(!shell.sessions.has_composer_draft(b));
            })
            .unwrap();
    }
}
