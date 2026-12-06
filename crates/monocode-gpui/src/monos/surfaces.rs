use super::{
    changes::ProjectChanges,
    dashboard,
    filters::Filters,
    html::Html,
    overview::Overview,
    panels::{Field, OpenPicker, OverviewTab, Route, SettingsSection},
    work,
};
use crate::{
    input::Input,
    popover::{Anchor, Menu},
    ui::AnchorSlot,
};
use gpui::{Context, Entity, EntityId, FocusHandle, Pixels, Point, Subscription, Task};
use monocode_core::mono::files::AgentFiles;
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

/// How many readers of each kind stay cached; only one is on screen at a time.
pub(super) const MAX_READERS: usize = 8;

/// An open reader with the document incarnation and body it was built from.
pub(super) struct Reader<T> {
    pub(super) created_at: u64,
    pub(super) body: String,
    pub(super) view: Entity<T>,
}

pub(super) type Readers<T> = HashMap<String, Reader<T>>;

/// The step list of the Activity tab: its Mono, chat entity, turn offset, a
/// fingerprint of the rows it shows, and the view drawing them.
pub(super) struct Activity {
    pub(super) mono: String,
    pub(super) chat: EntityId,
    pub(super) turn: isize,
    pub(super) key: u64,
    pub(super) view: Entity<crate::transcript::TranscriptView>,
}

/// Overview panel, route stack, activity timeline, review pane and contribution graph state.
pub(super) struct OverviewState {
    pub(super) details: Entity<Overview>,
    pub(super) original_chrome: bool,
    pub(super) tab: OverviewTab,
    pub(super) previous: OverviewTab,
    /// When the Overview tab last appeared for a Mono, so its graph draws in.
    pub(super) dashboard_shown: Option<(String, Instant)>,
    /// Each Mono's contributions as last loaded, and those loading now.
    pub(super) contributions: HashMap<String, dashboard::Loaded>,
    pub(super) contributions_loading: HashSet<String>,
    pub(super) reveal: Option<crate::project_tabs::TabReveal<OverviewTab>>,
    pub(super) route: Option<Route>,
    pub(super) review: Option<Entity<crate::review::ReviewPane>>,
    pub(super) activity: Option<Activity>,
    /// The turn the Activity tab shows, counted from the newest loaded page:
    /// older pages loading above it don't move it.
    pub(super) activity_turn: Option<isize>,
}

/// Mono settings modal, file editor and memory editor state.
pub(super) struct EditorState {
    pub(super) section: Option<SettingsSection>,
    pub(super) focus: FocusHandle,
    pub(super) fields: HashMap<Field, Entity<Input>>,
    /// Saves a name once typing pauses.
    pub(super) renaming: Option<Task<()>>,
    pub(super) memory_edit: Option<String>,
    pub(super) memory_adding: bool,
    pub(super) memory_pending: HashSet<Field>,
    pub(super) field_blurs: HashSet<EntityId>,
    /// What each field's events drive, dropped with the field.
    field_observations: HashMap<EntityId, Vec<Subscription>>,
    pub(super) file_versions: HashMap<String, (String, String)>,
    pub(super) saving_files: HashSet<String>,
    pub(super) file_load_revision: u64,
    pub(super) files: Option<AgentFiles>,
}

impl EditorState {
    pub(super) fn observe_field(&mut self, field: &Entity<Input>, subscription: Subscription) {
        self.field_observations
            .entry(field.entity_id())
            .or_default()
            .push(subscription);
    }

    /// Keeps the fields `keep` accepts; the others go with their subscriptions.
    pub(super) fn retain_fields(&mut self, mut keep: impl FnMut(&Field) -> bool) {
        self.fields.retain(|key, _| keep(key));
        let live: HashSet<EntityId> = self.fields.values().map(Entity::entity_id).collect();
        self.field_blurs.retain(|id| live.contains(id));
        self.field_observations.retain(|id, _| live.contains(id));
    }

    #[cfg(test)]
    pub(super) fn field_observation_count(&self) -> usize {
        self.field_observations.values().map(Vec::len).sum()
    }
}

/// Document view caches (markdown, legacy HTML and native visuals) and work metadata cache.
pub(super) struct DocumentsState {
    pub(super) work: work::Cache,
    /// Open readers, each with the body it was built from. A reader is only
    /// rebuilt when its own body or creation time changes, so background
    /// refreshes of a Mono's work keep its selection, scroll position and focus.
    pub(super) markdown: Readers<crate::transcript::TranscriptView>,
    pub(super) html: Readers<Html>,
    /// Native visuals the Mono published in its chat, opened as documents.
    pub(super) visuals: crate::visuals::pool::VisualPool<String>,
    /// Incarnation (`created_at`, `body`) for cached visual documents.
    pub(super) visual_meta: HashMap<String, (u64, String)>,
}

/// Popovers, context menus, background dialog and anchor slots.
pub(super) struct OverlaysState {
    pub(super) notice_region: AnchorSlot,
    pub(super) picker: Option<OpenPicker>,
    pub(super) settings_anchor: AnchorSlot,
    pub(super) model_anchor: AnchorSlot,
    pub(super) subsession_model_anchor: AnchorSlot,
    pub(super) subsession_effort_anchor: AnchorSlot,
    pub(super) projects_anchor: AnchorSlot,
    pub(super) access_anchor: AnchorSlot,
    pub(super) menu: Option<(String, Entity<Menu>, Vec<Subscription>)>,
    pub(super) menu_anchor: Anchor,
    /// The open background dialog, centred in the window it opened in.
    pub(super) background: Option<(
        Entity<crate::project_settings::BackgroundDialog>,
        Subscription,
        Point<Pixels>,
    )>,
    pub(super) session_filter_anchor: AnchorSlot,
}

/// Rail order, bounds and drag-reorder state.
#[derive(Default)]
pub(super) struct RailState {
    pub(super) ids: Vec<String>,
    pub(super) drag: Option<(String, Point<Pixels>, Option<String>)>,
    pub(super) bounds: HashMap<String, AnchorSlot>,
    pub(super) skip_click: bool,
}

/// UI surfaces owned by Monos: overview, settings/files editor, documents, overlays,
/// project changes, rail and backgrounds.
pub(super) struct State {
    pub(super) overview: OverviewState,
    pub(super) editor: EditorState,
    pub(super) docs: DocumentsState,
    pub(super) overlays: OverlaysState,
    pub(super) rail: RailState,
    pub(super) project_changes: ProjectChanges,
    pub(super) backgrounds: HashMap<String, Entity<crate::project_background::ProjectBackground>>,
    pub(super) session_filters: Filters,
}

impl State {
    pub(super) fn new(
        details: Entity<Overview>,
        notice_region: AnchorSlot,
        session_filters: Filters,
        cx: &mut Context<super::Monos>,
    ) -> Self {
        Self {
            overview: OverviewState {
                details,
                original_chrome: false,
                tab: OverviewTab::Overview,
                previous: OverviewTab::Overview,
                dashboard_shown: None,
                contributions: HashMap::new(),
                contributions_loading: HashSet::new(),
                reveal: None,
                route: None,
                review: None,
                activity: None,
                activity_turn: None,
            },
            editor: EditorState {
                section: None,
                focus: cx.focus_handle(),
                fields: HashMap::new(),
                renaming: None,
                memory_edit: None,
                memory_adding: false,
                memory_pending: HashSet::new(),
                field_blurs: HashSet::new(),
                field_observations: HashMap::new(),
                file_versions: HashMap::new(),
                saving_files: HashSet::new(),
                file_load_revision: 0,
                files: None,
            },
            docs: DocumentsState {
                work: work::Cache::default(),
                markdown: HashMap::new(),
                html: HashMap::new(),
                visuals: crate::visuals::pool::VisualPool::new(crate::visuals::pool::RETAINED),
                visual_meta: HashMap::new(),
            },
            overlays: OverlaysState {
                notice_region,
                picker: None,
                settings_anchor: AnchorSlot::default(),
                model_anchor: AnchorSlot::default(),
                subsession_model_anchor: AnchorSlot::default(),
                subsession_effort_anchor: AnchorSlot::default(),
                projects_anchor: AnchorSlot::default(),
                access_anchor: AnchorSlot::default(),
                menu: None,
                menu_anchor: Anchor::Point(Point::default()),
                background: None,
                session_filter_anchor: AnchorSlot::default(),
            },
            rail: RailState::default(),
            project_changes: ProjectChanges::default(),
            backgrounds: HashMap::new(),
            session_filters,
        }
    }

    pub(super) fn forget_mono(&mut self, id: &str) {
        self.overview.contributions.remove(id);
        self.overview.contributions_loading.remove(id);
        self.docs.work.forget(id);
        self.project_changes.forget(id);
        self.backgrounds.remove(id);
        self.rail.bounds.remove(id);
    }
}
