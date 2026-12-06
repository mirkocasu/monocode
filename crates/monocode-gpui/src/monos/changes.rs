//! The Mono's changes view: assigned-project tabs with a retained commit/review
//! surface per checkout. Only the selected checkout owns a live Git poller.
use super::{
    Monos,
    panels::{OpenPicker, Route},
};
use crate::{
    popover::{Anchor, Menu, MenuAction, MenuEvent, MenuItem},
    store::locked,
    theme::*,
    ui::{AnchorSlot, icon},
};
use gpui::{
    AnyElement, App, Context, Entity, Role, Subscription, Window, div, prelude::*, px, rgb,
};
use monocode_core::{mono::Mono, provider::Kind};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Checkout {
    root: String,
    count: usize,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Project {
    path: String,
    checkouts: Vec<Checkout>,
}
impl Project {
    fn count(&self) -> usize {
        self.checkouts.iter().map(|c| c.count).sum()
    }
}
#[derive(Clone, PartialEq, Eq)]
struct Source {
    session: Option<i64>,
    cwd: String,
    updated: u64,
    projects: Vec<String>,
}
#[derive(Default)]
struct Summary {
    source: Option<Source>,
    projects: Vec<Project>,
    error: Option<String>,
    loaded: Option<Instant>,
    loading: bool,
    revision: u64,
}
struct Surface {
    git: Entity<crate::git_status::ProjectGit>,
    changes: Entity<crate::changes::Changes>,
    review: Option<Entity<crate::review::ReviewPane>>,
    enabled: bool,
    _subscriptions: Vec<Subscription>,
}
#[derive(Default)]
pub(super) struct ProjectChanges {
    summaries: HashMap<String, Summary>,
    selected: HashMap<String, String>,
    last_roots: HashMap<(String, String), String>,
    surfaces: HashMap<(String, String), Surface>,
    #[cfg(test)]
    pub(super) summary_loads: usize,
}
impl ProjectChanges {
    pub(super) fn forget(&mut self, mono: &str) {
        self.summaries.remove(mono);
        self.selected.remove(mono);
        self.last_roots.retain(|(m, _), _| m != mono);
        self.surfaces.retain(|(m, _), _| m != mono);
    }
    #[cfg(test)]
    pub(super) fn surface_roots(&self) -> Vec<String> {
        self.surfaces.keys().map(|(_, root)| root.clone()).collect()
    }
    #[cfg(test)]
    pub(super) fn surface_changes(&self, root: &str) -> Option<Entity<crate::changes::Changes>> {
        self.surfaces
            .iter()
            .find(|((_, r), _)| r == root)
            .map(|(_, surface)| surface.changes.clone())
    }
    #[cfg(test)]
    pub(super) fn watching(&self) -> bool {
        self.surfaces.values().any(|s| s.enabled)
    }
    #[cfg(test)]
    pub(super) fn supersede(&mut self) {
        for summary in self.summaries.values_mut() {
            summary.revision += 1;
        }
    }
    #[cfg(test)]
    pub(super) fn expire(&mut self) {
        for summary in self.summaries.values_mut() {
            summary.loaded = None;
        }
    }
    pub(super) fn count(&self, mono: &str) -> usize {
        self.summaries
            .get(mono)
            .map_or(0, |s| s.projects.iter().map(Project::count).sum())
    }
    fn projects(&self, mono: &Mono) -> Vec<Project> {
        let saved = self.summaries.get(&mono.id).map(|s| &s.projects);
        mono.projects
            .iter()
            .map(|path| {
                saved
                    .and_then(|p| p.iter().find(|p| &p.path == path))
                    .cloned()
                    .unwrap_or_else(|| Project {
                        path: path.clone(),
                        checkouts: vec![Checkout {
                            root: path.clone(),
                            count: 0,
                        }],
                    })
            })
            .collect()
    }
    fn selected_root(&self, mono: &Mono, projects: &[Project]) -> Option<String> {
        selected_root(self.selected.get(&mono.id).map(String::as_str), projects)
    }
}

fn selected_root(selected: Option<&str>, projects: &[Project]) -> Option<String> {
    selected
        .and_then(|selected| {
            projects
                .iter()
                .flat_map(|p| &p.checkouts)
                .find(|c| c.root == selected)
        })
        .or_else(|| projects.first().and_then(|p| p.checkouts.first()))
        .map(|c| c.root.clone())
}

/// Locate a file by walking directory metadata, without reading its contents or
/// diffing the repository.
fn repository(path: &Path) -> Option<(String, String)> {
    let checkout = monocode_core::git::Checkout::find(path)?;
    Some((
        checkout.root.to_string_lossy().into_owned(),
        checkout.main_root().to_string_lossy().into_owned(),
    ))
}

fn group_files(
    attached: &[String],
    files: &[monocode_core::checkpoint::CheckpointFile],
    previous: &[Project],
    mut locate: impl FnMut(&Path) -> Option<(String, String)>,
) -> Vec<Project> {
    let locations: Vec<_> = attached.iter().map(|p| locate(Path::new(p))).collect();
    let mut projects: Vec<_> = attached
        .iter()
        .map(|path| {
            let mut checkouts = previous
                .iter()
                .find(|p| &p.path == path)
                .map(|p| {
                    p.checkouts
                        .iter()
                        .map(|c| Checkout {
                            root: c.root.clone(),
                            count: 0,
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if !checkouts.iter().any(|c| &c.root == path) {
                checkouts.insert(
                    0,
                    Checkout {
                        root: path.clone(),
                        count: 0,
                    },
                );
            }
            Project {
                path: path.clone(),
                checkouts,
            }
        })
        .collect();
    let mut seen = HashSet::new();
    for file in files {
        if !seen.insert(&file.path) {
            continue;
        }
        let Some((root, main)) = locate(Path::new(&file.path)) else {
            continue;
        };
        // Prefer the most specific assigned folder, then its main repository.
        let index = attached
            .iter()
            .enumerate()
            .filter(|(_, path)| Path::new(&file.path).starts_with(Path::new(path)))
            .max_by_key(|(_, path)| path.len())
            .map(|(i, _)| i)
            .or_else(|| {
                locations.iter().position(|location| {
                    location
                        .as_ref()
                        .is_some_and(|(_, assigned_main)| assigned_main == &main)
                })
            });
        let Some(index) = index else {
            continue;
        };
        let project = &mut projects[index];
        let target = if Path::new(&file.path).starts_with(Path::new(&project.path)) {
            project.path.clone()
        } else {
            root
        };
        if let Some(checkout) = project.checkouts.iter_mut().find(|c| c.root == target) {
            checkout.count += 1;
        } else {
            project.checkouts.push(Checkout {
                root: target,
                count: 1,
            });
        }
    }
    projects
}

impl Monos {
    /// The badge reads one session recording, not the full indexes of all its
    /// assigned repositories. Coalesced, cached and always off the UI thread.
    pub(crate) fn refresh_changes_summary(&mut self, cx: &mut Context<Self>) {
        if let Some(mono) = self.current().cloned() {
            self.ensure_changes_summary(&mono, cx);
        }
    }

    pub(super) fn ensure_changes_summary(&mut self, mono: &Mono, cx: &mut Context<Self>) {
        let chat = self.roster.chats.get(&mono.id).map(|v| v.read(cx));
        let source = Source {
            session: chat.as_ref().map(|v| v.summary().id).or(mono.session_id),
            cwd: chat
                .as_ref()
                .map(|v| {
                    v.settings()
                        .worktree_cwd
                        .as_ref()
                        .unwrap_or(&v.summary().cwd)
                        .clone()
                })
                .unwrap_or_else(|| mono.projects.first().cloned().unwrap_or_default()),
            updated: chat.as_ref().map_or(0, |v| v.summary().updated_at),
            projects: mono.projects.clone(),
        };
        let summary = self
            .surfaces
            .project_changes
            .summaries
            .entry(mono.id.clone())
            .or_default();
        if summary.source.as_ref() != Some(&source) {
            if summary
                .source
                .as_ref()
                .is_some_and(|old| old.session != source.session || old.cwd != source.cwd)
            {
                summary.projects.clear();
            } else {
                summary
                    .projects
                    .retain(|p| source.projects.contains(&p.path));
            }
            summary.source = Some(source.clone());
            summary.loaded = None;
            summary.revision += 1;
        }
        if summary.loading
            || summary
                .loaded
                .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        summary.loading = true;
        #[cfg(test)]
        {
            self.surfaces.project_changes.summary_loads += 1;
        }
        let revision = summary.revision;
        let previous = summary.projects.clone();
        let id = mono.id.clone();
        let work_source = source.clone();
        let database = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let files = match (work_source.session, monocode_core::checkpoint::store()) {
                (Some(session), Some(store))
                    if !work_source.cwd.is_empty() && work_source.cwd != "~" =>
                {
                    let mut aliases = vec![session.to_string()];
                    if let Ok(persisted) =
                        locked(&database).and_then(|s| s.persisted_session_id(session))
                        && !aliases.contains(&persisted)
                    {
                        aliases.push(persisted);
                    }
                    store
                        .status_readonly_aliases(&aliases, &work_source.cwd)?
                        .files
                }
                _ => Vec::new(),
            };
            Ok::<_, String>(group_files(
                &work_source.projects,
                &files,
                &previous,
                repository,
            ))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(summary) = this.surfaces.project_changes.summaries.get_mut(&id) else {
                    return;
                };
                summary.loading = false;
                if summary.revision != revision || summary.source.as_ref() != Some(&source) {
                    // Its source moved on while it loaded; load what it is now.
                    this.refresh_changes_summary(cx);
                    cx.notify();
                    return;
                }
                summary.loaded = Some(Instant::now());
                let differs = match result {
                    Ok(projects) => {
                        let differs = summary.projects != projects || summary.error.is_some();
                        summary.projects = projects;
                        summary.error = None;
                        differs
                    }
                    Err(error) => {
                        let differs = summary.error.as_ref() != Some(&error);
                        summary.error = Some(error);
                        differs
                    }
                };
                if differs {
                    this.changed(cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn hide_review(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = &self.surfaces.overview.review {
            review.update(cx, |view, cx| view.set_visible(false, cx));
        }
    }

    pub(super) fn clear_review(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = self.surfaces.overview.review.take() {
            review.update(cx, |view, cx| view.set_visible(false, cx));
        }
    }

    pub(super) fn set_overview_route(&mut self, route: Option<Route>, cx: &mut Context<Self>) {
        let was_review = self.surfaces.overview.route == Some(Route::Review);
        self.surfaces.overview.route = route;
        if was_review && self.surfaces.overview.route != Some(Route::Review) {
            self.hide_review(cx);
        }
    }

    /// Stops watching git and releases any open review pane for a Mono being removed.
    pub(super) fn stop_changes_for_mono(&mut self, id: &str, cx: &mut Context<Self>) {
        let mut to_hide = Vec::new();
        for ((mono, _), surface) in &mut self.surfaces.project_changes.surfaces {
            if mono != id {
                continue;
            }
            if surface.enabled {
                surface.enabled = false;
                surface.git.update(cx, |v, _| v.stop_watching());
                surface.changes.update(cx, |v, cx| v.set_enabled(false, cx));
            }
            if let Some(review) = &surface.review {
                to_hide.push(review.clone());
            }
        }
        for review in to_hide {
            if self
                .surfaces
                .overview
                .review
                .as_ref()
                .is_some_and(|open| open.entity_id() == review.entity_id())
            {
                self.surfaces.overview.review = None;
                if self.surfaces.overview.route == Some(Route::Review) {
                    self.surfaces.overview.route = None;
                }
            }
            review.update(cx, |view, cx| view.set_visible(false, cx));
        }
    }

    /// Stops watching git while nothing shows the Changes tab.
    pub(crate) fn pause_changes(&mut self, cx: &mut Context<Self>) {
        for surface in self.surfaces.project_changes.surfaces.values_mut() {
            if surface.enabled {
                surface.enabled = false;
                surface.git.update(cx, |v, _| v.stop_watching());
                surface.changes.update(cx, |v, cx| v.set_enabled(false, cx));
            }
        }
        self.hide_review(cx);
    }

    pub(super) fn ensure_changes(
        &mut self,
        mono: &Mono,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let projects = self.surfaces.project_changes.projects(mono);
        let selected = self.surfaces.project_changes.selected_root(mono, &projects);
        // Checkouts that left this Mono take their models with them. Another
        // checkout's surface stays only while it holds a commit in progress or
        // the review page shows it.
        let roots: HashSet<&str> = projects
            .iter()
            .flat_map(|p| &p.checkouts)
            .map(|c| c.root.as_str())
            .collect();
        let shown = (self.surfaces.overview.route == Some(Route::Review))
            .then_some(self.surfaces.overview.review.as_ref())
            .flatten()
            .map(Entity::entity_id);
        let app: &App = cx;
        let mut dropped = Vec::new();
        self.surfaces
            .project_changes
            .surfaces
            .retain(|(m, r), surface| {
                let reviewed = surface
                    .review
                    .as_ref()
                    .is_some_and(|review| Some(review.entity_id()) == shown);
                let keep = m != &mono.id
                    || selected.as_ref() == Some(r)
                    || roots.contains(r.as_str())
                        && (reviewed || surface.changes.read(app).holds_work(app));
                if !keep {
                    dropped.push((
                        surface.enabled.then(|| surface.git.clone()),
                        surface.review.clone(),
                    ));
                }
                keep
            });
        for (git, review) in dropped {
            if let Some(git) = git {
                git.update(cx, |v, _| v.stop_watching());
            }
            if let Some(review) = review {
                if self
                    .surfaces
                    .overview
                    .review
                    .as_ref()
                    .is_some_and(|open| open.entity_id() == review.entity_id())
                {
                    self.surfaces.overview.review = None;
                    if self.surfaces.overview.route == Some(Route::Review) {
                        self.surfaces.overview.route = None;
                    }
                }
                review.update(cx, |view, cx| view.set_visible(false, cx));
            }
        }
        let Some(root) = selected else {
            self.pause_changes(cx);
            return;
        };
        self.surfaces
            .project_changes
            .selected
            .insert(mono.id.clone(), root.clone());
        let key = (mono.id.clone(), root.clone());
        for (other, surface) in &mut self.surfaces.project_changes.surfaces {
            if other != &key && surface.enabled {
                surface.enabled = false;
                surface.git.update(cx, |v, _| v.stop_watching());
                surface.changes.update(cx, |v, cx| v.set_enabled(false, cx));
            }
        }
        if !self.surfaces.project_changes.surfaces.contains_key(&key) {
            let git = cx.new(|cx| crate::git_status::ProjectGit::new(root, cx));
            let provider = self
                .chat()
                .map(|v| Kind::from_id(&v.read(cx).summary().provider))
                .unwrap_or(Kind::Codex);
            let changes = cx.new(|cx| {
                let mut view = crate::changes::Changes::new(git.clone(), window, cx);
                view.text_provider = provider;
                view
            });
            let event_key = key.clone();
            let changes_event = cx.subscribe(
                &changes,
                move |this, view, event: &crate::changes::ChangesEvent, cx| match event {
                    crate::changes::ChangesEvent::View(mode) => {
                        view.update(cx, |v, cx| v.set_view(*mode, cx))
                    }
                    crate::changes::ChangesEvent::OpenDiff { cwd, path, staged } => {
                        this.open_change_review(&event_key, cwd, path.as_deref(), *staged, cx)
                    }
                },
            );
            let summary_id = mono.id.clone();
            let git_event = cx.subscribe(
                &git,
                move |this, _, changed: &crate::git_status::GitChanged, cx| {
                    if !(changed.project || changed.status || changed.refs) {
                        return;
                    }
                    if let Some(summary) =
                        this.surfaces.project_changes.summaries.get_mut(&summary_id)
                    {
                        summary.loaded = None;
                        summary.revision += 1;
                    }
                    if let Some(mono) = this.roster.get(&summary_id).cloned() {
                        this.ensure_changes_summary(&mono, cx);
                    }
                    cx.notify();
                },
            );
            self.surfaces.project_changes.surfaces.insert(
                key.clone(),
                Surface {
                    git,
                    changes,
                    review: None,
                    enabled: false,
                    _subscriptions: vec![changes_event, git_event],
                },
            );
        }
        let surface = self
            .surfaces
            .project_changes
            .surfaces
            .get_mut(&key)
            .unwrap();
        if !surface.enabled {
            surface.enabled = true;
            surface.changes.update(cx, |v, cx| v.set_enabled(true, cx));
            surface.git.update(cx, |v, cx| v.set_polling(true, cx));
        }
        if self.surfaces.overview.route == Some(Route::Review)
            && let Some(review) = self.surfaces.overview.review.clone()
            && !review.read(cx).visible()
        {
            review.update(cx, |view, cx| view.set_visible(true, cx));
        }
    }

    fn open_change_review(
        &mut self,
        key: &(String, String),
        cwd: &str,
        path: Option<&str>,
        staged: bool,
        cx: &mut Context<Self>,
    ) {
        // A retained surface never follows another Mono's current selection.
        if self.roster.active.as_ref() != Some(&key.0)
            || self.surfaces.project_changes.selected.get(&key.0) != Some(&key.1)
        {
            return;
        }
        let Some(surface) = self.surfaces.project_changes.surfaces.get(key) else {
            return;
        };
        let review = surface.review.clone().unwrap_or_else(|| {
            cx.new(|cx| {
                crate::review::ReviewPane::new(
                    surface.git.clone(),
                    crate::review::ReviewState::default(),
                    cx,
                )
            })
        });
        if surface.review.is_none() {
            let review_key = key.clone();
            let event = cx.subscribe(
                &review,
                move |this, _, event: &crate::review::ReviewEvent, cx| {
                    match event {
                        crate::review::ReviewEvent::Empty => {
                            if let Some(surface) =
                                this.surfaces.project_changes.surfaces.get_mut(&review_key)
                                && let Some(review) = surface.review.take()
                            {
                                review.update(cx, |view, cx| view.set_visible(false, cx));
                            }
                            if this.roster.active.as_ref() == Some(&review_key.0)
                                && this.surfaces.project_changes.selected.get(&review_key.0)
                                    == Some(&review_key.1)
                            {
                                this.clear_review(cx);
                                if this.surfaces.overview.route == Some(Route::Review) {
                                    this.surfaces.overview.route = None;
                                }
                            }
                        }
                        crate::review::ReviewEvent::Comment(text) => {
                            this.enqueue(&review_key.0, text.clone(), Vec::new(), false, cx)
                        }
                        _ => (),
                    }
                    cx.notify();
                },
            );
            self.surfaces
                .project_changes
                .surfaces
                .get_mut(key)
                .unwrap()
                ._subscriptions
                .push(event);
        }
        if let Some(previous) = self.surfaces.overview.review.as_ref()
            && previous.entity_id() != review.entity_id()
        {
            previous.update(cx, |view, cx| view.set_visible(false, cx));
        }
        review.update(cx, |view, cx| {
            view.open(
                crate::review::ReviewTab::Changes {
                    cwd: cwd.into(),
                    path: path.map(str::to_owned),
                    staged: Some(staged),
                },
                cx,
            );
            view.set_visible(true, cx);
        });
        self.surfaces
            .project_changes
            .surfaces
            .get_mut(key)
            .unwrap()
            .review = Some(review.clone());
        self.surfaces.overview.review = Some(review);
        self.surfaces.overview.route = Some(Route::Review);
        cx.notify();
    }

    pub(super) fn select_change_project(
        &mut self,
        mono: &str,
        project: &str,
        root: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(m) = self.roster.get(mono).cloned() else {
            return;
        };
        let projects = self.surfaces.project_changes.projects(&m);
        if !projects
            .iter()
            .any(|p| p.path == project && p.checkouts.iter().any(|c| c.root == root))
        {
            return;
        }
        self.surfaces
            .project_changes
            .selected
            .insert(mono.into(), root.into());
        self.surfaces
            .project_changes
            .last_roots
            .insert((mono.into(), project.into()), root.into());
        self.ensure_changes(&m, window, cx);
        cx.notify();
    }

    fn pick_change_checkout(
        &mut self,
        mono: String,
        project: String,
        checkouts: Vec<Checkout>,
        anchor: AnchorSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.surfaces.project_changes.selected.get(&mono);
        let items: Vec<MenuItem> = checkouts
            .iter()
            .enumerate()
            .map(|(ix, checkout)| {
                MenuAction::new(
                    format!("checkout:{ix}"),
                    monocode_core::util::paths::basename(&checkout.root),
                )
                .description(checkout.root.clone())
                .checked(selected == Some(&checkout.root))
                .badge(if checkout.count > 0 {
                    checkout.count.to_string()
                } else {
                    String::new()
                })
                .into()
            })
            .collect();
        let menu = cx.new(|cx| Menu::new("Working copies", items, window, cx).width(280.));
        let event = cx.subscribe(&menu, move |this, _, event: &MenuEvent, cx| {
            this.surfaces.overlays.picker = None;
            if let MenuEvent::Picked(action, _) = event
                && let Some(checkout) = action
                    .strip_prefix("checkout:")
                    .and_then(|n| n.parse::<usize>().ok())
                    .and_then(|i| checkouts.get(i))
            {
                // Entity creation needs a Window; defer selection to the next
                // overview render, which also activates exactly one poller.
                if this
                    .roster
                    .get(&mono)
                    .is_some_and(|m| m.projects.contains(&project))
                {
                    this.surfaces
                        .project_changes
                        .selected
                        .insert(mono.clone(), checkout.root.clone());
                    this.surfaces
                        .project_changes
                        .last_roots
                        .insert((mono.clone(), project.clone()), checkout.root.clone());
                    this.pause_changes(cx);
                }
            }
            cx.notify();
        });
        self.surfaces.overlays.picker = Some(OpenPicker {
            schedule: None,
            menu,
            anchor: Anchor::Slot(anchor),
            width: 280.,
            align: crate::popover::Align::Start,
            _events: vec![event],
        });
        cx.notify();
    }

    pub(super) fn changes_list(&self, mono: &Mono, cx: &mut Context<Self>) -> AnyElement {
        let projects = self.surfaces.project_changes.projects(mono);
        if projects.is_empty() {
            return div()
                .px_4()
                .py_4()
                .text_size(px(12.))
                .text_color(content(0.45))
                .child(format!(
                    "Give {} a project to work on, and its changes show up here to commit.",
                    mono.label()
                ))
                .into_any_element();
        }
        let selected = self.surfaces.project_changes.selected_root(mono, &projects);
        let tabs = div()
            .id("mono-changes-projects")
            .debug_selector(|| "mono-changes-projects".into())
            .role(Role::TabList)
            .aria_label("Projects")
            .h(px(PANE_HEADER_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(1.))
            .px_2()
            .overflow_x_scroll()
            .border_b_1()
            .border_color(content(0.08))
            .children(projects.into_iter().enumerate().map(|(ix, project)| {
                let active = project
                    .checkouts
                    .iter()
                    .any(|c| selected.as_ref() == Some(&c.root));
                let appearances = crate::appearances::Appearances::global(cx);
                let label = appearances.read(cx).label(&project.path);
                let mark = appearances.read(cx).mark(&project.path, 14.);
                let count = project.count();
                let remembered = self
                    .surfaces
                    .project_changes
                    .last_roots
                    .get(&(mono.id.clone(), project.path.clone()));
                let target = project
                    .checkouts
                    .iter()
                    .find(|c| {
                        if active {
                            selected.as_ref() == Some(&c.root)
                        } else {
                            remembered == Some(&c.root)
                        }
                    })
                    .unwrap_or(&project.checkouts[0])
                    .root
                    .clone();
                let mono_id = mono.id.clone();
                let path = project.path.clone();
                let title = format!(
                    "{label}, {count} pending changes{}",
                    if active { ", selected" } else { "" }
                );
                let checkouts = project.checkouts.clone();
                let picker_mono = mono.id.clone();
                let picker_project = project.path.clone();
                let anchor = AnchorSlot::default();
                div()
                    .h(px(24.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .rounded_md()
                    .when(active, |d| d.bg(content(0.08)))
                    .text_size(px(12.))
                    .text_color(content(if active { 1. } else { 0.5 }))
                    .child(
                        div()
                            .id(("mono-changes-project", ix))
                            .debug_selector(move || format!("mono-changes-project-{ix}"))
                            .role(Role::Tab)
                            .aria_selected(active)
                            .aria_label(title)
                            .cursor_pointer()
                            .h_full()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .rounded_md()
                            .hover(|s| s.bg(content(0.05)))
                            .child(mark)
                            .child(div().max_w(px(160.)).truncate().child(label))
                            .when(count > 0, |d| {
                                d.child(div().text_color(content(0.4)).child(count.to_string()))
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_change_project(&mono_id, &path, &target, window, cx)
                            })),
                    )
                    .when(project.checkouts.len() > 1, |d| {
                        d.child(
                            div()
                                .id(("mono-changes-checkouts", ix))
                                .role(Role::Button)
                                .aria_label("Switch project working copy")
                                .size(px(18.))
                                .mr_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_sm()
                                .hover(|s| s.bg(content(0.08)))
                                .child(anchor.probe())
                                .child(icon("chevron-down", 12.))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.pick_change_checkout(
                                        picker_mono.clone(),
                                        picker_project.clone(),
                                        checkouts.clone(),
                                        anchor.clone(),
                                        window,
                                        cx,
                                    )
                                })),
                        )
                    })
            }));
        div()
            .id("mono-changes")
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(tabs)
            .when_some(
                selected.and_then(|root| {
                    self.surfaces
                        .project_changes
                        .surfaces
                        .get(&(mono.id.clone(), root))
                }),
                |d, surface| d.child(div().flex_1().min_h_0().child(surface.changes.clone())),
            )
            .when_some(
                self.surfaces
                    .project_changes
                    .summaries
                    .get(&mono.id)
                    .and_then(|s| s.error.clone()),
                |d, error| {
                    d.child(
                        div()
                            .px_3()
                            .py_2()
                            .text_size(px(12.))
                            .text_color(rgb(crate::ui::DANGER))
                            .child(format!("Couldn’t load repositories: {error}")),
                    )
                },
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(path: &str) -> monocode_core::checkpoint::CheckpointFile {
        monocode_core::checkpoint::CheckpointFile {
            path: path.into(),
            relative: path.into(),
            status: "modified".into(),
            additions: 1,
            deletions: 0,
            exact: true,
            undoable: true,
        }
    }
    fn locate(path: &Path) -> Option<(String, String)> {
        for (root, main) in [("/a-wt", "/a"), ("/a", "/a"), ("/ab", "/ab"), ("/b", "/b")] {
            if path.starts_with(root) {
                return Some((root.into(), main.into()));
            }
        }
        None
    }
    #[test]
    fn all_assignments_have_tabs_and_recorded_worktrees_stay_with_their_project() {
        let assigned = vec!["/a".into(), "/b".into(), "/empty".into()];
        let grouped = group_files(
            &assigned,
            &[
                file("/a/one"),
                file("/a-wt/two"),
                file("/a-wt/two"),
                file("/b/one"),
                file("/ab/outside"),
            ],
            &[],
            locate,
        );
        assert_eq!(
            grouped.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(),
            ["/a", "/b", "/empty"]
        );
        assert_eq!(
            grouped.iter().map(Project::count).collect::<Vec<_>>(),
            [2, 1, 0]
        );
        assert_eq!(
            grouped[0]
                .checkouts
                .iter()
                .map(|c| c.root.as_str())
                .collect::<Vec<_>>(),
            ["/a", "/a-wt"]
        );
        let committed = group_files(&assigned, &[], &grouped, locate);
        assert_eq!(
            committed[0].checkouts.len(),
            2,
            "checkout survives commit so it can still be pushed"
        );
        assert_eq!(committed.iter().map(Project::count).sum::<usize>(), 0);
    }
    #[test]
    fn selection_survives_refresh_and_falls_back_when_assignment_is_removed() {
        let projects = group_files(
            &["/a".into(), "/b".into()],
            &[file("/a-wt/one")],
            &[],
            locate,
        );
        assert_eq!(
            selected_root(Some("/a-wt"), &projects).as_deref(),
            Some("/a-wt")
        );
        assert_eq!(
            selected_root(Some("/removed"), &projects).as_deref(),
            Some("/a")
        );
        assert_eq!(
            selected_root(Some("/a-wt"), &projects[1..]).as_deref(),
            Some("/b")
        );
        assert_eq!(selected_root(None, &[]), None);
    }
    #[test]
    fn a_monos_selection_and_badge_do_not_leak_to_another_mono() {
        let mut state = ProjectChanges::default();
        let a = Mono {
            id: "first".into(),
            projects: vec!["/a".into(), "/b".into()],
            ..Default::default()
        };
        let b = Mono {
            id: "second".into(),
            projects: a.projects.clone(),
            ..Default::default()
        };
        state.selected.insert(a.id.clone(), "/b".into());
        state.summaries.insert(
            a.id.clone(),
            Summary {
                projects: group_files(&a.projects, &[file("/a/one")], &[], locate),
                ..Default::default()
            },
        );
        assert_eq!(
            state.selected_root(&a, &state.projects(&a)).as_deref(),
            Some("/b")
        );
        assert_eq!(
            state.selected_root(&b, &state.projects(&b)).as_deref(),
            Some("/a")
        );
        assert_eq!((state.count(&a.id), state.count(&b.id)), (1, 0));
    }
}
