//! The settings surface replaces the rail body and the workspace, preserving
//! open conversations. Its breadcrumb/actions occupy the inset title bar.
use super::Shell;
use crate::conversation::Conversation;
use crate::settings::{ArchivedSession, Section, SettingsContext, SettingsEvent, SettingsView};
use crate::store::locked;
use gpui::prelude::*;
use gpui::{App, Context, Entity, Focusable, PathPromptOptions, Subscription, Window};
use monocode_core::provider::Kind;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher, Hash, Hasher};
use std::path::Path;

/// The settings nav in the sidebar's place. Settings changes draw it again
/// on their own; the sidebar around it keeps what it drew.
pub(super) struct SettingsNav {
    shell: gpui::WeakEntity<Shell>,
    settings: Entity<SettingsView>,
    _changes: Subscription,
    #[cfg(test)]
    shown: Option<Section>,
}
impl SettingsNav {
    fn new(
        shell: gpui::WeakEntity<Shell>,
        settings: Entity<SettingsView>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            shell,
            _changes: cx.observe(&settings, |_, _, cx| cx.notify()),
            settings,
            #[cfg(test)]
            shown: None,
        }
    }
}
impl Render for SettingsNav {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let section = self.settings.read(cx).section;
        #[cfg(test)]
        {
            self.shown = Some(section);
        }
        let search = self.settings.update(cx, |v, cx| v.search_field(true, cx));
        let (select, back) = (self.shell.clone(), self.shell.clone());
        crate::settings::nav(
            section,
            search,
            move |section, window, cx| {
                let _ = select.update(cx, |this, cx| {
                    this.settings_section_needs(section, window, cx);
                    this.select_settings(section, cx)
                });
            },
            move |window, cx| {
                let _ = back.update(cx, |this, cx| this.close_settings(window, cx));
            },
        )
    }
}
impl Shell {
    /// The live sessions whose model lists Settings offers: per provider, the
    /// first one running with the account the project uses, the active one
    /// first.
    fn settings_catalog_sessions(&self, cx: &App) -> Vec<Entity<Conversation>> {
        let active = self.active_chat(cx);
        let mut profiles: HashMap<_, _> = Kind::ALL
            .into_iter()
            .map(|kind| {
                (
                    kind,
                    crate::accounts::get(cx)
                        .map(|center| center.read(cx).selected(kind, &self.workspace.project).id)
                        .unwrap_or_else(|| monocode_core::accounts::DEFAULT.into()),
                )
            })
            .collect();
        if let Some(active) = &active {
            let v = active.read(cx);
            profiles.insert(
                Kind::from_id(&v.summary().provider),
                v.settings().account.id.clone(),
            );
        }
        let mut providers = HashSet::new();
        active
            .iter()
            .chain(self.sessions.live_views().map(|(_, v)| v))
            .filter(|session| {
                let session = session.read(cx);
                let provider = &session.summary().provider;
                profiles.get(&Kind::from_id(provider)) == Some(&session.settings().account.id)
                    && !session.catalog().is_empty()
                    && providers.insert(provider.clone())
            })
            .cloned()
            .collect()
    }
    /// A hash of what `settings_context` reads, but the mobile status: an
    /// open Settings is given a new snapshot only once this changes, so a
    /// Shell notify for an animation frame builds none. A field added to the
    /// snapshot is hashed here too.
    pub(super) fn settings_inputs(&self, cx: &App) -> u64 {
        let mut hash = DefaultHasher::new();
        std::sync::Arc::as_ptr(&self.remote).hash(&mut hash);
        self.mobile
            .invite
            .as_ref()
            .map(|invite| (&invite.url, invite.expires))
            .hash(&mut hash);
        self.quick.error.hash(&mut hash);
        // The statuses come in a map, whose order changes between copies.
        let entries = BuildHasherDefault::<DefaultHasher>::default();
        self.inbox_connections
            .as_ref()
            .map(|service| {
                service
                    .read(cx)
                    .statuses()
                    .iter()
                    .fold(0u64, |sum, entry| sum.wrapping_add(entries.hash_one(entry)))
            })
            .hash(&mut hash);
        for &id in &self.order {
            id.hash(&mut hash);
            self.session_working_copy(id, cx).hash(&mut hash);
            let metadata = self.session_metadata(id, cx);
            metadata.as_ref().is_some_and(|m| m.busy).hash(&mut hash);
            metadata
                .map(|m| m.summary)
                .filter(|s| s.archived && s.cwd == self.workspace.project)
                .map(|s| (&s.title, &s.provider, s.updated_at))
                .hash(&mut hash);
        }
        for session in self.settings_catalog_sessions(cx) {
            let session = session.read(cx);
            session.summary().provider.hash(&mut hash);
            for model in session.catalog() {
                (&model.id, &model.name).hash(&mut hash);
            }
        }
        self.monos
            .as_ref()
            .map(|m| m.read(cx).settings_monos(|p| self.project_label(p, cx)))
            .hash(&mut hash);
        std::mem::discriminant(&self.layout_mode()).hash(&mut hash);
        // A label is the project's own name, or else its folder's.
        let appearances = self.appearances.read(cx);
        let labelled = |paths: &[String], hash: &mut DefaultHasher| {
            paths.len().hash(hash);
            for path in paths {
                (path, appearances.get(path).map(|a| &a.name)).hash(hash);
            }
        };
        labelled(std::slice::from_ref(&self.workspace.project), &mut hash);
        labelled(self.workspace.archived_projects(), &mut hash);
        labelled(self.workspace.projects(), &mut hash);
        hash.finish()
    }
    pub(super) fn settings_context(
        &self,
        mobile: Option<monocode_core::mobile::Status>,
        built_from: u64,
        cx: &App,
    ) -> SettingsContext {
        let mut archived: Vec<_> = self
            .order
            .iter()
            .filter_map(|&id| self.session_metadata(id, cx).map(|m| m.summary))
            .filter(|s| s.archived && s.cwd == self.workspace.project)
            .map(|s| ArchivedSession {
                id: s.id,
                title: s.title.clone(),
                provider: s.provider.clone(),
                updated_at: s.updated_at,
            })
            .collect();
        archived.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        let catalogs = self
            .settings_catalog_sessions(cx)
            .into_iter()
            .map(|session| {
                let session = session.read(cx);
                (
                    session.summary().provider.clone(),
                    session.settings_models(),
                )
            })
            .collect();
        SettingsContext {
            built_from,
            remote: Some(crate::settings::SharedRemote(self.remote.clone())),
            mobile,
            mobile_invite: self.mobile.invite.clone(),
            quick_error: self.quick.error.clone(),
            inbox_connections: self
                .inbox_connections
                .as_ref()
                .map(|service| service.read(cx).statuses())
                .unwrap_or_default(),
            sessions: self
                .order
                .iter()
                .map(|&id| {
                    (
                        id,
                        self.session_working_copy(id, cx).to_owned(),
                        self.session_metadata(id, cx).is_some_and(|m| m.busy),
                    )
                })
                .collect(),
            monos: self
                .monos
                .as_ref()
                .map(|m| m.read(cx).settings_monos(|p| self.project_label(p, cx)))
                .unwrap_or_default(),
            catalogs,
            layout: self.layout_mode(),
            cwd: self.workspace.project.clone(),
            project_label: self.project_label(&self.workspace.project, cx),
            archived,
            archived_projects: self
                .workspace
                .archived_projects()
                .iter()
                .map(|path| (path.clone(), self.project_label(path, cx)))
                .collect(),
            projects: self
                .workspace
                .projects()
                .iter()
                .map(|path| (path.clone(), self.project_label(path, cx)))
                .collect(),
        }
    }
    pub(super) fn open_settings(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.leave_app_search(cx);
        self.close_preview(cx);
        self.menu = None;
        self.settings_section_needs(section, window, cx);
        if self.settings.is_some() {
            self.select_settings(section, cx);
            return;
        }
        self.navigation_revision += 1;
        let context = self.settings_context(self.mobile_status(), self.settings_inputs(cx), cx);
        let prefs = self.workspace.preferences.clone();
        let source_paths: Vec<std::path::PathBuf> = self
            .workspace
            .skill_source_paths
            .iter()
            .map(std::path::PathBuf::from)
            .collect();
        let view = cx.new(|cx| {
            let mut view = SettingsView::new(section, prefs, context, cx);
            view.set_skill_source_paths(source_paths);
            view
        });
        self.settings_events = Some(cx.subscribe_in(
            &view,
            window,
            |this, _, event: &SettingsEvent, window, cx| {
                match event {
                    SettingsEvent::Section(section) => {
                        this.settings_section_needs(*section, window, cx);
                        this.select_settings(*section, cx)
                    }
                    SettingsEvent::ManageInboxProvider(provider) => {
                        this.open_inbox(window, cx);
                        if let Some(inbox) = &this.inbox {
                            inbox.update(cx, |inbox, cx| inbox.open_connection(*provider, cx));
                        }
                    }
                    SettingsEvent::WhatsNew => {
                        this.open_whats_new(crate::notifications::updater::version().into(), cx)
                    }
                    SettingsEvent::CheckAppUpdates => {
                        this.notification_state
                            .updater
                            .update(cx, |updater, cx| updater.check(true, cx));
                    }
                    SettingsEvent::CheckHarnessUpdates => {
                        let hidden = this.workspace.preferences.hidden_providers.clone();
                        this.notification_state
                            .harness
                            .update(cx, |notice, cx| notice.check_now(hidden, cx));
                    }
                    SettingsEvent::Changed(prefs) => {
                        #[cfg(target_os = "linux")]
                        if this.workspace.preferences.wayland_window_decorations
                            != prefs.wayland_window_decorations
                            && let Some(decorations) =
                                prefs.wayland_decorations(cx.compositor_name())
                        {
                            window.request_decorations(decorations);
                        }
                        this.set_preferences(*prefs.clone(), cx);
                        this.save(cx);
                        this.invalidate_chrome(cx);
                        cx.notify();
                    }
                    SettingsEvent::Preview(prefs) => {
                        this.workspace.preferences = *prefs.clone();
                        this.invalidate_chrome(cx);
                        cx.notify();
                    }
                    SettingsEvent::NewLayout(on) => {
                        if this.layout_mode().is_classic() == *on {
                            this.toggle_layout(cx);
                        }
                        this.sync_settings(cx);
                    }
                    SettingsEvent::NewLayoutBoxy(boxy) => {
                        this.workspace.set_boxy_frame(*boxy);
                        this.layout_changed(cx);
                        this.sync_settings(cx);
                    }
                    SettingsEvent::SkillSourceMode(path, source) => {
                        let key = path.display().to_string();
                        let changed = if *source {
                            this.workspace.skill_source_paths.insert(key)
                        } else {
                            this.workspace.skill_source_paths.remove(&key)
                        };
                        if changed {
                            this.save(cx);
                        }
                    }
                    SettingsEvent::OpenSession(id) => {
                        this.close_settings(window, cx);
                        this.open(*id, window, cx);
                    }
                    SettingsEvent::Archive(id, archived) => {
                        if this
                            .session_metadata(*id, cx)
                            .is_some_and(|m| m.summary.archived != *archived)
                        {
                            this.toggle_archive(*id, cx);
                        }
                    }
                    SettingsEvent::Delete(id) => this.delete_from_settings(*id, window, cx),
                    SettingsEvent::UnarchiveProject(path) => this.unarchive_project(path, cx),
                    SettingsEvent::DeleteProject(path) => {
                        this.confirm_delete_project(path.clone(), window, cx)
                    }
                    SettingsEvent::RemoveWorktree {
                        cwd,
                        path,
                        delete_sessions,
                    } => this.remove_settings_worktree(
                        cwd.clone(),
                        path.clone(),
                        *delete_sessions,
                        cx,
                    ),
                    SettingsEvent::ChooseBackground => this.choose_chat_background(cx),
                    SettingsEvent::ResetMono(id) => {
                        if let Some(m) = this.monos.clone() {
                            let reset = m.update(cx, |m, cx| m.reset_defaults(id, cx));
                            cx.spawn(async move |this, cx| {
                                let result = reset.await;
                                let _ = this.update(cx, |this, cx| {
                                    if let Some(settings) = &this.settings {
                                        settings
                                            .update(cx, |s, cx| s.management_finished(result, cx));
                                    }
                                    this.sync_settings(cx);
                                });
                            })
                            .detach();
                        }
                    }
                    SettingsEvent::MonoSidebar(id, show, folders) => {
                        if let Some(m) = this.monos.clone() {
                            m.update(cx, |m, cx| m.sidebar_preferences(id, *show, *folders, cx));
                        }
                        this.sync_settings(cx);
                    }
                    SettingsEvent::MobileRefresh => this.sync_settings(cx),
                    SettingsEvent::MobileConfigure {
                        enabled,
                        open_router,
                        remote_address,
                    } => this.mobile_configure(*enabled, *open_router, remote_address.clone(), cx),
                    SettingsEvent::MobilePair => this.mobile_pair(cx),
                    SettingsEvent::MobileCancelInvite => this.mobile_cancel_invite(cx),
                    SettingsEvent::MobileRevoke(id) => this.mobile_revoke(id, cx),
                }
            },
        ));
        let shell = cx.weak_entity();
        self.settings_nav = Some(cx.new(|cx| SettingsNav::new(shell, view.clone(), cx)));
        self.settings = Some(view.clone());
        // Settings has its own complete rail, even when the project rail was hidden.
        self.settings_nav_visible = true;
        self.sidebar_slide = None;
        self.sidebar_fraction = 1.;
        window.focus(&view.focus_handle(cx), cx);
        this_update(self, cx);
    }
    /// The Inbox exists once something needs it: its page shows each
    /// provider's connection, which only the Inbox knows.
    fn settings_section_needs(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if section == Section::Inbox && crate::outside::live(cx) {
            self.ensure_background_inbox(window, cx);
        }
    }
    pub(super) fn select_settings(&mut self, section: Section, cx: &mut Context<Self>) {
        if let Some(view) = &self.settings {
            view.update(cx, |v, cx| v.select_section(section, cx));
        }
        this_update(self, cx);
    }
    pub(super) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings = None;
        self.settings_events = None;
        self.settings_nav = None;
        // A code nobody can see should not stay usable.
        if self.mobile.invite.is_some() {
            self.mobile_cancel_invite(cx);
        }
        self.sidebar_slide = None;
        self.sidebar_fraction = if self.workspace.sidebar_visible {
            1.
        } else {
            0.
        };
        self.focus_active(window, cx);
        this_update(self, cx);
    }
    /// Keeps the workspace copy, open Settings and persisted state in sync
    /// when a widget or editor updates the `Preferences` global.
    pub(super) fn observe_preferences(&mut self, cx: &mut Context<Self>) {
        let observer = cx.observe_global::<crate::settings::Preferences>(|this, cx| {
            let prefs = cx.global::<crate::settings::Preferences>().clone();
            if this.workspace.preferences == prefs {
                return;
            }
            let old = std::mem::replace(&mut this.workspace.preferences, prefs);
            this.apply_preferences(Some(&old), cx);
            this.sync_settings(cx);
            this.save(cx);
            cx.notify();
        });
        self.observations.push(observer);
    }

    pub(super) fn set_preferences(
        &mut self,
        prefs: crate::settings::Preferences,
        cx: &mut Context<Self>,
    ) -> bool {
        let global_matches = cx.try_global::<crate::settings::Preferences>() == Some(&prefs);
        if self.workspace.preferences == prefs && global_matches {
            return false;
        }
        // Slider drags preview into `workspace.preferences` before commit, so
        // recover the last committed value from the global when they already match.
        let old = if self.workspace.preferences != prefs {
            std::mem::replace(&mut self.workspace.preferences, prefs.clone())
        } else {
            cx.try_global::<crate::settings::Preferences>()
                .cloned()
                .unwrap_or_else(|| self.workspace.preferences.clone())
        };
        crate::settings::Preferences::set(prefs, cx);
        self.apply_preferences(Some(&old), cx);
        true
    }

    pub(super) fn update_preferences(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut crate::settings::Preferences),
    ) -> bool {
        let mut next = self.workspace.preferences.clone();
        change(&mut next);
        self.set_preferences(next, cx)
    }

    /// Learn which provider CLIs are installed before a model picker opens,
    /// and again whenever binary paths may have changed.
    fn probe_installed_providers(&mut self, cx: &mut Context<Self>) {
        let Some(outside) = crate::outside::get(cx) else {
            return;
        };
        let work = cx
            .background_executor()
            .spawn(async move { crate::pickers::missing_providers_with(outside.as_ref()) });
        cx.spawn(async move |this, cx| {
            let missing = work.await;
            let _ = this.update(cx, |_, cx| {
                crate::pickers::remember_missing_providers(missing, cx);
            });
        })
        .detach();
    }

    pub(super) fn apply_preferences(
        &mut self,
        old: Option<&crate::settings::Preferences>,
        cx: &mut Context<Self>,
    ) {
        let changed =
            |pred: fn(&crate::settings::Preferences, &crate::settings::Preferences) -> bool| {
                old.is_none_or(|prev| pred(prev, &self.workspace.preferences))
            };
        let notifications_changed = changed(|a, b| {
            a.sounds != b.sounds
                || a.notifications != b.notifications
                || a.project_notifications != b.project_notifications
                || a.notification_projects != b.notification_projects
        });
        let quick_changed =
            changed(|a, b| a.quick_composer != b.quick_composer || a.keybindings != b.keybindings);
        let search_changed = changed(|a, b| a.search_panel != b.search_panel);
        let agents_changed = changed(|a, b| {
            a.idle_agents != b.idle_agents || a.claude_entrypoint != b.claude_entrypoint
        });
        let binaries_changed = changed(|a, b| a.binary_paths != b.binary_paths);
        let monos_changed = changed(|a, b| {
            a.monos != b.monos
                || a.mono_menu_bar_icon != b.mono_menu_bar_icon
                || a.default_provider != b.default_provider
                || a.default_models != b.default_models
                || a.project_providers != b.project_providers
                || a.hidden_providers != b.hidden_providers
                || a.recent_models != b.recent_models
                || a.background_model != b.background_model
                || a.default_access != b.default_access
                || a.provider_efforts != b.provider_efforts
        });
        let monos_toggled = old.is_some() && changed(|a, b| a.monos != b.monos);
        let keybindings_changed = changed(|a, b| a.keybindings != b.keybindings);
        let menu_changed = changed(|a, b| {
            a.keybindings != b.keybindings
                || a.autosave != b.autosave
                || a.file_word_wrap != b.file_word_wrap
        });
        let terminal_changed = changed(|a, b| a.terminal_placement != b.terminal_placement);
        let transcripts_changed = changed(|a, b| {
            a.transcript_layout != b.transcript_layout
                || a.anchor_prompts != b.anchor_prompts
                || a.paced_reveal != b.paced_reveal
                || a.collapse_tool_groups != b.collapse_tool_groups
                || a.fold_finished_work != b.fold_finished_work
        });
        let conversation_changed = old.is_some()
            && changed(|a, b| {
                a.chat_background != b.chat_background
                    || a.empty_session != b.empty_session
                    || a.composer_mascot != b.composer_mascot
                    || a.model_controls != b.model_controls
            });

        if old.is_none() {
            crate::settings::Preferences::set(self.workspace.preferences.clone(), cx);
        }
        if notifications_changed {
            #[cfg(test)]
            {
                self.probe.notification_syncs += 1;
            }
            self.sync_notification_preferences(cx);
        }
        if quick_changed {
            self.configure_quick_composer(cx);
        }
        // Switching search styles closes an open search of the other style.
        if search_changed
            && self
                .app_search
                .as_ref()
                .is_some_and(|s| s.panel != self.workspace.preferences.search_panel)
        {
            self.leave_app_search(cx);
            self.update_chat_visibility(cx);
            self.invalidate_chrome(cx);
        }
        if agents_changed || binaries_changed {
            crate::services::reconfigure(&self.workspace.preferences);
        }
        if binaries_changed {
            self.probe_installed_providers(cx);
        }
        if agents_changed {
            self.keep_visible_idle_agents(cx);
        }
        if monos_changed && let Some(monos) = &self.monos {
            #[cfg(test)]
            {
                self.probe.monos_applies += 1;
            }
            let prefs = self.workspace.preferences.clone();
            monos.update(cx, |m, cx| m.set_preferences(prefs, cx));
        }
        // Turning Monos off closes the open one, which uncovers the workspace.
        if monos_toggled {
            self.reconcile_navigation(cx);
        }
        if keybindings_changed {
            #[cfg(test)]
            {
                self.probe.keymap_reinstalls += 1;
            }
            crate::commands::apply(&self.workspace.preferences.keybindings, cx);
        }
        // After the keymap, so the menu shows rebound shortcuts.
        if menu_changed {
            #[cfg(test)]
            {
                self.probe.menu_installs += 1;
            }
            crate::app_menu::install(&self.workspace.preferences, cx);
        }
        if terminal_changed {
            self.sync_right_panel(cx);
        }
        if transcripts_changed {
            #[cfg(test)]
            {
                self.probe.transcript_applies += 1;
            }
            let transcripts: Vec<_> = self
                .sessions
                .live_views()
                .map(|(_, s)| s.read(cx).transcript().clone())
                .collect();
            for transcript in transcripts {
                transcript.update(cx, |view, cx| {
                    view.apply_preferences(&self.workspace.preferences, cx)
                });
            }
        }
        if conversation_changed {
            let views: Vec<_> = self.sessions.live_views().map(|(_, s)| s.clone()).collect();
            for session in views {
                session.update(cx, |_, cx| cx.notify());
            }
        }
    }
    fn choose_chat_background(&mut self, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        let directory =
            crate::services::data_dir(cx).join(crate::project_settings::GLOBAL_BACKGROUNDS);
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = prompt.await
                && let Some(path) = paths.first()
            {
                let source = path.clone();
                let work = cx.background_executor().spawn(async move {
                    monocode_core::project_appearance::import_image(
                        &source, &directory, "global", false,
                    )
                });
                let result = work.await;
                let _ = this.update_in(cx, |this, window, cx| match result {
                    Ok(path) => this.apply_chat_background(path, cx),
                    Err(error) => {
                        let prompt = window.prompt(
                            gpui::PromptLevel::Warning,
                            "Cannot use this image",
                            Some(&error),
                            &["OK"],
                            cx,
                        );
                        cx.spawn(async move |_, _| {
                            let _ = prompt.await;
                        })
                        .detach();
                    }
                });
            }
        })
        .detach();
    }
    fn apply_chat_background(&mut self, path: String, cx: &mut Context<Self>) {
        self.update_preferences(cx, |p| p.chat_background = Some(path));
        self.save(cx);
        self.sync_settings(cx);
        cx.notify();
    }
    fn finish_worktree_action(&mut self, result: Result<(), String>, cx: &mut Context<Self>) {
        if let Some(view) = &self.settings {
            view.update(cx, |v, cx| v.management_finished(result, cx));
        }
        self.sync_git(cx);
        self.sync_settings(cx);
        self.invalidate_chrome(cx);
        cx.notify();
    }
    fn any_busy(&self, ids: &[i64], cx: &App) -> bool {
        ids.iter().any(|id| {
            self.sessions
                .view(*id)
                .is_some_and(|v| v.read(cx).is_busy())
        })
    }
    fn remove_settings_worktree(
        &mut self,
        cwd: String,
        path: String,
        delete_sessions: bool,
        cx: &mut Context<Self>,
    ) {
        use monocode_core::files::is_equal_or_inside;
        if self.terminal_inside(&path, cx) {
            self.finish_worktree_action(
                Err("Close the terminals using this worktree first.".into()),
                cx,
            );
            return;
        }
        let ids = self
            .sessions
            .summary_ids()
            .filter(|id| is_equal_or_inside(self.session_working_copy(*id, cx), &path))
            .collect::<Vec<_>>();
        if self.any_busy(&ids, cx) {
            self.finish_worktree_action(
                Err("Stop the running sessions using this worktree first.".into()),
                cx,
            );
            return;
        }
        let check_cwd = cwd.clone();
        let check_path = path.clone();
        let work = cx.background_executor().spawn(async move {
            monocode_core::worktree_management::check_blocking(
                Path::new(&check_cwd),
                Path::new(&check_path),
            )
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = work.await {
                let _ = this.update(cx, |this, cx| this.finish_worktree_action(Err(error), cx));
                return;
            }
            let pending = this.update_in(cx, |this, window, cx| {
                // Recheck before deleting any conversations after the preflight worker.
                if this.terminal_inside(&path, cx) || this.any_busy(&ids, cx) {
                    return Err(
                        "This worktree is now in use. Close its terminals and stop its \
                                sessions first."
                            .to_owned(),
                    );
                }
                if delete_sessions {
                    for id in &ids {
                        this.delete_session(*id, window, cx);
                    }
                }
                Ok(this.store.clone())
            });
            let store = match pending {
                Ok(Ok(store)) => store,
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| this.finish_worktree_action(Err(error), cx));
                    return;
                }
                Err(_) => return,
            };
            store.flush_writes().await;
            let worker_path = path.clone();
            let work = cx.background_executor().spawn(async move {
                if delete_sessions {
                    let kept = store.read(|store| store.has_session_in_path(&worker_path))?;
                    if kept {
                        return Err(
                            "Some sessions could not be deleted, so the worktree was kept.".into(),
                        );
                    }
                }
                let snapshot = monocode_core::git::snapshot(Path::new(&cwd))?;
                let main = snapshot
                    .worktrees
                    .first()
                    .ok_or("No main working copy found")?;
                monocode_core::worktree_management::remove_blocking(
                    Path::new(&main.path),
                    Path::new(&worker_path),
                )?;
                locked(&store)?.detach_worktree(&worker_path, &main.path)
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let result = result.map(|detached| {
                    for (summary, settings) in detached {
                        let id = summary.id;
                        this.sessions.register_summary(summary.clone());
                        this.sessions
                            .set_worktree(id, settings.worktree_cwd.clone());
                        if let Some(view) = this.sessions.view(id).cloned() {
                            view.update(cx, |v, cx| v.worktree_deleted(summary, settings, cx));
                        }
                    }
                    this.worktree_focus
                        .retain(|_, focus| !is_equal_or_inside(&focus.path, &path));
                });
                this.finish_worktree_action(result, cx);
            });
        })
        .detach();
    }
    fn delete_from_settings(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = window.prompt(
            gpui::PromptLevel::Critical,
            "Delete this conversation permanently?",
            Some("Its messages and saved settings will be removed."),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if prompt.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.delete_session(id, window, cx);
            });
        })
        .detach();
    }
}
fn this_update(this: &mut Shell, cx: &mut Context<Shell>) {
    this.invalidate_chrome(cx);
    this.update_chat_visibility(cx);
    cx.notify();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tests::window;
    use crate::theme::content;
    use crate::{
        shell::Shell,
        store::{Database, locked},
        workspace::Workspace,
    };
    use gpui::TestAppContext;
    use gpui::px;
    use std::sync::atomic::Ordering;

    struct TempRoot(std::path::PathBuf);
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A repository with one commit and a linked worktree beside it.
    fn repo_with_worktree() -> (TempRoot, String, String) {
        let root = TempRoot(std::env::temp_dir().join(format!(
            "monocode-worktree-in-use-{}",
            monocode_core::util::ids::new_id()
        )));
        let project = root.0.join("project");
        let tree = root.0.join("feature");
        std::fs::create_dir_all(&project).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&project)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        std::fs::write(project.join("README.md"), "Fixture\n").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "Fixture",
        ]);
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            &tree.to_string_lossy(),
        ]);
        let project = project.to_string_lossy().into_owned();
        let tree = tree.to_string_lossy().into_owned();
        (root, project, tree)
    }

    #[gpui::test]
    fn a_worktree_with_a_pane_or_title_terminal_inside_is_kept(cx: &mut TestAppContext) {
        let (_root, project, tree) = repo_with_worktree();
        let (window, owner, _) = window(cx);
        let pane = window
            .update(cx, |shell, _, cx| {
                let pane = shell.workspace.next_pane_id();
                shell.workspace.insert_terminal_pane_for_test(
                    pane,
                    crate::workspace::TerminalPane {
                        owner,
                        cwd: tree.clone(),
                    },
                );
                shell.remove_settings_worktree(project.clone(), tree.clone(), false, cx);
                pane
            })
            .unwrap();
        cx.run_until_parked();
        assert!(Path::new(&tree).is_dir(), "the terminal's folder stays");
        // Closed, the same removal goes through.
        window
            .update(cx, |shell, _, cx| {
                shell.workspace.remove_terminal_pane(pane);
                shell.remove_settings_worktree(project.clone(), tree.clone(), false, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!Path::new(&tree).exists());
    }

    #[gpui::test]
    fn pairing_dialog_is_a_window_overlay_and_updates_from_settings_notifications(
        cx: &mut TestAppContext,
    ) {
        cx.update(super::super::bind_keys);
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(Section::Connections, w, cx)
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("mobile-pair-overlay").is_none());
        window
            .update(visual, |shell, _, cx| {
                shell.mobile.invite = Some(monocode_core::mobile::Invite {
                    url: format!("monocode://pair?invite={}", "q".repeat(500)),
                    expires: monocode_core::time::now_ms() / 1000 + 900,
                });
                // This notifies Settings alone. The root overlay must observe it.
                shell.sync_settings(cx);
            })
            .unwrap();
        visual.run_until_parked();
        let viewport = window.update(visual, |_, w, _| w.viewport_size()).unwrap();
        let scrim = visual
            .debug_bounds("mobile-pair-overlay")
            .expect("Settings changes show the portal at the shell root");
        assert_eq!(scrim.origin, gpui::point(px(0.), px(0.)));
        assert_eq!(scrim.size, viewport);
        let dialog = visual.debug_bounds("mobile-pair-dialog").unwrap();
        assert_eq!(dialog.size.width, px(560.));
        assert!((dialog.center().x - viewport.width / 2.).abs() < px(1.));
        assert!((dialog.center().y - viewport.height / 2.).abs() < px(1.));
        let qr = visual.debug_bounds("mobile-pair-code").unwrap();
        visual.simulate_click(qr.center(), Default::default());
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("mobile-pair-overlay").is_some(),
            "clicking inside does not dismiss or reach Settings"
        );
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(visual.debug_bounds("mobile-pair-overlay").is_none());
        window
            .update(visual, |shell, _, _| {
                assert!(
                    shell.settings.is_some(),
                    "Escape only dismisses the pairing dialog"
                );
                assert!(shell.mobile.invite.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn settings_skill_form_opens_and_cancels_without_leaving_settings(cx: &mut TestAppContext) {
        cx.update(super::super::bind_keys);
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(Section::Skills, w, cx)
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let add = visual.debug_bounds("settings-add-skill").unwrap();
        visual.simulate_click(add.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("settings-skill-form").is_some());
        assert!(visual.debug_bounds("settings-management-dialog").is_none());
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(visual.debug_bounds("settings-skill-form").is_none());
        window
            .update(visual, |shell, _, cx| {
                let settings = shell.settings.as_ref().unwrap().read(cx);
                assert_eq!(settings.machine_asks(), 0, "no skill folder is read");
            })
            .unwrap();
    }

    #[gpui::test]
    fn escape_closes_the_inner_settings_dialog_first(cx: &mut TestAppContext) {
        cx.update(super::super::bind_keys);
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| shell.open_settings(Section::Mcp, w, cx))
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let add = visual.debug_bounds("settings-add-mcp").unwrap();
        visual.simulate_click(add.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("settings-management-dialog").is_some());
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                let settings = shell.settings.as_ref().unwrap().read(cx);
                assert_eq!(
                    settings.machine_asks(),
                    0,
                    "no MCP config is read, no CLI run"
                );
            })
            .unwrap();
        assert!(visual.debug_bounds("settings-management-dialog").is_none());
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| assert!(shell.settings.is_none()))
            .unwrap();
    }
    #[gpui::test]
    fn the_settings_nav_follows_a_page_change_settings_made_itself(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(Section::General, w, cx)
            })
            .unwrap();
        cx.run_until_parked();
        let (settings, nav) = window
            .read_with(cx, |shell, _| {
                (
                    shell.settings.clone().unwrap(),
                    shell.settings_nav.clone().unwrap(),
                )
            })
            .unwrap();
        assert_eq!(
            nav.read_with(cx, |nav, _| nav.shown),
            Some(Section::General)
        );
        settings.update(cx, |settings, cx| {
            settings.select_section(Section::Appearance, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            nav.read_with(cx, |nav, _| nav.shown),
            Some(Section::Appearance)
        );
    }
    #[gpui::test]
    fn settings_nav_search_steps_through_results_with_arrows(cx: &mut TestAppContext) {
        cx.update(|cx| {
            super::super::bind_keys(cx);
            crate::input::bind(cx);
            crate::popover::bind(cx);
        });
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(Section::General, w, cx)
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let back = visual.debug_bounds("settings-nav-back").unwrap();
        let search = visual.debug_bounds("settings-search").unwrap();
        let first = visual.debug_bounds("settings-nav-general").unwrap();
        assert!(search.bottom() < first.top() && first.bottom() < back.top());
        visual.simulate_click(search.center(), Default::default());
        visual.simulate_input("theme");
        visual.run_until_parked();
        assert!(visual.debug_bounds("settings-result-1").is_some());
        visual.simulate_keystrokes("down");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(
                    shell.settings.as_ref().unwrap().read(cx).search_state().1,
                    1
                )
            })
            .unwrap();
    }
    #[gpui::test]
    fn settings_replace_native_rail_and_tabs_and_return_to_the_same_session(
        cx: &mut TestAppContext,
    ) {
        cx.update(super::super::bind_keys);
        let (window, _, active) = window(cx);
        window
            .update(cx, |shell, w, cx| shell.focus_active(w, cx))
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_keystrokes("cmd-,");
        visual.run_until_parked();
        let card = visual.debug_bounds("main-pane-frame").unwrap();
        let header = visual.debug_bounds("settings-header").unwrap();
        let page = visual.debug_bounds("settings-page-header").unwrap();
        assert!(
            header.bottom() <= px(40.),
            "breadcrumb and search live in the title bar"
        );
        assert!(
            (page.left()
                - card.left()
                - (card.size.width - px(8.) - px(1024.)).max(px(0.)) / 2.
                - px(33.))
            .abs()
                < px(1.),
            "the 32px page padding plus the card border: page={page:?}, frame={card:?}"
        );
        assert!(visual.debug_bounds("settings-toggle-sounds").is_some());
        assert!(visual.debug_bounds("sidebar-content").is_none());
        for (section, selector) in Section::all().zip([
            "settings-nav-general",
            "settings-nav-connections",
            "settings-nav-appearance",
            "settings-nav-keybindings",
            "settings-nav-chat",
            "settings-nav-providers",
            "settings-nav-mcp",
            "settings-nav-permissions",
            "settings-nav-skills",
            "settings-nav-monos",
            "settings-nav-inbox",
            "settings-nav-archive",
            "settings-nav-worktrees",
        ]) {
            let bounds = visual.debug_bounds(selector).unwrap();
            visual.simulate_click(bounds.center(), Default::default());
            visual.run_until_parked();
            window
                .update(visual, |shell, _, cx| {
                    assert_eq!(shell.settings.as_ref().unwrap().read(cx).section, section)
                })
                .unwrap();
            assert!(
                visual.debug_bounds("settings-page-header").is_some(),
                "page {} renders",
                section.label()
            );
        }
        window
            .update(visual, |shell, _, cx| {
                let settings = shell.settings.as_ref().unwrap().read(cx);
                assert_eq!(settings.machine_asks(), 0, "no page reads the machine");
            })
            .unwrap();
        let back = visual.debug_bounds("settings-nav-back").unwrap();
        visual.simulate_click(back.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.settings.is_none());
                assert_eq!(shell.workspace.active, Some(active));
                assert_eq!(shell.workspace.tabs().len(), 2);
            })
            .unwrap();
        assert!(visual.debug_bounds("sidebar-content").is_some());
    }

    #[gpui::test]
    fn settings_nav_collapses_with_search_on_top_and_back_at_the_bottom(cx: &mut TestAppContext) {
        cx.update(super::super::bind_keys);
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| shell.focus_active(w, cx))
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_keystrokes("cmd-,");
        visual.run_until_parked();
        let back = visual.debug_bounds("settings-nav-back").unwrap();
        let search = visual.debug_bounds("settings-search").unwrap();
        let general = visual.debug_bounds("settings-nav-general").unwrap();
        let header = visual.debug_bounds("settings-header").unwrap();
        assert!(
            search.bottom() <= general.top(),
            "search heads the nav, above the pages"
        );
        assert!(general.bottom() <= back.top(), "Back sits below the pages");
        assert!(search.right() <= header.left(), "search lives in the nav");

        let toggle = visual.debug_bounds("toggle-sidebar").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.settings.is_some());
                assert_eq!(shell.sidebar_fraction, 0.);
                assert!(
                    shell.workspace.sidebar_visible,
                    "the project sidebar is untouched"
                );
            })
            .unwrap();
        let search = visual.debug_bounds("settings-search").unwrap();
        let header = visual.debug_bounds("settings-header").unwrap();
        assert!(
            search.left() >= header.left() && search.bottom() <= header.bottom(),
            "collapsed, search moves to the title bar"
        );

        let toggle = visual.debug_bounds("toggle-sidebar").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| assert_eq!(shell.sidebar_fraction, 1.))
            .unwrap();
    }

    #[gpui::test]
    fn native_setting_edits_persist_and_theme_switches_live(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(Section::Appearance, w, cx)
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let light = visual.debug_bounds("settings-theme-light").unwrap();
        visual.simulate_click(light.center(), Default::default());
        visual.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert_eq!(shell.workspace.preferences.theme, "light");
                let saved = shell.latest_state.lock().unwrap().clone();
                let restored: Workspace = serde_json::from_str(&saved).unwrap();
                assert_eq!(restored.preferences.theme, "light");
                assert!(
                    content(1.).l < 0.3,
                    "the native text ink switched to the light palette"
                );
            })
            .unwrap();
        let glass = visual
            .debug_bounds("settings-toggle-main-pane-glass")
            .unwrap();
        assert!(glass.size.width > px(0.));
        let dark = visual.debug_bounds("settings-theme-dark").unwrap();
        visual.simulate_click(dark.center(), Default::default());
        visual.run_until_parked();
    }

    #[gpui::test]
    fn shortcut_recording_rebinds_native_settings_and_reset_restores_it(cx: &mut TestAppContext) {
        cx.update(crate::input::bind);
        cx.update(super::super::bind_keys);
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(Section::Keybindings, w, cx)
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let recorder = visual.debug_bounds("shortcut-App: Settings").unwrap();
        visual.simulate_click(recorder.center(), Default::default());
        visual.simulate_keystrokes("cmd-k");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(
                    !shell
                        .workspace
                        .preferences
                        .keybindings
                        .contains_key("App: Settings"),
                    "a default shortcut cannot be claimed twice"
                )
            })
            .unwrap();
        visual.simulate_keystrokes("cmd-alt-y");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(
                    shell.workspace.preferences.keybindings["App: Settings"]
                        .as_ref()
                        .unwrap()
                        .ends_with('y')
                )
            })
            .unwrap();
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| assert!(shell.settings.is_none()))
            .unwrap();
        visual.simulate_keystrokes("cmd-,");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.settings.is_none(), "old chord is removed")
            })
            .unwrap();
        visual.simulate_keystrokes("cmd-alt-y");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(
                    shell.settings.is_some(),
                    "the newly recorded chord dispatches the native action"
                )
            })
            .unwrap();
        window
            .update(visual, |shell, _, cx| {
                shell.select_settings(Section::Keybindings, cx)
            })
            .unwrap();
        visual.run_until_parked();
        let reset = visual.debug_bounds("reset-shortcut-App: Settings").unwrap();
        visual.simulate_click(reset.center(), Default::default());
        visual.run_until_parked();
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.simulate_keystrokes("cmd-,");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(
                    shell.settings.is_some(),
                    "reset restores the native default shortcut"
                )
            })
            .unwrap();
    }

    #[gpui::test]
    fn favorite_models_reach_the_workspace_and_the_saved_state(cx: &mut TestAppContext) {
        let store = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let summary = store.create("codex", "/work/monocode").unwrap();
        let summaries = store.sessions().unwrap();
        let mut state = Workspace::default();
        state.open(summary.id);
        let saved = serde_json::to_string(&state).unwrap();
        let database = Database::new(store);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| {
                    Shell::new(
                        database.clone(),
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
        cx.run_until_parked();
        let favorite = crate::settings::ModelChoice {
            provider: "hermes".into(),
            model: Some("hermes:example-vendor:example-model".into()),
        };
        let stored = |favorites: &[crate::settings::ModelChoice]| {
            let state = locked(&database).unwrap().ui_state().unwrap().unwrap();
            let state: Workspace = serde_json::from_str(&state).unwrap();
            assert_eq!(state.preferences.favorite_models, favorites);
        };
        cx.update(|cx| {
            crate::settings::Preferences::update(cx, |prefs| {
                prefs.favorite_models.push(favorite.clone());
            });
        });
        cx.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(
                    shell.workspace.preferences.favorite_models,
                    std::slice::from_ref(&favorite)
                )
            })
            .unwrap();
        stored(std::slice::from_ref(&favorite));
        cx.update(|cx| {
            crate::settings::Preferences::update(cx, |prefs| {
                prefs.favorite_models.clear();
            });
        });
        cx.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert!(shell.workspace.preferences.favorite_models.is_empty())
            })
            .unwrap();
        stored(&[]);
    }

    #[gpui::test]
    fn choosing_a_chat_background_updates_the_global_and_clears_empty_canvas_at_once(
        cx: &mut TestAppContext,
    ) {
        let (window, _, active) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert!(
                    shell.sessions[&active].read(cx).empty_canvas_active(),
                    "empty session starts with its configured canvas"
                );
                shell.apply_chat_background("/tmp/bg.png".into(), cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(
                    cx.global::<crate::settings::Preferences>()
                        .chat_background
                        .as_deref(),
                    Some("/tmp/bg.png")
                );
                assert!(
                    !shell.sessions[&active].read(cx).empty_canvas_active(),
                    "empty session clears its canvas immediately once the global sees the background"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn project_mute_toggle_skips_keymap_menu_and_transcript_reapplies(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, w, cx| {
                shell.probe.keymap_reinstalls = 0;
                shell.probe.menu_installs = 0;
                shell.probe.transcript_applies = 0;
                shell.probe.monos_applies = 0;
                shell.probe.notification_syncs = 0;
                shell.run_project_notification_menu("/work/monocode", "mute:1h", w, cx);
                assert_eq!(shell.probe.notification_syncs, 1);
                assert_eq!(shell.probe.keymap_reinstalls, 0);
                assert_eq!(shell.probe.menu_installs, 0);
                assert_eq!(shell.probe.transcript_applies, 0);
                assert_eq!(shell.probe.monos_applies, 0);
            })
            .unwrap();
    }

    #[gpui::test]
    fn hovering_model_picker_tabs_does_not_persist_until_commit(cx: &mut TestAppContext) {
        let (window, _, active) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let generation_before = window
            .update(visual, |shell, w, cx| {
                let before = shell.generation.load(Ordering::SeqCst);
                shell.sessions[&active].update(cx, |c, cx| c.toggle_model_menu(w, cx));
                before
            })
            .unwrap();
        visual.run_until_parked();
        let model_row = visual.debug_bounds("menu-action-model").unwrap();
        visual.simulate_mouse_move(model_row.center(), None, Default::default());
        visual.run_until_parked();
        let fav_tab = visual.debug_bounds("model-tab-favorites").unwrap();
        visual.simulate_mouse_move(fav_tab.center(), None, Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(
                    shell.generation.load(Ordering::SeqCst),
                    generation_before,
                    "hovering provider tabs must not trigger workspace persist"
                );
                assert_eq!(shell.workspace.preferences.model_picker_tab, None);
                assert_eq!(crate::settings::Preferences::picker_tab_in(cx), None);
            })
            .unwrap();
        visual.simulate_click(fav_tab.center(), Default::default());
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(
                    crate::settings::Preferences::picker_tab_in(cx),
                    Some("favorites")
                );
                assert_eq!(
                    shell.workspace.preferences.model_picker_tab.as_deref(),
                    Some("favorites")
                );
                assert!(shell.generation.load(Ordering::SeqCst) > generation_before);
            })
            .unwrap();
    }

    #[gpui::test]
    fn archived_filter_toggle_updates_the_preferences_global(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert!(!cx.global::<crate::settings::Preferences>().show_archived);
                shell.change_session_filter("archived", cx);
                assert!(shell.workspace.preferences.show_archived);
                assert!(cx.global::<crate::settings::Preferences>().show_archived);
                shell.change_session_filter("clear", cx);
                assert!(!shell.workspace.preferences.show_archived);
                assert!(!cx.global::<crate::settings::Preferences>().show_archived);
            })
            .unwrap();
    }

    #[gpui::test]
    fn slider_preview_then_commit_updates_the_preferences_global(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(Section::Appearance, w, cx);
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let track = visual.debug_bounds("settings-slider-hue").unwrap();
        let y = track.center().y;
        let mods = gpui::Modifiers::none();
        visual.simulate_mouse_down(gpui::point(track.left(), y), gpui::MouseButton::Left, mods);
        let away = gpui::point(track.right() + px(200.), y - px(200.));
        visual.simulate_mouse_move(away, gpui::MouseButton::Left, mods);
        visual.simulate_mouse_up(away, gpui::MouseButton::Left, mods);
        visual.run_until_parked();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.preferences.theme_hue, 360);
                assert_eq!(cx.global::<crate::settings::Preferences>().theme_hue, 360);
            })
            .unwrap();
    }

    #[gpui::test]
    fn title_bar_labels_follow_rebound_and_disabled_shortcuts(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        window
            .update(cx, |shell, _, _| {
                let keys = &mut shell.workspace.preferences.keybindings;
                keys.insert("App: Toggle Sidebar".into(), Some("cmd-shift-e".into()));
                keys.insert("App: Toggle Session Sidebar".into(), None);
                keys.insert("Pane: Close".into(), Some("alt-shift-w".into()));
                let shortcut = crate::commands::keys_label("cmd-shift-e");
                assert_eq!(
                    shell.toggle_sidebar_label(),
                    format!("Toggle Sidebar ({shortcut})")
                );
                assert_eq!(
                    shell.toggle_right_panel_label(true),
                    "Toggle right sidebar (uncommitted changes)"
                );
                let close = shell.hinted(
                    crate::popover::MenuAction::new("close", "Close Tab"),
                    &crate::commands::CLOSE_PANE,
                );
                assert_eq!(
                    close.shortcut.as_deref(),
                    Some(crate::commands::keys_label("alt-shift-w").as_str())
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn turning_monos_off_resyncs_the_right_panel_the_open_mono_had_hidden(cx: &mut TestAppContext) {
        let (window, _, _) = window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                shell.update_preferences(cx, |p| p.monos = true);
                shell.workspace.set_classic_layout(false);
                shell.workspace.right_panel_open = true;
                shell.ensure_right_panel(w, cx);
                shell.sync_right_panel(cx);
                let project = shell.workspace.project.clone();
                shell.mono_manager().update(cx, |monos, cx| {
                    let id = monos.create_test_mono(vec![project]).id.clone();
                    monos.open(&id, w, cx);
                });
                assert!(shell.mono_active(cx));
                shell.sync_right_panel(cx);
                assert!(!shell.right_panel.as_ref().unwrap().read(cx).is_shown());
                shell.update_preferences(cx, |p| p.monos = false);
                assert!(!shell.mono_active(cx));
                assert!(
                    shell.right_panel.as_ref().unwrap().read(cx).is_shown(),
                    "the panel the Mono hid shows again"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn skill_preview_source_choice_persists_across_reopen_and_restart_without_changing_preferences(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _) = window(cx);
        let skill_path = std::path::PathBuf::from("/tmp/skills/review/SKILL.md");
        window
            .update(cx, |shell, w, cx| {
                shell.open_settings(Section::Skills, w, cx);
                shell.probe.keymap_reinstalls = 0;
                shell.probe.menu_installs = 0;
                shell.probe.transcript_applies = 0;
                shell.settings.as_ref().unwrap().update(cx, |view, cx| {
                    view.preview_skill_for_test(
                        skill_path.clone(),
                        "---\nname: review\n---\n# Review\n",
                        cx,
                    );
                });
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        // Deliver the frame that applies the measured Skills container breakpoint.
        visual.update(|window, cx| window.simulate_next_frame(cx));
        visual.run_until_parked();

        let source = visual
            .debug_bounds("settings-skill-document-source")
            .unwrap();
        visual.simulate_click(source.center(), Default::default());
        visual.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();

        // Toggling Source must not run global preference applies, and must survive close/reopen.
        let saved = window
            .update(visual, |shell, w, cx| {
                assert!(
                    shell
                        .settings
                        .as_ref()
                        .unwrap()
                        .read(cx)
                        .is_skill_source(&skill_path),
                    "clicking Source switches the skill preview to Source mode"
                );
                assert_eq!(shell.probe.keymap_reinstalls, 0);
                assert_eq!(shell.probe.menu_installs, 0);
                assert_eq!(shell.probe.transcript_applies, 0);
                let saved = shell.latest_state.lock().unwrap().clone();
                shell.close_settings(w, cx);
                shell.open_settings(Section::Skills, w, cx);
                assert!(
                    shell
                        .settings
                        .as_ref()
                        .unwrap()
                        .read(cx)
                        .is_skill_source(&skill_path),
                    "reopening Settings keeps the skill in Source mode"
                );
                saved
            })
            .unwrap();

        // Restarting from the saved workspace JSON restores the choice into a fresh Shell.
        let mut restored_json: serde_json::Value = serde_json::from_str(&saved).unwrap();
        monocode_core::prefs_schema::migrate_workspace(&mut restored_json);
        let restored = Workspace::restore(Some(&restored_json.to_string()), &[], "/work/monocode");
        let reopened = visual.update(|_, cx| {
            let store = crate::store::Database::new(
                monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
            );
            cx.open_window(Default::default(), |w, cx| {
                cx.new(|cx| {
                    let mut shell = super::Shell::new(
                        store,
                        Vec::new(),
                        "/work/monocode".into(),
                        Some(serde_json::to_string(&restored).unwrap()),
                        w,
                        cx,
                    );
                    shell.open_settings(Section::Skills, w, cx);
                    shell
                })
            })
            .unwrap()
        });
        reopened
            .read_with(visual, |shell, cx| {
                assert!(
                    shell
                        .settings
                        .as_ref()
                        .unwrap()
                        .read(cx)
                        .is_skill_source(&skill_path),
                    "restarting from saved workspace keeps the skill in Source mode"
                );
            })
            .unwrap();

        // A legacy `patched` workspace with `preferences.skill_source_paths` migrates on load.
        let mut legacy = serde_json::json!({
            "preferences": {
                "skill_source_paths": [skill_path.display().to_string()],
            },
        });
        monocode_core::prefs_schema::migrate_workspace(&mut legacy);
        let legacy_restored = Workspace::restore(Some(&legacy.to_string()), &[], "/work/monocode");
        assert!(
            legacy_restored
                .skill_source_paths
                .contains(&skill_path.display().to_string())
        );

        // Switching back to Preview clears the saved choice.
        window
            .update(visual, |shell, _, cx| {
                shell.settings.as_ref().unwrap().update(cx, |view, cx| {
                    view.preview_skill_for_test(
                        skill_path.clone(),
                        "---\nname: review\n---\n# Review\n",
                        cx,
                    );
                });
            })
            .unwrap();
        visual.run_until_parked();
        visual.update(|window, cx| window.simulate_next_frame(cx));
        visual.run_until_parked();
        let preview = visual
            .debug_bounds("settings-skill-document-preview")
            .unwrap();
        visual.simulate_click(preview.center(), Default::default());
        visual.executor().advance_clock(super::Shell::SAVE_DEBOUNCE);
        visual.run_until_parked();
        window
            .update(visual, |shell, w, cx| {
                shell.close_settings(w, cx);
                shell.open_settings(Section::Skills, w, cx);
                assert!(
                    !shell
                        .settings
                        .as_ref()
                        .unwrap()
                        .read(cx)
                        .is_skill_source(&skill_path),
                    "switching back to Preview removes the saved Source choice"
                );
            })
            .unwrap();
    }
}
