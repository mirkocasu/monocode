//! Viewport state: closing a tab never deletes or stops a session.
//! A title tab is keyed by one of its sessions; a tab holding more than one
//! pane keeps its split tree in `layouts` and its last focused pane in
//! `focused`. `active` is always the focused session.
use crate::pane_layout::{Edge, LayoutLeaf, LeafIds, PaneNode, SplitDir, leaf};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const PROJECT_RAIL_WIDTH_MIN: f32 = 176.;
pub(crate) const PROJECT_RAIL_WIDTH_MAX: f32 = 360.;
pub(crate) const PROJECT_RAIL_WIDTH_DEFAULT: f32 = 220.;
pub(crate) const SIDEBAR_WIDTH_MIN: f32 = 200.;
pub(crate) const SIDEBAR_WIDTH_MAX: f32 = 560.;
pub(crate) const SIDEBAR_WIDTH_DEFAULT: f32 = 260.;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum AppView {
    Inbox,
    Notes,
    Automations,
}
impl AppView {
    pub fn label(self) -> &'static str {
        match self {
            Self::Inbox => "Inbox",
            Self::Notes => "Notes",
            Self::Automations => "Automations",
        }
    }
    pub fn icon(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Notes => "note",
            Self::Automations => "zap",
        }
    }
}

/// The title strip has one order, including conversations, app views and Monos.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum TitleTab {
    Session(i64),
    Search,
    App(AppView),
    Mono {
        id: String,
        project: String,
        worktree: String,
    },
}

impl TitleTab {
    pub fn session(&self) -> Option<i64> {
        match self {
            Self::Session(id) => Some(*id),
            Self::Mono { .. } | Self::Search | Self::App(_) => None,
        }
    }
}

/// A named section of projects in the original project navigation.
pub(crate) use monocode_core::prefs_schema::ProjectRailGroup;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Workspace {
    pub window: crate::window_state::WindowState,
    tabs: Vec<i64>,
    title_order: Vec<TitleTab>,
    /// Tabs pinned to the strip's left edge as icon cards, in pin order.
    /// Each stays in `title_order` too; this only marks and orders them.
    pinned_tabs: Vec<TitleTab>,
    scope_focus: HashMap<String, TitleTab>,
    /// Sidebar narrowing belongs to this run. Reopen on the full project,
    /// while saved conversations retain their own execution directories.
    #[serde(skip)]
    pub worktree_focus: HashMap<String, crate::worktree_switcher::WorktreeFocus>,
    /// Directly opened chats join the workspace on screen without changing
    /// their execution directory. Like workspace selection, these pins are local
    /// to the current run and disappear when their tabs close.
    #[serde(skip)]
    tab_workspaces: HashMap<i64, String>,
    pub active: Option<i64>,
    projects: Vec<String>,
    /// Projects archived from the rail, newest first. Their chats stay in
    /// history; adding the project again takes it out of this list.
    archived_projects: Vec<String>,
    pub project: String,
    /// Last focused open session in each project, independent of tab order.
    pub project_focus: HashMap<String, i64>,
    pub recent_files: HashMap<String, Vec<String>>,
    pub collapsed: HashSet<String>,
    pub sidebar_visible: bool,
    sidebar_width: f32,
    pub compact_session_cards: bool,
    /// The Search field heading the sidebar; ⌘K opens search either way.
    pub sidebar_search_visible: bool,
    pub sidebar_notes_visible: bool,
    pub sidebar_automations_visible: bool,
    pub sidebar_inbox_visible: bool,
    pub sidebar_activity_visible: bool,
    /// The inset right panel: open state, tab, width and tab order.
    pub right_panel_open: bool,
    pub right_panel_tab: crate::right_panel::RightTab,
    right_panel_width: f32,
    right_panel_tabs: Vec<crate::right_panel::RightTab>,
    pub changes_view: crate::changes::ChangesView,
    /// Each tab's file/review pane beside its chat.
    reviews: HashMap<i64, crate::review::ReviewState>,
    /// Independent file panes use negative IDs in the layout tree. Their
    /// originating session supplies project/worktree scope and Add to Chat.
    review_owners: HashMap<i64, i64>,
    /// Monos dragged into a split, by their negative pane IDs. Each keeps the
    /// Mono tab it came from, which it becomes again once it stands alone.
    mono_panes: HashMap<i64, TitleTab>,
    /// Terminals pulled out of a dock into a split or onto the title strip,
    /// by their negative pane IDs. Like file panes, each borrows its owner
    /// session's project and worktree scope.
    terminal_panes: HashMap<i64, TerminalPane>,
    /// Split trees of tabs with more than one pane, by tab key.
    layouts: HashMap<i64, PaneNode>,
    /// The pane each split tab returns to when it is activated.
    focused: HashMap<i64, i64>,
    /// Each project's terminal dock, by project path.
    docks: HashMap<String, TerminalDock>,
    /// Each project's saved commands, run from the footer's Actions button.
    pub actions: HashMap<String, Vec<ProjectAction>>,
    /// The id of the action each project last ran; the footer shows it.
    pub last_actions: HashMap<String, String>,
    /// Saved as two flags; read through `layout_mode`. The Focused frame
    /// choice is kept while the classic layout is on, so leaving it
    /// restores it.
    classic_layout: bool,
    new_layout_boxy: bool,
    pub project_rail_open: bool,
    /// Read from snapshots saved before the pin lived in the preferences;
    /// `restore` moves it there and it is never written back.
    #[serde(rename = "project_rail_monos_pinned", skip_serializing)]
    legacy_rail_monos_pinned: bool,
    project_rail_width: f32,
    project_rail_pinned: HashSet<String>,
    project_rail_groups: Vec<ProjectRailGroup>,
    project_rail_assignments: HashMap<String, String>,
    /// Changes whenever the projects, pins, groups or assignments do, so the
    /// rail rebuilds its rows only then.
    #[serde(skip)]
    rail_revision: u64,
    pub classic_sidebar_tabs: HashMap<String, String>,
    pub classic_sidebar_tab_order: Vec<String>,
    pub new_layout_prompt_dismissed: bool,
    /// The rail stops asking for a GitHub star once dismissed.
    pub github_star_prompt_dismissed: bool,
    /// Skills whose Settings preview is shown as raw source rather than rendered markdown.
    pub skill_source_paths: HashSet<String>,
    pub preferences: crate::settings::Preferences,
    pub session_filters: monocode_core::session_filters::Filters,
    pub project_appearance: HashMap<String, monocode_core::project_appearance::ProjectAppearance>,
    /// Last desktop source values, used to reconcile subsequent desktop changes
    /// while retaining deliberate native project and preference edits.
    pub desktop_project_preferences: Option<serde_json::Value>,
    /// Unmodified desktop viewport metadata, including pane types and explicit
    /// tab-group assignments that do not yet have a native representation.
    pub desktop_workspace_snapshot: Option<serde_json::Value>,
}

/// A saved command the footer runs in a terminal with one click.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ProjectAction {
    pub id: String,
    pub name: String,
    pub command: String,
    /// One of `ACTION_ICONS`.
    pub icon: String,
}
/// The icons an action can wear, in picker order; the first is the default.
pub(crate) const ACTION_ICONS: [&str; 6] =
    ["play", "test-tube", "hammer", "rocket", "bug", "package"];
impl ProjectAction {
    pub fn icon(&self) -> &'static str {
        ACTION_ICONS
            .iter()
            .find(|icon| **icon == self.icon)
            .copied()
            .unwrap_or(ACTION_ICONS[0])
    }
}

/// The edge of the workspace the terminal dock sits on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DockSide {
    Top,
    #[default]
    Bottom,
    Left,
    Right,
}
impl DockSide {
    pub fn vertical(self) -> bool {
        matches!(self, DockSide::Top | DockSide::Bottom)
    }
    pub fn default_size(self) -> f32 {
        if self.vertical() { 220. } else { 360. }
    }
    /// At least a usable strip, at most 70% of the window.
    pub fn clamp(self, value: f32, viewport: (f32, f32)) -> f32 {
        if !value.is_finite() {
            return self.default_size();
        }
        let (min, max) = self.limits(viewport);
        value.round().clamp(min, max)
    }
    pub fn limits(self, viewport: (f32, f32)) -> (f32, f32) {
        let (min, span) = if self.vertical() {
            (88., viewport.1)
        } else {
            (180., viewport.0)
        };
        (min, (span * 0.7).floor().max(min))
    }
}
/// A terminal living in the pane tree. Shells are not restored; the pane
/// reopens a fresh shell in the same directory, as a dock tab does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TerminalPane {
    pub owner: i64,
    pub cwd: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct DockTerminalId(u64);

impl DockTerminalId {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DockTerminal {
    pub id: DockTerminalId,
    pub cwd: String,
}

/// A project's dock: its place, size and the terminals it holds. Shells are
/// not restored; the dock reopens the same tabs in their directories.
#[derive(Clone, Debug)]
pub(crate) struct TerminalDock {
    pub side: DockSide,
    size: f32,
    pub open: bool,
    entries: Vec<DockTerminal>,
    active_id: Option<DockTerminalId>,
}

impl PartialEq for TerminalDock {
    fn eq(&self, other: &Self) -> bool {
        self.side == other.side
            && self.size == other.size
            && self.open == other.open
            && self.active_index() == other.active_index()
            && self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .zip(&other.entries)
                .all(|(a, b)| a.cwd == b.cwd)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct TerminalDockWire {
    side: DockSide,
    size: f32,
    open: bool,
    terminals: Vec<String>,
    active: usize,
}

impl Default for TerminalDockWire {
    fn default() -> Self {
        Self {
            side: DockSide::Bottom,
            size: DockSide::Bottom.default_size(),
            open: true,
            terminals: Vec::new(),
            active: 0,
        }
    }
}

impl Serialize for TerminalDock {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct TerminalDockRef<'a> {
            side: DockSide,
            size: f32,
            open: bool,
            terminals: Vec<&'a str>,
            active: usize,
        }
        TerminalDockRef {
            side: self.side,
            size: self.size,
            open: self.open,
            terminals: self.entries.iter().map(|e| e.cwd.as_str()).collect(),
            active: self.active_index(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TerminalDock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = TerminalDockWire::deserialize(deserializer)?;
        let entries: Vec<DockTerminal> = wire
            .terminals
            .into_iter()
            .map(|cwd| DockTerminal {
                id: DockTerminalId::next(),
                cwd,
            })
            .collect();
        let active_id = entries
            .get(wire.active)
            .or_else(|| entries.first())
            .map(|e| e.id);
        Ok(Self {
            side: wire.side,
            size: wire.size,
            open: wire.open,
            entries,
            active_id,
        })
    }
}

impl Default for TerminalDock {
    fn default() -> Self {
        Self {
            side: DockSide::Bottom,
            size: DockSide::Bottom.default_size(),
            open: true,
            entries: Vec::new(),
            active_id: None,
        }
    }
}
impl TerminalDock {
    pub fn size(&self) -> f32 {
        self.size
    }
    pub fn entries(&self) -> &[DockTerminal] {
        &self.entries
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn active_id(&self) -> Option<DockTerminalId> {
        self.active_id
            .filter(|id| self.entries.iter().any(|e| e.id == *id))
            .or_else(|| self.entries.first().map(|e| e.id))
    }
    pub fn active_index(&self) -> usize {
        self.active_id
            .and_then(|id| self.entries.iter().position(|e| e.id == id))
            .unwrap_or(0)
    }
    #[cfg(test)]
    pub fn set_active_id(&mut self, id: DockTerminalId) -> bool {
        if self.entries.iter().any(|e| e.id == id) {
            self.active_id = Some(id);
            true
        } else {
            false
        }
    }
    pub fn set_active_index(&mut self, ix: usize) -> Option<usize> {
        if self.entries.is_empty() {
            self.active_id = None;
            return None;
        }
        let ix = ix.min(self.entries.len() - 1);
        self.active_id = Some(self.entries[ix].id);
        Some(ix)
    }
    #[cfg(test)]
    pub fn cwds(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.cwd.as_str()).collect()
    }
    /// The new terminal is active and the dock opens.
    pub fn add(&mut self, cwd: String) -> DockTerminalId {
        let id = DockTerminalId::next();
        self.entries.push(DockTerminal { id, cwd });
        self.active_id = Some(id);
        self.open = true;
        id
    }
    /// The next tab takes over a closed active one.
    /// False once the last terminal is gone.
    pub fn close_id(&mut self, id: DockTerminalId) -> bool {
        let Some(ix) = self.entries.iter().position(|e| e.id == id) else {
            return !self.entries.is_empty();
        };
        let was_active = self.active_id == Some(id);
        self.entries.remove(ix);
        if self.entries.is_empty() {
            self.active_id = None;
            return false;
        }
        if was_active {
            let target = ix.min(self.entries.len() - 1);
            self.active_id = Some(self.entries[target].id);
        }
        true
    }
    /// The active terminal stays active wherever it lands.
    pub fn reorder(&mut self, from: usize, to: usize) {
        let len = self.entries.len();
        if from >= len || to >= len || from == to {
            return;
        }
        let entry = self.entries.remove(from);
        self.entries.insert(to, entry);
    }
    /// `keep` is left, and active.
    pub fn keep_only(&mut self, keep: DockTerminalId) -> Vec<DockTerminalId> {
        let mut removed = Vec::new();
        let Some(ix) = self.entries.iter().position(|e| e.id == keep) else {
            return removed;
        };
        let kept = self.entries.swap_remove(ix);
        removed.extend(self.entries.drain(..).map(|e| e.id));
        self.entries.push(kept);
        self.active_id = Some(keep);
        removed
    }
    pub fn set_side(&mut self, side: DockSide) {
        if side != self.side {
            // A dock moved across axes starts from that axis's default.
            if side.vertical() != self.side.vertical() {
                self.size = side.default_size();
            }
            self.side = side;
        }
    }
    pub fn clamp_size(&mut self, viewport: (f32, f32)) {
        self.size = self.side.clamp(self.size, viewport);
    }
    pub fn set_size(&mut self, size: f32) {
        self.size = size;
    }
    pub fn reset_size(&mut self) {
        self.size = self.side.default_size();
    }
}
impl Default for Workspace {
    fn default() -> Self {
        Self {
            window: Default::default(),
            tabs: Vec::new(),
            title_order: Vec::new(),
            pinned_tabs: Vec::new(),
            scope_focus: HashMap::new(),
            worktree_focus: HashMap::new(),
            tab_workspaces: HashMap::new(),
            active: None,
            projects: Vec::new(),
            archived_projects: Vec::new(),
            project: String::new(),
            project_focus: HashMap::new(),
            recent_files: HashMap::new(),
            collapsed: HashSet::new(),
            sidebar_visible: true,
            sidebar_width: SIDEBAR_WIDTH_DEFAULT,
            compact_session_cards: true,
            sidebar_search_visible: true,
            sidebar_notes_visible: true,
            sidebar_automations_visible: true,
            sidebar_inbox_visible: true,
            sidebar_activity_visible: true,
            right_panel_open: false,
            right_panel_tab: Default::default(),
            right_panel_width: crate::right_panel::WIDTH_DEFAULT,
            right_panel_tabs: crate::right_panel::RightTab::normalize(&[]),
            changes_view: Default::default(),
            reviews: Default::default(),
            review_owners: Default::default(),
            terminal_panes: Default::default(),
            mono_panes: Default::default(),
            layouts: Default::default(),
            focused: Default::default(),
            docks: Default::default(),
            actions: HashMap::new(),
            last_actions: HashMap::new(),
            classic_layout: false,
            // Fresh installs start on the boxy frame; saved choices are kept.
            new_layout_boxy: true,
            project_rail_open: true,
            legacy_rail_monos_pinned: false,
            project_rail_width: PROJECT_RAIL_WIDTH_DEFAULT,
            project_rail_pinned: HashSet::new(),
            project_rail_groups: Vec::new(),
            project_rail_assignments: HashMap::new(),
            rail_revision: 0,
            classic_sidebar_tabs: HashMap::new(),
            classic_sidebar_tab_order: Vec::new(),
            new_layout_prompt_dismissed: false,
            github_star_prompt_dismissed: false,
            skill_source_paths: HashSet::new(),
            preferences: crate::settings::Preferences::default(),
            session_filters: Default::default(),
            project_appearance: Default::default(),
            desktop_project_preferences: None,
            desktop_workspace_snapshot: None,
        }
    }
}
pub(crate) enum TabLeafIds<'a> {
    Single(std::iter::Once<i64>),
    Tree(LeafIds<'a>),
}

impl Iterator for TabLeafIds<'_> {
    type Item = i64;
    fn next(&mut self) -> Option<i64> {
        match self {
            Self::Single(iter) => iter.next(),
            Self::Tree(iter) => iter.next(),
        }
    }
}

/// What a pane shows. A session's pane takes the session's id; the others
/// get ids of their own from the same space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaneKind {
    Session,
    /// A session's review, split off beside its chat.
    Review,
    Mono,
    /// A terminal pulled out of its dock.
    Terminal,
}

/// How the shell arranges its navigation around the session workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LayoutMode {
    /// The original layout: a project rail beside the session sidebar.
    Classic,
    /// The Focused layout's single sidebar beside a rounded workspace card.
    #[default]
    Rounded,
    /// The Focused layout with a full-height, square workspace frame.
    Boxy,
}
impl LayoutMode {
    pub fn is_classic(self) -> bool {
        self == Self::Classic
    }
    /// Classic and Boxy draw square, full-height frames; Rounded floats
    /// the workspace as a card.
    pub fn squared(self) -> bool {
        self != Self::Rounded
    }
}

impl Workspace {
    pub fn layout_mode(&self) -> LayoutMode {
        match (self.classic_layout, self.new_layout_boxy) {
            (true, _) => LayoutMode::Classic,
            (false, true) => LayoutMode::Boxy,
            (false, false) => LayoutMode::Rounded,
        }
    }
    /// Switches between the classic and Focused layouts; the Focused frame
    /// choice stays as it was.
    #[cfg(test)]
    pub fn set_classic_layout(&mut self, classic: bool) {
        self.classic_layout = classic;
    }
    /// Someone leaving the classic layout before answering the new-layout
    /// notice has never picked a frame, so they land on the boxy default.
    /// Those who already went through it keep the frame they had.
    pub fn toggle_classic_layout(&mut self) {
        if self.classic_layout && !self.new_layout_prompt_dismissed {
            self.new_layout_boxy = true;
            self.new_layout_prompt_dismissed = true;
        }
        self.classic_layout = !self.classic_layout;
    }
    /// The Focused layout's frame: boxy or rounded. Classic keeps it for
    /// when the Focused layout returns.
    pub fn boxy_frame(&self) -> bool {
        self.new_layout_boxy
    }
    pub fn set_boxy_frame(&mut self, boxy: bool) {
        self.new_layout_boxy = boxy;
    }

    pub fn sidebar_width(&self) -> f32 {
        self.sidebar_width
    }
    pub fn set_sidebar_width(&mut self, width: f32) {
        if width.is_finite() {
            self.sidebar_width = width.clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
        }
    }
    pub fn project_rail_width(&self) -> f32 {
        self.project_rail_width
    }
    pub fn set_project_rail_width(&mut self, width: f32) {
        self.project_rail_width = if width.is_finite() {
            width.clamp(PROJECT_RAIL_WIDTH_MIN, PROJECT_RAIL_WIDTH_MAX)
        } else {
            PROJECT_RAIL_WIDTH_DEFAULT
        };
    }
    pub fn reset_project_rail_width(&mut self) {
        self.project_rail_width = PROJECT_RAIL_WIDTH_DEFAULT;
    }
    pub fn right_panel_width(&self) -> f32 {
        self.right_panel_width
    }
    #[cfg(test)]
    pub fn set_right_panel_width(&mut self, width: f32) {
        if width.is_finite() {
            self.right_panel_width = width
                .clamp(
                    crate::right_panel::WIDTH_MIN,
                    crate::right_panel::WIDTH_CEILING,
                )
                .round();
        }
    }
    pub fn set_right_panel_width_raw(&mut self, width: f32) {
        self.right_panel_width = width;
    }
    pub fn reset_right_panel_width(&mut self) {
        self.right_panel_width = crate::right_panel::WIDTH_DEFAULT;
    }
    pub fn right_panel_tabs(&self) -> &[crate::right_panel::RightTab] {
        &self.right_panel_tabs
    }
    pub fn set_right_panel_tabs(&mut self, tabs: &[crate::right_panel::RightTab]) {
        self.right_panel_tabs = crate::right_panel::RightTab::normalize(tabs);
    }

    pub fn projects(&self) -> &[String] {
        &self.projects
    }
    pub fn archived_projects(&self) -> &[String] {
        &self.archived_projects
    }
    pub fn project_rail_pinned(&self) -> &HashSet<String> {
        &self.project_rail_pinned
    }
    pub fn project_rail_groups(&self) -> &[ProjectRailGroup] {
        &self.project_rail_groups
    }
    pub fn project_rail_assignments(&self) -> &HashMap<String, String> {
        &self.project_rail_assignments
    }
    pub fn rail_revision(&self) -> u64 {
        self.rail_revision
    }
    pub fn tabs(&self) -> &[i64] {
        &self.tabs
    }
    pub fn title_order(&self) -> &[TitleTab] {
        &self.title_order
    }
    pub fn pinned_tabs(&self) -> &[TitleTab] {
        &self.pinned_tabs
    }
    pub fn is_pinned(&self, tab: &TitleTab) -> bool {
        self.pinned_tabs.contains(tab)
    }
    pub fn scope_focus(&self, scope: &str) -> Option<&TitleTab> {
        self.scope_focus.get(scope)
    }
    #[cfg(test)]
    pub fn scope_focus_map(&self) -> &HashMap<String, TitleTab> {
        &self.scope_focus
    }
    pub fn tab_workspace(&self, tab: i64) -> Option<&str> {
        self.tab_workspaces.get(&tab).map(String::as_str)
    }
    pub fn set_tab_workspace(&mut self, tab: i64, path: String) {
        if self.tabs.contains(&tab) {
            self.tab_workspaces.insert(tab, path);
        }
    }

    pub fn review_state(&self, id: i64) -> Option<&crate::review::ReviewState> {
        self.reviews.get(&id)
    }
    pub fn set_review(&mut self, id: i64, state: crate::review::ReviewState) {
        self.reviews.insert(id, state);
    }
    #[cfg(test)]
    pub fn review_mut(&mut self, id: i64) -> Option<&mut crate::review::ReviewState> {
        self.reviews.get_mut(&id)
    }
    pub fn remove_review(&mut self, id: i64) -> Option<crate::review::ReviewState> {
        self.reviews.remove(&id)
    }
    pub fn pane_kind(&self, id: i64) -> PaneKind {
        if self.review_owners.contains_key(&id) {
            PaneKind::Review
        } else if self.mono_panes.contains_key(&id) {
            PaneKind::Mono
        } else if self.terminal_panes.contains_key(&id) {
            PaneKind::Terminal
        } else {
            PaneKind::Session
        }
    }
    pub fn is_review_pane(&self, id: i64) -> bool {
        self.review_owners.contains_key(&id)
    }
    pub fn review_panes(&self) -> impl Iterator<Item = (i64, i64)> + '_ {
        self.review_owners
            .iter()
            .map(|(&pane, &owner)| (pane, owner))
    }
    pub fn allocate_review_pane(&mut self, owner: i64, state: crate::review::ReviewState) -> i64 {
        let pane = self.next_pane_id();
        self.review_owners.insert(pane, owner);
        self.reviews.remove(&owner);
        self.reviews.insert(pane, state);
        pane
    }

    pub fn mono_pane_tab(&self, pane: i64) -> Option<&TitleTab> {
        self.mono_panes.get(&pane)
    }
    pub fn is_mono_pane(&self, id: i64) -> bool {
        self.mono_panes.contains_key(&id)
    }
    pub fn has_mono_panes(&self) -> bool {
        !self.mono_panes.is_empty()
    }
    pub fn mono_pane_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.mono_panes.keys().copied()
    }
    pub fn remove_mono_pane(&mut self, pane: i64) {
        self.mono_panes.remove(&pane);
    }

    pub fn terminal_pane(&self, pane: i64) -> Option<&TerminalPane> {
        self.terminal_panes.get(&pane)
    }
    pub fn is_terminal_pane(&self, id: i64) -> bool {
        self.terminal_panes.contains_key(&id)
    }
    pub fn terminal_panes(&self) -> impl Iterator<Item = (&i64, &TerminalPane)> + '_ {
        self.terminal_panes.iter()
    }
    pub fn add_terminal_pane(&mut self, owner: i64, cwd: String) -> i64 {
        let pane = self.next_pane_id();
        self.terminal_panes
            .insert(pane, TerminalPane { owner, cwd });
        pane
    }
    #[cfg(test)]
    pub fn insert_terminal_pane_for_test(&mut self, id: i64, pane: TerminalPane) {
        self.terminal_panes.insert(id, pane);
    }
    #[cfg(test)]
    pub fn remove_terminal_pane(&mut self, id: i64) -> Option<TerminalPane> {
        self.terminal_panes.remove(&id)
    }

    pub fn dock(&self, project: &str) -> Option<&TerminalDock> {
        self.docks.get(project)
    }
    pub fn docks_iter(&self) -> impl Iterator<Item = (&str, &TerminalDock)> + '_ {
        self.docks.iter().map(|(k, v)| (k.as_str(), v))
    }
    pub fn dock_add_terminal(
        &mut self,
        project: &str,
        cwd: String,
        viewport: (f32, f32),
        open: bool,
    ) -> DockTerminalId {
        let dock = self.docks.entry(project.to_owned()).or_default();
        dock.clamp_size(viewport);
        let id = dock.add(cwd);
        dock.open = open;
        id
    }
    pub fn dock_close_terminal(&mut self, project: &str, id: DockTerminalId) -> Option<bool> {
        let dock = self.docks.get_mut(project)?;
        let has_more = dock.close_id(id);
        if !has_more {
            dock.open = false;
        }
        Some(has_more)
    }
    pub fn dock_reorder(&mut self, project: &str, from: usize, to: usize) {
        if let Some(dock) = self.docks.get_mut(project) {
            dock.reorder(from, to);
        }
    }
    pub fn dock_keep_only(&mut self, project: &str, keep: DockTerminalId) -> Vec<DockTerminalId> {
        self.docks
            .get_mut(project)
            .map_or_else(Vec::new, |dock| dock.keep_only(keep))
    }
    pub fn dock_set_open(&mut self, project: &str, open: bool) {
        if let Some(dock) = self.docks.get_mut(project) {
            dock.open = open;
        }
    }
    pub fn dock_set_active_index(&mut self, project: &str, ix: usize) -> Option<usize> {
        self.docks.get_mut(project)?.set_active_index(ix)
    }
    pub fn dock_set_side(&mut self, project: &str, side: DockSide, viewport: (f32, f32)) {
        if let Some(dock) = self.docks.get_mut(project) {
            dock.set_side(side);
            dock.clamp_size(viewport);
        }
    }
    pub fn dock_set_size(&mut self, project: &str, size: f32) {
        if let Some(dock) = self.docks.get_mut(project) {
            dock.set_size(size);
        }
    }
    pub fn dock_reset_size(&mut self, project: &str) {
        if let Some(dock) = self.docks.get_mut(project) {
            dock.reset_size();
        }
    }

    pub fn restore(saved: Option<&str>, sessions: &[(i64, String)], cwd: &str) -> Self {
        let mut state = saved
            .and_then(|s| serde_json::from_str::<Self>(s).ok())
            .unwrap_or_default();
        if state.project.is_empty() {
            state.project = cwd.into();
        }
        for appearance in state.project_appearance.values_mut() {
            appearance.normalize();
        }
        let known = state.prune_detached_panes(sessions);
        state.restore_tabs(&known);
        state.settle_mono_panes();
        state.prune_terminal_panes();
        state.normalize_title_order();
        state.migrate_legacy_sidecar(sessions);
        state.restore_active_and_focus(saved.is_none(), sessions, cwd);
        state.clamp_widths();
        state
            .reviews
            .retain(|id, review| known.contains(id) && !review.tabs.is_empty());
        state.restore_docks();
        state.add_project(cwd);
        state.add_project(&state.project.clone());
        if std::mem::take(&mut state.legacy_rail_monos_pinned) {
            state.preferences.rail_monos_pinned = true;
        }
        state
    }
    fn clamp_widths(&mut self) {
        self.set_project_rail_width(self.project_rail_width);
        self.sidebar_width = self
            .sidebar_width
            .clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
        self.right_panel_width = self
            .right_panel_width
            .clamp(
                crate::right_panel::WIDTH_MIN,
                crate::right_panel::WIDTH_CEILING,
            )
            .round();
        self.right_panel_tabs = crate::right_panel::RightTab::normalize(&self.right_panel_tabs);
    }
    fn prune_detached_panes(&mut self, sessions: &[(i64, String)]) -> HashSet<i64> {
        let mut known: HashSet<_> = sessions.iter().map(|s| s.0).collect();
        self.review_owners.retain(|id, owner| {
            *id < 0
                && known.contains(owner)
                && self.reviews.get(id).is_some_and(|r| !r.tabs.is_empty())
        });
        known.extend(self.review_owners.keys().copied());
        let owners = &self.review_owners;
        self.mono_panes.retain(|id, mono| {
            *id < 0 && !owners.contains_key(id) && matches!(mono, TitleTab::Mono { .. })
        });
        known.extend(self.mono_panes.keys().copied());
        let (owners, monos) = (&self.review_owners, &self.mono_panes);
        self.terminal_panes.retain(|id, pane| {
            *id < 0
                && !owners.contains_key(id)
                && !monos.contains_key(id)
                && sessions.iter().any(|(known, _)| *known == pane.owner)
        });
        known.extend(self.terminal_panes.keys().copied());
        known
    }
    fn restore_tabs(&mut self, known: &HashSet<i64>) {
        let mut seen = HashSet::new();
        let mut layouts = std::mem::take(&mut self.layouts);
        let mut focused = std::mem::take(&mut self.focused);
        for tab in std::mem::take(&mut self.tabs) {
            let layout = layouts.remove(&tab).unwrap_or_else(|| leaf(tab));
            let Some(layout) = layout.retain(&mut |id| known.contains(&id) && seen.insert(id))
            else {
                continue;
            };
            let key = if layout.contains(tab) {
                tab
            } else {
                layout.first_leaf()
            };
            self.tabs.push(key);
            self.rekey_title_tab(&TitleTab::Session(tab), TitleTab::Session(key));
            if layout.is_split() {
                if let Some(pane) = focused.remove(&tab).filter(|id| layout.contains(*id)) {
                    self.focused.insert(key, pane);
                }
                self.layouts.insert(key, layout);
            }
        }
    }
    fn restore_docks(&mut self) {
        self.docks.retain(|_, dock| !dock.is_empty());
        for dock in self.docks.values_mut() {
            let active = dock.active_index().min(dock.entries().len() - 1);
            dock.set_active_index(active);
            dock.clamp_size((4000., 4000.));
        }
    }
    /// An old native sidecar could focus an internal session folder. It must
    /// not restore that folder as a remembered user project.
    fn migrate_legacy_sidecar(&mut self, sessions: &[(i64, String)]) {
        if self
            .desktop_project_preferences
            .as_ref()
            .and_then(|source| source.get("projects"))
            .is_some()
            && self.active.is_some_and(|id| {
                sessions.iter().any(|(known, path)| {
                    *known == self.session_for_pane(id) && !self.projects.contains(path)
                })
            })
        {
            self.active = None;
        }
    }
    fn restore_active_and_focus(&mut self, fresh: bool, sessions: &[(i64, String)], cwd: &str) {
        if self.active.is_none_or(|id| self.tab_of(id).is_none()) {
            self.active = self
                .project_focus
                .get(&self.project)
                .copied()
                .filter(|id| {
                    self.tab_of(*id).is_some()
                        && sessions.iter().any(|(known, path)| {
                            *known == self.session_for_pane(*id) && *path == self.project
                        })
                })
                .or_else(|| {
                    self.tabs
                        .iter()
                        .rev()
                        .map(|tab| self.tab_focus(*tab))
                        .find(|id| {
                            sessions.iter().any(|(known, path)| {
                                *known == self.session_for_pane(*id) && *path == self.project
                            })
                        })
                });
        }
        if fresh && let Some((id, _)) = sessions.iter().find(|(_, path)| path == cwd) {
            self.open(*id);
        }
        let open: HashSet<_> = self.iter_open_sessions().collect();
        let focus = std::mem::take(&mut self.project_focus);
        let owner = |id: i64| self.session_for_pane(id);
        self.project_focus = focus
            .into_iter()
            .filter(|(project, id)| {
                open.contains(id)
                    && sessions
                        .iter()
                        .any(|(known, path)| *known == owner(*id) && path == project)
            })
            .collect();
        if let Some((_, project)) = sessions.iter().find(|(id, _)| {
            self.active
                .is_some_and(|pane| self.session_for_pane(pane) == *id)
        }) {
            self.project = project.clone();
            self.project_focus
                .insert(project.clone(), self.active.unwrap());
        }
    }
    pub fn add_project(&mut self, path: &str) {
        self.archived_projects.retain(|p| p != path);
        if !self.projects.iter().any(|p| p == path) {
            self.projects.push(path.into());
            self.rail_revision += 1;
        }
    }
    pub fn archive_project(&mut self, path: &str) {
        self.archived_projects.retain(|p| p != path);
        self.archived_projects.insert(0, path.to_owned());
    }
    pub fn remove_from_rail(&mut self, path: &str) {
        self.rail_revision += 1;
        self.projects.retain(|p| p != path);
        self.project_rail_pinned.remove(path);
    }
    pub fn remove_project_data(&mut self, path: &str) {
        self.remove_from_rail(path);
        self.archived_projects.retain(|p| p != path);
        self.project_rail_assignments.remove(path);
        self.rail_revision += 1;
        self.project_appearance.remove(path);
        self.project_focus.remove(path);
        self.collapsed.remove(path);
    }
    #[cfg(test)]
    pub fn set_projects(&mut self, projects: Vec<String>) {
        self.projects = projects;
        self.rail_revision += 1;
    }
    #[cfg(test)]
    pub fn retain_projects(&mut self, f: impl FnMut(&String) -> bool) {
        self.projects.retain(f);
        self.rail_revision += 1;
    }
    pub fn toggle_project_rail_pin(&mut self, path: &str) {
        self.rail_revision += 1;
        if !self.project_rail_pinned.remove(path) {
            self.project_rail_pinned.insert(path.into());
        }
    }
    pub fn assign_project_rail_group(&mut self, path: &str, group: Option<&str>) {
        self.rail_revision += 1;
        match group {
            None => {
                self.project_rail_assignments.remove(path);
            }
            Some(group) => {
                self.project_rail_assignments
                    .insert(path.into(), group.into());
            }
        }
    }
    pub fn create_project_rail_group(&mut self, path: Option<&str>, group: ProjectRailGroup) {
        let id = group.id.clone();
        self.rail_revision += 1;
        self.project_rail_groups.push(group);
        if let Some(path) = path {
            self.project_rail_assignments.insert(path.into(), id);
        }
    }
    pub fn delete_project_rail_group(&mut self, id: &str) {
        self.rail_revision += 1;
        self.project_rail_groups.retain(|g| g.id != id);
        self.project_rail_assignments.retain(|_, group| group != id);
    }
    pub fn toggle_project_rail_group_collapsed(&mut self, id: &str) {
        self.rail_revision += 1;
        if let Some(group) = self.project_rail_groups.iter_mut().find(|g| g.id == id) {
            group.collapsed = !group.collapsed;
        }
    }
    pub fn update_project_rail_group(&mut self, id: &str, f: impl FnOnce(&mut ProjectRailGroup)) {
        self.rail_revision += 1;
        if let Some(group) = self.project_rail_groups.iter_mut().find(|g| g.id == id) {
            f(group);
        }
    }
    pub fn reorder_project_rail_group_subset(
        &mut self,
        subset: &HashSet<String>,
        reordered: Vec<String>,
    ) {
        self.rail_revision += 1;
        let groups: HashMap<_, _> = self
            .project_rail_groups
            .iter()
            .map(|g| (g.id.clone(), g.clone()))
            .collect();
        let mut order = reordered.into_iter();
        for group in &mut self.project_rail_groups {
            if subset.contains(&group.id)
                && let Some(id) = order.next()
                && let Some(next) = groups.get(&id)
            {
                *group = next.clone();
            }
        }
    }
    pub fn reorder_project_subset(&mut self, subset: &HashSet<String>, reordered: Vec<String>) {
        self.rail_revision += 1;
        let mut order = reordered.into_iter();
        for path in &mut self.projects {
            if subset.contains(path.as_str())
                && let Some(id) = order.next()
            {
                *path = id;
            }
        }
    }
    #[cfg(test)]
    pub fn set_project_rail_groups(&mut self, groups: Vec<ProjectRailGroup>) {
        self.project_rail_groups = groups;
        self.rail_revision += 1;
    }
    #[cfg(test)]
    pub fn set_project_rail_assignments(&mut self, assignments: HashMap<String, String>) {
        self.project_rail_assignments = assignments;
        self.rail_revision += 1;
    }
    /// The rail group a project is listed under. Assignments to deleted
    /// groups leave the project in the ungrouped list.
    pub fn project_rail_group(&self, path: &str) -> Option<&str> {
        let id = self.project_rail_assignments.get(path)?;
        self.project_rail_groups
            .iter()
            .any(|group| &group.id == id)
            .then_some(id.as_str())
    }
    /// Whether two projects sit in the same rail section and reorder together.
    pub fn project_rail_peers(&self, a: &str, b: &str) -> bool {
        let pinned = self.project_rail_pinned.contains(a);
        pinned == self.project_rail_pinned.contains(b)
            && (pinned || self.project_rail_group(a) == self.project_rail_group(b))
    }
    /// Projects in the order the current layout shows them. The rail lists
    /// pinned projects, then each group's members, then the rest.
    pub fn visible_project_order(&self) -> Vec<String> {
        if !self.layout_mode().is_classic() {
            return self.projects.clone();
        }
        let unpinned = |p: &&String| !self.project_rail_pinned.contains(*p);
        let mut order: Vec<String> = self
            .projects
            .iter()
            .filter(|p| self.project_rail_pinned.contains(*p))
            .cloned()
            .collect();
        for group in &self.project_rail_groups {
            order.extend(
                self.projects
                    .iter()
                    .filter(unpinned)
                    .filter(|p| self.project_rail_group(p) == Some(group.id.as_str()))
                    .cloned(),
            );
        }
        order.extend(
            self.projects
                .iter()
                .filter(unpinned)
                .filter(|p| self.project_rail_group(p).is_none())
                .cloned(),
        );
        order
    }
    /// The projects that reorder alongside `path`, in the order shown: the
    /// whole list, or just its rail section.
    pub fn project_peers(&self, path: &str) -> Vec<String> {
        self.visible_project_order()
            .into_iter()
            .filter(|p| !self.layout_mode().is_classic() || self.project_rail_peers(p, path))
            .collect()
    }
    /// Moves a project to `to` in the saved order. Returns whether it moved.
    pub fn move_project(&mut self, path: &str, to: usize) -> bool {
        let Some(from) = self.projects.iter().position(|p| p == path) else {
            return false;
        };
        let to = to.min(self.projects.len() - 1);
        if from == to {
            return false;
        }
        let project = self.projects.remove(from);
        self.projects.insert(to, project);
        self.rail_revision += 1;
        true
    }
    /// Moves a project one place along what the layout shows, staying inside
    /// its rail section. Returns whether it moved.
    pub fn step_project_order(&mut self, path: &str, step: isize) -> bool {
        let peers = self.project_peers(path);
        let Some(ix) = peers.iter().position(|p| p == path) else {
            return false;
        };
        let Some(neighbour) = ix
            .checked_add_signed(step.signum())
            .and_then(|ix| peers.get(ix))
        else {
            return false;
        };
        let to = self.projects.iter().position(|p| p == neighbour).unwrap();
        self.move_project(path, to)
    }
    /// Moves a project to either end of its section: `step < 0` for the start.
    pub fn move_project_to_end(&mut self, path: &str, step: isize) -> bool {
        let peers = self.project_peers(path);
        let target = if step < 0 {
            peers.first()
        } else {
            peers.last()
        };
        let Some(to) = target.and_then(|t| self.projects.iter().position(|p| p == t)) else {
            return false;
        };
        self.move_project(path, to)
    }
    pub fn session_for_pane(&self, id: i64) -> i64 {
        self.review_owners
            .get(&id)
            .copied()
            .or_else(|| self.terminal_panes.get(&id).map(|t| t.owner))
            .unwrap_or(id)
    }
    /// A file or terminal pane standing in for its owner session.
    pub fn is_detached_pane(&self, id: i64) -> bool {
        self.review_owners.contains_key(&id) || self.terminal_panes.contains_key(&id)
    }
    /// File, Mono and terminal panes share the negative IDs below every
    /// session.
    pub fn next_pane_id(&self) -> i64 {
        self.review_owners
            .keys()
            .chain(self.mono_panes.keys())
            .chain(self.terminal_panes.keys())
            .copied()
            .min()
            .unwrap_or(0)
            .min(0)
            - 1
    }
    pub fn mono_pane(&self, mono: &str) -> Option<i64> {
        self.mono_panes.iter().find_map(|(pane, tab)| {
            matches!(tab, TitleTab::Mono { id, .. } if id == mono).then_some(*pane)
        })
    }
    /// The pane that scopes a tab to a project: its focus, unless that is a
    /// Mono, which works across projects.
    pub fn scope_pane(&self, tab: i64) -> i64 {
        let focus = self.tab_focus(tab);
        if !self.mono_panes.contains_key(&focus) {
            return focus;
        }
        self.iter_tab_leaf_ids(tab)
            .find(|id| !self.mono_panes.contains_key(id))
            .unwrap_or(focus)
    }
    fn rekey_title_tab(&mut self, from: &TitleTab, to: TitleTab) {
        if *from == to {
            return;
        }
        if self.title_order.contains(&to) {
            self.title_order.retain(|entry| entry != from);
        }
        for entry in self
            .title_order
            .iter_mut()
            .chain(self.scope_focus.values_mut())
            .chain(self.pinned_tabs.iter_mut())
        {
            if entry == from {
                *entry = to.clone();
            }
        }
        self.prune_pinned_tabs();
    }
    fn remove_title_tab(&mut self, target: &TitleTab) {
        self.title_order.retain(|entry| entry != target);
        self.scope_focus.retain(|_, entry| entry != target);
        self.pinned_tabs.retain(|entry| entry != target);
    }
    pub fn remember_title_tab(&mut self, scope: String, tab: TitleTab) {
        if self.layout_mode().is_classic() && matches!(tab, TitleTab::Mono { .. }) {
            return;
        }
        if !self.title_order.contains(&tab) {
            self.title_order.push(tab.clone());
        }
        self.scope_focus.insert(scope, tab);
    }
    pub fn toggle_pin_tab(&mut self, tab: TitleTab) -> Option<bool> {
        if !self.title_order.contains(&tab) {
            return None;
        }
        if self.pinned_tabs.contains(&tab) {
            self.pinned_tabs.retain(|t| *t != tab);
            Some(false)
        } else {
            self.pinned_tabs.push(tab);
            Some(true)
        }
    }
    pub fn ensure_tab(&mut self, id: i64) {
        if self.tab_of(id).is_none() {
            self.tabs.push(id);
            let entry = TitleTab::Session(id);
            if !self.title_order.contains(&entry) {
                self.title_order.push(entry);
            }
        }
    }
    pub fn close_title_tabs(&mut self, closing: &HashSet<TitleTab>) {
        for tab in closing {
            if let TitleTab::Session(id) = tab {
                self.close(*id);
            } else {
                self.remove_title_tab(tab);
            }
        }
    }
    pub fn reorder_title_subset(&mut self, visible_before: &[TitleTab], tab: &TitleTab, to: usize) {
        let mut visible = visible_before.to_vec();
        let Some(from) = visible.iter().position(|entry| entry == tab) else {
            return;
        };
        let entry = visible.remove(from);
        visible.insert(to.min(visible.len()), entry);
        let set: HashSet<_> = visible.iter().cloned().collect();
        let mut ordered = visible.into_iter();
        for entry in &mut self.title_order {
            if set.contains(entry) {
                *entry = ordered.next().unwrap();
            }
        }
        self.tabs = self
            .title_order
            .iter()
            .filter_map(TitleTab::session)
            .collect();
    }
    /// Focus a session, opening it as its own tab unless a tab holds it.
    pub fn open(&mut self, id: i64) {
        match self.tab_of(id) {
            Some(tab) => {
                if self.layouts.contains_key(&tab) {
                    self.focused.insert(tab, id);
                }
            }
            None => {
                self.tabs.push(id);
                let entry = TitleTab::Session(id);
                if !self.title_order.contains(&entry) {
                    self.title_order.push(entry);
                }
            }
        }
        self.active = Some(id);
    }
    /// Close the whole title tab holding `id`; its sessions keep running.
    pub fn close(&mut self, id: i64) {
        let Some(tab) = self.tab_of(id) else {
            return;
        };
        let ix = self.tabs.iter().position(|t| *t == tab).unwrap_or(0);
        self.tabs.remove(ix);
        self.tab_workspaces.remove(&tab);
        self.remove_title_tab(&TitleTab::Session(tab));
        let layout = self.layouts.remove(&tab);
        self.focused.remove(&tab);
        self.project_focus.retain(|_, focus| {
            layout
                .as_ref()
                .map_or(*focus != tab, |node| !node.contains(*focus))
        });
        if self
            .active
            .is_some_and(|active| self.tab_of(active).is_none())
        {
            self.active = self
                .tabs
                .get(ix)
                .or_else(|| self.tabs.last())
                .map(|tab| self.tab_focus(*tab));
        }
    }
    /// The title tab holding a session.
    pub fn tab_of(&self, id: i64) -> Option<i64> {
        self.tabs.iter().copied().find(|tab| {
            *tab == id
                || self
                    .layouts
                    .get(tab)
                    .is_some_and(|layout| layout.contains(id))
        })
    }
    pub fn active_tab(&self) -> Option<i64> {
        self.active.and_then(|id| self.tab_of(id))
    }
    pub fn layout(&self, tab: i64) -> Cow<'_, PaneNode> {
        match self.layouts.get(&tab) {
            Some(node) => Cow::Borrowed(node),
            None => Cow::Owned(leaf(tab)),
        }
    }
    pub fn is_split(&self, tab: i64) -> bool {
        self.layouts.get(&tab).is_some_and(PaneNode::is_split)
    }
    pub fn iter_tab_leaf_ids(&self, tab: i64) -> TabLeafIds<'_> {
        match self.layouts.get(&tab) {
            Some(node) => TabLeafIds::Tree(node.iter_leaf_ids()),
            None => TabLeafIds::Single(std::iter::once(tab)),
        }
    }
    pub fn visit_layout_leaves(&self, tab: i64, f: &mut impl FnMut(LayoutLeaf)) {
        match self.layouts.get(&tab) {
            Some(node) => node.visit_leaves(f),
            None => f(LayoutLeaf {
                id: tab,
                rect: crate::pane_layout::Rect::FULL,
                axis: SplitDir::Right,
            }),
        }
    }
    pub fn iter_open_sessions(&self) -> impl Iterator<Item = i64> + '_ {
        self.tabs
            .iter()
            .flat_map(|tab| self.iter_tab_leaf_ids(*tab))
    }
    /// Every session shown in some tab.
    pub fn open_sessions(&self) -> Vec<i64> {
        self.iter_open_sessions().collect()
    }
    /// The pane a tab activates.
    pub fn tab_focus(&self, tab: i64) -> i64 {
        self.focused
            .get(&tab)
            .copied()
            .filter(|id| self.layouts.get(&tab).is_some_and(|l| l.contains(*id)))
            .unwrap_or(tab)
    }
    /// Store a tab's tree, rekeying it when its key session left and
    /// dropping the tree once a single pane remains.
    fn set_layout(&mut self, tab: i64, layout: PaneNode) -> i64 {
        let Some(ix) = self.tabs.iter().position(|t| *t == tab) else {
            return tab;
        };
        let focus = self.focused.remove(&tab);
        self.layouts.remove(&tab);
        // A tab is keyed by a conversation when it holds one, never a Mono.
        let key = if layout.contains(tab) && !self.mono_panes.contains_key(&tab) {
            tab
        } else {
            layout
                .iter_leaf_ids()
                .find(|id| !self.mono_panes.contains_key(id))
                .unwrap_or_else(|| layout.first_leaf())
        };
        self.tabs[ix] = key;
        if key != tab
            && let Some(scope) = self.tab_workspaces.remove(&tab)
        {
            self.tab_workspaces.insert(key, scope);
        }
        self.rekey_title_tab(&TitleTab::Session(tab), TitleTab::Session(key));
        if layout.is_split() {
            if let Some(focus) = focus.filter(|id| layout.contains(*id)) {
                self.focused.insert(key, focus);
            }
            self.layouts.insert(key, layout);
        }
        key
    }
    /// Take a session out of whichever tab holds it. A tab left empty
    /// closes; the active session moves to a neighbouring pane.
    fn take_out(&mut self, id: i64) {
        let Some(tab) = self.tab_of(id) else {
            return;
        };
        let removed = self.layouts.get(&tab).map_or_else(
            || (None, None),
            |layout| (layout.remove(id), layout.sibling(id)),
        );
        self.project_focus.retain(|_, focus| *focus != id);
        match removed.0 {
            Some(rest) => {
                let next = removed.1.unwrap_or_else(|| rest.first_leaf());
                let key = self.set_layout(tab, rest);
                if self.active == Some(id) {
                    self.active = Some(next);
                }
                if self.layouts.contains_key(&key) && self.focused.get(&key) == Some(&id) {
                    self.focused.insert(key, next);
                }
            }
            None => self.close(id),
        }
    }
    /// Close one pane of a split tab. False when it is the tab's only pane.
    pub fn close_pane(&mut self, id: i64) -> bool {
        let Some(tab) = self.tab_of(id) else {
            return false;
        };
        if !self.is_split(tab) {
            return false;
        }
        self.take_out(id);
        if let Some(active) = self.active
            && let Some(tab) = self.tab_of(active)
            && self.layouts.contains_key(&tab)
        {
            self.focused.insert(tab, active);
        }
        true
    }
    /// cmd-d: a new session beside the focused pane.
    pub fn split(&mut self, new: i64, dir: SplitDir) {
        let Some(focused) = self.active else {
            self.open(new);
            return;
        };
        let Some(tab) = self.tab_of(focused) else {
            self.open(new);
            return;
        };
        self.take_out(new);
        let tab = self.tab_of(focused).unwrap_or(tab);
        let next = self.layout(tab).split_pane(focused, dir, new);
        let key = self.set_layout(tab, next);
        self.focused.insert(key, new);
        self.active = Some(new);
    }
    /// A pane, tab-strip session or sidebar session dropped on a pane edge.
    pub fn place(&mut self, id: i64, target: i64, edge: Edge) {
        if id == target || self.tab_of(target).is_none() {
            return;
        }
        let same = self.tab_of(id) == self.tab_of(target);
        if !same {
            self.take_out(id);
        }
        let Some(tab) = self.tab_of(target) else {
            return;
        };
        let next = self.layout(tab).place_pane(id, target, edge);
        let key = self.set_layout(tab, next);
        self.focused.insert(key, id);
        self.active = Some(id);
    }
    /// A whole title tab dropped on a pane edge: its tree moves intact.
    pub fn place_tab(&mut self, source: i64, target: i64, edge: Edge) {
        let Some(target_tab) = self.tab_of(target) else {
            return;
        };
        if source == target_tab || !self.tabs.contains(&source) {
            return;
        }
        let focus = self.tab_focus(source);
        self.tabs.retain(|t| *t != source);
        self.tab_workspaces.remove(&source);
        self.remove_title_tab(&TitleTab::Session(source));
        let incoming = self.layouts.remove(&source).unwrap_or_else(|| leaf(source));
        self.focused.remove(&source);
        let next = self.layout(target_tab).place_layout(incoming, target, edge);
        let key = self.set_layout(target_tab, next);
        self.focused.insert(key, focus);
        self.active = Some(focus);
    }
    /// A Mono tab dropped on a pane edge leaves the strip for the split.
    pub fn place_mono(&mut self, mono: TitleTab, target: i64, edge: Edge) -> Option<i64> {
        if !matches!(mono, TitleTab::Mono { .. }) || self.tab_of(target).is_none() {
            return None;
        }
        let pane = self.next_pane_id();
        self.remove_title_tab(&mono);
        self.mono_panes.insert(pane, mono);
        self.place(pane, target, edge);
        Some(pane)
    }
    /// The visible Mono becomes a split's first pane, its tab keeping its
    /// slot, so a tab or pane can be dropped beside it.
    pub fn mono_tab_pane(&mut self, mono: TitleTab) -> i64 {
        let pane = self.next_pane_id();
        self.tabs.push(pane);
        self.rekey_title_tab(&mono, TitleTab::Session(pane));
        if !self.title_order.contains(&TitleTab::Session(pane)) {
            self.title_order.push(TitleTab::Session(pane));
        }
        self.mono_panes.insert(pane, mono);
        self.active = Some(pane);
        pane
    }
    /// A Mono pane left alone in its tab becomes its Mono tab again, in the
    /// same slot; one no tab holds is forgotten. Returns the Mono when it
    /// had focus, for the caller to show.
    pub fn settle_mono_panes(&mut self) -> Option<TitleTab> {
        let mut focused = None;
        let panes: Vec<_> = self.mono_panes.keys().copied().collect();
        for pane in panes {
            match self.tab_of(pane) {
                Some(tab) if self.is_split(tab) => continue,
                Some(tab) => {
                    let mono = self.mono_panes[&pane].clone();
                    self.tabs.retain(|t| *t != tab);
                    self.tab_workspaces.remove(&tab);
                    self.layouts.remove(&tab);
                    self.focused.remove(&tab);
                    self.rekey_title_tab(&TitleTab::Session(tab), mono.clone());
                    if self.active == Some(pane) {
                        self.active = None;
                        focused = Some(mono);
                    }
                }
                None => {}
            }
            self.mono_panes.remove(&pane);
        }
        focused
    }
    /// Terminal panes no tab holds any more, forgotten. Their shells stop
    /// with them, so the caller drops their views.
    pub fn prune_terminal_panes(&mut self) -> Vec<i64> {
        let open: HashSet<_> = self.iter_open_sessions().collect();
        let gone: Vec<_> = self
            .terminal_panes
            .keys()
            .copied()
            .filter(|id| !open.contains(id))
            .collect();
        for id in &gone {
            self.terminal_panes.remove(id);
        }
        gone
    }
    /// A pane dragged onto the tab strip becomes its own tab at `to`.
    pub fn detach(&mut self, id: i64, to: usize) {
        if !self.tab_of(id).is_some_and(|tab| self.is_split(tab)) {
            return;
        }
        let scope = self
            .tab_of(id)
            .and_then(|tab| self.tab_workspaces.get(&tab))
            .cloned();
        self.take_out(id);
        self.tabs.insert(to.min(self.tabs.len()), id);
        if let Some(scope) = scope {
            self.tab_workspaces.insert(id, scope);
        }
        let next = self
            .tabs
            .iter()
            .skip(to + 1)
            .find_map(|next| {
                self.title_order
                    .iter()
                    .position(|tab| *tab == TitleTab::Session(*next))
            })
            .unwrap_or(self.title_order.len());
        self.title_order.insert(next, TitleTab::Session(id));
        self.active = Some(id);
    }
    /// Show `to` in `from`'s pane (Session: Next/Previous in tab).
    pub fn swap_session(&mut self, from: i64, to: i64) {
        if self.tab_of(to).is_some() {
            return;
        }
        let Some(tab) = self.tab_of(from) else {
            return;
        };
        let next = self.layout(tab).replace_leaf(from, to);
        let key = self.set_layout(tab, next);
        if self.layouts.contains_key(&key) {
            self.focused.insert(key, to);
        }
    }
    /// cmd-opt-arrows within the active tab.
    pub fn neighbor(&self, dir: Edge) -> Option<i64> {
        let active = self.active?;
        self.layout(self.tab_of(active)?).neighbor(active, dir)
    }
    pub fn place_sash(&mut self, tab: i64, path: &[usize], index: usize, boundary: f32) {
        if let Some(layout) = self.layouts.get_mut(&tab) {
            layout.place_sash(path, index, boundary);
        }
    }
    pub fn sash_range(&self, tab: i64, path: &[usize], index: usize) -> Option<(f32, f32, f32)> {
        self.layouts.get(&tab)?.sash_range(path, index)
    }
    pub(crate) fn normalize_title_order(&mut self) {
        self.tab_workspaces.retain(|tab, _| self.tabs.contains(tab));
        self.scope_focus
            .retain(|_, tab| tab.session().is_none_or(|id| self.tabs.contains(&id)));
        let mut seen = HashSet::new();
        self.title_order.retain(|tab| {
            tab.session().is_none_or(|id| self.tabs.contains(&id)) && seen.insert(tab.clone())
        });
        for id in &self.tabs {
            let tab = TitleTab::Session(*id);
            if seen.insert(tab.clone()) {
                self.title_order.push(tab);
            }
        }
        self.prune_pinned_tabs();
    }
    /// Pins follow their tabs: a tab that left the strip is no longer pinned.
    pub fn prune_pinned_tabs(&mut self) {
        let mut seen = HashSet::new();
        let order = &self.title_order;
        self.pinned_tabs
            .retain(|tab| order.contains(tab) && seen.insert(tab.clone()));
    }
}

/// Closed tabs are pruned rather than reopened by Back, and a new visit
/// discards Forward.
#[derive(Default)]
pub(crate) struct VisitHistory {
    pub back: Vec<i64>,
    pub forward: Vec<i64>,
    current: Option<i64>,
}
impl VisitHistory {
    fn push(&mut self, id: i64) {
        if self.back.last() != Some(&id) {
            self.back.push(id);
        }
        if self.back.len() > 50 {
            self.back.remove(0);
        }
    }
    pub fn record(&mut self, id: i64) {
        if self.current == Some(id) {
            return;
        }
        if let Some(current) = self.current {
            self.push(current);
        }
        self.current = Some(id);
        self.forward.clear();
    }
    pub fn step(&mut self, direction: isize) -> Option<i64> {
        let target = if direction < 0 {
            let target = self.back.pop()?;
            if let Some(current) = self.current {
                self.forward.insert(0, current);
            }
            target
        } else {
            if self.forward.is_empty() {
                return None;
            }
            let target = self.forward.remove(0);
            if let Some(current) = self.current {
                self.push(current);
            }
            target
        };
        self.current = Some(target);
        Some(target)
    }
    pub fn prune(&mut self, tabs: &[i64], active: Option<i64>) {
        self.back.retain(|id| tabs.contains(id));
        self.forward.retain(|id| tabs.contains(id));
        if self.current.is_none_or(|id| !tabs.contains(&id)) {
            self.current = active;
        }
        while self
            .back
            .last()
            .copied()
            .is_some_and(|id| Some(id) == self.current)
        {
            self.back.pop();
        }
        while self
            .forward
            .first()
            .copied()
            .is_some_and(|id| Some(id) == self.current)
        {
            self.forward.remove(0);
        }
    }
}

#[cfg(test)]
mod tests {
    /// A saved workspace as the store hands it to `restore`.
    fn migrated(mut saved: serde_json::Value) -> String {
        monocode_core::prefs_schema::migrate_workspace(&mut saved);
        saved.to_string()
    }

    #[test]
    fn legacy_empty_session_choices_survive_upgrade_and_new_choices_take_precedence() {
        for (preferences, expected) in [
            (serde_json::json!({}), "ink"),
            (serde_json::json!({"empty_session_games": false}), "none"),
            (serde_json::json!({"empty_session_games": true}), "games"),
            (
                serde_json::json!({"empty_session_games": false, "empty_session": "games"}),
                "games",
            ),
            (
                serde_json::json!({"empty_session_games": true, "empty_session": "none"}),
                "none",
            ),
        ] {
            let saved =
                migrated(serde_json::json!({"preferences": preferences, "sidebar_width": 280.}));
            let state = super::Workspace::restore(Some(&saved), &[], "/project");
            assert_eq!(state.preferences.empty_session, expected);
            assert_eq!(state.sidebar_width, 280.);
            let saved = serde_json::to_string(&state).unwrap();
            assert!(!saved.contains("empty_session_games"));
            let reopened = super::Workspace::restore(Some(&saved), &[], "/project");
            assert_eq!(reopened.preferences.empty_session, expected);
        }
    }

    #[test]
    fn rail_moves_stay_inside_their_section_and_follow_the_drawn_order() {
        let mut state = super::Workspace {
            classic_layout: true,
            projects: ["/a", "/b", "/c", "/d", "/e", "/f"]
                .map(str::to_owned)
                .to_vec(),
            project_rail_pinned: ["/e".to_owned()].into(),
            project_rail_groups: vec![super::ProjectRailGroup {
                id: "g".into(),
                name: "Group".into(),
                ..Default::default()
            }],
            project_rail_assignments: [("/b", "g"), ("/d", "g"), ("/f", "deleted")]
                .map(|(p, g)| (p.to_owned(), g.to_owned()))
                .into(),
            ..Default::default()
        };
        // Pinned, then the group, then the rest. A deleted group's member
        // falls back to the ungrouped list.
        assert_eq!(
            state.visible_project_order(),
            ["/e", "/b", "/d", "/a", "/c", "/f"]
        );
        assert_eq!(state.project_peers("/f"), ["/a", "/c", "/f"]);
        assert!(state.step_project_order("/f", -1));
        assert_eq!(state.project_peers("/a"), ["/a", "/f", "/c"]);
        assert!(!state.step_project_order("/b", -1), "/b leads its group");
        assert!(state.move_project_to_end("/b", 1));
        assert_eq!(state.project_peers("/d"), ["/d", "/b"]);
        assert!(!state.step_project_order("/e", 1), "/e is the only pin");
        // The projects row shows the saved order as it is.
        state.classic_layout = false;
        assert_eq!(state.visible_project_order(), state.projects);
        assert!(state.move_project_to_end("/e", -1));
        assert_eq!(state.projects[0], "/e");
    }

    #[test]
    fn the_classic_layout_keeps_the_focused_frame_for_its_return() {
        let mut state = super::Workspace {
            new_layout_prompt_dismissed: true,
            ..Default::default()
        };
        state.set_boxy_frame(false);
        state.toggle_classic_layout();
        assert_eq!(state.layout_mode(), super::LayoutMode::Classic);
        state.toggle_classic_layout();
        assert_eq!(state.layout_mode(), super::LayoutMode::Rounded);
        // Leaving classic before the new-layout notice lands on boxy.
        state.toggle_classic_layout();
        state.new_layout_prompt_dismissed = false;
        state.toggle_classic_layout();
        assert_eq!(state.layout_mode(), super::LayoutMode::Boxy);
        assert!(state.new_layout_prompt_dismissed);
    }

    #[test]
    fn legacy_boxy_layout_and_hidden_rail_migrate_without_changing_appearance() {
        let saved = migrated(
            serde_json::json!({"classic_layout":true,"preferences":{"collapsed_project_rail":"hidden"}}),
        );
        let state = super::Workspace::restore(Some(&saved), &[], "/work");
        assert_eq!(state.layout_mode(), super::LayoutMode::Boxy);
        assert!(
            !serde_json::to_string(&state)
                .unwrap()
                .contains("collapsed_project_rail")
        );
        let saved = serde_json::to_string(&state).unwrap();
        let mut state = super::Workspace::restore(Some(&saved), &[], "/work");
        state.classic_layout = true;
        state.project_rail_open = false;
        state.project_rail_width = 248.;
        let saved = serde_json::to_string(&state).unwrap();
        let state = super::Workspace::restore(Some(&saved), &[], "/work");
        assert_eq!(state.layout_mode(), super::LayoutMode::Classic);
        assert!(state.boxy_frame());
        assert!(!state.project_rail_open);
        assert_eq!(state.project_rail_width, 248.);
    }

    use super::*;
    #[test]
    fn navigation_prunes_closed_tabs_and_a_new_visit_discards_forward() {
        let mut h = VisitHistory::default();
        h.record(1);
        h.record(2);
        h.record(3);
        assert_eq!(h.step(-1), Some(2));
        h.prune(&[1, 3], Some(3));
        assert_eq!(h.step(-1), Some(1));
        assert_eq!(h.step(1), Some(3));
        h.step(-1);
        h.record(4);
        assert!(h.forward.is_empty());
        for id in 5..100 {
            h.record(id);
        }
        assert_eq!(h.back.len(), 50);
    }
    fn mono(id: &str) -> TitleTab {
        TitleTab::Mono {
            id: id.into(),
            project: "/work".into(),
            worktree: "/work".into(),
        }
    }
    #[test]
    fn a_mono_joins_a_split_and_becomes_its_tab_again_when_alone() {
        let mut s = Workspace::default();
        s.open(1);
        s.title_order.push(mono("m"));
        s.open(2);
        let pane = s.place_mono(mono("m"), 1, Edge::Right).unwrap();
        assert!(pane < 0);
        assert_eq!(s.layout(1).leaf_ids(), vec![1, pane]);
        assert_eq!(s.active, Some(pane));
        assert_eq!(s.scope_pane(1), 1, "a Mono never scopes its tab");
        assert_eq!(
            s.title_order,
            vec![TitleTab::Session(1), TitleTab::Session(2)]
        );
        assert_eq!(s.mono_pane("m"), Some(pane));
        assert_eq!(s.settle_mono_panes(), None);
        // Restarting keeps the Mono in its split.
        let saved = serde_json::to_string(&s).unwrap();
        let restored = Workspace::restore(
            Some(&saved),
            &[(1, "/work".into()), (2, "/work".into())],
            "/work",
        );
        assert_eq!(restored.layout(1).leaf_ids(), vec![1, pane]);
        assert_eq!(restored.mono_pane("m"), Some(pane));
        // Detached to the strip, it is the Mono tab again in the same slot.
        s.detach(pane, 1);
        assert_eq!(s.settle_mono_panes(), Some(mono("m")));
        assert_eq!(
            s.title_order,
            vec![TitleTab::Session(1), mono("m"), TitleTab::Session(2)]
        );
        assert!(s.mono_panes.is_empty());
        assert_eq!(s.tabs, vec![1, 2]);
    }
    #[test]
    fn a_tab_dropped_on_the_visible_mono_splits_beside_it() {
        let mut s = Workspace::default();
        s.open(1);
        s.title_order.push(mono("m"));
        let pane = s.mono_tab_pane(mono("m"));
        assert_eq!(
            s.title_order,
            vec![TitleTab::Session(1), TitleTab::Session(pane)]
        );
        s.place_tab(1, pane, Edge::Left);
        assert_eq!(s.tabs, vec![1], "the conversation keys the tab");
        assert_eq!(s.layout(1).leaf_ids(), vec![1, pane]);
        assert_eq!(s.title_order, vec![TitleTab::Session(1)]);
        assert_eq!(s.settle_mono_panes(), None);
        // Closing the conversation's pane leaves the Mono on its own.
        assert!(s.close_pane(1));
        assert_eq!(s.settle_mono_panes(), Some(mono("m")));
        assert_eq!(s.title_order, vec![mono("m")]);
        assert!(s.tabs.is_empty());
        // A closed tab forgets its Mono pane.
        s.open(1);
        s.place_mono(mono("m"), 1, Edge::Bottom);
        s.close(1);
        assert_eq!(s.settle_mono_panes(), None);
        assert!(s.mono_panes.is_empty());
    }
    #[test]
    fn close_and_reopen_keep_session_identity() {
        let mut s = Workspace::default();
        s.open(1);
        s.open(2);
        s.open(3);
        s.open(2);
        assert_eq!(s.tabs, vec![1, 2, 3]);
        s.close(1);
        assert_eq!(s.active, Some(2));
        s.close(2);
        assert_eq!(s.active, Some(3));
        s.open(2);
        s.open(3);
        assert_eq!(s.active, Some(3));
        s.close(3);
        s.close(2);
        assert_eq!(s.active, None);
        s.open(1);
        assert_eq!(s.tabs, vec![1]);
    }
    #[test]
    fn split_tabs_place_detach_and_close_panes_without_losing_sessions() {
        let mut s = Workspace::default();
        s.open(1);
        s.open(2);
        s.open(1);
        s.split(3, SplitDir::Right);
        s.tab_workspaces.insert(1, "/selected".into());
        s.tab_workspaces.insert(2, "/other".into());
        assert_eq!(s.tabs, [1, 2]);
        assert_eq!(s.layout(1).leaf_ids(), [1, 3]);
        assert_eq!((s.active, s.active_tab()), (Some(3), Some(1)));
        // Another tab's session joins this one; its old tab closes.
        s.place(2, 1, Edge::Bottom);
        assert_eq!(s.tabs, [1]);
        assert!(!s.tab_workspaces.contains_key(&2));
        assert_eq!(s.layout(1).leaf_ids(), [1, 2, 3]);
        assert_eq!(s.open_sessions(), [1, 2, 3]);
        // Closing the key pane rekeys the tab and keeps its place.
        s.open(4);
        s.open(1);
        assert!(s.close_pane(1));
        assert_eq!(s.tabs, [2, 4]);
        assert_eq!(s.tab_workspaces[&2], "/selected");
        assert!(!s.tab_workspaces.contains_key(&1));
        assert_eq!(s.active, Some(2));
        assert_eq!(s.tab_focus(2), 2);
        s.open(3);
        s.open(s.tab_focus(4));
        assert_eq!(s.active, Some(4));
        s.open(s.tab_focus(2));
        assert_eq!(s.active, Some(3));
        // A pane dragged to the strip becomes a tab where it was dropped.
        s.detach(3, 0);
        assert_eq!(s.tabs, [3, 2, 4]);
        assert_eq!(s.tab_workspaces[&3], "/selected");
        assert!(!s.layouts.contains_key(&2));
        assert!(!s.close_pane(3));
        // A whole tab dropped on a pane moves in intact.
        s.split(5, SplitDir::Down);
        s.place_tab(3, 4, Edge::Left);
        assert_eq!(s.tabs, [2, 4]);
        assert!(!s.tab_workspaces.contains_key(&3));
        assert_eq!(s.layout(4).leaf_ids(), [3, 5, 4]);
        assert_eq!(s.active, Some(5));
        s.close(5);
        assert_eq!(s.tabs, [2]);
        assert_eq!(s.tab_workspaces.len(), 1);
        assert_eq!(s.active, Some(2));
    }
    #[test]
    fn restore_keeps_split_tabs_and_prunes_their_missing_panes() {
        let mut s = Workspace::default();
        s.open(1);
        s.split(2, SplitDir::Right);
        s.split(3, SplitDir::Down);
        s.open(9);
        s.open(2);
        let json = serde_json::to_string(&s).unwrap();
        let sessions: Vec<_> = [2, 3].iter().map(|id| (*id, "/w".into())).collect();
        let s = Workspace::restore(Some(&json), &sessions, "/w");
        assert_eq!(s.tabs, [2]);
        assert_eq!(s.layout(2).leaf_ids(), [2, 3]);
        assert_eq!(s.active, Some(2));
        assert_eq!(s.tab_focus(2), 2);
    }
    #[test]
    fn terminal_docks_add_close_move_and_clamp_like_project_terminal() {
        let mut dock = TerminalDock::default();
        assert_eq!((dock.side, dock.size()), (DockSide::Bottom, 220.));
        let a = dock.add("/w/a".into());
        let b = dock.add("/w/b".into());
        let c = dock.add("/w/c".into());
        assert_eq!(dock.active_index(), 2);
        assert!(dock.set_active_id(b));
        assert!(dock.close_id(b));
        assert_eq!((dock.entries().len(), dock.active_index()), (2, 1));
        assert!(dock.close_id(a));
        assert_eq!(dock.active_index(), 0);
        assert!(!dock.close_id(c));
        dock.set_side(DockSide::Right);
        assert_eq!(dock.size(), 360.);
        dock.set_size(500.);
        dock.set_side(DockSide::Left);
        assert_eq!(dock.size(), 500.);
        assert_eq!(DockSide::Bottom.clamp(10., (1280., 800.)), 88.);
        assert_eq!(DockSide::Bottom.clamp(900., (1280., 800.)), 560.);
        assert_eq!(DockSide::Left.clamp(f32::NAN, (1280., 800.)), 360.);
        let mut s = Workspace::default();
        s.docks.insert("/w".into(), dock.clone());
        let mut kept = dock.clone();
        kept.add("/w".into());
        s.docks.insert("/k".into(), kept);
        let json = serde_json::to_string(&s).unwrap();
        let s = Workspace::restore(Some(&json), &[], "/w");
        assert!(!s.docks.contains_key("/w"));
        assert_eq!(s.docks["/k"].cwds(), ["/w"]);
    }
    #[test]
    fn terminal_docks_reorder_keeping_the_active_terminal_and_close_others() {
        let mut dock = TerminalDock::default();
        let ids: Vec<_> = ["/a", "/b", "/c", "/d"]
            .into_iter()
            .map(|cwd| dock.add(cwd.into()))
            .collect();
        dock.set_active_index(1);
        dock.reorder(1, 3);
        assert_eq!(dock.cwds(), ["/a", "/c", "/d", "/b"]);
        assert_eq!(dock.active_index(), 3);
        dock.reorder(0, 2);
        assert_eq!(dock.cwds(), ["/c", "/d", "/a", "/b"]);
        assert_eq!(dock.active_index(), 3);
        dock.reorder(3, 0);
        assert_eq!(dock.cwds(), ["/b", "/c", "/d", "/a"]);
        assert_eq!(dock.active_index(), 0);
        dock.set_active_index(2);
        dock.reorder(3, 1);
        assert_eq!(dock.cwds(), ["/b", "/a", "/c", "/d"]);
        assert_eq!(dock.active_index(), 3);
        dock.keep_only(ids[2]);
        assert_eq!((dock.cwds(), dock.active_index()), (vec!["/c"], 0));
    }
    #[test]
    fn restore_keeps_project_selection_and_prunes_stale_project_focus() {
        let sessions = vec![(3, "/b".into()), (2, "/a".into()), (1, "/a".into())];
        let mut state = Workspace::default();
        for id in [1, 2, 3] {
            state.open(id);
        }
        state.project = "/a".into();
        state.active = Some(99);
        state.project_focus.insert("/a".into(), 1);
        state.project_focus.insert("/b".into(), 99);
        state.worktree_focus.insert(
            "/a".into(),
            crate::worktree_switcher::WorktreeFocus {
                path: "/a-tree".into(),
                branch: Some("feature".into()),
            },
        );
        state.tab_workspaces.insert(1, "/a-tree".into());
        let mut saved = serde_json::to_value(&state).unwrap();
        assert!(saved.get("worktree_focus").is_none());
        assert!(saved.get("tab_workspaces").is_none());
        // Older native sidecars saved this transient filter. Ignore it too.
        saved["worktree_focus"] = serde_json::json!({
            "/a": {"path":"/a-tree", "branch":"feature"}
        });
        let json = serde_json::to_string(&saved).unwrap();
        let restored = Workspace::restore(Some(&json), &sessions, "/b");
        assert_eq!(restored.active, Some(1));
        assert_eq!(restored.project, "/a");
        assert!(restored.worktree_focus.is_empty());
        assert!(restored.tab_workspaces.is_empty());
        assert!(!restored.project_focus.contains_key("/b"));
        state.active = Some(3);
        let json = serde_json::to_string(&state).unwrap();
        let restored = Workspace::restore(Some(&json), &sessions, "/a");
        assert_eq!(restored.active, Some(3));
        assert_eq!(restored.project, "/b");
        let fresh = Workspace::restore(None, &sessions, "/a");
        assert_eq!(fresh.active, Some(2));
        assert_eq!(fresh.project, "/a");
        assert_eq!(fresh.layout_mode(), LayoutMode::Boxy);
        let rounded = Workspace::restore(Some(r#"{"new_layout_boxy":false}"#), &sessions, "/a");
        assert_eq!(rounded.layout_mode(), LayoutMode::Rounded);
    }
    #[test]
    fn restoring_history_keeps_only_remembered_or_selected_projects() {
        let saved = serde_json::json!({
            "project": "/code/app",
            "projects": ["/code/app", "/code/other"],
            "tabs": [2],
            "active": 2,
            "desktop_project_preferences": {"projects": ["/code/app", "/code/other"]}
        })
        .to_string();
        let sessions = vec![
            (1, "/code/app".into()),
            (2, "/tmp/internal-mono-chat".into()),
            (3, "/private/var/folders/temporary".into()),
        ];
        let restored = Workspace::restore(Some(&saved), &sessions, "/code/app");
        assert_eq!(restored.projects, ["/code/app", "/code/other"]);
        assert_eq!(restored.project, "/code/app");
        assert_eq!(restored.active, None);
        let serialized = serde_json::to_value(restored).unwrap();
        assert_eq!(
            serialized["desktop_project_preferences"]["projects"],
            serde_json::json!(["/code/app", "/code/other"])
        );
    }
    #[test]
    fn restore_prunes_stale_tabs_and_preserves_an_intentionally_empty_workspace() {
        let mut s = Workspace::default();
        s.open(1);
        s.open(8);
        s.tabs.push(1);
        s.sidebar_width = 900.;
        let json = serde_json::to_string(&s).unwrap();
        let s = Workspace::restore(Some(&json), &[(1, "/work/a".into())], "/work/b");
        assert_eq!(s.tabs, vec![1]);
        assert_eq!(s.active, None);
        assert_eq!(s.project, "/work/b");
        assert_eq!(s.sidebar_width, 560.);
        assert_eq!(s.projects, vec!["/work/b"]);
        let s = Workspace::restore(Some("{}"), &[(1, "/work/a".into())], "/work/a");
        assert!(s.tabs.is_empty());
        assert!(
            s.compact_session_cards,
            "older workspaces retain compact cards"
        );
        assert!(
            s.sidebar_activity_visible,
            "older workspaces keep the activity card visible"
        );
    }
    #[test]
    fn desktop_snapshot_translation_deserializes_and_retains_unported_metadata() {
        let source = serde_json::json!({
            "projectCwd":"/work", "activeTabId":"tab",
            "tabs":[{
                "id":"tab", "focusedId":"b", "groupId":"assigned", "editorPanes":[],
                "layout":{
                    "type":"split", "dir":"down", "sizes":[0.4,0.6],
                    "children":[{"type":"leaf","id":"a"},{"type":"leaf","id":"b"}]
                }
            }],
            "projectTerminals":[{
                "projectPath":"/work", "side":"bottom", "size":240, "open":false,
                "pane":{
                    "activeFileId":"term",
                    "files":[{"id":"term", "terminal":true, "cwd":"/work/sub"}]
                }
            }]
        });
        let mapped =
            monocode_core::desktop_preferences::workspace_from_snapshot(&source, |id| match id {
                "a" => Some(1),
                "b" => Some(2),
                _ => None,
            });
        let saved = mapped.to_string();
        let restored = Workspace::restore(
            Some(&saved),
            &[(1, "/work".into()), (2, "/work".into())],
            "/work",
        );
        assert_eq!(restored.tabs, [1]);
        assert_eq!(restored.active, Some(2));
        assert!(restored.layouts[&1].is_split());
        assert_eq!(restored.focused[&1], 2);
        assert_eq!(restored.docks["/work"].cwds(), ["/work/sub"]);
        assert!(!restored.docks["/work"].open);
        assert_eq!(restored.desktop_workspace_snapshot.as_ref(), Some(&source));
    }

    /// Every field the import writes must come back unchanged from a restore
    /// and a save, or the two crates have drifted apart on a name, a unit or
    /// a serde shape.
    fn assert_survives_restore(imported: &serde_json::Value, sessions: &[(i64, String)]) {
        let restored = Workspace::restore(Some(&imported.to_string()), sessions, "/work");
        let saved = serde_json::to_value(&restored).unwrap();
        for (field, value) in imported.as_object().unwrap() {
            if field.starts_with("desktop_") {
                continue;
            }
            if field == "preferences" {
                for (name, value) in value.as_object().unwrap() {
                    assert_eq!(&saved["preferences"][name], value, "preferences.{name}");
                }
                continue;
            }
            assert_eq!(&saved[field], value, "{field}");
        }
    }

    #[test]
    fn the_desktop_import_comes_back_unchanged_from_a_restore() {
        use monocode_core::desktop_preferences::DesktopPreferences;
        let entries = [
            ("sounds", "0"),
            ("colorScheme", "light"),
            ("workspaceTheme", "tidepool"),
            ("sidebarOpacity", "0.42"),
            ("uiScale", "1.4"),
            ("chatBackgroundPath", "/images/background.png"),
            ("chatBackgroundSessionOpacity", "0.31"),
            ("newThreadBackgroundEffect", "ascii"),
            ("idleAgentLimit", "5"),
            ("modelControls", "beside"),
            ("railMonosPinned", "true"),
            ("insetLayout", "1"),
            ("sessionSidebarOpen", "0"),
            ("projectRailWidth", "248"),
            ("rightPanelOpen", "1"),
            ("rightPanelWidth", "300"),
            ("rightPanelTabOrder", r#"["graph","files"]"#),
            ("changesView", "tree"),
            ("recentProjects", r#"[{"path":"/work"},{"path":"/other"}]"#),
            ("projectRailPinned", r#"["/other"]"#),
            ("projectRailOrder", r#"["/other","/work"]"#),
            ("sidebarTabOrder", r#"["files","sessions"]"#),
            ("projectSidebarTabs.v1", r#"{"/work":"files"}"#),
            (
                "projectGroups",
                r##"[{"id":"g","name":"Group","colorIndex":2,"customColor":"#aabbcc"}]"##,
            ),
            ("projectGroupAssignments", r#"{"/work":"g"}"#),
            ("defaultModels", r#"{"codex":"codex:gpt-6.1-sol"}"#),
            ("favoriteModels", r#"["claude:opus-4.8"]"#),
            ("hiddenPickerProviders", r#"["claude"]"#),
            ("providerBinaryPaths.v1", r#"{"codex":"/bin/codex"}"#),
            (
                "keybindingOverrides",
                r#"{"App: Search":{"shortcut":"Command+KeyJ"}}"#,
            ),
            (
                "sessionSidebarFilters",
                r#"{"showArchived":true,"hiddenHarnesses":["codex"],"time":"7d","status":{"working":true}}"#,
            ),
            ("lastModel", r#"{"harness":"claude"}"#),
        ];
        let desktop = DesktopPreferences::from_entries(
            entries.map(|(key, value)| (format!("monocode.{key}"), value.to_owned())),
        );
        let mut imported = serde_json::json!({});
        desktop.apply_workspace(&mut imported);
        assert_eq!(imported["preferences"]["ui_scale"], 140);
        assert_eq!(imported["project_rail_groups"][0]["name"], "Group");
        assert_survives_restore(&imported, &[]);
        let restored = Workspace::restore(Some(&imported.to_string()), &[], "/work");
        assert!(!restored.preferences.sounds);
        assert_eq!(restored.preferences.ui_scale, 140);
        assert_eq!(
            restored.preferences.default_provider.as_deref(),
            Some("claude")
        );
        assert!(restored.preferences.rail_monos_pinned);
        assert_eq!(restored.projects, ["/other", "/work"]);
        assert_eq!(restored.right_panel_width, 300.);
        assert_eq!(
            restored.project_rail_groups[0].custom_color.as_deref(),
            Some("#aabbcc")
        );
        assert_eq!(restored.classic_sidebar_tabs["/work"], "files");
    }

    #[test]
    fn an_old_snapshot_with_the_workspace_rail_pin_moves_it_into_the_preferences() {
        let saved = serde_json::json!({"project_rail_monos_pinned": true}).to_string();
        let restored = Workspace::restore(Some(&saved), &[], "/work");
        assert!(restored.preferences.rail_monos_pinned);
        let resaved = serde_json::to_string(&restored).unwrap();
        assert!(!resaved.contains("project_rail_monos_pinned"));
        let mut again = serde_json::from_str::<serde_json::Value>(&resaved).unwrap();
        again["preferences"]["rail_monos_pinned"] = false.into();
        let restored = Workspace::restore(Some(&again.to_string()), &[], "/work");
        assert!(!restored.preferences.rail_monos_pinned);
    }

    #[test]
    fn the_desktop_snapshot_comes_back_unchanged_from_a_restore() {
        let source = serde_json::json!({
            "projectCwd":"/work", "activeTabId":"tab",
            "tabs":[{
                "id":"tab", "focusedId":"b",
                "layout":{
                    "type":"split", "dir":"right", "sizes":[0.25,0.75],
                    "children":[{"type":"leaf","id":"a"},{"type":"leaf","id":"b"}]
                }
            }],
            "projectReturnTargets":[{"projectPath":"/work", "tabId":"tab"}],
            "projectTerminals":[{
                "projectPath":"/work", "side":"left", "size":360, "open":true,
                "pane":{
                    "activeFileId":"term",
                    "files":[{"id":"term", "terminal":true, "cwd":"/work/sub"}]
                }
            }]
        });
        let mapped =
            monocode_core::desktop_preferences::workspace_from_snapshot(&source, |id| match id {
                "a" => Some(1),
                "b" => Some(2),
                _ => None,
            });
        assert_survives_restore(&mapped, &[(1, "/work".into()), (2, "/work".into())]);
    }

    fn assert_workspace_invariants(ws: &Workspace) {
        let mut seen_sessions = HashSet::new();
        for &tab in ws.tabs() {
            assert!(seen_sessions.insert(tab), "duplicate tab {tab}");
        }
        let mut seen_order = HashSet::new();
        for tab in ws.title_order() {
            assert!(
                seen_order.insert(tab.clone()),
                "duplicate title tab {tab:?}"
            );
            if let TitleTab::Session(id) = tab {
                assert!(ws.tabs().contains(id), "stale session {id} in title_order");
            }
        }
        for &tab in ws.tabs() {
            assert!(
                seen_order.contains(&TitleTab::Session(tab)),
                "tab {tab} missing from title_order"
            );
        }
        let mut seen_pins = HashSet::new();
        for pin in ws.pinned_tabs() {
            assert!(seen_pins.insert(pin.clone()), "duplicate pin {pin:?}");
            assert!(seen_order.contains(pin), "dangling pin {pin:?}");
        }
        for (scope, focused) in ws.scope_focus_map() {
            if let Some(id) = focused.session() {
                assert!(
                    ws.tabs().contains(&id),
                    "dangling scope_focus {scope}->{id}"
                );
            }
        }
        for &tab in ws.tab_workspaces.keys() {
            assert!(ws.tabs().contains(&tab), "dangling tab_workspace {tab}");
        }
        for (&tab, layout) in &ws.layouts {
            assert!(ws.tabs().contains(&tab), "dangling layout {tab}");
            assert!(layout.is_split(), "unsplit layout stored for {tab}");
            if let Some(focus) = ws.focused.get(&tab) {
                assert!(layout.contains(*focus), "focused {focus} not in {tab}");
            }
        }
        for &tab in ws.focused.keys() {
            assert!(
                ws.layouts.contains_key(&tab),
                "focused without split layout {tab}"
            );
        }
        if let Some(active) = ws.active {
            assert!(ws.tab_of(active).is_some(), "active {active} has no tab");
        }
    }

    #[test]
    fn workspace_tab_invariants_hold_across_mutations() {
        let mut ws = Workspace::default();
        ws.add_project("/work/p");
        assert_workspace_invariants(&ws);

        ws.open(1);
        ws.remember_title_tab("/work/p".into(), TitleTab::Session(1));
        ws.set_tab_workspace(1, "/work/p".into());
        assert_workspace_invariants(&ws);

        ws.open(2);
        ws.remember_title_tab("/work/p".into(), TitleTab::Session(2));
        ws.toggle_pin_tab(TitleTab::Session(2));
        assert_workspace_invariants(&ws);

        ws.split(3, SplitDir::Right);
        assert_workspace_invariants(&ws);

        ws.open(4);
        ws.place(4, 3, Edge::Bottom);
        assert_workspace_invariants(&ws);

        ws.swap_session(3, 5);
        assert_workspace_invariants(&ws);

        let review = ws.allocate_review_pane(1, Default::default());
        ws.place(review, 5, Edge::Right);
        assert_workspace_invariants(&ws);

        let mono = TitleTab::Mono {
            id: "m1".into(),
            project: "/work/p".into(),
            worktree: "/work/p".into(),
        };
        ws.remember_title_tab("/work/p".into(), mono.clone());
        let mono_pane = ws.place_mono(mono.clone(), 4, Edge::Left).unwrap();
        assert_workspace_invariants(&ws);
        assert!(ws.settle_mono_panes().is_none());

        ws.close_pane(mono_pane);
        let _ = ws.settle_mono_panes();
        assert_workspace_invariants(&ws);

        ws.detach(5, 0);
        assert_workspace_invariants(&ws);

        let subset = vec![TitleTab::Session(5), TitleTab::Session(1)];
        ws.reorder_title_subset(&subset, &TitleTab::Session(1), 0);
        assert_workspace_invariants(&ws);

        ws.toggle_pin_tab(TitleTab::Session(2));
        assert_workspace_invariants(&ws);

        let closing: HashSet<_> = [TitleTab::Session(5), mono].into_iter().collect();
        ws.close_title_tabs(&closing);
        assert_workspace_invariants(&ws);

        ws.close(review);
        assert_workspace_invariants(&ws);
    }

    #[test]
    fn workspace_invariants_hold_across_random_operation_sequences() {
        let monos: Vec<_> = (0..2)
            .map(|n| TitleTab::Mono {
                id: format!("m{n}"),
                project: "/work/p".into(),
                worktree: "/work/p".into(),
            })
            .collect();
        let edges = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];
        for seed in 1..=300u64 {
            let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut next = move |bound: usize| {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                (rng % bound as u64) as usize
            };
            let mut ws = Workspace::default();
            let mut log = Vec::new();
            for _ in 0..80 {
                let id = next(7) as i64 + 1;
                let target = next(7) as i64 + 1;
                let edge = edges[next(4)];
                let mono = monos[next(2)].clone();
                let step = next(15);
                log.push((step, id, target));
                match step {
                    0 => ws.open(id),
                    1 => ws.close(id),
                    2 => {
                        if ws.active != Some(id) {
                            ws.split(id, SplitDir::Right)
                        }
                    }
                    3 => ws.place(id, target, edge),
                    4 => ws.place_tab(id, target, edge),
                    5 => {
                        let to = target + 10;
                        if ws.tab_of(id).is_some() && ws.tab_of(to).is_none() {
                            ws.swap_session(id, to);
                            ws.open(to);
                        }
                    }
                    6 => ws.detach(id, next(4)),
                    7 => {
                        ws.close_pane(id);
                    }
                    8 => {
                        if let Some(tab) = ws.tab_of(id) {
                            ws.remember_title_tab("/work/p".into(), TitleTab::Session(tab));
                        }
                    }
                    9 => {
                        ws.toggle_pin_tab(TitleTab::Session(id));
                    }
                    10 => {
                        let visible: Vec<_> = ws.title_order().to_vec();
                        ws.reorder_title_subset(&visible, &TitleTab::Session(id), next(5));
                    }
                    11 => {
                        let closing = [TitleTab::Session(id), TitleTab::Session(target)]
                            .into_iter()
                            .collect();
                        ws.close_title_tabs(&closing);
                    }
                    12 => {
                        ws.place_mono(mono, target, edge);
                    }
                    13 => {
                        ws.settle_mono_panes();
                    }
                    _ => {
                        ws.remember_title_tab("/work/p".into(), mono);
                    }
                }
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    assert_workspace_invariants(&ws)
                }))
                .is_err()
                {
                    panic!("seed {seed} broke an invariant after (op, id, target) {log:?}");
                }
            }
        }
    }

    #[test]
    fn layout_borrows_split_trees_and_open_sessions_matches_iter_open_sessions() {
        let mut ws = Workspace::default();
        ws.open(10);
        assert!(matches!(ws.layout(10), Cow::Owned(_)));
        ws.open(20);
        ws.split(30, SplitDir::Right);
        let split_tab = ws.tab_of(30).unwrap();
        let borrowed = ws.layout(split_tab);
        assert!(matches!(borrowed, Cow::Borrowed(_)));
        assert!(std::ptr::eq(
            borrowed.as_ref(),
            ws.layouts.get(&split_tab).unwrap()
        ));
        assert_eq!(
            ws.iter_tab_leaf_ids(split_tab).collect::<Vec<_>>(),
            borrowed.leaf_ids()
        );
        assert_eq!(
            ws.iter_open_sessions().collect::<Vec<_>>(),
            ws.open_sessions()
        );
    }
}
