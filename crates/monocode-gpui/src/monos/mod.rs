//! Mono workspaces: one runtime per identity, shared by the rail, title tabs,
//! overview, settings and floating windows.
pub(crate) mod avatar;
pub(crate) mod cards;
mod changes;
mod color_picker;
mod dashboard;
mod files;
mod filters;
mod floating;
mod host;
mod html;
mod memory_ui;
mod mobile;
mod notifications;
mod overview;
mod panel_stack;
mod panels;
mod roster;
mod scheduler;
mod search;
#[cfg(all(target_os = "macos", not(test)))]
mod status;
mod surfaces;
#[cfg(test)]
mod tests;
mod work;
use crate::tab_tile::title_tab_plate;
use crate::ui::AnchorSlot;
use crate::ui::{icon, icon_button, section_label};
use crate::{
    conversation::{Conversation, MonoSubmitted, SessionChanged},
    shell::Shell,
    store::{Database, locked},
    theme::*,
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, MouseButton, Role,
    SharedString, WeakEntity, Window, div, prelude::*, px, rgb,
};
use monocode_core::transcript::Role as RowRole;
use monocode_core::{
    agent::{AccessMode, Settings},
    mono::{self, Message, Mono, Roster, habits},
    provider::Kind,
};
use panels::{Field, OverviewTab, Route, SettingsSection};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
/// Safe deterministic filename for a Mono document opened in the workspace:
/// strips path separators and `..`, keeps `.html` for HTML documents and `.md`
/// otherwise, and disambiguates duplicate titles by a short hash of the id.
fn document_workspace_filename(document: &mono::Document) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in document.title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
            if slug.len() >= 48 {
                break;
            }
        } else if !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "document" } else { slug };
    let hash = monocode_core::util::ids::content_hash(&document.id);
    let suffix = &hash[..hash.len().min(8)];
    let ext = if document.kind == "html" {
        "html"
    } else {
        "md"
    };
    format!("{slug}-{suffix}.{ext}")
}

/// Writes `document` inside `<mono_dir>/documents/` while strictly enforcing
/// `#1141` `allowed_roots` (refusing symlinks or targets outside the Mono's roots).
fn materialize_mono_document(
    mono_dir: &Path,
    allowed_roots: &[PathBuf],
    document: &mono::Document,
) -> Result<PathBuf, String> {
    if std::fs::symlink_metadata(mono_dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("Refused to write Mono document through a symlinked directory.".into());
    }
    let dir = mono_dir.join("documents");
    if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("Refused to write Mono document through a symlinked directory.".into());
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not prepare document folder: {e}"))?;
    if monocode_core::files::path_within_roots(&dir, allowed_roots).is_none() {
        return Err("Mono document folder is outside this Mono's allowed roots.".into());
    }
    let path = dir.join(document_workspace_filename(document));
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("Refused to overwrite a symlinked Mono document file.".into());
    }
    monocode_core::util::fsx::write_private(&path, document.body.as_bytes())
        .map_err(|e| format!("Could not write Mono document: {e}"))?;
    if monocode_core::files::path_within_roots(&path, allowed_roots).is_none() {
        return Err("Mono document resolved outside this Mono's allowed roots.".into());
    }
    Ok(path)
}

/// What changed in the Monos, so the shell runs only the matching sync.
pub(crate) enum Changed {
    /// The roster: which Monos and chats exist, and what they are set to.
    Roster,
    /// Only a Mono's name: what shows it repaints, nothing else resyncs.
    Label,
    /// One Mono chat's session: its transcript, status or account.
    Chat(Entity<Conversation>),
}
pub(crate) struct TabOpened(pub String);
pub(crate) struct ShowDetails(pub String);
pub(crate) use notifications::{NotificationChanged, NotificationFinished, NotificationPosted};
#[derive(Clone, PartialEq)]
pub(crate) struct OverviewChrome {
    active: Option<String>,
    tab: OverviewTab,
    routed: bool,
    counts: (usize, usize, usize, usize),
}
/// A Mono at a glance, as its rail dot, its title and its floating panel
/// show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MonoStatus {
    Working,
    NeedsYou,
    Idle,
}
impl MonoStatus {
    fn of(chat: Option<&Entity<Conversation>>, cx: &App) -> Self {
        match chat.map(|c| c.read(cx).mono_status()) {
            Some("working") => Self::Working,
            Some("needs-you") => Self::NeedsYou,
            _ => Self::Idle,
        }
    }
    /// The name the avatar animates by.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::NeedsYou => "needs-you",
            Self::Idle => "idle",
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::NeedsYou => "Needs you",
            Self::Idle => "Idle",
        }
    }
    /// The status dot: accent when it needs you, the Mono's color while it
    /// works, grey at rest.
    pub(crate) fn fill(self, color: u32) -> gpui::Hsla {
        match self {
            Self::Working => rgb(color).into(),
            Self::NeedsYou => accent_color(),
            Self::Idle => content(0.3),
        }
    }
}
/// How long a remote launch may go unconfirmed by its machine before it is
/// abandoned and its Mono told.
pub(crate) const LAUNCH_START_MINUTES: u64 = 5;

pub(crate) struct Monos {
    #[cfg(all(target_os = "macos", not(test)))]
    status: Option<status::Status>,
    #[cfg(test)]
    status_syncs: usize,
    parent_window: Option<gpui::AnyWindowHandle>,
    owner: WeakEntity<Shell>,
    store: Database,
    root: PathBuf,
    prefs: crate::settings::Preferences,
    error: Option<String>,
    roster: roster::State,
    scheduler: scheduler::State,
    host: host::State,
    cards: cards::State,
    surfaces: surfaces::State,
    floating: floating::State,
}
impl EventEmitter<Changed> for Monos {}
impl EventEmitter<TabOpened> for Monos {}
impl EventEmitter<ShowDetails> for Monos {}
impl Monos {
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub(crate) fn active_id(&self) -> Option<&str> {
        self.roster.active.as_deref()
    }
    pub(crate) fn has_active(&self) -> bool {
        self.roster.active.is_some()
    }
    pub(crate) fn is_active(&self, id: &str) -> bool {
        self.roster.active.as_deref() == Some(id)
    }
    /// Projects, allowed link roots, and hint rows for resolving a file link
    /// clicked in Mono `id`'s chat (`#1141`, `#986`, `#1405`).
    pub(crate) fn mono_link_context(
        &self,
        id: &str,
        cx: &App,
    ) -> Option<(
        Vec<PathBuf>,
        Vec<PathBuf>,
        Vec<monocode_core::transcript::Row>,
    )> {
        let mono = self.roster.get(id)?;
        let projects = mono
            .projects
            .iter()
            .filter(|p| !p.trim().is_empty())
            .map(|p| monocode_core::util::env::expand_home(std::path::Path::new(p.trim())))
            .collect();
        let allowed_roots = mono.allowed_link_roots(&self.root);
        let rows = self
            .roster
            .chats
            .get(id)
            .map(|chat| chat.read(cx).transcript().read(cx).link_hint_rows())
            .unwrap_or_default();
        Some((projects, allowed_roots, rows))
    }
    pub(crate) fn set_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);
        cx.notify();
    }
    /// Materializes a Mono document inside this Mono's own data directory
    /// (respecting `#1141` allowed link roots) and opens it full-width in the
    /// workspace as a standalone file tab (`#987`).
    pub(super) fn open_document_in_workspace(
        &mut self,
        document: mono::Document,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mono) = self.current() else {
            return;
        };
        let mono_id = mono.id.clone();
        let mono_dir = self.root.join(&mono_id);
        let allowed_roots = mono.allowed_link_roots(&self.root);
        let owner = self.owner.clone();
        let handle = self.parent_window.unwrap_or_else(|| window.window_handle());
        let activate = self
            .parent_window
            .is_some_and(|parent| parent != window.window_handle());
        let work = cx
            .background_executor()
            .spawn(async move { materialize_mono_document(&mono_dir, &allowed_roots, &document) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(path) => {
                    let target = path.to_string_lossy().into_owned();
                    let app: &mut App = cx;
                    app.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |owner, cx| {
                                owner.open_mono_path_link(&mono_id, &target, activate, window, cx)
                            });
                        });
                    });
                }
                Err(error) => {
                    this.error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }
    pub(crate) fn details_view(&self) -> Entity<overview::Overview> {
        self.surfaces.overview.details.clone()
    }
    pub(crate) fn details_focus_handle(&self, cx: &App) -> FocusHandle {
        self.surfaces.overview.details.focus_handle(cx)
    }
    pub(crate) fn mono(&self, id: &str) -> Option<&Mono> {
        self.roster.get(id)
    }
    pub(crate) fn monos(&self) -> &[Mono] {
        &self.roster.data.monos
    }
    pub(crate) fn roster_loaded(&self) -> bool {
        self.roster.loaded
    }
    pub(crate) fn has_monos(&self) -> bool {
        !self.roster.data.monos.is_empty()
    }
    pub(crate) fn count(&self) -> usize {
        self.roster.data.monos.len()
    }
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.roster.get(id).is_some()
    }
    pub(crate) fn label(&self, id: &str) -> Option<String> {
        self.roster.get(id).map(Mono::label)
    }
    pub(crate) fn pane_mark(&self, id: &str) -> Option<(String, u32)> {
        self.roster
            .get(id)
            .map(|mono| (mono.mascot.clone(), mono.color))
    }
    pub(crate) fn picker_monos(&self) -> Vec<crate::pickers::PickerMono> {
        self.roster
            .data
            .monos
            .iter()
            .map(|mono| crate::pickers::PickerMono {
                id: mono.id.clone(),
                name: mono.label(),
                mascot: mono.mascot.clone(),
                color: mono.color,
            })
            .collect()
    }
    pub(crate) fn settings_monos(
        &self,
        label: impl Fn(&str) -> String,
    ) -> Vec<crate::settings::MonoSetting> {
        self.roster
            .data
            .monos
            .iter()
            .map(|mono| crate::settings::MonoSetting {
                id: mono.id.clone(),
                name: mono.label(),
                mascot: mono.mascot.clone(),
                color: mono.color,
                projects: mono.projects.iter().map(|p| label(p)).collect(),
                show: mono.show_started_sessions_in_sidebar,
                folders: mono.use_sidebar_folders,
            })
            .collect()
    }
    pub(crate) fn active_rail_badge(&self, cx: &App) -> Option<(String, String, u32, String)> {
        let mono = self.current()?;
        let status = self
            .chat()
            .map_or("idle", |chat| chat.read(cx).mono_status());
        Some((
            mono.label(),
            mono.mascot.clone(),
            mono.color,
            status.to_owned(),
        ))
    }
    pub(crate) fn mobile_document_lookup(
        &self,
        id: &str,
    ) -> Option<(
        String,
        Option<i64>,
        bool,
        Option<monocode_core::mono::Document>,
    )> {
        self.roster.data.monos.iter().find_map(|mono| {
            let document = mono.documents.iter().find(|d| d.id == id);
            (document.is_some() || mono.desktop_document_ids.iter().any(|d| d == id)).then(|| {
                let native = mono.native_document(id).is_some();
                (mono.id.clone(), mono.session_id, native, document.cloned())
            })
        })
    }
    /// The subscriptions held for chats, fields and habit runs.
    #[cfg(test)]
    pub(crate) fn subscription_count(&self) -> usize {
        self.roster.chat_observation_count()
            + self.surfaces.editor.field_observation_count()
            + self.scheduler.running.len()
    }
    #[cfg(test)]
    pub(crate) fn status_syncs(&self) -> usize {
        self.status_syncs
    }
    #[cfg(test)]
    pub(crate) fn create_test_mono(&mut self, projects: Vec<String>) -> &mut Mono {
        let id = self.roster.data.create(projects).id.clone();
        self.roster.data.get_mut(&id).unwrap()
    }
    #[cfg(test)]
    pub(crate) fn push_test_mono(&mut self, mono: Mono) {
        self.roster.data.monos.push(mono);
    }
    pub(crate) fn resource_sessions(
        &self,
        cx: &App,
    ) -> Vec<(i64, crate::resource_pressure::SessionInfo)> {
        self.roster
            .chats
            .values()
            .chain(self.scheduler.running.values().map(|r| &r.view))
            .map(|v| {
                let s = v.read(cx).summary();
                (
                    s.id,
                    crate::resource_pressure::SessionInfo {
                        title: s.title.clone().into(),
                        provider: s.provider.clone(),
                    },
                )
            })
            .collect()
    }
    pub(crate) fn stop_session(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Some(view) = self
            .roster
            .chats
            .values()
            .chain(self.scheduler.running.values().map(|r| &r.view))
            .find(|v| v.read(cx).summary().id == id)
        {
            view.update(cx, |v, cx| v.stop_if_busy(cx));
        }
    }
    pub(crate) fn bind_window(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.parent_window = Some(window.window_handle());
        self.sync_status(cx);
    }
    #[cfg(any(target_os = "macos", test))]
    fn status_menu_quit_hook() -> fn(&mut App) {
        crate::quit
    }

    #[cfg(any(target_os = "macos", test))]
    fn run_status_action(&mut self, id: &str, cx: &mut Context<Self>) {
        if id == "quit" {
            Self::status_menu_quit_hook()(cx);
        } else if id == "composer" {
            // The composer is its own panel: the workspace window
            // stays where it is.
            #[cfg(all(target_os = "macos", not(test)))]
            if let Some(handle) = self.parent_window {
                let owner = self.owner.clone();
                let app: &mut App = cx;
                app.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        let _ = owner.update(cx, |o, cx| o.mono_quick_compose(window, cx));
                    });
                });
            }
        } else if self.roster.get(id).is_some() {
            // Only the floating chat opens; the workspace keeps
            // whichever Mono or session it was showing.
            self.open_floating(id.into(), cx);
        }
    }

    fn sync_status(&mut self, _cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.status_syncs += 1;
        }
        #[cfg(all(target_os = "macos", not(test)))]
        {
            if !self.prefs.mono_menu_bar_icon {
                self.status = None;
                return;
            }
            if self.status.is_none() {
                self.status = status::Status::new();
            }
            let entity = _cx.weak_entity();
            let app = std::cell::RefCell::new(_cx.to_async());
            let run = std::rc::Rc::new(move |id: &str| {
                let _ = entity.update(&mut *app.borrow_mut(), |this, cx| {
                    this.run_status_action(id, cx);
                });
            });
            let monos = self
                .roster
                .data
                .monos
                .iter()
                .map(|m| (m.id.clone(), m.label()))
                .collect::<Vec<_>>();
            if let Some(status) = &mut self.status {
                status.update(&monos, run);
            }
        }
    }
    pub(crate) fn hide_html(&self, cx: &App) {
        for reader in self.surfaces.docs.html.values() {
            reader.view.read(cx).hide();
        }
    }
    pub(crate) fn sidebar_preferences(
        &mut self,
        id: &str,
        show: bool,
        folders: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(m) = self.roster.get_mut(id) {
            m.show_started_sessions_in_sidebar = show;
            m.use_sidebar_folders = folders;
        }
        let sessions = self
            .roster
            .get(id)
            .map(|m| m.launches.iter().map(|l| l.session_id).collect::<Vec<_>>())
            .unwrap_or_default();
        for session in sessions {
            self.group_launch(id, session, cx);
        }
        self.configure_chat(id, cx);
        self.save(cx);
    }
    pub(crate) fn new(
        store: Database,
        owner: WeakEntity<Shell>,
        prefs: crate::settings::Preferences,
        active: Option<String>,
        notice_region: AnchorSlot,
        cx: &mut Context<Self>,
    ) -> Self {
        let root = crate::services::data_dir(cx).join("monos");
        let (mut roster, roster_error, session_filters) = match store.read(|db| {
            let (roster, roster_error) = match Roster::load(db) {
                Ok(roster) => (roster, None),
                Err(error) => (Roster::default(), Some(error)),
            };
            let session_filters = db
                .setting("mono-session-filters")
                .ok()
                .flatten()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            Ok((roster, roster_error, session_filters))
        }) {
            Ok(loaded) => loaded,
            Err(error) => (Roster::default(), Some(error), Default::default()),
        };
        // An older build saved whole replies and provider errors here.
        for message in roster.monos.iter_mut().flat_map(|m| m.outbox.iter_mut()) {
            if let Some(error) = &mut message.error {
                *error = crate::conversation::mono_short_error(error);
            }
        }
        let (bridge, rx) = if !crate::outside::live(cx) {
            (None, None)
        } else {
            match mono::bridge::Server::start() {
                Ok((server, rx)) => (Some(server), Some(rx)),
                Err(_) => (None, None),
            }
        };
        let manager = cx.entity();
        let details = cx.new(|cx| overview::Overview::new(manager, cx));
        let mut this = Self {
            #[cfg(all(target_os = "macos", not(test)))]
            status: None,
            #[cfg(test)]
            status_syncs: 0,
            parent_window: None,
            owner,
            store,
            root,
            prefs,
            error: roster_error.clone(),
            roster: roster::State::new(roster, None, roster_error.is_none()),
            scheduler: scheduler::State::default(),
            host: host::State::new(bridge, None),
            cards: cards::State::default(),
            surfaces: surfaces::State::new(details, notice_region, session_filters, cx),
            floating: floating::State::default(),
        };
        let appearances = crate::appearances::Appearances::global(cx);
        this.cards.appearances =
            Some(cx.observe(&appearances, |this, _, cx| this.refresh_cards(cx)));
        if let Some(rx) = rx {
            this.host._bridge_task = Some(cx.spawn(async move |this, cx| {
                while let Ok(call) = rx.recv().await {
                    if this.update(cx, |this, cx| this.app_call(call, cx)).is_err() {
                        break;
                    }
                }
            }));
        }
        // Habits run on schedule, hidden or not.
        this.scheduler.tick_job = Some(crate::schedule::every(
            cx,
            Duration::from_secs(10),
            crate::schedule::Rule::Always,
            |this: &mut Self, _, cx| this.tick(cx),
        ));
        if this.prefs.monos
            && let Some(id) = active.filter(|id| this.roster.get(id).is_some())
        {
            this.roster.active = Some(id.clone());
            this.ensure_chat(&id, cx);
            this.reload_files(&id, cx);
        }
        this
    }
    pub(crate) fn is_mono_session(&self, id: i64) -> bool {
        self.roster.data.hidden_sessions.contains(&id)
            || self.roster.data.of_session(id).is_some()
            || self
                .roster
                .data
                .monos
                .iter()
                .any(|m| m.habit_sessions.contains(&id))
    }
    pub(crate) fn hidden_session(&self, id: i64) -> bool {
        self.is_mono_session(id)
            || self.roster.data.monos.iter().any(|m| {
                !m.show_started_sessions_in_sidebar && m.launches.iter().any(|l| l.session_id == id)
            })
    }
    pub(crate) fn set_preferences(
        &mut self,
        prefs: crate::settings::Preferences,
        cx: &mut Context<Self>,
    ) {
        let was = self.prefs.monos;
        let icon = self.prefs.mono_menu_bar_icon;
        self.prefs = prefs;
        if was && !self.prefs.monos {
            self.roster.active = None;
        } else if !was && self.prefs.monos {
            self.wake_tick(cx);
        }
        if icon != self.prefs.mono_menu_bar_icon {
            self.sync_status(cx);
        }
        cx.notify();
    }
    pub(crate) fn set_original_chrome(&mut self, original: bool, cx: &mut Context<Self>) {
        if self.surfaces.overview.original_chrome == original {
            return;
        }
        self.surfaces.overview.original_chrome = original;
        self.surfaces
            .overview
            .details
            .update(cx, |view, cx| view.set_original_chrome(original, cx));
        cx.notify();
    }
    /// A floating panel can show a chat while the workspace stays inactive.
    pub(crate) fn floating_shows_session(&self, id: i64, cx: &App) -> bool {
        self.roster.data.monos.iter().any(|mono| {
            self.open_chat(&mono.id)
                .is_some_and(|chat| chat.read(cx).summary().id == id)
                && self.floating_shows(&mono.id, cx)
        })
    }
    /// The session the details panel shows as a page, if any.
    pub(crate) fn routed_session(&self) -> Option<i64> {
        match self.surfaces.overview.route {
            Some(Route::Session(id)) => Some(id),
            _ => None,
        }
    }
    pub(crate) fn overview_chrome(&self) -> OverviewChrome {
        let counts = self.current().map_or((0, 0, 0, 0), |mono| {
            (
                mono.launches.len(),
                mono.documents.len(),
                self.scheduler.habits.len(),
                self.surfaces.project_changes.count(&mono.id),
            )
        });
        OverviewChrome {
            active: self.roster.active.clone(),
            tab: self.surfaces.overview.tab,
            routed: self.surfaces.overview.route.is_some(),
            counts,
        }
    }
    fn show_overview(&self, cx: &mut Context<Self>) {
        if let Some(id) = self.roster.active.clone() {
            cx.emit(ShowDetails(id));
        }
    }
    /// The Mono title of the original full-width Mono view.
    pub(crate) fn original_title(&self, inset: f32, cx: &App) -> AnyElement {
        let Some(mono) = self.current() else {
            return div().flex_1().min_w_0().into_any_element();
        };
        let state = MonoStatus::of(self.roster.chats.get(&mono.id), cx);
        div()
            .id("original-mono-title")
            .debug_selector(|| "original-mono-title".into())
            .flex_1()
            .min_w_0()
            .h_full()
            .pl(px(inset))
            .pr_4()
            .flex()
            .items_center()
            .gap_2()
            .child(avatar::avatar(
                &mono.mascot,
                mono.color,
                state.id(),
                16.,
                state == MonoStatus::Idle,
            ))
            .child(
                div()
                    .debug_selector(|| "original-mono-name".into())
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(content(1.))
                    .child(mono.label()),
            )
            .child(
                div()
                    .debug_selector(|| "original-mono-status".into())
                    .flex_shrink_0()
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::NORMAL)
                    .text_color(if state == MonoStatus::NeedsYou {
                        accent_color()
                    } else {
                        content(0.45)
                    })
                    .child(state.label()),
            )
            .into_any_element()
    }
    pub(crate) fn open_current_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.roster.active.clone() else {
            return;
        };
        self.surfaces.editor.section = Some(SettingsSection::General);
        window.focus(&self.surfaces.editor.focus, cx);
        self.reload_files(&id, cx);
        cx.notify();
    }
    pub(crate) fn current(&self) -> Option<&Mono> {
        self.roster.current()
    }
    pub(crate) fn chat(&self) -> Option<Entity<Conversation>> {
        self.roster.chat()
    }
    /// A Mono's chat when it is open, without opening it.
    pub(crate) fn open_chat(&self, id: &str) -> Option<Entity<Conversation>> {
        self.roster.open_chat(id)
    }
    /// A Mono's chat for a split pane or a paired phone, loading it in the
    /// background when it is not open yet.
    pub(crate) fn pane_chat(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Conversation>> {
        self.ensure_chat(id, cx);
        self.roster.chats.get(id).cloned()
    }
    /// A phone's message to a Mono, queued as one typed in its chat.
    pub(crate) fn mobile_send(
        &mut self,
        id: &str,
        text: String,
        attachments: Vec<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.roster.get(id).is_none() {
            return Err("Mono is no longer available".into());
        }
        self.ensure_chat(id, cx);
        self.enqueue(id, text, attachments, false, cx);
        Ok(())
    }
    pub(crate) fn account_changed(
        &mut self,
        kind: Kind,
        id: &str,
        removed: bool,
        cx: &mut Context<Self>,
    ) {
        for view in self.roster.chats.values() {
            if view.read(cx).summary().provider == kind.id()
                && view.read(cx).settings().account.id == id
            {
                view.update(cx, |view, cx| {
                    if removed {
                        view.account_unavailable(cx)
                    } else {
                        view.account_authenticated(cx)
                    }
                });
            }
        }
    }
    /// Shows a background write's failure in the error banner.
    fn surface(&self, work: gpui::Task<Result<(), String>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            if let Err(e) = work.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(e);
                    cx.notify();
                });
            }
        })
        .detach();
    }
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.wake_tick(cx);
        self.announce(Changed::Roster, cx);
    }
    fn announce(&mut self, change: Changed, cx: &mut Context<Self>) {
        self.sync_status(cx);
        self.refresh_changes_summary(cx);
        cx.emit(change);
        cx.notify();
    }
    fn save(&mut self, cx: &mut Context<Self>) {
        self.persist(cx);
        self.changed(cx);
    }
    /// Queues a write of the roster. Writes run one at a time, and each takes
    /// the roster as it is when its turn comes, so saves made meanwhile share
    /// one write and the ones behind it find nothing left to write.
    fn persist(&mut self, cx: &mut Context<Self>) {
        self.roster.unsaved = true;
        let store = self.store.clone();
        self.roster.writes.push(cx, async move |this, cx| {
            let Ok(Some((roster, queued, discarded))) = this.update(cx, |this, _| {
                if !std::mem::take(&mut this.roster.unsaved)
                    && this.roster.discarded_steers.is_empty()
                {
                    return None;
                }
                #[cfg(test)]
                {
                    this.roster.writes_sent += 1;
                }
                let queued = this
                    .roster
                    .data
                    .monos
                    .iter()
                    .map(|m| {
                        (
                            m.id.clone(),
                            m.outbox.iter().map(|q| q.id.clone()).collect::<Vec<_>>(),
                        )
                    })
                    .collect::<Vec<_>>();
                let discarded = std::mem::take(&mut this.roster.discarded_steers);
                Some((this.roster.data.clone(), queued, discarded))
            }) else {
                return;
            };
            let work = cx.background_executor().spawn(async move {
                let save = (|| -> Result<(), String> {
                    let db = locked(&store)?;
                    roster.save(&db)?;
                    // Until the discard is durable, recovery still needs this hold.
                    for (session, message) in &discarded {
                        db.release_mono_steer(*session, message)?;
                    }
                    Ok(())
                })();
                save.map_err(|error| (error, discarded))
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| match result {
                Err((error, discarded)) => {
                    // The write behind this one, if any, tries again.
                    this.roster.unsaved = true;
                    this.roster.discarded_steers.extend(discarded);
                    this.error = Some(error);
                    cx.notify();
                }
                Ok(_) => {
                    for (id, messages) in queued {
                        this.roster.persisted_messages.extend(messages);
                        this.dispatch(&id, cx);
                    }
                }
            });
        });
    }
    fn ensure_chat(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.roster.chats.contains_key(id) || !self.roster.loading_chats.insert(id.into()) {
            return;
        }
        let Some(mono) = self.roster.get(id).cloned() else {
            return;
        };
        let load = self.roster.chat_loads.get(id).copied().unwrap_or_default();
        let store = self.store.clone();
        let prefs = self.prefs.clone();
        let id = id.to_string();
        let work = cx.background_executor().spawn(async move {
            let db = locked(&store)?;
            if let Some(missing) = &mono.unavailable_session {
                return Err(format!("This Mono's saved conversation ({missing}) is unavailable. Its identity and history have been preserved."));
            }
            if let Some(session) = mono.session_id {
                let summary = db.mono_session(session)?
                    .ok_or("This Mono's saved conversation is unavailable. Reset its conversation explicitly to start a new one.")?;
                let queued: Vec<&str> = mono.outbox.iter().map(|q| q.id.as_str()).collect();
                let delivered = db
                    .delivered_messages(summary.id, &queued)
                    .unwrap_or_default();
                let delivered = mono
                    .outbox
                    .iter()
                    .filter(|q| delivered.contains(&q.id))
                    .map(|q| q.id.clone())
                    .collect::<Vec<_>>();
                return Ok::<_, String>((summary, None, delivered));
            }
            let home = monocode_core::util::env::home()
                .map_or(".".into(), |home| home.display().to_string());
            let provider = prefs
                .default_provider
                .as_deref()
                .and_then(Kind::parse)
                .unwrap_or(Kind::Codex);
            let mut summary = db.create(provider.id(), &home)?;
            summary.title = mono.label();
            db.title(summary.id, &summary.title)?;
            // A Mono's chat is conversation: it answers quickly at low effort
            // and hands heavy work to background sessions. Only new chats get
            // this; existing Monos keep whatever effort they already have.
            let settings = Settings {
                access: AccessMode::Auto,
                model: prefs.default_models.get(provider.id()).cloned(),
                effort: Some("low".into()),
                ..Default::default()
            };
            db.configure_agent(summary.id, provider.id(), &settings)?;
            Ok((summary, Some(settings), Vec::new()))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.roster.chat_loads.get(&id).copied().unwrap_or_default() != load {
                    // A chat this load created has no Mono to belong to.
                    if let Ok((summary, Some(_), _)) = result {
                        let store = this.store.clone();
                        let work = cx.background_executor().spawn(async move {
                            let recordings = locked(&store)?.delete(summary.id)?;
                            recordings.forget();
                            Ok(())
                        });
                        this.surface(work, cx);
                    }
                    return;
                }
                this.roster.loading_chats.remove(&id);
                let (summary, settings, delivered) = match result {
                    Ok(value) => value,
                    Err(e) => {
                        this.error = Some(e);
                        this.changed(cx);
                        return;
                    }
                };
                if !this.roster.data.hidden_sessions.contains(&summary.id) {
                    this.roster.data.hidden_sessions.push(summary.id);
                }
                let Some(mono) = this.roster.get_mut(&id) else {
                    return;
                };
                mono.session_id = Some(summary.id);
                mono.outbox.retain(|q| !delivered.contains(&q.id));
                let mono = mono.clone();
                let view = cx.new(|cx| Conversation::new(summary, this.store.clone(), cx));
                let root = this.root.clone();
                let env = this.host.environment(view.read(cx).summary().id);
                view.update(cx, |view, cx| {
                    view.configure_mono(mono, root, env, cx);
                    if let Some(settings) = settings {
                        view.install_transfer(settings, None, cx);
                    }
                    view.load(cx);
                });
                let mut observations = Vec::new();
                let source = id.clone();
                observations.push(cx.subscribe(
                    &view,
                    move |this, _, event: &MonoSubmitted, cx| {
                        this.enqueue(
                            &source,
                            event.text.clone(),
                            event
                                .attachments
                                .iter()
                                .map(|p| p.to_string_lossy().to_string())
                                .collect(),
                            false,
                            cx,
                        )
                    },
                ));
                let source = id.clone();
                observations.push(cx.subscribe(&view, move |this, _, _: &SessionChanged, cx| {
                    this.chat_changed(&source, cx);
                }));
                let source = id.clone();
                observations.push(cx.subscribe(
                    &view,
                    move |this, _, _: &crate::conversation::UsageResumed, cx| {
                        let empty = this.roster.get(&source).is_none_or(|m| m.outbox.is_empty());
                        if empty {
                            this.enqueue(
                                &source,
                                "Continue from where you left off.".into(),
                                Vec::new(),
                                false,
                                cx,
                            );
                        } else {
                            if let Some(mono) = this.roster.get_mut(&source) {
                                for message in &mut mono.outbox {
                                    message.error = None;
                                }
                            }
                            this.save(cx);
                            this.configure_chat(&source, cx);
                        }
                    },
                ));
                let source = id.clone();
                let mut shown = None;
                observations.push(cx.observe(&view, move |this, view, cx| {
                    // A chat notifies on every streamed update. The Monos show
                    // its status and rows, and a running turn's steps while
                    // the Activity tab is open.
                    let chat = view.read(cx);
                    let seen = (
                        MonoStatus::of(Some(&view), cx),
                        chat.is_busy(),
                        chat.mono_rows(cx).len(),
                    );
                    if this.roster.active.as_ref() == Some(&source)
                        && (shown.replace(seen) != Some(seen)
                            || this.surfaces.overview.tab == OverviewTab::Activity)
                    {
                        cx.notify();
                    }
                    this.dispatch(&source, cx);
                }));
                let source = id.clone();
                observations.push(cx.subscribe(
                    &view,
                    move |this, _, event: &crate::conversation::MonoQueueChanged, cx| {
                        this.queue_changed(&source, &event.id, event.remove, cx)
                    },
                ));
                let transcript = view.read(cx).transcript().clone();
                let target = view.clone();
                let source = id.clone();
                observations.push(cx.subscribe(
                    &transcript,
                    move |this, transcript, event: &crate::transcript::MonoResponseAction, cx| {
                        match event {
                            crate::transcript::MonoResponseAction::Queue { id, remove } => {
                                this.queue_changed(&source, id, *remove, cx)
                            }
                            crate::transcript::MonoResponseAction::Activity(turn) => {
                                let base = panels::history_base(transcript.read(cx));
                                this.surfaces.overview.activity_turn =
                                    Some(*turn as isize - base as isize);
                                this.show_overview(cx);
                                this.set_overview_route(None, cx);
                                this.surfaces.overview.tab = OverviewTab::Activity;
                                cx.notify();
                            }
                            crate::transcript::MonoResponseAction::Quote { text, window } => {
                                let target = target.clone();
                                let text = text.clone();
                                let handle = *window;
                                let app: &mut App = cx;
                                app.defer(move |cx| {
                                    let _ = handle.update(cx, |_, window, cx| {
                                        target.update(cx, |v, cx| v.mono_quote(&text, window, cx))
                                    });
                                });
                            }
                        }
                    },
                ));
                let source = id.clone();
                observations.push(cx.subscribe(
                    &transcript,
                    move |this, _, event: &crate::transcript::CardAction, cx| {
                        this.card_action(&source, &event.0, cx)
                    },
                ));
                this.roster.insert_chat(id.clone(), view, observations);
                if let Some(handle) = this.parent_window {
                    let owner = cx.weak_entity();
                    let id = id.clone();
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                if this.roster.active.as_deref() == Some(&id)
                                    && this.surfaces.editor.focus.is_focused(window)
                                {
                                    this.focus_active(window, cx);
                                }
                            });
                        });
                    });
                }
                this.save(cx);
                this.dispatch(&id, cx);
            });
        })
        .detach();
    }
    fn forget_chat_load(&mut self, id: &str) {
        if self.roster.loading_chats.remove(id) {
            *self.roster.chat_loads.entry(id.to_string()).or_default() += 1;
        }
    }
    /// Retry clears a queued message's error; discard drops it.
    fn queue_changed(&mut self, source: &str, id: &str, remove: bool, cx: &mut Context<Self>) {
        let mut discarded = None;
        if let Some(mono) = self.roster.get_mut(source) {
            if remove {
                let before = mono.outbox.len();
                mono.outbox.retain(|m| m.id != id);
                if mono.outbox.len() != before {
                    discarded = mono.session_id.map(|session| (session, id.to_owned()));
                }
                self.roster.retried.remove(id);
            } else if let Some(message) = mono.outbox.iter_mut().find(|m| m.id == id) {
                if let Some(session) = mono.session_id
                    && let Err(error) =
                        locked(&self.store).and_then(|db| db.release_mono_steer(session, id))
                {
                    self.error = Some(error);
                    self.changed(cx);
                    return;
                }
                message.error = None;
                self.roster.retried.insert(id.into());
            }
        }
        if let Some(discarded) = discarded {
            self.roster.discarded_steers.push(discarded);
        }
        self.save(cx);
        self.configure_chat(source, cx);
    }
    fn configure_chat(&mut self, id: &str, cx: &mut Context<Self>) {
        self.refresh_work(id, cx);
        if let Some(mono) = self.roster.get(id) {
            // The shell may be mid-update when this runs; reach it afterwards.
            let launches = mono.launches.iter().map(|l| l.session_id).collect();
            let owner = self.owner.clone();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |shell, cx| shell.mono_track_sessions(launches, cx));
            });
        }
        if let (Some(mono), Some(view)) = (
            self.roster.get(id).cloned(),
            self.roster.chats.get(id).cloned(),
        ) {
            let env = self.host.environment(view.read(cx).summary().id);
            let root = self.root.clone();
            view.update(cx, |view, cx| view.configure_mono(mono, root, env, cx));
        }
    }
    fn enqueue(
        &mut self,
        id: &str,
        text: String,
        attachments: Vec<String>,
        internal: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(mono) = self.roster.get_mut(id) {
            mono.outbox.push(Message {
                id: monocode_core::util::ids::new_id(),
                text,
                sent_at: Some(monocode_core::time::now_ms()),
                internal,
                error: None,
                attachments,
            });
            self.save(cx);
            self.configure_chat(id, cx);
            self.dispatch(id, cx);
        }
    }
    fn dispatch(&mut self, id: &str, cx: &mut Context<Self>) {
        let delivered = self
            .roster
            .chats
            .get(id)
            .map(|v| v.read(cx).mono_delivered().clone())
            .unwrap_or_default();
        let failures = self
            .roster
            .chats
            .get(id)
            .cloned()
            .map(|view| view.update(cx, |view, _| view.mono_take_failures()))
            .unwrap_or_default();
        let mut changed = false;
        if let Some(mono) = self.roster.get_mut(id) {
            let before = mono.outbox.len();
            mono.outbox
                .retain(|message| !delivered.contains(&message.id));
            changed = before != mono.outbox.len();
            for (id, error) in failures {
                if let Some(message) = mono.outbox.iter_mut().find(|m| m.id == id) {
                    message.error = Some(error);
                    changed = true;
                }
            }
        }
        if changed {
            self.save(cx);
            self.configure_chat(id, cx);
        }

        if let Some(view) = self.roster.chats.get(id).cloned().filter(|v| {
            !self.roster.failed_reports.contains(id) && v.read(cx).ready_for_external(cx)
        }) {
            let reports = self
                .roster
                .get_mut(id)
                .map(|m| std::mem::take(&mut m.pending_reports))
                .unwrap_or_default();
            if !reports.is_empty() {
                let mut failed = Vec::new();
                for report in reports {
                    if self.roster.failed_reports.contains(id) {
                        failed.push(report);
                        continue;
                    }
                    let (role, text) = report
                        .strip_prefix("mono-card:")
                        .map(|s| (RowRole::MonoCard, s.to_string()))
                        .unwrap_or_else(|| (RowRole::Assistant, report.clone()));
                    let body = (role == RowRole::Assistant).then(|| {
                        text.strip_prefix("**Habit report**")
                            .unwrap_or(&text)
                            .trim()
                            .to_owned()
                    });
                    if let Err(error) = view.update(cx, |v, cx| v.mono_post(role, text, cx)) {
                        self.error = Some(error);
                        self.roster.failed_reports.insert(id.into());
                        failed.push(report);
                    } else if let Some(body) = body {
                        let session = view.read(cx).summary().id;
                        cx.emit(NotificationPosted { session, body });
                    }
                }
                if let Some(mono) = self.roster.get_mut(id) {
                    mono.pending_reports.extend(failed);
                }
                self.save(cx);
            }
        }
        let Some(view) = self.roster.chats.get(id).cloned() else {
            return;
        };
        let busy = view.read(cx).is_busy();
        // A failed message waits for Retry or Discard; the messages behind it
        // still go out in order. A sendable message that isn't saved yet holds
        // the rest back, so nothing overtakes it.
        let Some(message) = self
            .roster
            .get(id)
            .and_then(|m| {
                m.outbox.iter().find(|message| {
                    message.error.is_none()
                        && (!busy
                            || !(message.internal || self.roster.retried.contains(&message.id)))
                })
            })
            .cloned()
            .filter(|m| self.roster.persisted_messages.contains(&m.id))
        else {
            return;
        };
        if view.update(cx, |v, cx| v.mono_dispatch(&message, cx)) && !busy {
            self.roster.retried.remove(&message.id);
            self.roster.inflight.insert(id.into(), message);
        }
    }
    fn chat_changed(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(view) = self.roster.chats.get(id) else {
            return;
        };
        let view = view.read(cx);
        let row_count = view.mono_rows(cx).len();
        let finished = !view.is_busy();
        let completion =
            (finished && self.roster.inflight.contains_key(id)).then(|| NotificationFinished {
                summary: view.summary().clone(),
                body: view.notification_reply_body(cx),
                habit: false,
                was_cancelled: view.notification_was_cancelled(),
            });
        cx.emit(NotificationChanged);
        if let Some(completion) = completion {
            cx.emit(completion);
        }
        if self.roster.active.as_deref() == Some(id) {
            if let Some(mono) = self.roster.get_mut(id) {
                mono.seen_rows = row_count;
            }
            self.refresh_changes_summary(cx);
        }
        if finished {
            if let Some(mut sent) = self.roster.inflight.remove(id) {
                // The reply is already in this chat's transcript; the queue
                // card only needs the reason the turn failed.
                let chat = self.roster.chats[id].read(cx);
                let (ok, status) = chat.external_status();
                let status = crate::conversation::mono_short_error(&status);
                // A turn that ran and only waits for room to save is done:
                // Retry would run its prompt again.
                if !ok && !chat.reply_kept_unsaved() && !status.starts_with("Stopped") {
                    if let Some(mono) = self.roster.get_mut(id) {
                        if let Some(queued) = mono.outbox.iter_mut().find(|m| m.id == sent.id) {
                            queued.error = Some(status);
                        } else {
                            sent.id = monocode_core::util::ids::new_id();
                            sent.error = Some(status);
                            mono.outbox.insert(0, sent);
                        }
                    }
                    self.save(cx);
                    self.configure_chat(id, cx);
                }
            }
            self.check_completions(cx);
            self.reload_files(id, cx);
        }
        self.dispatch(id, cx);
        if let Some(view) = self.roster.chats.get(id).cloned() {
            self.announce(Changed::Chat(view), cx);
        }
    }
    pub(crate) fn open(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.prefs.monos || self.roster.get(id).is_none() {
            return;
        }
        if self.roster.active.as_deref() != Some(id) {
            self.save_open_file(cx);
            self.pause_changes(cx);
            self.clear_review(cx);
            self.surfaces.overview.route = None;
            self.surfaces
                .overview
                .details
                .update(cx, |details, cx| details.reset(cx));
            self.surfaces
                .editor
                .retain_fields(|k| matches!(k, Field::File(_)));
            self.surfaces.editor.files = None;
            self.surfaces.overview.activity_turn = None;
            // Readers belong to the Mono they were opened in.
            self.forget_readers();
            self.surfaces.editor.memory_adding = false;
            self.surfaces.editor.memory_edit = None;
            self.surfaces.editor.section = None;
        }
        self.roster.active = Some(id.into());
        self.ensure_chat(id, cx);
        self.refresh_changes_summary(cx);
        self.reload_files(id, cx);
        cx.emit(TabOpened(id.into()));
        self.focus_active(window, cx);
        if let Some(view) = self.roster.chats.get(id) {
            let count = view.read(cx).mono_rows(cx).len();
            if let Some(mono) = self.roster.get_mut(id) {
                mono.seen_rows = count;
            }
        }
        self.save(cx);
    }
    pub(crate) fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.surfaces.editor.section.is_none()
            && let Some(chat) = self.chat()
        {
            window.focus(&chat.read(cx).input().focus_handle(cx), cx);
        } else {
            window.focus(&self.surfaces.editor.focus, cx);
        }
    }
    pub(crate) fn close(&mut self, cx: &mut Context<Self>) {
        self.save_open_file(cx);
        self.pause_changes(cx);
        self.clear_review(cx);
        self.surfaces.overview.route = None;
        self.hide_html(cx);
        if self.roster.active.take().is_some() {
            self.surfaces
                .overview
                .details
                .update(cx, |details, cx| details.reset(cx));
            self.surfaces.editor.section = None;
            self.surfaces.overlays.picker = None;
            self.save(cx);
        }
    }
    pub(crate) fn dismiss_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.surfaces.overlays.picker.take().is_some()
            || self.surfaces.overlays.menu.take().is_some()
        {
            cx.notify();
            return true;
        }
        if self.surfaces.editor.section.take().is_none() {
            return false;
        }
        self.save_open_file(cx);
        if let Some(chat) = self.chat() {
            window.focus(&chat.read(cx).input().focus_handle(cx), cx);
        }
        cx.notify();
        true
    }
    pub(crate) fn create(
        &mut self,
        projects: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.roster.data.create(projects).id.clone();
        self.save(cx);
        self.open(&id, window, cx);
        self.surfaces.editor.section = Some(SettingsSection::General);
        window.focus(&self.surfaces.editor.focus, cx);
        self.changed(cx);
    }
    pub(super) fn legacy_project(&self, id: &str) -> Option<String> {
        self.roster
            .get(id)
            .and_then(|mono| mono.legacy_project_hint().map(str::to_owned))
    }
    fn reload_files(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.roster.active.as_deref() != Some(id) {
            return;
        }
        self.surfaces.editor.file_load_revision += 1;
        let revision = self.surfaces.editor.file_load_revision;
        let Some(mono) = self.roster.get(id).cloned() else {
            return;
        };
        let root = self.root.clone();
        let id = id.to_string();
        let work = cx.background_executor().spawn(async move {
            let files = mono::load_files(&root, &mono)?;
            let habits = habits::load_for(&root, &mono.id, mono.legacy_project_hint())?;
            Ok::<_, String>((files, habits))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.roster.active.as_deref() == Some(&id)
                    && this.surfaces.editor.file_load_revision == revision
                {
                    match result {
                        Ok((files, habits)) => {
                            this.surfaces.editor.files = Some(files);
                            this.scheduler.habits = habits;
                        }
                        Err(error) => this.error = Some(error),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
    /// Every Mono, whichever project is open: hiding the ones that don't list
    /// it lost existing Monos. A new Mono still starts on `project`.
    pub(crate) fn rail(&mut self, project: Option<String>, cx: &mut Context<Self>) -> AnyElement {
        self.rail_impl(project, false, false, cx)
    }
    /// Original navigation lists every Mono, before the projects.
    pub(crate) fn project_navigation_rail(
        &mut self,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.rail_impl(None, true, compact, cx)
    }
    fn rail_impl(
        &mut self,
        project: Option<String>,
        original: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.prefs.monos {
            return div().into_any_element();
        }
        let roster = self.roster.data.monos.clone();
        self.surfaces.rail.ids = roster.iter().map(|m| m.id.clone()).collect();
        for mono in &roster {
            self.surfaces
                .rail
                .bounds
                .entry(mono.id.clone())
                .or_default();
        }
        let count = roster.len();
        let has = count > 0;
        if original && !has && compact {
            return div().into_any_element();
        }
        let add_project = project.clone();
        let heading = if original {
            div()
                .h(px(30.))
                .pl(px(10.))
                .pr_3()
                .pt_1()
                .pb(px(6.))
                .flex()
                .items_center()
                .gap_1()
                .when(compact, |d| d.px(px(14.)))
                .when(!compact, |d| {
                    d.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_1()
                            .text_size(px(12.))
                            .line_height(px(20.))
                            .text_color(content(0.5))
                            .child("Monos"),
                    )
                })
        } else {
            section_label("Monos")
        }
        .when(has, |d| {
            d.child(
                icon_button("new-mono", "New mono", "plus")
                    .debug_selector(|| "sidebar-mono-button".into())
                    .size(px(20.))
                    // Centred on the sidebar's trailing column, with the
                    // session filter and the navigation hints and counts.
                    .when(!original, |d| d.mr(px(-3.)))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.create(add_project.clone().into_iter().collect(), w, cx)
                    })),
            )
        });
        div()
            .when(!original, |d| d.px_2().pb_3())
            .when(original && !compact, |d| d.pb_2())
            .when(compact, |d| {
                d.w_full().flex().flex_col().items_center().gap(px(6.))
            })
            .when(!compact, |d| d.child(heading))
            .when(!has, |d| {
                d.child(
                    div()
                        .id("new-mono-row")
                        .debug_selector(|| "new-mono".into())
                        .role(Role::Button)
                        .aria_label("New mono")
                        .h(px(32.))
                        .when(original, |d| {
                            d.ml(px(6.)).mr_2().font_weight(gpui::FontWeight::MEDIUM)
                        })
                        .px_2()
                        .rounded_md()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(14.))
                        .text_color(content(0.5))
                        .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                        .child(icon("plus", 16.))
                        .child("New mono")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.create(project.clone().into_iter().collect(), w, cx)
                        })),
                )
            })
            .children(roster.into_iter().enumerate().map(|(index, mono)| {
                let active = self.roster.active.as_deref() == Some(&mono.id);
                let status = MonoStatus::of(self.roster.chats.get(&mono.id), cx);
                let state = status.id();
                let unread = self
                    .roster
                    .chats
                    .get(&mono.id)
                    .map(|v| {
                        v.read(cx)
                            .mono_rows(cx)
                            .iter()
                            .skip(mono.seen_rows)
                            .filter(|r| {
                                r.role == RowRole::Assistant && r.first && !r.text.trim().is_empty()
                            })
                            .count()
                    })
                    .unwrap_or(0);
                // An open Mono has already been seen. Activity belongs on the
                // mascot, rather than an idle dot at the end of every row.
                let unread = if active { 0 } else { unread };
                let label = if unread == 0 {
                    format!("{}, {state}", mono.label())
                } else {
                    format!(
                        "{}, {state}, {unread} new {}",
                        mono.label(),
                        if unread == 1 { "reply" } else { "replies" }
                    )
                };
                let id = mono.id.clone();
                let options = id.clone();
                let context = id.clone();
                let drag = id.clone();
                let slot = self.surfaces.rail.bounds[&id].clone();
                div()
                    .id(SharedString::from(format!("mono-rail-{id}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("mono-rail-{id}")
                    })
                    .group("mono-rail-row")
                    .role(Role::Button)
                    .aria_label(label)
                    .h(px(32.))
                    .when(original && !compact, |d| d.ml(px(6.)).mr_2())
                    .when(original && !compact && index + 1 < count, |d| d.mb_px())
                    .when(compact, |d| d.w(px(32.)))
                    .px_2()
                    .rounded_md()
                    .relative()
                    .flex()
                    .items_center()
                    .gap_2()
                    .opacity(if active { 1. } else { 0.65 })
                    .when(active, |d| d.bg(content(0.1)))
                    .hover(|s| s.bg(content(0.08)).opacity(1.))
                    .child(
                        div()
                            .size(px(16.))
                            .relative()
                            .flex_shrink_0()
                            .child(avatar::avatar(&mono.mascot, mono.color, state, 16., true))
                            .when(original, |d| {
                                d.child(
                                    div()
                                        .absolute()
                                        .right(px(-2.))
                                        .top(px(-2.))
                                        .size(px(6.))
                                        .rounded_full()
                                        .border_1()
                                        .border_color(crate::theme::background_base())
                                        .bg(status.fill(mono.color)),
                                )
                            }),
                    )
                    .when(!compact, |d| {
                        d.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .when(unread > 0, |d| d.pr(px(24.)))
                                .group_hover("mono-rail-row", |s| s.pr(px(24.)))
                                .text_size(px(14.))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .child(mono.label()),
                        )
                    })
                    .when(unread > 0 && !compact, |d| {
                        d.child(
                            div()
                                .absolute()
                                .right_1()
                                .top(px(4.))
                                .size(px(24.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .group_hover("mono-rail-row", |s| s.invisible())
                                .child(
                                    div()
                                        .debug_selector({
                                            let id = mono.id.clone();
                                            move || format!("mono-rail-unread-{id}")
                                        })
                                        .when(!original, |d| d.size(px(6.)))
                                        .when(original, |d| {
                                            d.h(px(16.))
                                                .min_w(px(16.))
                                                .px_1()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(10.))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(rgb(0xffffff))
                                                .child(if unread > 99 {
                                                    "99+".into()
                                                } else {
                                                    unread.to_string()
                                                })
                                        })
                                        .rounded_full()
                                        .bg(accent_color()),
                                ),
                        )
                    })
                    .when(!compact, |d| {
                        d.child(
                            div()
                                .absolute()
                                .right_1()
                                .top(px(4.))
                                .invisible()
                                .group_hover("mono-rail-row", |s| s.visible())
                                .child(
                                    icon_button("mono-options", "Mono options", "more-horizontal")
                                        .debug_selector({
                                            let id = mono.id.clone();
                                            move || format!("mono-rail-options-{id}")
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            cx.stop_propagation();
                                            this.open_options(&options, None, w, cx);
                                        })),
                                ),
                        )
                    })
                    .child(slot.probe())
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if std::mem::take(&mut this.surfaces.rail.skip_click) {
                            return;
                        }
                        this.open(&id, w, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, w, cx| {
                            this.open_options(&context, Some(event.position), w, cx)
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, _| {
                            this.surfaces.rail.skip_click = false;
                            this.surfaces.rail.drag = Some((drag.clone(), event.position, None));
                        }),
                    )
            }))
            // The rail section owns its menu and background dialog; the Mono
            // view paints them instead while it is open.
            .when(self.current().is_none(), |d| {
                d.children(self.options_surface(cx))
                    .children(self.background_modal())
            })
            .into_any_element()
    }
    pub(crate) fn title_tab(&self, id: &str, width: f32, cx: &Context<Self>) -> Option<AnyElement> {
        self.roster.get(id).map(|mono| {
            let id = mono.id.clone();
            let close = id.clone();
            let active = self.roster.active.as_deref() == Some(&id);
            let selector = format!("mono-title-tab-{id}");
            let group: SharedString = selector.clone().into();
            div()
                .id(SharedString::from(format!("mono-title-{id}")))
                .debug_selector(move || selector.clone())
                .role(Role::Tab)
                .aria_label(mono.label())
                .aria_selected(active)
                .h(px(TITLE_BAR_HEIGHT))
                .w(px(width))
                .flex_shrink_0()
                .relative()
                .flex()
                .items_center()
                .group(group.clone())
                .child(
                    title_tab_plate(active, false)
                        .w_full()
                        .min_w_0()
                        .pr_7()
                        .gap(px(crate::tab_tile::TAB_TILE_GAP))
                        .group_hover(group.clone(), move |s| {
                            s.opacity(1.).bg(title_tab_fill(active, true))
                        })
                        .child(crate::tab_tile::mark_tile(
                            &crate::tab_tile::TAB_TILE,
                            crate::tab_tile::Face::Neutral,
                            avatar::avatar(&mono.mascot, mono.color, "idle", 14., true),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h(px(20.))
                                .text_size(px(TITLE_TAB_TEXT_SIZE))
                                .text_color(content(if active { 1. } else { 0.5 }))
                                .group_hover(group.clone(), |s| s.text_color(content(1.)))
                                .child(crate::tab_label::tab_label(mono.label())),
                        ),
                )
                .child(
                    div()
                        .id("close-mono-tab")
                        .debug_selector(|| "close-mono-tab-button".into())
                        .role(Role::Button)
                        .aria_label("Close Mono tab")
                        .absolute()
                        .right_1()
                        .top(px(10.))
                        .size(px(20.))
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_center()
                        .opacity(0.)
                        .group_hover(group, |s| s.opacity(1.))
                        .hover(|s| s.bg(content(0.1)))
                        .child(icon("close", 12.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            let owner = this.owner.clone();
                            let close = close.clone();
                            window.defer(cx, move |window, cx| {
                                let _ = owner.update(cx, |shell, cx| {
                                    shell.close_mono_tab(&close, window, cx)
                                });
                            });
                        })),
                )
                .on_mouse_up(
                    MouseButton::Middle,
                    cx.listener({
                        let id = id.clone();
                        move |this, _, window, cx| {
                            cx.stop_propagation();
                            let owner = this.owner.clone();
                            let id = id.clone();
                            window.defer(cx, move |window, cx| {
                                let _ = owner
                                    .update(cx, |shell, cx| shell.close_mono_tab(&id, window, cx));
                            });
                        }
                    }),
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    let owner = this.owner.clone();
                    let id = id.clone();
                    w.defer(cx, move |w, cx| {
                        let _ = owner.update(cx, |shell, cx| shell.click_mono_tab(&id, w, cx));
                    });
                }))
                .into_any_element()
        })
    }
}
impl gpui::Render for Monos {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.hide_html(cx);
        let Some(mono) = self.current().cloned() else {
            return div().into_any_element();
        };
        let bg = self
            .surfaces
            .backgrounds
            .entry(mono.id.clone())
            .or_insert_with(|| cx.new(|_| crate::project_background::ProjectBackground::default()))
            .clone();
        let empty = self
            .chat()
            .is_none_or(|v| !v.read(cx).summary().has_messages);
        bg.update(cx, |bg, cx| {
            bg.configure(mono.background.clone(), empty, None, cx)
        });
        div()
            .size_full()
            .min_w_0()
            .flex()
            .relative()
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && this.surfaces.editor.section.is_some()
                    && this.surfaces.overlays.picker.is_none()
                    && this.surfaces.overlays.menu.is_none()
                {
                    this.save_open_file(cx);
                    this.surfaces.editor.section = None;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .capture_any_mouse_down(|_, window, _| {
                #[cfg(target_os = "macos")]
                crate::appkit::focus_content(window);
                #[cfg(not(target_os = "macos"))]
                let _ = window;
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .relative()
                    .child(bg)
                    .children(
                        self.attention_views(&mono.id, cx)
                            .into_iter()
                            .map(|view| view.update(cx, |v, cx| v.mono_attention(window, cx))),
                    )
                    .map(|d| {
                        if self.floating_shows(&mono.id, cx) {
                            d.child(self.floating_placeholder(&mono, cx))
                        } else if let Some(chat) = self.chat() {
                            d.child(div().flex_1().min_h_0().child(chat))
                        } else {
                            d
                        }
                    })
                    .when(!self.surfaces.overview.original_chrome, |d| {
                        d.child(self.topbar(&mono, cx))
                    }),
            )
            .children(self.settings_modal(&mono, window, cx))
            .children(self.picker_surface(cx))
            .children(self.options_surface(cx))
            .children(self.background_modal())
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, _| {
                if let Some((_, start, over)) = &mut this.surfaces.rail.drag
                    && (event.position - *start).magnitude() > 5.
                {
                    this.surfaces.rail.skip_click = true;
                    *over = this.surfaces.rail.bounds.iter().find_map(|(id, s)| {
                        s.get()
                            .filter(|b| b.contains(&event.position))
                            .map(|_| id.clone())
                    });
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_reorder(cx);
                }),
            )
            .into_any_element()
    }
}
