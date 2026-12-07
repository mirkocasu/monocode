//! The three application destinations share one navigation and focus boundary.
use super::{MenuTarget, Shell, session_loading, tabs::TAB_CLOSE_MIN_WIDTH};
use crate::inbox_service::{Changed, InboxService};
use crate::tab_tile::title_tab_plate;
use crate::theme::*;
use crate::ui::icon;
use crate::{automations, inbox, notes};
use crate::{
    popover::Anchor,
    store::locked,
    tab_tile::{Face, NARROW_TAB, TAB_TILE, TAB_TILE_GAP, mark_tile},
    workspace::TitleTab,
};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Focusable, MouseButton, MouseDownEvent, Role, SharedString,
    StyleRefinement, Window, div, px,
};

pub(super) use crate::workspace::AppView;

pub(super) struct SurfaceTab {
    pub(super) tab: TitleTab,
    pub(super) menu: MenuTarget,
    pub(super) label: &'static str,
    pub(super) icon: &'static str,
    pub(super) id: SharedString,
    /// Hover group that reveals the close button.
    pub(super) group: &'static str,
    pub(super) close_id: SharedString,
    pub(super) active: bool,
}

impl Shell {
    pub(super) fn app_view_open(&self) -> bool {
        self.active_app_view.is_some()
    }

    pub(super) fn app_view_label(&self) -> Option<&'static str> {
        self.active_app_view.map(|view| match view {
            AppView::Inbox => "Inbox",
            AppView::Notes => "Notes",
            AppView::Automations => "Automations",
        })
    }

    pub(super) fn app_title_tab(
        &self,
        view: AppView,
        width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let label = view.label();
        self.surface_title_tab(
            SurfaceTab {
                tab: TitleTab::App(view),
                menu: MenuTarget::AppTab(view),
                label,
                icon: view.icon(),
                id: format!("app-title-tab-{label}").into(),
                group: "app-title-tab",
                close_id: format!("close-app-tab-{label}").into(),
                active: self.active_app_view == Some(view),
            },
            width,
            cx,
        )
    }

    /// A title bar tab for a page that has no conversation behind it.
    pub(super) fn surface_title_tab(
        &self,
        spec: SurfaceTab,
        width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let SurfaceTab {
            tab,
            menu,
            label,
            icon: icon_name,
            id,
            group,
            close_id,
            active,
        } = spec;
        let close = active || width >= TAB_CLOSE_MIN_WIDTH;
        let (tab_id, close_selector) = (id.clone(), close_id.clone());
        div()
            .id(id)
            .debug_selector(move || tab_id.to_string())
            .group(group)
            .role(Role::Tab)
            .aria_label(label)
            .aria_selected(active)
            .cursor_pointer()
            .w(px(width))
            .h(px(TITLE_BAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .relative()
            .child(
                title_tab_plate(active, false)
                    .text_color(content(if active { 1. } else { 0.5 }))
                    .w_full()
                    .min_w_0()
                    .when(close && width >= TAB_CLOSE_MIN_WIDTH, |d| d.pr_7())
                    .when(width < NARROW_TAB, |d| {
                        d.px(px(((width - TAB_TILE.w) / 2.).max(0.)))
                    })
                    .gap(px(TAB_TILE_GAP))
                    .group_hover(group, |s| {
                        s.text_color(content(1.)).bg(title_tab_fill(active, true))
                    })
                    .child(mark_tile(
                        &TAB_TILE,
                        Face::Neutral,
                        icon(icon_name, 14.).text_color(crate::tab_tile::tile_ink()),
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(TITLE_TAB_TEXT_SIZE))
                            .child(label),
                    ),
            )
            .when(close, |d| {
                let closing = tab.clone();
                d.child(
                    div()
                        .id(close_id)
                        .debug_selector(move || close_selector.to_string())
                        .role(Role::Button)
                        .aria_label(format!("Close {label}"))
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
                            this.close_title_tabs(std::slice::from_ref(&closing), None, window, cx);
                        })),
                )
            })
            .on_mouse_down(MouseButton::Left, {
                let tab = tab.clone();
                cx.listener(move |this, event, _, cx| this.start_tab_drag(tab.clone(), event, cx))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_menu(menu.clone(), Anchor::Point(event.position), window, cx)
                }),
            )
            .on_mouse_up(MouseButton::Middle, {
                let tab = tab.clone();
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_title_tabs(std::slice::from_ref(&tab), None, window, cx);
                })
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.tabs.take_skip_click() {
                    return;
                }
                this.open_title_tab(&tab, window, cx);
            }))
    }
    /// Reads how many notes the store holds for the sidebar's Notes row.
    pub(super) fn load_note_count(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let work = cx
            .background_executor()
            .spawn(async move { locked(&store)?.list_notes().map(|notes| notes.len()) });
        cx.spawn(async move |this, cx| {
            let Ok(count) = work.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.note_count != Some(count) {
                    this.note_count = Some(count);
                    this.notify_sidebar(cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn leave_app_views(&mut self, cx: &mut Context<Self>) {
        if self.active_app_view == Some(AppView::Notes)
            && let Some(notes) = &self.notes
        {
            notes.update(cx, |notes, cx| notes.flush(cx));
        }
        self.active_app_view = None;
        self.invalidate_chrome(cx);
    }

    pub(super) fn close_app_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_app_views(cx);
        if self.workspace.active.is_none() {
            let previous = self
                .workspace
                .project_focus
                .get(&self.workspace.project)
                .copied()
                .filter(|id| self.workspace.tab_of(*id).is_some());
            if let Some(id) = previous {
                self.activate_session(id, window, cx);
            }
        }
        self.ensure_project_session(window, cx);
        self.update_chat_visibility(cx);
        self.sync_right_panel(cx);
        self.focus_active(window, cx);
        if let Some(tab) = self.active_title_tab(cx) {
            self.remember_title_tab(tab);
        }
        self.reconcile_navigation(cx);
        cx.notify();
    }

    fn prepare_app_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_app_search(cx);
        self.close_preview(cx);
        self.close_menu(cx);
        if self.settings.is_some() {
            self.close_settings(window, cx);
        }
        if let Some(monos) = self.monos.clone() {
            monos.update(cx, |monos, cx| monos.close(cx));
        }
        self.navigation_revision += 1;
        self.review_focused = false;
        self.pending_composer_focus = None;
    }

    fn show_app_view(&mut self, view: AppView, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_app_view != Some(view) {
            self.leave_app_views(cx);
        }
        self.active_app_view = Some(view);
        if !self.layout_mode().is_classic() {
            self.remember_title_tab(TitleTab::App(view));
            self.reveal_active_tab(cx);
        }
        self.update_chat_visibility(cx);
        self.sync_right_panel(cx);
        self.invalidate_chrome(cx);
        self.focus_app_view(window, cx);
        self.save(cx);
        cx.notify();
    }

    /// The open app view, drawn again only when it changes itself: Shell's
    /// own redraws reuse what it drew.
    pub(super) fn app_view_body(&self) -> Option<AnyElement> {
        let view = self.active_app_view_handle()?;
        Some(
            view.cached(StyleRefinement::default().size_full())
                .into_any_element(),
        )
    }

    fn active_app_view_handle(&self) -> Option<gpui::AnyView> {
        match self.active_app_view? {
            AppView::Notes => self.notes.clone().map(Into::into),
            AppView::Inbox => self.inbox.clone().map(Into::into),
            AppView::Automations => self.automations.clone().map(Into::into),
        }
    }

    /// The open app view shows times relative to now ("3m", a run's
    /// minutes): the session clock draws it again.
    pub(super) fn tick_app_view(&self, cx: &mut App) {
        if let Some(view) = self.active_app_view_handle() {
            cx.notify(view.entity_id());
        }
    }

    pub(super) fn focus_app_view(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let focus = match self.active_app_view {
            Some(AppView::Notes) => self.notes.as_ref().map(|view| view.focus_handle(cx)),
            Some(AppView::Inbox) => self.inbox.as_ref().map(|view| view.focus_handle(cx)),
            Some(AppView::Automations) => {
                self.automations.as_ref().map(|view| view.focus_handle(cx))
            }
            None => return false,
        };
        if let Some(focus) = focus {
            window.focus(&focus, cx);
        }
        true
    }

    pub(super) fn open_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_app_view(window, cx);
        let fresh = self.notes.is_none();
        if fresh {
            let view = cx.new(|cx| notes::Notes::new(self.store.clone(), window, cx));
            self.app_view_events.push(cx.subscribe_in(
                &view,
                window,
                |this, _, event: &notes::Event, window, cx| match event {
                    notes::Event::Close => this.close_app_view(window, cx),
                    notes::Event::OpenSource(id) => this.open(*id, window, cx),
                    notes::Event::AddToChat(note) => this.note_to_chat(note.clone(), window, cx),
                },
            ));
            self.app_view_events
                .push(cx.observe(&view, |this, notes, cx| {
                    if let Some(count) = notes.read(cx).count()
                        && this.note_count != Some(count)
                    {
                        this.note_count = Some(count);
                        this.notify_sidebar(cx);
                    }
                }));
            self.notes = Some(view);
        }
        if let Some(notes) = &self.notes {
            let cwd = self.workspace.project.clone();
            let projects = self.workspace.projects().to_vec();
            notes.update(cx, |notes, cx| {
                notes.set_context(cwd, projects, cx);
                if !fresh {
                    notes.refresh(cx);
                }
            });
        }
        self.show_app_view(AppView::Notes, window, cx);
    }

    pub(super) fn open_inbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_app_view(window, cx);
        self.ensure_background_inbox(window, cx);
        if let Some(inbox) = &self.inbox {
            inbox.update(cx, |inbox, cx| inbox.refresh_on_open(cx));
        }
        self.show_app_view(AppView::Inbox, window, cx);
    }

    /// A link to a work item: shown in the Inbox when it can show it, otherwise
    /// in the browser.
    pub(super) fn open_work_link(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_background_inbox(window, cx);
        let Some(inbox) = self
            .inbox
            .clone()
            .filter(|inbox| inbox.read(cx).can_open(url))
        else {
            cx.open_url(url);
            return;
        };
        // Select before the view activates, so it does not pick a row first.
        inbox.update(cx, |inbox, cx| inbox.open_url(url, cx));
        self.open_inbox(window, cx);
    }

    /// See [`inbox::Inbox::heartbeat_items`]; None while no Inbox exists.
    pub(crate) fn inbox_for_heartbeat(
        &self,
        projects: &[String],
        since: u64,
        cx: &App,
    ) -> Option<(Vec<monocode_core::inbox::Item>, u64)> {
        self.inbox
            .as_ref()?
            .read(cx)
            .heartbeat_items(projects, since)
    }

    pub(super) fn ensure_background_inbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inbox.is_none() {
            let projects = self.workspace.projects().iter().map(Into::into).collect();
            let cwd = self.workspace.project.clone().into();
            let connections = cx.new(|_| InboxService::default());
            let view = cx.new(|cx| {
                inbox::Inbox::new(
                    self.store.clone(),
                    connections.clone(),
                    projects,
                    cwd,
                    window,
                    cx,
                )
            });
            self.app_view_events.push(cx.subscribe_in(
                &view,
                window,
                |this, _, event: &inbox::Event, window, cx| match event {
                    inbox::Event::Close => this.close_app_view(window, cx),
                    inbox::Event::OpenSession(id) => this.open(*id, window, cx),
                    inbox::Event::StartSession { item, prompt } => {
                        this.start_inbox_session(item.as_ref().clone(), prompt.clone(), cx);
                    }
                    // The Inbox notifies on every keystroke and selection; the
                    // shell shows only its unread mark.
                    inbox::Event::UnreadChanged => {
                        this.invalidate_chrome(cx);
                        cx.notify();
                    }
                },
            ));
            self.app_view_events.push(cx.subscribe(
                &connections,
                |this, service, _: &Changed, cx| {
                    if let Some(automations) = &this.automations {
                        let connected = service.read(cx).connected();
                        automations
                            .update(cx, |view, cx| view.set_trigger_connections(connected, cx));
                    }
                    this.sync_settings(cx);
                    cx.notify();
                },
            ));
            self.inbox_connections = Some(connections);
            self.inbox = Some(view);
        }
        if let Some(inbox) = &self.inbox {
            let projects = self.workspace.projects().iter().map(Into::into).collect();
            let cwd = self.workspace.project.clone().into();
            inbox.update(cx, |inbox, cx| {
                inbox.set_context(projects, cwd, cx);
            });
        }
    }

    pub(super) fn open_automations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_app_view(window, cx);
        // The trigger menu offers the providers the Inbox has connected.
        if crate::outside::live(cx) {
            self.ensure_background_inbox(window, cx);
        }
        let fresh = self.automations.is_none();
        if fresh {
            let cwd = self.workspace.project.clone();
            let projects = self.workspace.projects().to_vec();
            let view =
                cx.new(|cx| automations::Automations::new(self.store.clone(), cwd, projects, cx));
            self.app_view_events.push(cx.subscribe_in(
                &view,
                window,
                |this, _, event: &automations::Event, window, cx| match event {
                    automations::Event::Close => this.close_app_view(window, cx),
                    automations::Event::Launch(run) => {
                        this.launch_automation(run.as_ref().clone(), true, cx)
                    }
                    automations::Event::OpenSession(id) => {
                        if let Some(native) = this.store.resolve_existing_session_id_cached(id) {
                            this.open(native, window, cx);
                        } else {
                            let store = this.store.clone();
                            let id = id.clone();
                            let work = cx.background_executor().spawn(async move {
                                store.resolve_existing_session_id_reading(&id)
                            });
                            cx.spawn_in(window, async move |this, cx| {
                                if let Ok(Some(native)) = work.await {
                                    let _ = this.update_in(cx, |this, window, cx| {
                                        this.open(native, window, cx)
                                    });
                                }
                            })
                            .detach();
                        }
                    }
                },
            ));
            self.automations = Some(view);
        }
        if let Some(view) = &self.automations {
            let cwd = self.workspace.project.clone();
            let projects = self.workspace.projects().to_vec();
            view.update(cx, |view, cx| {
                let connections = self
                    .inbox_connections
                    .as_ref()
                    .map(|service| service.read(cx).connected())
                    .unwrap_or_default();
                view.set_trigger_connections(connections, cx);
                view.set_context(cwd, projects, cx);
                if !fresh {
                    view.refresh(cx);
                }
            });
        }
        self.show_app_view(AppView::Automations, window, cx);
    }

    pub(super) fn note_to_chat(
        &mut self,
        note: monocode_core::notes::Note,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = note
            .source_cwd
            .clone()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| self.workspace.project.clone());
        let choice = self.new_chat_choice(&cwd);
        let defaults = session_loading::NewSessionDefaults::read(choice, &cwd, cx);
        let store = self.store.clone();
        self.leave_app_views(cx);
        self.navigation_revision += 1;
        let revision = self.navigation_revision;
        let work = cx.background_executor().spawn(async move {
            let store = locked(&store)?;
            let title = (!note.title.trim().is_empty()).then(|| note.title.clone());
            let (summary, settings) = defaults.create_with(
                &store,
                &cwd,
                session_loading::NewSessionOverrides {
                    title,
                    ..Default::default()
                },
            )?;
            Ok::<_, String>((summary, settings, note))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((summary, settings, note)) => {
                    let id = summary.id;
                    this.add(summary, cx);
                    if let Some(view) = this.sessions.view(id).cloned() {
                        view.update(cx, |view, cx| {
                            view.seed_new_settings(settings, cx);
                            view.input().update(cx, |input, cx| {
                                input.set_text(format!("@note/{} ", note.slug), cx)
                            });
                        });
                    }
                    if this.navigation_revision == revision {
                        this.activate_session(id, window, cx);
                    }
                    this.save(cx);
                }
                Err(error) => {
                    this.error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
        self.update_chat_visibility(cx);
        self.focus_active(window, cx);
    }

    pub(super) fn start_inbox_session(
        &mut self,
        item: monocode_core::inbox::Item,
        prompt: String,
        cx: &mut Context<Self>,
    ) {
        let cwd = if item.project_path.is_empty() {
            self.workspace.project.clone()
        } else {
            item.project_path.clone()
        };
        let choice = self.new_chat_choice(&cwd);
        let defaults = session_loading::NewSessionDefaults::read(choice, &cwd, cx);
        let store = self.store.clone();
        self.navigation_revision += 1;
        let revision = self.navigation_revision;
        let work = cx.background_executor().spawn(async move {
            if !std::path::Path::new(&cwd).is_dir() {
                return Err("Choose a project folder before starting work on this item".into());
            }
            let store = locked(&store)?;
            let (summary, settings) = defaults.create_with(
                &store,
                &cwd,
                session_loading::NewSessionOverrides {
                    title: Some(format!("{} · {}", item.reference(), item.title)),
                    work_item: Some(item.work_item()),
                    ..Default::default()
                },
            )?;
            Ok::<_, String>((summary, settings, prompt))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((summary, settings, prompt)) => {
                    let id = summary.id;
                    this.add(summary, cx);
                    if let Some(view) = this.sessions.view(id).cloned() {
                        view.update(cx, |view, cx| view.quick_submit(prompt, settings, cx));
                    }
                    if this.navigation_revision == revision {
                        this.activate_session(id, window, cx);
                    }
                    this.save(cx);
                }
                Err(error) => {
                    this.error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}
