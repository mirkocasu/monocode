use super::{Shell, new_chat_choice, session_loading};
use crate::accounts::{AccountEvent, AccountUiEvent};
use crate::store::locked;
use gpui::Context;
use monocode_core::provider::Kind;
impl Shell {
    pub(super) fn observe_accounts(&mut self, cx: &mut Context<Self>) {
        if let Some(data) = crate::accounts::get(cx) {
            self.observations
                .push(
                    cx.subscribe(&data, |this, _, event: &AccountEvent, cx| match event {
                        AccountEvent::Select {
                            kind,
                            id,
                            project,
                            session,
                        } => this.select_provider_account(*kind, id, project, *session, cx),
                        AccountEvent::Removing(kind, id) => {
                            let views: Vec<_> =
                                this.sessions.live_views().map(|(_, v)| v.clone()).collect();
                            for view in views {
                                if view.read(cx).summary().provider == kind.id()
                                    && view.read(cx).settings().account.id == *id
                                {
                                    view.update(cx, |v, cx| v.account_unavailable(cx));
                                }
                            }
                            if let Some(monos) = &this.monos {
                                monos.update(cx, |m, cx| m.account_changed(*kind, id, true, cx));
                            }
                        }
                        AccountEvent::Authenticated(kind, id) => {
                            let views: Vec<_> =
                                this.sessions.live_views().map(|(_, v)| v.clone()).collect();
                            for view in views {
                                if view.read(cx).summary().provider == kind.id()
                                    && view.read(cx).settings().account.id == *id
                                {
                                    view.update(cx, |v, cx| v.account_authenticated(cx));
                                }
                            }
                            if let Some(monos) = &this.monos {
                                monos.update(cx, |m, cx| m.account_changed(*kind, id, false, cx));
                            }
                            this.update_usage_provider(cx);
                        }
                        AccountEvent::Updated => this.update_usage_provider(cx),
                    }),
                );
        }
        if let Some(ui) = crate::accounts::ui(cx) {
            self.observations
                .push(cx.observe(&ui, |this, _, cx| this.sync_covered(cx)));
            self.observations
                .push(cx.subscribe(&ui, |_, _, event: &AccountUiEvent, cx| {
                    if matches!(event, AccountUiEvent::Manage) {
                        cx.spawn(async move |this, cx| {
                            let _ = this.update_in(cx, |this, window, cx| {
                                this.open_settings(crate::settings::Section::Providers, window, cx)
                            });
                        })
                        .detach();
                    }
                }));
        }
    }
    fn select_provider_account(
        &mut self,
        kind: Kind,
        id: &str,
        project: &str,
        session: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        let Some(center) = crate::accounts::get(cx) else {
            return;
        };
        if !center.read(cx).exists(kind, id) {
            return;
        }
        let profile = center.read(cx).profile(id);
        let view = session
            .and_then(|id| self.sessions.view(id).cloned())
            .or_else(|| {
                self.monos
                    .as_ref()
                    .and_then(|m| m.read(cx).chat())
                    .filter(|v| Some(v.read(cx).summary().id) == session)
            });
        let Some(view) = view else {
            return;
        };
        let current = view.read(cx);
        if current.summary().provider != kind.id()
            || !super::app_commands::same_project(&current.summary().cwd, project)
        {
            return;
        }
        // The footer can be used while a restored/evicted conversation is
        // loading. Resolve its actual account and terminal error before
        // deciding whether the selection needs a new conversation.
        if current.needs_history_restore() {
            let owner = cx.weak_entity();
            let id = id.to_owned();
            let project = project.to_owned();
            let session = Some(current.summary().id);
            view.update(cx, |view, cx| {
                view.defer_history_action(
                    move |_, cx| {
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |shell, cx| {
                                shell.select_provider_account(kind, &id, &project, session, cx)
                            });
                        });
                    },
                    cx,
                );
            });
            return;
        }
        if current.settings().account.id == id {
            return;
        }
        // An idle conversation moves to the account in place, limited or not.
        // Only a running turn falls through to a fresh session.
        if !current.is_busy() {
            if current.summary().has_messages || current.account_recovery_limit(cx).is_some() {
                view.update(cx, |v, cx| v.switch_account(profile, cx));
            } else {
                view.update(cx, |v, cx| v.set_blank_account(profile, cx));
                self.update_usage_provider(cx);
            }
            return;
        }
        let settings = current.settings().for_new_session(profile);
        let cwd = current.summary().cwd.clone();
        let defaults = session_loading::NewSessionDefaults::read(
            new_chat_choice::NewChatChoice {
                kind,
                model: settings.model.clone(),
            },
            &cwd,
            cx,
        );
        let store = self.store.clone();
        let revision = self.navigation_revision;
        let work = cx.background_executor().spawn(async move {
            let store = locked(&store)?;
            defaults.create_with(
                &store,
                &cwd,
                session_loading::NewSessionOverrides {
                    base_settings: Some(settings),
                    ..Default::default()
                },
            )
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((summary, settings)) => {
                    let id = summary.id;
                    this.add(summary, cx);
                    if let Some(view) = this.sessions.view(id).cloned() {
                        view.update(cx, |v, cx| v.install_transfer(settings, None, cx));
                    }
                    if this.navigation_revision == revision {
                        this.activate_session(id, window, cx);
                    } else {
                        this.invalidate_chrome(cx);
                        cx.notify();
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::locked;
    use monocode_core::provider::Kind;
    use monocode_core::transcript::Role as RowRole;

    /// The saved conversation the footer's account switch starts from.
    #[derive(Clone, Copy, Default)]
    struct Saved {
        /// The native history file exists under the old account.
        history: bool,
        /// The conversation's history is unloaded when the account changes.
        cold: bool,
        /// The old account hit its usage limit.
        limited: bool,
    }

    fn account_switch(cx: &mut gpui::TestAppContext, saved: Saved) {
        use monocode_core::transcript::Row;
        let Saved {
            history: carry,
            cold,
            limited,
        } = saved;
        let (window, _, id) = crate::shell::tests::window(cx);
        let (target, destination, original_count, active, tab_count) = window
            .update(cx, |shell, _, cx| {
                let center = crate::accounts::get(cx).unwrap();
                let (source, target) = center.update(cx, |center, _| {
                    (
                        center.add_test_account(Kind::Claude, "Limited"),
                        center.add_test_account(Kind::Claude, "Available"),
                    )
                });
                let source_profile = center.read(cx).profile(&source.id);
                let target_profile = center.read(cx).profile(&target.id);
                let destination = target_profile
                    .home(Kind::Claude)
                    .unwrap()
                    .join("projects/-fixture/saved-thread.jsonl");
                if carry {
                    let transcript = source_profile
                        .home(Kind::Claude)
                        .unwrap()
                        .join("projects/-fixture/saved-thread.jsonl");
                    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
                    std::fs::write(transcript, "{\"conversation\":\"original\"}\n").unwrap();
                }
                let mut rows = vec![
                    Row {
                        role: RowRole::User,
                        text: "Finish the integration".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                    Row {
                        role: RowRole::Assistant,
                        text: "The integration is partly implemented".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    },
                ];
                if limited {
                    // Older native saves persisted this as a system notice and
                    // have no structured usage_limit setting.
                    rows.push(Row {
                        role: RowRole::System,
                        text: "rate_limit".into(),
                        first: true,
                        sent_at: None,
                        action: None,
                    });
                }
                {
                    let store = locked(&shell.store).unwrap();
                    store
                        .save_provider_accounts(center.read(cx).book())
                        .unwrap();
                    store.provider_id(id, "saved-thread").unwrap();
                    store.write_rows(id, 0, &rows).unwrap();
                }
                shell.sessions[&id].update(cx, |view, cx| {
                    let mut settings = view.settings().clone();
                    settings.account = source_profile;
                    // Block provider launch at preflight: these tests exercise the
                    // account transfer and routing without making a live request.
                    settings.worktree_removed = true;
                    view.install_transfer(settings, None, cx);
                    view.summary_mut().has_messages = true;
                    view.summary_mut().provider_id = Some("saved-thread".into());
                    view.transcript().update(cx, |v, cx| {
                        if cold {
                            v.visible(false, cx);
                        }
                        v.patch(0, rows, cx);
                    });
                    assert!(view.settings().usage_limit.is_none());
                    if cold {
                        assert!(view.unload_history(cx));
                    }
                });
                let state = (
                    target.id.clone(),
                    destination,
                    shell.sessions.live_count(),
                    shell.workspace.active,
                    shell.workspace.tabs().len(),
                );
                center.update(cx, |center, cx| {
                    center.choose(
                        Kind::Claude,
                        target.id,
                        "/work/monocode".into(),
                        Some(id),
                        cx,
                    );
                });
                state
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.sessions.live_count(), original_count);
                assert_eq!(
                    locked(&shell.store).unwrap().sessions().unwrap().len(),
                    original_count
                );
                assert_eq!(shell.workspace.active, active);
                assert_eq!(shell.workspace.tabs().len(), tab_count);
                let view = shell.sessions[&id].read(cx);
                assert_eq!(view.summary().id, id);
                assert_eq!(view.settings().account.id, target);
                assert!(
                    view.transcript()
                        .read(cx)
                        .source_rows()
                        .iter()
                        .any(|row| row.text == "The integration is partly implemented")
                );
                if carry {
                    assert_eq!(view.summary().provider_id.as_deref(), Some("saved-thread"));
                    assert!(view.settings().pending_provider_switch.is_none());
                    assert!(view.settings().handoff.is_none());
                    assert_eq!(
                        std::fs::read_to_string(&destination).unwrap(),
                        "{\"conversation\":\"original\"}\n"
                    );
                } else {
                    assert!(view.summary().provider_id.is_none());
                    let pending = view.settings().pending_provider_switch.as_ref().unwrap();
                    assert_eq!(pending.skip_outgoing_recap, limited);
                    assert_eq!(pending.provider_id.as_deref(), Some("saved-thread"));
                    assert_ne!(pending.account.id, target);
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn footer_account_switch_carries_a_limited_session_in_place(cx: &mut gpui::TestAppContext) {
        account_switch(
            cx,
            Saved {
                history: true,
                limited: true,
                ..Default::default()
            },
        );
    }

    #[gpui::test]
    fn footer_account_switch_restores_a_saved_limit_before_choosing_a_session(
        cx: &mut gpui::TestAppContext,
    ) {
        account_switch(
            cx,
            Saved {
                history: true,
                cold: true,
                limited: true,
            },
        );
    }

    #[gpui::test]
    fn footer_account_switch_keeps_the_local_session_when_native_history_is_missing(
        cx: &mut gpui::TestAppContext,
    ) {
        account_switch(
            cx,
            Saved {
                limited: true,
                ..Default::default()
            },
        );
    }

    #[gpui::test]
    fn footer_account_switch_carries_an_unlimited_session_in_place(cx: &mut gpui::TestAppContext) {
        account_switch(
            cx,
            Saved {
                history: true,
                ..Default::default()
            },
        );
    }

    #[gpui::test]
    fn footer_account_switch_hands_off_an_unlimited_session_without_native_history(
        cx: &mut gpui::TestAppContext,
    ) {
        account_switch(cx, Saved::default());
    }

    #[gpui::test]
    fn switching_accounts_reuses_the_session_with_or_without_messages(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, _, id) = crate::shell::tests::window(cx);
        let count = window
            .update(cx, |shell, _, cx| {
                let center = crate::accounts::get(cx).unwrap();
                let account = center.update(cx, |center, _| {
                    center.add_test_account(Kind::Claude, "Work")
                });
                locked(&shell.store)
                    .unwrap()
                    .save_provider_accounts(center.read(cx).book())
                    .unwrap();
                let count = shell.sessions.live_count();
                shell.select_provider_account(
                    Kind::Claude,
                    &account.id,
                    "/work/monocode",
                    Some(id),
                    cx,
                );
                assert_eq!(shell.sessions.live_count(), count);
                assert_eq!(
                    shell.sessions[&id].read(cx).settings().account.id,
                    account.id
                );
                shell.sessions[&id].update(cx, |v, _| v.summary_mut().has_messages = true);
                shell.select_provider_account(
                    Kind::Claude,
                    monocode_core::accounts::DEFAULT,
                    "/work/monocode",
                    Some(id),
                    cx,
                );
                count
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let view = shell.sessions[&id].read(cx);
                assert_eq!(view.settings().account.id, monocode_core::accounts::DEFAULT);
                assert!(view.settings().usage_limit.is_none());
                assert_eq!(shell.sessions.live_count(), count);
            })
            .unwrap();
    }

    #[gpui::test]
    fn manage_event_from_accounts_ui_opens_provider_settings(cx: &mut gpui::TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let ui = cx.update(|cx| crate::accounts::ui(cx).unwrap());
        ui.update(cx, |_, cx| cx.emit(AccountUiEvent::Manage));
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let settings = shell.settings.as_ref().expect("settings should open");
                assert_eq!(
                    settings.read(cx).section,
                    crate::settings::Section::Providers
                );
            })
            .unwrap();
    }
}
