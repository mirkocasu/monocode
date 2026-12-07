//! Inbox: the provider rail and work-item detail surface, backed by the native
//! adapters and the desktop app's existing credential files.
mod actions;
mod avatar;
mod connections;
mod detail;
mod diff;
mod document;
mod extras;
mod list;
mod ui;
pub(crate) use avatar::image as avatar_image;
pub(crate) use ui::provider_icon;

/// A provider's 14px mark for compact menus such as the composer's `#` picker.
pub(crate) fn provider_mark(provider: monocode_core::inbox::Provider) -> gpui::Svg {
    ui::provider_mark(provider)
}

use crate::inbox_service::InboxService;
use crate::ui::{AnchorSlot, Feedback};
use crate::{
    diff_view::{DiffEvent, DiffView},
    input::{self, Input},
    schedule::{self, Next, Rule},
    store::{Database, locked},
    theme::*,
};
use detail::Tab;
use gpui::{
    App, AppContext, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyBinding,
    ListAlignment, ListState, MouseButton, Role, Subscription, Window, div, prelude::*, px,
};
use list::poll_due;
use monocode_core::inbox::{Item, Service, Snapshot, ViewState};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use ui::error;

gpui::actions!(inbox, [Dismiss]);

/// Ask the shell to show a work-item link in the Inbox.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = inbox_link, no_json)]
pub(crate) struct OpenWorkLink(pub String);

/// A click on a link to a work item: the Inbox shows it when this window has
/// one, otherwise (or with Cmd) the browser does.
pub(crate) fn follow_link(url: &str, event: &ClickEvent, window: &mut Window, cx: &mut App) {
    if event.modifiers().secondary() || !open_in_inbox(url, window, cx) {
        cx.open_url(url);
    }
}

/// Hand `url` to this window's shell. False when the window has no inbox to
/// show it in, such as a window that is not the main one.
pub(crate) fn open_in_inbox(url: &str, window: &mut Window, cx: &mut App) -> bool {
    let action = OpenWorkLink(url.into());
    if !window.is_action_available(&action, cx) {
        return false;
    }
    window.dispatch_action(Box::new(action), cx);
    true
}

/// For code that has no window in hand: the first window with an inbox shows
/// the link once the current update has finished, or the browser does.
pub(crate) fn open_link_later(url: &str, cx: &mut App) {
    let url = url.to_owned();
    cx.defer(move |cx| {
        let mut windows = cx.windows();
        if let Some(active) = cx.active_window() {
            windows.retain(|window| *window != active);
            windows.insert(0, active);
        }
        let shown = windows.into_iter().any(|window| {
            window
                .update(cx, |_, window, cx| open_in_inbox(&url, window, cx))
                .unwrap_or(false)
        });
        if !shown {
            cx.open_url(&url);
        }
    });
}

/// Escape steps back one level: the connection dialog, a confirmation, open
/// menus, then the Inbox itself.
pub(crate) fn bind(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", Dismiss, Some("Inbox"))]);
}

/// How long a change to the view state waits, so a run of them is one write.
const SAVE_DELAY: Duration = Duration::from_millis(400);

/// Whether the Inbox has ever been fed by a provider, so it is worth polling
/// before anyone opens it.
pub(crate) fn used_before(store: &Database) -> bool {
    locked(store).is_ok_and(|db| ViewState::load(&db).seen.seeded)
}

/// The latest Inbox rows, for the composer's `#` picker.
pub(crate) struct Catalog {
    pub items: std::sync::Arc<Vec<Item>>,
    pub at: Instant,
}
impl gpui::Global for Catalog {}

pub(crate) enum Event {
    Close,
    /// How many items are unread changed; the shell marks the Inbox with it.
    UnreadChanged,
    OpenSession(i64),
    StartSession {
        item: Box<Item>,
        prompt: String,
    },
}

#[derive(Default, Clone, Copy)]
struct PreloadEdits {
    source: bool,
    filters: bool,
    list_width: bool,
}

#[derive(Default)]
struct SaveState {
    loaded: bool,
    dirty: bool,
    edited: PreloadEdits,
    timer: Option<gpui::Task<()>>,
    in_flight: Option<async_channel::Receiver<()>>,
}

/// Applies edits made before the stored view state finished loading onto the
/// loaded state so neither side clobbers the other.
fn merge_loaded_state(
    mut loaded: ViewState,
    current: &ViewState,
    edited: PreloadEdits,
    projects: &[PathBuf],
    cwd: &Path,
) -> ViewState {
    if edited.source {
        loaded.source = current.source;
    }
    if edited.filters {
        loaded.filters = current.filters.clone();
        loaded.hidden_linear_teams = current.hidden_linear_teams.clone();
        loaded.hidden_jira_projects = current.hidden_jira_projects.clone();
    } else {
        loaded.scope_to(projects, cwd);
    }
    if edited.list_width {
        loaded.list_width = current.list_width;
    }
    loaded.fetch_limit = loaded.fetch_limit.max(current.fetch_limit);
    loaded.seen.seeded |= current.seen.seeded;
    loaded.seen.pruned_through = loaded.seen.pruned_through.max(current.seen.pruned_through);
    for (key, &at) in &current.seen.items {
        let entry = loaded.seen.items.entry(key.clone()).or_default();
        *entry = (*entry).max(at);
    }
    loaded
}

pub(crate) struct Inbox {
    store: Database,
    service: Service,
    connections_service: Entity<InboxService>,
    projects: Vec<PathBuf>,
    appearances: Entity<crate::appearances::Appearances>,
    sessions_error: Option<String>,
    focus: FocusHandle,
    active: bool,
    list: list::State,
    detail: detail::State,
    extras: extras::State,
    actions: actions::State,
    connections: connections::State,
    save: SaveState,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Event> for Inbox {}
impl Focusable for Inbox {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Inbox {
    pub(crate) fn new(
        store: Database,
        connections: Entity<InboxService>,
        mut projects: Vec<PathBuf>,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let poll = crate::outside::live(cx);
        if !projects.contains(&cwd) {
            projects.push(cwd.clone());
        }
        let data_dir = store
            .data_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cwd.clone());
        let mut state = ViewState::default();
        state.scope_to(&projects, &cwd);
        let load_store = store.clone();
        let loaded_state = cx.background_executor().spawn(async move {
            load_store
                .read(|db| Ok(ViewState::load(db)))
                .unwrap_or_default()
        });
        cx.spawn(async move |this, cx| {
            let loaded = loaded_state.await;
            let _ = this.update(cx, |this, cx| {
                this.save.loaded = true;
                let edited = std::mem::take(&mut this.save.edited);
                this.list.state = merge_loaded_state(
                    loaded,
                    &this.list.state,
                    edited,
                    &this.projects,
                    &this.service.cwd,
                );
                this.recount_unread(cx);
                if this.save.dirty {
                    this.save(cx);
                }
                if std::mem::take(&mut this.list.refresh_queued) {
                    this.refresh(cx);
                } else if poll {
                    this.refresh_on_open(cx);
                }
                cx.notify();
            });
        })
        .detach();
        let search = cx.new(|cx| Input::field("Filter inbox", "Filter inbox", content(0.4), cx));
        let comment = cx.new(|cx| {
            let input = Input::textarea(cx).label("Comment").rows(40., 144.);
            let placeholder = match input.submit_hint(cx) {
                Some(keys) => format!("Leave a comment ({keys})"),
                None => "Leave a comment".into(),
            };
            input.placeholder(placeholder)
        });
        let connect_url = cx.new(|cx| Input::field("Instance URL", "https://", content(0.4), cx));
        let connect_email = cx.new(|cx| Input::field("Email", "you@example.com", content(0.4), cx));
        let connect_token =
            cx.new(|cx| Input::field("API token", "Personal access token", content(0.4), cx));
        let diff_view = cx.new(DiffView::new);
        let appearances = crate::appearances::Appearances::global(cx);
        let subscriptions = vec![
            cx.observe(&appearances, |_, _, cx| cx.notify()),
            // Wait for any active background write, then flush dirty state so
            // quitting never drops read marks or reorders writes.
            cx.on_app_quit(|this, cx| {
                this.save.timer.take();
                let in_flight = this.save.in_flight.take();
                let pending = this.save.dirty.then(|| {
                    this.save.dirty = false;
                    (
                        this.save.loaded,
                        this.save.edited,
                        this.projects.clone(),
                        this.service.cwd.clone(),
                        this.list.state.clone(),
                        this.store.clone(),
                    )
                });
                let bg = cx.background_executor().clone();
                async move {
                    if let Some(in_flight) = in_flight {
                        let _ = in_flight.recv().await;
                    }
                    if let Some((loaded, edited, projects, cwd, state, store)) = pending {
                        store.flush_writes().await;
                        bg.spawn(async move {
                            let _ = locked(&store).and_then(|db| {
                                let state = if loaded {
                                    state
                                } else {
                                    merge_loaded_state(
                                        ViewState::load(&db),
                                        &state,
                                        edited,
                                        &projects,
                                        &cwd,
                                    )
                                };
                                state.save(&db)
                            });
                        })
                        .await;
                    }
                }
            }),
            cx.subscribe(&search, |_, _, _: &input::Changed, cx| cx.notify()),
            cx.subscribe(&comment, |this, _, _: &input::Changed, cx| {
                let count = this.detail.summary_scroll.item_count();
                this.detail
                    .summary_scroll
                    .remeasure_items(count.saturating_sub(1)..count);
                cx.notify();
            }),
            cx.subscribe(&comment, |this, _, _: &input::Submitted, cx| {
                this.post_comment(cx)
            }),
            cx.subscribe_in(
                &diff_view,
                window,
                |this, _, event: &DiffEvent, window, cx| {
                    if let DiffEvent::Comment(text) = event {
                        this.actions
                            .comment
                            .update(cx, |input, cx| input.set_text(text.clone(), cx));
                        this.detail.tab = Tab::Summary;
                        this.detail.summary_scroll.scroll_to_end();
                        window.focus(&this.actions.comment.focus_handle(cx), cx);
                        cx.notify();
                    }
                },
            ),
        ];
        if poll {
            schedule::every(
                cx,
                Duration::from_secs(30),
                Rule::Always,
                |this: &mut Self, tick, cx| {
                    let Some(due) = poll_due(
                        tick.visibility,
                        this.active,
                        this.list.last_refresh.elapsed(),
                    ) else {
                        return Next::Idle;
                    };
                    if due.list {
                        this.refresh(cx);
                        if this.active
                            && this.list.selected.is_some()
                            && !this.detail.loading
                            && !this.actions.posting
                            && !this.actions.acting
                        {
                            this.load_detail(false, cx);
                        }
                    }
                    if due.checks
                        && this.list.selected.is_some()
                        && this.detail.tab == Tab::Checks
                        && !this.extras.loading
                        && !this.actions.posting
                        && !this.actions.acting
                    {
                        this.refresh_checks(cx);
                    }
                    Next::Every
                },
            );
        }
        Self {
            service: Service {
                data_dir,
                cwd: cwd.clone(),
            },
            connections_service: connections,
            store,
            projects,
            appearances,
            sessions_error: None,
            focus: cx.focus_handle(),
            active: false,
            list: list::State {
                state,
                snapshot: Snapshot::default(),
                authors: vec![],
                unread: 0,
                item_index: HashMap::new(),
                rows: Vec::new(),
                linked: vec![],
                search,
                selected: None,
                pinned: None,
                auto_selected: false,
                back: vec![],
                link_notice: None,
                link_request: 0,
                loading: false,
                error: None,
                filters_open: false,
                filter_anchor: AnchorSlot::default(),
                resize_start: None,
                refresh_queued: false,
                last_refresh: Instant::now(),
                fetched: None,
            },
            detail: detail::State {
                tab: Tab::Summary,
                details: None,
                thread: None,
                generation: 0,
                loading: false,
                stale: true,
                error: None,
                thread_error: None,
                copied_link: Feedback::single(),
                document: None,
                documents: HashMap::new(),
                summary_scroll: ListState::new(0, ListAlignment::Top, px(200.)),
                summary_width: Default::default(),
                activity: vec![],
                activity_revision: 0,
                summary_rows: Default::default(),
                expanded_comments: Default::default(),
            },
            extras: extras::State {
                request: 0,
                loading: false,
                error: None,
                diff_truncated: None,
                diff_view,
                checks: None,
            },
            actions: actions::State {
                comment,
                posting: false,
                post_error: None,
                reply: None,
                acting: false,
                merge_action: "merge".into(),
                start_project: cwd,
                project_picker: false,
                project_anchor: AnchorSlot::default(),
                action_menu: false,
                action_anchor: AnchorSlot::default(),
                pr_action_anchors: std::array::from_fn(|_| AnchorSlot::default()),
                error: None,
                notice: None,
                confirm_action: None,
            },
            connections: connections::State {
                menu_open: false,
                anchor: AnchorSlot::default(),
                provider: None,
                url: connect_url,
                email: connect_email,
                token: connect_token,
                connecting: false,
                error: None,
            },
            save: SaveState::default(),
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn set_context(
        &mut self,
        mut projects: Vec<PathBuf>,
        cwd: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if !projects.contains(&cwd) {
            projects.push(cwd.clone());
        }
        if self.projects != projects || self.service.cwd != cwd {
            self.cancel_link();
            let switched = self.service.cwd != cwd;
            if switched {
                self.list.state.scope_to(&projects, &cwd);
                self.save(cx);
            }
            self.projects = projects;
            self.service.cwd = cwd.clone();
            self.actions.start_project = cwd;
            if switched {
                let visible = self.visible_indices(cx);
                if self
                    .list
                    .selected
                    .as_ref()
                    .is_some_and(|key| !visible.iter().any(|&ix| &self.list.rows[ix].key == key))
                {
                    self.deselect(cx);
                    if self.active
                        && let Some(key) = self.first_visible_key(cx)
                    {
                        self.auto_select(key, cx);
                    }
                }
            }
            self.refresh(cx);
        }
    }

    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            if let Some(item) = self.item() {
                self.mark_seen(&item, cx);
            } else if let Some(key) = self.first_visible_key(cx) {
                self.auto_select(key, cx);
            }
        }
        cx.notify();
    }

    /// Writes the view state a moment later, off the UI thread: it changes on
    /// every selection, and a write waits for the store, which workers share.
    fn save(&mut self, cx: &mut Context<Self>) {
        self.save.dirty = true;
        if !self.save.loaded || self.save.timer.is_some() || self.save.in_flight.is_some() {
            return;
        }
        self.save.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.save.timer = None;
                if this.save.dirty && this.save.in_flight.is_none() {
                    this.flush_save(cx);
                }
            });
        }));
    }

    fn flush_save(&mut self, cx: &mut Context<Self>) {
        self.save.dirty = false;
        let state = self.list.state.clone();
        let (done_tx, done_rx) = async_channel::bounded(1);
        self.save.in_flight = Some(done_rx);
        let write = self.store.write(cx, move |db| state.save(db));
        cx.spawn(async move |this, cx| {
            let result = write.await;
            drop(done_tx);
            let _ = this.update(cx, |this, cx| {
                this.save.in_flight = None;
                if let Err(error) = result {
                    this.list.error = Some(error);
                    cx.notify();
                }
                if this.save.dirty {
                    this.save(cx);
                }
            });
        })
        .detach();
    }
}

impl gpui::Render for Inbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = self.list_view(cx);
        let detail = self.detail_view(window, cx);
        div()
            .id("inbox-view")
            .role(Role::Group)
            .aria_label("Inbox")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .key_context("Inbox")
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
                if this.connections.provider.is_some() && !this.connections.connecting {
                    this.connections.provider = None;
                } else if this.actions.confirm_action.is_some() && !this.actions.acting {
                    this.actions.confirm_action = None;
                } else if this.list.filters_open
                    || this.connections.menu_open
                    || this.actions.project_picker
                    || this.actions.action_menu
                {
                    this.list.filters_open = false;
                    this.connections.menu_open = false;
                    this.actions.project_picker = false;
                    this.actions.action_menu = false;
                } else {
                    cx.emit(Event::Close);
                }
                cx.notify();
            }))
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    if let Some((start, width)) = this.list.resize_start {
                        let max = (f32::from(window.viewport_size().width) * 0.5).clamp(240., 420.);
                        this.list.state.list_width =
                            (width + f32::from(event.position.x) - start).clamp(240., max);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.list.resize_start.take().is_some() {
                        if !this.save.loaded {
                            this.save.edited.list_width = true;
                        }
                        this.save(cx);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.list.resize_start.take().is_some() {
                        if !this.save.loaded {
                            this.save.edited.list_width = true;
                        }
                        this.save(cx);
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .child(list)
                    .child(div().flex_1().min_w_0().min_h_0().child(detail)),
            )
            .when_some(self.list.error.clone(), |d, text| d.child(error(text)))
            .when_some(self.sessions_error.clone(), |d, text| d.child(error(text)))
            .when(self.list.filters_open, |d| {
                d.child(self.filters_menu(window, cx))
            })
            .when(self.connections.menu_open, |d| {
                d.child(self.connection_menu(cx))
            })
            .when(self.actions.project_picker, |d| {
                d.child(self.project_menu(cx))
            })
            .when(self.actions.action_menu, |d| {
                d.child(self.action_menu_view(cx))
            })
            .when(self.connections.provider.is_some(), |d| {
                d.child(crate::modal::window_overlay(
                    window,
                    self.connection_dialog(cx),
                ))
            })
            .when(self.actions.confirm_action.is_some(), |d| {
                d.child(self.action_confirmation(cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::detail::{Linked, ParsedThread, Tab, body_key};
    use super::list::{PollDue, fallback_source, merge, open_refresh_due, poll_due};
    use super::*;
    use crate::schedule::Visibility;
    use gpui::{TestAppContext, WindowHandle};
    use monocode_core::{
        inbox::{self as model, Check, Checks, Details, Provider, Status, Thread},
        session_groups::WorkItem,
    };
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn a_hidden_app_does_not_poll_the_inbox_view() {
        let waited = Duration::from_secs(400);
        assert_eq!(poll_due(Visibility::Hidden, true, waited), None);
        assert_eq!(
            poll_due(Visibility::Inactive, true, Duration::from_secs(60)),
            Some(PollDue {
                list: false,
                checks: true,
            }),
            "between 120s list refreshes, only active Checks tab polling runs"
        );
        assert_eq!(
            poll_due(Visibility::Active, true, Duration::from_secs(120)),
            Some(PollDue {
                list: true,
                checks: true,
            })
        );
        let closed = poll_due(Visibility::Active, false, Duration::from_secs(200));
        assert_eq!(
            closed,
            Some(PollDue {
                list: false,
                checks: false,
            }),
            "a closed Inbox refreshes every five minutes"
        );
    }

    #[test]
    fn a_partial_failure_names_the_repositories_and_keeps_stale_rows_including_azure_boards() {
        let failure = |repo: &str, kind: &str, error: &str| model::PartialFailure {
            repo: repo.into(),
            kind: kind.into(),
            error: error.into(),
        };
        assert_eq!(
            ui::partial_summary(
                "GitHub",
                &[failure("acme/up", "issue", "issues are disabled")]
            ),
            "Couldn't load GitHub items from acme/up: issues are disabled"
        );
        let many = ["a/1", "a/2", "a/3", "a/4", "a/5"]
            .map(|repo| failure(repo, "issue", "rate limited"))
            .to_vec();
        assert_eq!(
            ui::partial_summary("GitHub", &many),
            "Couldn't load GitHub items from a/1, a/2, a/3 and 2 more: rate limited"
        );

        let mut gh_failed = item("github", 1, "2026-01-01T00:00:00Z");
        gh_failed.kind = "issue".into();
        gh_failed.repo = "acme/up".into();
        let mut gh_fresh = item("github", 2, "2026-01-02T00:00:00Z");
        gh_fresh.kind = "pr".into();
        gh_fresh.repo = "acme/app".into();
        let mut ado_board = item("azuredevops", 10, "2026-01-01T00:00:00Z");
        ado_board.kind = "issue".into();
        ado_board.repo = "Team".into();
        let previous = Snapshot {
            items: vec![gh_failed.clone(), ado_board.clone()],
            ..Default::default()
        };
        let mut fresh = Snapshot {
            items: vec![gh_fresh.clone()],
            ..Default::default()
        };
        fresh.partial.insert(
            Provider::GitHub,
            vec![failure("acme/up", "issue", "denied")],
        );
        fresh.partial.insert(
            Provider::AzureDevOps,
            vec![failure("Team/App", "issue", "timeout")],
        );
        let merged = merge(&previous, fresh);
        let keys: Vec<String> = merged.items.iter().map(Item::key).collect();
        assert!(keys.contains(&gh_fresh.key()));
        assert!(keys.contains(&gh_failed.key()));
        assert!(
            keys.contains(&ado_board.key()),
            "Azure Boards items keyed by project survive a project/repo partial failure"
        );
    }

    #[test]
    fn an_inbox_nobody_fed_is_not_polled_before_it_is_opened() {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        assert!(!used_before(&store));
        let mut state = ViewState::default();
        state
            .seen
            .seed(&[item("github", 1, "2026-01-01T00:00:00Z")]);
        state.save(&locked(&store).unwrap()).unwrap();
        assert!(used_before(&store));
    }

    fn item(provider: &str, number: i64, updated: &str) -> Item {
        Item {
            provider: Provider::parse(provider).unwrap(),
            kind: "pr".into(),
            number,
            repo: "acme/app".into(),
            updated_at: updated.into(),
            ..Default::default()
        }
    }
    fn connected(providers: &[&str]) -> Snapshot {
        Snapshot {
            connections: providers
                .iter()
                .map(|p| {
                    (
                        Provider::parse(p).unwrap(),
                        Status {
                            connected: true,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn an_offline_github_keeps_its_rows_and_the_source() {
        let offline = || {
            let mut fresh = connected(&["linear"]);
            fresh.connections.insert(
                Provider::GitHub,
                Status {
                    installed: true,
                    ..Default::default()
                },
            );
            fresh.items = vec![item("linear", 2, "2026-01-03T00:00:00Z")];
            fresh
        };
        let mut merged = connected(&["github", "linear"]);
        merged.items = vec![item("github", 1, "2026-01-02T00:00:00Z")];
        // The outage outlasts several polls.
        for _ in 0..3 {
            merged = merge(&merged, offline());
            assert!(merged.errors.contains_key(&Provider::GitHub));
            assert!(
                merged.connections[&Provider::GitHub].connected,
                "it stays in the source bar"
            );
            assert_eq!(
                merged.items.iter().map(|i| i.number).collect::<Vec<_>>(),
                [2, 1],
                "the last GitHub rows stay, newest first"
            );
            assert_eq!(fallback_source(&merged, Provider::GitHub), None);
        }
    }

    #[test]
    fn a_github_that_was_never_connected_or_signed_out_is_dropped() {
        let mut fresh = connected(&["linear"]);
        fresh
            .connections
            .insert(Provider::GitHub, Status::default());
        let merged = merge(&connected(&["linear"]), fresh);
        assert!(merged.errors.is_empty());
        assert_eq!(
            fallback_source(&merged, Provider::GitHub),
            Some(Provider::Linear)
        );

        let mut fresh = connected(&["linear"]);
        fresh
            .connections
            .insert(Provider::GitHub, Status::default());
        let mut previous = connected(&["github", "linear"]);
        previous.items = vec![item("github", 1, "2026-01-02T00:00:00Z")];
        let merged = merge(&previous, fresh);
        assert!(
            merged.errors.is_empty() && merged.items.is_empty(),
            "without gh installed it is gone, not offline"
        );
    }

    #[test]
    fn a_failed_tracker_fetch_keeps_the_teams_and_projects_to_hide() {
        let option = |id: &str| model::OptionRow {
            id: id.into(),
            ..Default::default()
        };
        let mut previous = connected(&["linear", "jira"]);
        previous.linear_teams = vec![option("web")];
        previous.jira_projects = vec![option("10001")];
        let mut failed = connected(&["linear", "jira"]);
        failed
            .errors
            .insert(Provider::Linear, "rate limited".into());
        let merged = merge(&previous, failed);
        assert_eq!(merged.linear_teams, [option("web")]);
        assert!(merged.jira_projects.is_empty(), "Jira answered");

        let mut answered = connected(&["linear"]);
        answered.linear_teams = vec![option("mobile")];
        let merged = merge(&previous, answered);
        assert_eq!(merged.linear_teams, [option("mobile")]);
    }

    #[test]
    fn a_refresh_keeps_the_order_core_gave_it_unless_old_rows_came_back() {
        let mut fresh = connected(&["github"]);
        fresh.items = vec![
            item("github", 1, "2026-01-01T00:00:00Z"),
            item("github", 2, "2026-03-01T00:00:00Z"),
        ];
        let merged = merge(&Snapshot::default(), fresh);
        assert_eq!(
            merged.items.iter().map(|i| i.number).collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[gpui::test]
    fn the_comment_hint_names_the_submit_key_of_the_keymap(cx: &mut TestAppContext) {
        cx.update(crate::input::bind);
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let (_, inbox) = crate::ui::testing::open_under_workspace(cx, |window, cx| {
            cx.new(|cx| {
                Inbox::new(
                    Database::new(store),
                    cx.new(|_| InboxService::default()),
                    vec![],
                    PathBuf::from("/private/tmp/inbox-hint"),
                    window,
                    cx,
                )
            })
        });
        let key = if cfg!(target_os = "macos") {
            "⌘"
        } else {
            "Ctrl+"
        };
        inbox.read_with(cx, |inbox, cx| {
            assert_eq!(
                inbox.actions.comment.read(cx).placeholder_text().as_ref(),
                format!("Leave a comment ({key}↩)")
            );
        });
    }

    #[gpui::test]
    fn escape_closes_open_menus_before_the_inbox(cx: &mut TestAppContext) {
        cx.update(bind);
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store = Database::new(store);
        let (window, inbox) = crate::ui::testing::open_under_workspace(cx, |window, cx| {
            cx.new(|cx| {
                Inbox::new(
                    store,
                    cx.new(|_| InboxService::default()),
                    vec![],
                    PathBuf::from("/private/tmp/inbox-p66"),
                    window,
                    cx,
                )
            })
        });
        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = closed.clone();
        let subscription = cx.update(|cx| {
            cx.subscribe(&inbox, move |_, event: &Event, _| {
                if matches!(event, Event::Close) {
                    seen.set(true);
                }
            })
        });
        window
            .update(cx, |_, window, cx| {
                inbox.update(cx, |inbox, cx| {
                    inbox.list.filters_open = true;
                    window.focus(&inbox.focus, cx);
                    cx.notify();
                })
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "escape");
        assert!(!inbox.read_with(cx, |inbox, _| inbox.list.filters_open));
        assert!(!closed.get());
        cx.simulate_keystrokes(window.into(), "escape");
        assert!(closed.get());
        let dismissed = window.read_with(cx, |host, _| host.dismissed).unwrap();
        assert!(!dismissed, "the shell's Escape never ran");
        drop(subscription);
    }

    fn open(cx: &mut TestAppContext) -> WindowHandle<Inbox> {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store = Database::new(store);
        cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-p21"),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        })
    }

    #[gpui::test]
    fn a_run_of_view_changes_is_written_once_after_the_delay(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store = Database::new(store);
        let shared = store.clone();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-p48"),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        let saved = || {
            shared
                .lock()
                .unwrap()
                .setting("native-inbox-state")
                .unwrap()
        };
        window
            .update(cx, |inbox, _, cx| {
                for number in 1..=3 {
                    inbox.mark_seen(&item("github", number, "2026-01-01T00:00:00Z"), cx);
                }
            })
            .unwrap();
        cx.run_until_parked();
        assert!(saved().is_none(), "nothing is written while changes arrive");
        cx.executor().advance_clock(SAVE_DELAY);
        cx.run_until_parked();
        let state: ViewState =
            serde_json::from_str(&saved().expect("written after the delay")).unwrap();
        assert_eq!(state.seen.items.len(), 3, "the run went out in one write");
    }

    #[gpui::test]
    fn quitting_writes_the_view_state_that_was_waiting(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store = Database::new(store);
        let shared = store.clone();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-p48-quit"),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        window
            .update(cx, |inbox, _, cx| {
                inbox.mark_seen(&item("github", 1, "2026-01-01T00:00:00Z"), cx);
            })
            .unwrap();
        cx.update(|cx| cx.shutdown());
        let saved = shared
            .lock()
            .unwrap()
            .setting("native-inbox-state")
            .unwrap()
            .expect("written on quit");
        let state: ViewState = serde_json::from_str(&saved).unwrap();
        assert_eq!(state.seen.items.len(), 1);
    }

    #[gpui::test]
    fn a_change_while_saving_flushes_in_order_on_quit(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let store = Database::new(store);
        let shared = store.clone();
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-p48-inflight"),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        let (gate_tx, gate_rx) = async_channel::bounded::<()>(1);
        let (done_tx, done_rx) = async_channel::bounded::<()>(1);
        let stale_store = shared.clone();
        cx.background_executor
            .spawn(async move {
                let _ = gate_rx.recv().await;
                let mut stale = ViewState::default();
                stale.seen.mark(&item("github", 1, "2026-01-01T00:00:00Z"));
                let _ = locked(&stale_store).and_then(|db| stale.save(&db));
                drop(done_tx);
            })
            .detach();
        window
            .update(cx, |inbox, _, cx| {
                inbox.save.in_flight = Some(done_rx);
                inbox.mark_seen(&item("github", 1, "2026-01-01T00:00:00Z"), cx);
                inbox.mark_seen(&item("github", 2, "2026-01-01T00:00:00Z"), cx);
                assert!(inbox.save.timer.is_none(), "waits for the active write");
                assert!(inbox.save.dirty);
            })
            .unwrap();
        // Unblocks the in-flight write once shutdown polls background work.
        cx.background_executor
            .spawn(async move {
                let _ = gate_tx.send(()).await;
            })
            .detach();
        cx.update(|cx| cx.shutdown());
        let saved = shared
            .lock()
            .unwrap()
            .setting("native-inbox-state")
            .unwrap()
            .expect("latest state written after in-flight save");
        let state: ViewState = serde_json::from_str(&saved).unwrap();
        assert_eq!(state.seen.items.len(), 2);
    }

    #[gpui::test]
    fn changes_before_stored_state_loads_preserve_saved_view_state(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut stored = ViewState {
            source: Provider::Linear,
            hidden_linear_teams: vec!["ops".into()],
            hidden_jira_projects: vec!["ENG".into()],
            list_width: 360.,
            ..Default::default()
        };
        stored.filters.assigned_to_me = true;
        stored.seen.seeded = true;
        stored.seen.mark(&item("github", 1, "2026-01-01T00:00:00Z"));
        stored.save(&store).unwrap();

        let store = Database::new(store);
        let shared = store.clone();
        let proj_a = PathBuf::from("/private/tmp/inbox-r1-16-a");
        let proj_b = PathBuf::from("/private/tmp/inbox-r1-16-b");
        let window = cx.update(|cx| {
            let proj_a = proj_a.clone();
            let proj_b = proj_b.clone();
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![proj_a.clone(), proj_b],
                        proj_a,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        // Trigger saves before the background ViewState::load returns.
        window
            .update(cx, |inbox, _, cx| {
                assert!(!inbox.save.loaded);
                inbox.set_context(vec![proj_a.clone(), proj_b.clone()], proj_b.clone(), cx);
                inbox.mark_seen(&item("github", 2, "2026-01-02T00:00:00Z"), cx);
                assert!(
                    inbox.save.timer.is_none(),
                    "saves wait until the stored state has loaded"
                );
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(SAVE_DELAY);
        cx.run_until_parked();
        window
            .update(cx, |inbox, _, _| {
                assert_eq!(
                    inbox.list.state.filters.hidden_projects,
                    vec![proj_a.to_string_lossy().into_owned()],
                    "the switched cwd scope stays applied in memory"
                );
            })
            .unwrap();
        let saved = shared
            .lock()
            .unwrap()
            .setting("native-inbox-state")
            .unwrap()
            .expect("merged state saved after load");
        let state: ViewState = serde_json::from_str(&saved).unwrap();
        assert_eq!(state.source, Provider::Linear);
        assert!(state.filters.assigned_to_me);
        assert_eq!(state.hidden_linear_teams, vec!["ops"]);
        assert_eq!(state.hidden_jira_projects, vec!["ENG"]);
        assert_eq!(state.list_width, 360.);
        assert!(state.seen.seeded);
        assert_eq!(state.seen.items.len(), 2);
    }

    #[gpui::test]
    fn the_unread_count_follows_the_snapshot_and_the_marks(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                let first = item("github", 1, "2026-01-02T00:00:00Z");
                let second = item("github", 2, "2026-01-02T00:00:00Z");
                inbox.list.state.seen.seeded = true;
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![first.clone(), second],
                        ..Default::default()
                    },
                    cx,
                );
                assert_eq!(inbox.unread_count(), 2);
                inbox.mark_seen(&first, cx);
                assert_eq!(inbox.unread_count(), 1);
                inbox.list.state.seen.items.clear();
                assert_eq!(
                    inbox.unread_count(),
                    1,
                    "the count is cached, so it moves only when the Inbox recounts"
                );
                inbox.recount_unread(cx);
                assert_eq!(inbox.unread_count(), 2);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_heartbeat_reads_the_last_rows_only_when_they_answer_its_question(cx: &mut TestAppContext) {
        let window = open(cx);
        cx.run_until_parked();
        window
            .update(cx, |inbox, _, cx| {
                let mono = inbox.service.cwd.to_string_lossy().into_owned();
                let other = "/private/tmp/inbox-other".to_string();
                inbox.projects = vec![PathBuf::from(&other), inbox.service.cwd.clone()];
                // The default lists every state, which a heartbeat never asks for.
                inbox.list.state.filters.status.open = true;
                let mut mine = item("github", 1, "2026-01-02T00:00:00Z");
                mine.project_path = mono.clone();
                let mut theirs = item("github", 2, "2026-01-02T00:00:00Z");
                theirs.project_path = other.clone();
                let mut issue = item("linear", 3, "2026-01-02T00:00:00Z");
                issue.project_path = mono.clone();
                let mut snapshot = connected(&["github", "linear"]);
                snapshot.items = vec![mine.clone(), theirs, issue];
                inbox.set_snapshot(snapshot, cx);
                let now = monocode_core::time::now_ms();
                let fetched = now - 60_000;
                let projects = [mono.clone()];
                let since = now - 30 * 60_000;
                assert_eq!(
                    inbox.heartbeat_items(&projects, since),
                    None,
                    "never fetched"
                );
                inbox.list.fetched = Some((inbox.fetch_scope(), fetched));
                assert_eq!(
                    inbox.heartbeat_items(&projects, since),
                    Some((vec![mine], fetched))
                );
                assert_eq!(inbox.heartbeat_items(&projects, fetched), None, "no newer");
                assert_eq!(
                    inbox.heartbeat_items(std::slice::from_ref(&other), since),
                    None,
                    "a shared repository's rows would go to the active checkout"
                );
                inbox.list.fetched = Some((inbox.fetch_scope(), now - 10 * 60_000));
                assert_eq!(inbox.heartbeat_items(&projects, 0), None, "too old");
                inbox.list.fetched = Some((inbox.fetch_scope(), fetched));
                inbox.list.state.filters.assigned_to_me = true;
                assert_eq!(
                    inbox.heartbeat_items(&projects, since),
                    None,
                    "another scope"
                );
                inbox.list.fetched = Some((inbox.fetch_scope(), fetched));
                assert_eq!(
                    inbox.heartbeat_items(&projects, since),
                    None,
                    "only the user's"
                );
                inbox.list.state.filters.assigned_to_me = false;
                inbox.list.state.filters.status.closed = true;
                inbox.list.fetched = Some((inbox.fetch_scope(), fetched));
                assert_eq!(
                    inbox.heartbeat_items(&projects, since),
                    None,
                    "closed ones too"
                );
                inbox.list.state.filters.status.closed = false;
                inbox.list.fetched = Some((inbox.fetch_scope(), fetched));
                inbox
                    .list
                    .snapshot
                    .errors
                    .insert(Provider::Linear, "Linear is down".into());
                assert!(inbox.heartbeat_items(&projects, since).is_some());
                inbox
                    .list
                    .snapshot
                    .errors
                    .insert(Provider::GitHub, "GitHub is down".into());
                assert_eq!(inbox.heartbeat_items(&projects, since), None, "stale rows");
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_diff_comment_moves_focus_to_the_composer_without_a_frame(cx: &mut TestAppContext) {
        cx.skip_drawing();
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                inbox
                    .extras
                    .diff_view
                    .update(cx, |_, cx| cx.emit(DiffEvent::Comment("Check this".into())));
            })
            .unwrap();
        window
            .update(cx, |inbox, window, cx| {
                assert_eq!(inbox.actions.comment.read(cx).text(), "Check this");
                assert!(inbox.actions.comment.focus_handle(cx).is_focused(window));
            })
            .unwrap();
    }

    #[gpui::test]
    fn only_a_changed_unread_count_is_announced(cx: &mut TestAppContext) {
        let window = open(cx);
        cx.run_until_parked();
        let inbox = window.root(cx).unwrap();
        let announced = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = announced.clone();
        let _events = cx.update(|cx| {
            cx.subscribe(&inbox, move |_, event: &Event, _| {
                if matches!(event, Event::UnreadChanged) {
                    count.set(count.get() + 1);
                }
            })
        });
        let first = item("github", 1, "2026-01-02T00:00:00Z");
        window
            .update(cx, |inbox, _, cx| {
                inbox.list.state.seen.seeded = true;
                let snapshot = Snapshot {
                    items: vec![first.clone(), item("github", 2, "2026-01-02T00:00:00Z")],
                    ..Default::default()
                };
                inbox.set_snapshot(snapshot.clone(), cx);
                inbox.set_snapshot(snapshot, cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            announced.get(),
            1,
            "the same items and a redraw say nothing"
        );
        window
            .update(cx, |inbox, _, cx| inbox.mark_seen(&first, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(announced.get(), 2);
    }

    #[gpui::test]
    fn checks_refresh_behind_the_rows_already_shown(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                let pr = item("github", 7, "");
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![pr.clone()],
                        ..Default::default()
                    },
                    cx,
                );
                inbox.list.selected = Some(pr.key());
                inbox.detail.tab = Tab::Checks;
                let check = |name: &str| Check {
                    name: name.into(),
                    state: "failure".into(),
                    ..Default::default()
                };
                inbox.extras.checks = Some(Checks {
                    checks: vec![check("build")],
                    ..Default::default()
                });
                let request = inbox.extras.request;

                inbox.checks_refreshed(&pr.key(), request, Err("offline".into()), cx);
                assert_eq!(inbox.extras.checks.as_ref().unwrap().checks.len(), 1);
                inbox.checks_refreshed(&pr.key(), request + 1, Ok(Checks::default()), cx);
                assert_eq!(
                    inbox.extras.checks.as_ref().unwrap().checks.len(),
                    1,
                    "an answer to an older request is dropped"
                );
                inbox.checks_refreshed(
                    &pr.key(),
                    request,
                    Ok(Checks {
                        checks: vec![check("build"), check("lint")],
                        ..Default::default()
                    }),
                    cx,
                );
                assert_eq!(inbox.extras.checks.as_ref().unwrap().checks.len(), 2);
            })
            .unwrap();
    }

    #[gpui::test]
    fn clearing_the_selection_drops_the_detail_and_its_in_flight_request(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                let pr = item("github", 7, "");
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![pr.clone()],
                        ..Default::default()
                    },
                    cx,
                );
                inbox.list.state.source = Provider::Linear;
                inbox.list.selected = Some(pr.key());
                inbox.detail.details = Some(Details::default());
                inbox.detail.loading = true;
                let request = inbox.detail.generation;

                inbox.filters_changed(false, cx);

                assert_eq!(inbox.list.selected, None);
                assert!(inbox.detail.details.is_none() && !inbox.detail.loading);
                assert_ne!(inbox.detail.generation, request);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_background_refetch_does_not_block_opening_a_session(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, _| {
                assert!(!inbox.can_start());
                inbox.detail.details = Some(Details::default());
                inbox.detail.loading = true;
                assert!(inbox.can_start());
            })
            .unwrap();
    }

    #[gpui::test]
    fn opening_while_a_fetch_runs_does_not_queue_another(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                inbox.list.loading = true;
                inbox.refresh_on_open(cx);
                assert!(!inbox.list.refresh_queued);
                inbox.refresh(cx);
                assert!(
                    inbox.list.refresh_queued,
                    "a refresh after a change still waits"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn opening_with_fresh_answered_rows_starts_no_fetch(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                inbox.list.snapshot = connected(&["github"]);
                inbox.list.last_refresh = Instant::now();
                inbox.refresh_on_open(cx);
                assert!(!inbox.list.loading, "fresh answered rows need no refetch");
            })
            .unwrap();
    }

    #[test]
    fn opening_fetches_only_when_the_rows_are_old_or_never_came() {
        let moment = Duration::from_secs(3);
        let old = Duration::from_secs(60);
        assert!(!open_refresh_due(true, true, old), "one is under way");
        assert!(!open_refresh_due(false, true, moment), "it just answered");
        assert!(open_refresh_due(false, true, old));
        assert!(
            open_refresh_due(false, false, moment),
            "a fetch that failed is not a fresh answer"
        );
    }

    #[gpui::test]
    fn the_selected_item_comes_from_the_index(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                let items = (0..500).map(|n| item("github", n, "")).collect::<Vec<_>>();
                let wanted = items[321].clone();
                inbox.set_snapshot(
                    Snapshot {
                        items,
                        ..Default::default()
                    },
                    cx,
                );
                assert_eq!(inbox.list.item_index.len(), 500);
                inbox.list.selected = Some(wanted.key());
                assert_eq!(inbox.item().map(|i| i.number), Some(321));
                inbox.list.snapshot.items.rotate_left(10);
                assert_eq!(
                    inbox.item().map(|i| i.number),
                    Some(321),
                    "a stale index falls back to a scan"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn documents_arrive_parsed_and_the_ui_thread_only_wraps_them(cx: &mut TestAppContext) {
        let window = open(cx);
        let parsed = std::thread::spawn(|| {
            let mut parsed = ParsedThread {
                body: Some(document::Parsed::new("Body **text**", Path::new("/repo"))),
                ..Default::default()
            };
            parsed.comments.insert(
                "c1".into(),
                (
                    body_key("first"),
                    document::Parsed::new("first", Path::new("/repo")),
                ),
            );
            parsed
        })
        .join()
        .unwrap();
        let thread = Thread {
            comments: vec![model::Comment {
                id: "c1".into(),
                body: "first".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let before = document::PARSES.with(|parses| parses.get());
        window
            .update(cx, |inbox, _, cx| {
                inbox.detail_loaded(Ok(Details::default()), Ok(thread), parsed, cx);
                assert!(inbox.detail.document.is_some());
                assert!(inbox.detail.documents.contains_key("c1"));
            })
            .unwrap();
        assert_eq!(
            document::PARSES.with(|parses| parses.get()),
            before,
            "nothing was parsed on this thread"
        );
    }

    #[gpui::test]
    fn row_data_is_derived_once_per_snapshot_and_per_link_change(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, cx| {
                let derivations = || list::DERIVATIONS.with(|count| count.get());
                let before = derivations();
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![item("github", 7, ""), item("github", 8, "")],
                        ..Default::default()
                    },
                    cx,
                );
                for _ in 0..5 {
                    assert_eq!(inbox.visible_indices(cx), [0, 1]);
                    assert_eq!(
                        inbox.first_visible_key(cx),
                        Some(item("github", 7, "").key())
                    );
                }
                assert_eq!(derivations() - before, 1, "reading rows derives nothing");
                assert!(inbox.list.rows.iter().all(|row| row.sessions == 0));
                inbox.set_linked(vec![Linked {
                    id: 1,
                    title: "Session".into(),
                    work: WorkItem {
                        kind: "pr".into(),
                        repo: "acme/app".into(),
                        number: 8,
                        url: String::new(),
                    },
                }]);
                assert_eq!(derivations() - before, 2);
                assert_eq!(
                    inbox
                        .list
                        .rows
                        .iter()
                        .map(|row| row.sessions)
                        .collect::<Vec<_>>(),
                    [0, 1]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn related_threads_come_from_the_linked_sessions_only(cx: &mut TestAppContext) {
        let window = open(cx);
        window
            .update(cx, |inbox, _, _| {
                let link = |id, number| Linked {
                    id,
                    title: format!("Session {id}"),
                    work: WorkItem {
                        kind: "pr".into(),
                        repo: "ACME/app".into(),
                        number,
                        url: String::new(),
                    },
                };
                inbox.set_linked(vec![link(1, 7), link(2, 8)]);
                let related = inbox.related_sessions(&item("github", 7, ""));
                assert_eq!(related.iter().map(|l| l.id).collect::<Vec<_>>(), [1]);
            })
            .unwrap();
    }

    #[gpui::test]
    fn refresh_on_open_and_set_context_wait_for_loaded_view_state(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(Path::new(":memory:")).unwrap();
        let mut stored = ViewState {
            hidden_linear_teams: vec!["ops".into()],
            hidden_jira_projects: vec!["ENG".into()],
            ..Default::default()
        };
        stored.filters.assigned_to_me = true;
        stored.filters.status.open = true;
        stored.seen.seeded = true;
        stored.seen.mark(&item("github", 1, "2026-01-01T00:00:00Z"));
        stored.save(&store).unwrap();

        let recorded = std::sync::Arc::new(std::sync::Mutex::new(
            Vec::<(Vec<PathBuf>, ViewState)>::new(),
        ));
        let log = recorded.clone();
        let fake = std::sync::Arc::new(crate::outside::fake::Fake {
            inbox_list: Some(std::sync::Arc::new(move |projects, state| {
                log.lock().unwrap().push((projects.to_vec(), state.clone()));
                let mut snapshot = connected(&["github"]);
                snapshot.items = vec![
                    item("github", 1, "2026-01-02T00:00:00Z"),
                    item("github", 2, "2026-01-02T00:00:00Z"),
                ];
                snapshot
            })),
            ..Default::default()
        });
        cx.update(|cx| crate::outside::install(fake.clone(), cx));

        let store = Database::new(store);
        let shared = store.clone();
        let proj_a = PathBuf::from("/private/tmp/inbox-r2-11-a");
        let proj_b = PathBuf::from("/private/tmp/inbox-r2-11-b");
        let window = cx.update(|cx| {
            let proj_a = proj_a.clone();
            let proj_b = proj_b.clone();
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![proj_a.clone(), proj_b],
                        proj_a,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        window
            .update(cx, |inbox, _, cx| {
                assert!(!inbox.save.loaded);
                inbox.refresh_on_open(cx);
                inbox.set_context(vec![proj_a.clone(), proj_b.clone()], proj_b.clone(), cx);
                assert!(!inbox.list.loading, "must wait for ViewState::load");
                assert!(inbox.list.refresh_queued);
                assert_eq!(fake.asked("inbox_list"), 0);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            fake.asked("inbox_list"),
            1,
            "providers are fetched once after stored filters load"
        );
        {
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), 1);
            let (_, state) = &calls[0];
            assert!(state.filters.assigned_to_me);
            assert!(state.filters.status.open);
            assert_eq!(state.hidden_linear_teams, vec!["ops"]);
            assert_eq!(state.hidden_jira_projects, vec!["ENG"]);
            assert_eq!(
                state.filters.hidden_projects,
                vec![proj_a.to_string_lossy().into_owned()]
            );
        }
        window
            .read_with(cx, |inbox, _| {
                assert_eq!(inbox.unread_count(), 2, "unread marks are not wiped");
            })
            .unwrap();
        cx.executor().advance_clock(SAVE_DELAY);
        cx.run_until_parked();
        let saved: ViewState = serde_json::from_str(
            &shared
                .lock()
                .unwrap()
                .setting("native-inbox-state")
                .unwrap()
                .expect("view state saved"),
        )
        .unwrap();
        assert!(saved.seen.seeded);
        assert_eq!(
            saved.seen.items.get(&item("github", 1, "").key()).copied(),
            Some(model::timestamp_ms("2026-01-01T00:00:00Z")),
            "existing read mark stays older than the new update"
        );
        assert!(
            !saved.seen.items.contains_key(&item("github", 2, "").key()),
            "new item stays unread"
        );
    }

    #[gpui::test]
    fn finish_refresh_before_loaded_does_not_seed_seen_or_keep_snapshot(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(Path::new(":memory:")).unwrap();
        let mut stored = ViewState::default();
        stored.filters.assigned_to_me = true;
        stored.seen.seeded = true;
        stored.seen.mark(&item("github", 1, "2026-01-01T00:00:00Z"));
        stored.save(&store).unwrap();

        let fake = std::sync::Arc::new(crate::outside::fake::Fake {
            inbox_list: Some(std::sync::Arc::new(|_, state| {
                assert!(state.filters.assigned_to_me);
                let mut snapshot = connected(&["github"]);
                snapshot.items = vec![
                    item("github", 1, "2026-01-02T00:00:00Z"),
                    item("github", 2, "2026-01-02T00:00:00Z"),
                ];
                snapshot
            })),
            ..Default::default()
        });
        cx.update(|cx| crate::outside::install(fake.clone(), cx));

        let store = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Inbox::new(
                        store,
                        cx.new(|_| InboxService::default()),
                        vec![],
                        PathBuf::from("/private/tmp/inbox-r2-11-finish"),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        window
            .update(cx, |inbox, _, cx| {
                assert!(!inbox.save.loaded);
                let mut early = connected(&["github"]);
                early.items = vec![
                    item("github", 1, "2026-01-02T00:00:00Z"),
                    item("github", 2, "2026-01-02T00:00:00Z"),
                ];
                let scope = inbox.fetch_scope();
                inbox.finish_refresh(scope, 1, early, Ok(vec![]), cx);
                assert!(!inbox.list.state.seen.seeded);
                assert!(inbox.list.state.seen.items.is_empty());
                assert!(inbox.list.snapshot.items.is_empty());
                assert!(!inbox.save.dirty);
                assert!(inbox.list.refresh_queued);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(fake.asked("inbox_list"), 1);
        window
            .read_with(cx, |inbox, _| {
                assert!(inbox.save.loaded);
                assert_eq!(inbox.unread_count(), 2);
            })
            .unwrap();
    }

    #[gpui::test]
    fn refresh_on_open_and_set_context_skip_provider_fetch_without_outside(
        cx: &mut TestAppContext,
    ) {
        let window = open(cx);
        cx.run_until_parked();
        let proj_a = PathBuf::from("/private/tmp/inbox-r2-12-a");
        let proj_b = PathBuf::from("/private/tmp/inbox-r2-12-b");
        window
            .update(cx, |inbox, _, cx| {
                assert!(inbox.save.loaded);
                inbox.refresh_on_open(cx);
                assert!(
                    !inbox.list.loading,
                    "refresh_on_open must not start a fetch without outside"
                );
                inbox.set_context(vec![proj_a.clone(), proj_b.clone()], proj_b.clone(), cx);
                assert!(
                    !inbox.list.loading,
                    "set_context must not start a fetch without outside"
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .read_with(cx, |inbox, _| {
                assert!(!inbox.list.loading);
                assert!(inbox.list.fetched.is_none());
                assert!(inbox.list.snapshot.connections.is_empty());
                assert!(inbox.list.snapshot.errors.is_empty());
            })
            .unwrap();
    }

    struct LinkShell {
        opened: Vec<String>,
        focus: gpui::FocusHandle,
    }
    impl gpui::Render for LinkShell {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .track_focus(&self.focus)
                .on_action(cx.listener(|this, event: &OpenWorkLink, _, cx| {
                    this.opened.push(event.0.clone());
                    cx.notify();
                }))
                .child("shell")
        }
    }

    #[gpui::test]
    fn work_links_reach_the_shell_from_a_window_and_from_code_without_one(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(gpui::WindowOptions::default(), |_, cx| {
                cx.new(|cx| LinkShell {
                    opened: vec![],
                    focus: cx.focus_handle(),
                })
            })
            .unwrap()
        });
        window
            .update(cx, |shell, window, cx| window.focus(&shell.focus, cx))
            .unwrap();
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let shown = window
            .update(cx, |_, window, cx| {
                open_in_inbox("https://github.com/acme/app/pull/1", window, cx)
            })
            .unwrap();
        assert!(shown, "the shell's handler makes the action available");
        cx.update(|cx| open_link_later("https://github.com/acme/app/pull/2", cx));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(
                    shell.opened,
                    [
                        "https://github.com/acme/app/pull/1",
                        "https://github.com/acme/app/pull/2"
                    ]
                )
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_window_without_a_shell_leaves_work_links_to_the_browser(cx: &mut TestAppContext) {
        struct Bare;
        impl gpui::Render for Bare {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child("bare")
            }
        }
        let window = cx.update(|cx| {
            cx.open_window(gpui::WindowOptions::default(), |_, cx| cx.new(|_| Bare))
                .unwrap()
        });
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let shown = window
            .update(cx, |_, window, cx| {
                open_in_inbox("https://github.com/acme/app/pull/1", window, cx)
            })
            .unwrap();
        assert!(!shown);
    }

    fn github_pr(number: i64) -> Item {
        Item {
            provider: Provider::GitHub,
            kind: "pr".into(),
            repo: "acme/app".into(),
            number,
            ..Default::default()
        }
    }

    #[gpui::test]
    fn following_a_listed_link_selects_it_and_back_returns(cx: &mut TestAppContext) {
        let window = open(cx);
        cx.run_until_parked();
        window
            .update(cx, |inbox, _, cx| {
                let (first, second) = (github_pr(1), github_pr(2));
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![first.clone(), second.clone()],
                        ..Default::default()
                    },
                    cx,
                );
                inbox.list.selected = Some(first.key());
                assert!(inbox.open_url("https://github.com/Acme/App/pull/2", cx));
                assert_eq!(inbox.list.selected, Some(second.key()));
                assert!(inbox.list.pinned.is_none(), "listed items are not pinned");
                assert_eq!(inbox.list.back.len(), 1);
                inbox.go_back(cx);
                assert_eq!(inbox.list.selected, Some(first.key()));
                assert!(inbox.list.back.is_empty());
                assert!(inbox.open_url("https://github.com/acme/app/pull/2", cx));
                inbox.select(first.key(), cx);
                assert!(inbox.list.back.is_empty(), "a rail pick starts a new trail");
            })
            .unwrap();
    }

    #[gpui::test]
    fn linear_links_open_listed_issues_and_other_urls_stay_with_the_browser(
        cx: &mut TestAppContext,
    ) {
        let window = open(cx);
        cx.run_until_parked();
        window
            .update(cx, |inbox, _, cx| {
                let issue = Item {
                    provider: Provider::Linear,
                    kind: "linear".into(),
                    repo: "ENG".into(),
                    identifier: "ENG-42".into(),
                    number: 42,
                    url: "https://linear.app/acme/issue/ENG-42/fix".into(),
                    ..Default::default()
                };
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![issue.clone()],
                        ..Default::default()
                    },
                    cx,
                );
                assert!(inbox.can_open("https://linear.app/acme/issue/eng-42"));
                assert!(!inbox.can_open("https://example.com/page"));
                assert!(!inbox.open_url("https://example.com/page", cx));
                assert!(inbox.open_url("https://linear.app/acme/issue/eng-42", cx));
                assert_eq!(inbox.list.selected, Some(issue.key()));
                assert_eq!(inbox.list.state.source, Provider::Linear);
                assert!(
                    inbox.list.back.is_empty(),
                    "the fixture's selection was not an item"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_followed_item_outside_the_list_leads_the_rail_until_another_row_is_picked(
        cx: &mut TestAppContext,
    ) {
        let window = open(cx);
        cx.run_until_parked();
        window
            .update(cx, |inbox, _, cx| {
                let listed = github_pr(1);
                let linked = github_pr(9);
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![listed.clone()],
                        ..Default::default()
                    },
                    cx,
                );
                inbox.list.selected = Some(listed.key());
                inbox.go_to(linked.clone(), Tab::Summary, cx);
                assert_eq!(inbox.item().map(|item| item.number), Some(9));
                assert_eq!(
                    inbox.list.pinned.as_ref().map(Item::key),
                    Some(linked.key())
                );
                inbox.select(listed.key(), cx);
                assert!(inbox.list.pinned.is_none());
                assert_eq!(inbox.item().map(|item| item.number), Some(1));
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_action_on_a_pinned_item_outside_the_list_updates_the_shown_item(cx: &mut TestAppContext) {
        let window = open(cx);
        cx.run_until_parked();
        window
            .update(cx, |inbox, _, cx| {
                let listed = github_pr(1);
                let linked = Item {
                    state: "open".into(),
                    ..github_pr(9)
                };
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![listed.clone()],
                        ..Default::default()
                    },
                    cx,
                );
                inbox.go_to(linked.clone(), Tab::Summary, cx);
                assert_eq!(
                    inbox.list.pinned.as_ref().map(Item::key),
                    Some(linked.key())
                );
                let closed = Item {
                    state: "closed".into(),
                    ..linked.clone()
                };
                inbox.replace_item(&linked.key(), closed);
                assert_eq!(inbox.item().map(|item| item.state), Some("closed".into()));
                assert_eq!(
                    inbox.list.snapshot.items,
                    vec![listed],
                    "the list is untouched"
                );
            })
            .unwrap();
    }

    fn pending_lookup(
        inbox: &mut Inbox,
        cx: &mut Context<Inbox>,
    ) -> async_channel::Sender<Result<Item, String>> {
        let (send, receive) = async_channel::bounded(1);
        let task = cx.background_executor().spawn(async move {
            receive
                .recv()
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
        });
        inbox.cancel_link();
        inbox.await_link(
            "https://github.com/acme/app/pull/99".into(),
            "acme/app#99".into(),
            Tab::Summary,
            task,
            cx,
        );
        send
    }

    fn selection_after_a_late_lookup(
        cx: &mut TestAppContext,
        act: impl FnOnce(&mut Inbox, &mut Context<Inbox>),
    ) -> Option<String> {
        let window = open(cx);
        cx.run_until_parked();
        let send = window
            .update(cx, |inbox, _, cx| {
                inbox.list.loading = true;
                inbox.set_snapshot(
                    Snapshot {
                        items: vec![github_pr(1), github_pr(2)],
                        ..Default::default()
                    },
                    cx,
                );
                inbox.list.selected = Some(github_pr(1).key());
                assert!(inbox.open_url("https://github.com/acme/app/pull/2", cx));
                let send = pending_lookup(inbox, cx);
                act(inbox, cx);
                send
            })
            .unwrap();
        send.try_send(Ok(github_pr(99))).unwrap();
        cx.run_until_parked();
        window
            .read_with(cx, |inbox, _| inbox.list.selected.clone())
            .unwrap()
    }

    #[gpui::test]
    fn a_late_link_lookup_does_not_replace_a_newer_selection(cx: &mut TestAppContext) {
        let linked = Some(github_pr(99).key());
        assert_eq!(selection_after_a_late_lookup(cx, |_, _| {}), linked);
        let picked =
            selection_after_a_late_lookup(cx, |inbox, cx| inbox.select(github_pr(1).key(), cx));
        assert_eq!(picked, Some(github_pr(1).key()), "a rail pick");
        let reselected =
            selection_after_a_late_lookup(cx, |inbox, cx| inbox.select(github_pr(2).key(), cx));
        assert_eq!(
            reselected,
            Some(github_pr(2).key()),
            "the row already shown"
        );
        let known = selection_after_a_late_lookup(cx, |inbox, cx| {
            assert!(inbox.open_url("https://github.com/acme/app/pull/1", cx));
        });
        assert_eq!(known, Some(github_pr(1).key()), "a listed link");
        let back = selection_after_a_late_lookup(cx, |inbox, cx| inbox.go_back(cx));
        assert_eq!(back, Some(github_pr(1).key()), "back");
        let source = selection_after_a_late_lookup(cx, |inbox, cx| {
            inbox.change_source(Provider::Linear, cx)
        });
        assert_ne!(source, linked, "another source");
        let project = selection_after_a_late_lookup(cx, |inbox, cx| {
            inbox.set_context(vec![], PathBuf::from("/private/tmp/inbox-other"), cx)
        });
        assert_ne!(project, linked, "another project");
    }

    #[gpui::test]
    fn an_automatic_row_pick_leaves_a_loading_link_to_arrive(cx: &mut TestAppContext) {
        let linked = selection_after_a_late_lookup(cx, |inbox, cx| {
            inbox.list.selected = None;
            inbox.auto_select(github_pr(1).key(), cx);
        });
        assert_eq!(linked, Some(github_pr(99).key()));
    }

    #[gpui::test]
    fn a_failed_link_lookup_shows_its_notice_on_an_empty_inbox(cx: &mut TestAppContext) {
        let window = open(cx);
        cx.run_until_parked();
        let send = window
            .update(cx, |inbox, _, cx| {
                assert!(inbox.list.snapshot.items.is_empty() && inbox.list.selected.is_none());
                pending_lookup(inbox, cx)
            })
            .unwrap();
        send.try_send(Err("Could not resolve acme/app#99".into()))
            .unwrap();
        cx.run_until_parked();
        window
            .read_with(cx, |inbox, _| {
                assert!(matches!(
                    inbox.list.link_notice,
                    Some(list::LinkNotice::Failed { .. })
                ))
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        assert!(
            visual.debug_bounds("inbox-link-browser").is_some(),
            "the browser fallback is drawn"
        );
    }
}
