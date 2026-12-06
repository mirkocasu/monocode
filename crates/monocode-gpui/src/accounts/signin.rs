use super::*;
use crate::theme::*;
use crate::ui::{icon, provider_icon};
use gpui::{AnyElement, FontWeight, Role, SharedString, div, px};

impl Accounts {
    pub(crate) fn footer_auth_panel(
        &self,
        kind: Kind,
        id: &str,
        focus: &gpui::FocusHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let data = self.data.read(cx);
        let signin = self
            .has_footer_auth(kind, id, cx)
            .then_some(data.signin.as_ref())
            .flatten();
        let complete = signin.is_some_and(|s| s.complete);
        let error = signin.and_then(|s| s.error.clone());
        let running = signin.is_some_and(|s| !s.complete && s.error.is_none());
        let auth_running = data
            .signin
            .as_ref()
            .is_some_and(|s| !s.complete && s.error.is_none());
        let disabled = auth_running || complete || data.working;
        let label: SharedString = if running {
            "Waiting for browser…".into()
        } else if complete {
            "Signed in".into()
        } else {
            format!("Sign in to {}", kind.label()).into()
        };
        let click_id = id.to_owned();
        let keyboard_id = id.to_owned();
        let mut button_text = shell_fill();
        button_text.a = 1.;
        div()
            .id("footer-provider-signin-panel")
            .role(Role::Status)
            .aria_label(if complete {
                "Signed in"
            } else {
                "Authentication required"
            })
            .min_h(px(272.))
            .px(px(20.))
            .py(px(24.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .text_color(content(1.))
            .child(
                div()
                    .size(px(64.))
                    .flex_shrink_0()
                    .rounded(px(16.))
                    .bg(content(0.06))
                    .border_1()
                    .border_color(content(0.08))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(provider_icon(kind.id(), 36.)),
            )
            .child(
                div()
                    .mt(px(14.))
                    .text_size(px(15.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_center()
                    .child(if complete {
                        format!("Signed in to {}", kind.label())
                    } else {
                        "Authentication required".into()
                    }),
            )
            .child(
                div()
                    .mt_1()
                    .max_w(px(224.))
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(content(0.45))
                    .text_center()
                    .child(if complete {
                        "You can retry your last message now.".into()
                    } else {
                        format!("Sign in to continue using {}.", kind.label())
                    }),
            )
            .child(
                div()
                    .id("footer-provider-auth-action")
                    .role(Role::Button)
                    .aria_label(label.clone())
                    .track_focus(focus)
                    .tab_index(0)
                    .mt_4()
                    .h(px(32.))
                    .px(px(14.))
                    .rounded_lg()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .bg(content(1.))
                    .text_color(button_text)
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .whitespace_nowrap()
                    .when(disabled, |d| d.opacity(0.55))
                    .when(!disabled, |d| {
                        d.cursor_pointer().hover(|s| s.bg(content(0.85)))
                    })
                    .when(running, |d| {
                        d.child(crate::ui::live::turning(
                            "refresh-cw",
                            14.,
                            crate::pulse::Rate::Half,
                            button_text,
                        ))
                    })
                    .when(complete, |d| {
                        d.child(icon("check", 14.).text_color(button_text))
                    })
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !disabled {
                            this.begin_footer_auth(kind, &click_id, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                        if !disabled && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.begin_footer_auth(kind, &keyboard_id, cx);
                            cx.stop_propagation();
                        }
                    })),
            )
            // The CLI cannot see a closed browser tab; let the user give up
            // on a waiting sign-in (from any surface) and start again.
            .when(auth_running && !complete, |d| {
                d.child(
                    div()
                        .id("footer-provider-auth-cancel")
                        .role(Role::Button)
                        .aria_label("Cancel sign-in")
                        .mt(px(8.))
                        .px(px(8.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(content(0.5))
                        .cursor_pointer()
                        .hover(|s| s.text_color(content(0.8)))
                        .child("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_auth(cx))),
                )
            })
            .children(error.map(|error| {
                div()
                    .id("footer-provider-signin-error")
                    .role(Role::Alert)
                    .mt(px(10.))
                    .max_w(px(240.))
                    .text_size(px(10.))
                    .line_height(px(16.))
                    .text_color(gpui::rgb(crate::ui::DANGER))
                    .text_center()
                    .child(error)
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn settings_add_signin_stays_inline_after_completion(cx: &mut gpui::TestAppContext) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Accounts::new(PathBuf::from("/fixture"), Book::default(), store, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |accounts, window, cx| {
                accounts.start_edit(Kind::Codex, None, false, window, cx);
                let account = Account {
                    id: "added".into(),
                    provider: "codex".into(),
                    label: "Work".into(),
                };
                accounts.data.update(cx, |data, _| {
                    data.signin = Some(SignIn {
                        kind: Kind::Codex,
                        profile: data.profile(&account.id),
                        cancel: Arc::new(AtomicBool::new(false)),
                        complete: false,
                        error: None,
                        adding: Some(account),
                    });
                });
                assert!(!accounts.has_modal_auth(cx));
                accounts.data.update(cx, |data, _| {
                    data.signin.as_mut().unwrap().complete = true;
                });
                assert!(!accounts.has_modal_auth(cx));
                assert!(!accounts.has_footer_auth(Kind::Codex, accounts::DEFAULT, cx));
            })
            .unwrap();
    }

    #[gpui::test]
    fn footer_signin_never_opens_a_modal_or_steals_window_focus(cx: &mut gpui::TestAppContext) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Accounts::new(PathBuf::from("/fixture"), Book::default(), store, cx))
            })
            .unwrap()
        });
        let (previous, footer_focus) = window
            .update(cx, |accounts, window, cx| {
                let previous = cx.focus_handle();
                let footer_focus = cx.focus_handle();
                window.focus(&previous, cx);
                accounts.begin_footer_auth(Kind::Codex, accounts::DEFAULT, cx);
                cx.notify();
                (previous, footer_focus)
            })
            .unwrap();
        for (complete, error) in [(false, None), (false, Some("Retry sign-in")), (true, None)] {
            window
                .update(cx, |accounts, _, cx| {
                    accounts.data.update(cx, |data, cx| {
                        let signin = data.signin.as_mut().unwrap();
                        signin.complete = complete;
                        signin.error = error.map(str::to_owned);
                        cx.notify();
                    });
                    cx.notify();
                })
                .unwrap();
            cx.refresh().unwrap();
            window
                .update(cx, |accounts, window, cx| {
                    assert!(previous.is_focused(window));
                    assert!(!accounts.dialog_presented);
                    assert!(!accounts.has_modal_auth(cx));
                    assert!(accounts.has_footer_auth(Kind::Codex, accounts::DEFAULT, cx));
                    assert!(!accounts.has_footer_auth(Kind::Claude, accounts::DEFAULT, cx));
                    assert!(!accounts.has_footer_auth(Kind::Codex, "another-account", cx));
                    let _ = accounts.footer_auth_panel(
                        Kind::Codex,
                        accounts::DEFAULT,
                        &footer_focus,
                        cx,
                    );
                })
                .unwrap();
        }
        // Modal sign-in still owns its dialog focus, separate from footer focus.
        window
            .update(cx, |accounts, _, cx| {
                accounts.cancel_auth(cx);
                accounts.begin_auth(Kind::Codex, accounts::DEFAULT, None, cx);
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        window
            .update(cx, |accounts, window, _| {
                assert!(accounts.dialog_presented);
                assert!(accounts.dialog_focus.is_focused(window));
                assert!(!footer_focus.is_focused(window));
            })
            .unwrap();
    }

    #[gpui::test]
    fn returning_to_the_app_does_not_cancel_active_signin_and_only_explicit_cancel_stops_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = std::env::temp_dir().join(format!(
            "monocode-b3-test-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        let view = cx.new(|cx| Accounts::new(dir.clone(), Book::default(), store, cx));
        let account = Account {
            id: "pending-add".into(),
            provider: "codex".into(),
            label: "Pending".into(),
        };
        let creds = view.read_with(cx, |accounts, cx| {
            accounts
                .data
                .read(cx)
                .profile(&account.id)
                .directory(Kind::Codex)
                .unwrap()
                .unwrap()
        });
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(creds.join("auth.json"), "{}").unwrap();
        view.update(cx, |accounts, cx| {
            accounts.data.update(cx, |data, cx| {
                assert!(data.start_auth(Kind::Codex, &account.id, Some(account.clone()), cx));
            });
        });
        // Returning to the app after >5s must not cancel an active sign-in or delete credentials.
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(10));
        cx.run_until_parked();
        view.read_with(cx, |accounts, cx| {
            let data = accounts.data.read(cx);
            assert!(data.signin.is_some());
            assert!(creds.exists());
        });
        // Explicit cancellation stops it and cleans up credentials.
        view.update(cx, |accounts, cx| accounts.cancel_auth(cx));
        cx.run_until_parked();
        view.read_with(cx, |accounts, cx| {
            assert!(accounts.data.read(cx).signin.is_none());
            assert!(!creds.exists());
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn cancel_edit_after_failed_add_clears_signin_and_partial_credentials(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = std::env::temp_dir().join(format!(
            "monocode-b14-test-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Accounts::new(dir.clone(), Book::default(), store, cx))
            })
            .unwrap()
        });
        let account = Account {
            id: "failed-add".into(),
            provider: "codex".into(),
            label: "Failed".into(),
        };
        let creds = window
            .read_with(cx, |accounts, cx| {
                accounts
                    .data
                    .read(cx)
                    .profile(&account.id)
                    .directory(Kind::Codex)
                    .unwrap()
                    .unwrap()
            })
            .unwrap();
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(creds.join("auth.json"), "{}").unwrap();
        for in_footer in [true, false] {
            std::fs::create_dir_all(&creds).unwrap();
            std::fs::write(creds.join("auth.json"), "{}").unwrap();
            window
                .update(cx, |accounts, window, cx| {
                    accounts.start_edit(Kind::Codex, None, in_footer, window, cx);
                    accounts.data.update(cx, |data, cx| {
                        data.working = false;
                        data.error = Some("Auth failed".into());
                        data.signin = Some(SignIn {
                            kind: Kind::Codex,
                            profile: data.profile(&account.id),
                            cancel: Arc::new(AtomicBool::new(false)),
                            complete: false,
                            error: Some("Auth failed".into()),
                            adding: Some(account.clone()),
                        });
                        cx.notify();
                    });
                    accounts.cancel_edit(window, cx);
                })
                .unwrap();
            cx.run_until_parked();
            window
                .read_with(cx, |accounts, cx| {
                    let data = accounts.data.read(cx);
                    assert!(accounts.editor.is_none());
                    assert!(data.signin.is_none());
                    assert!(data.error().is_none());
                })
                .unwrap();
            assert!(!creds.exists(), "partial credentials must be cleaned up");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn sign_in_goes_through_the_outside_seam_and_never_starts_a_cli_without_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let open = |cx: &mut gpui::TestAppContext| {
            let store = crate::store::Database::new(
                monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
            );
            cx.update(|cx| {
                cx.open_window(Default::default(), |_, cx| {
                    cx.new(|cx| {
                        Accounts::new(PathBuf::from("/fixture"), Book::default(), store, cx)
                    })
                })
                .unwrap()
            })
        };
        let signin = |window: &gpui::WindowHandle<Accounts>, cx: &mut gpui::TestAppContext| {
            window
                .read_with(cx, |accounts, cx| {
                    let signin = accounts.data.read(cx).signin.as_ref();
                    signin.map(|s| (s.complete, s.error.clone()))
                })
                .unwrap()
        };

        let window = open(cx);
        window
            .update(cx, |accounts, _, cx| {
                accounts.begin_auth(Kind::Codex, accounts::DEFAULT, None, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            signin(&window, cx),
            Some((false, None)),
            "no seam: the sign-in waits"
        );

        let fake = Arc::new(crate::outside::fake::Fake {
            sign_in_error: Some("Codex sign-in exited unexpectedly".into()),
            ..Default::default()
        });
        cx.update(|cx| crate::outside::install(fake.clone(), cx));
        let window = open(cx);
        window
            .update(cx, |accounts, _, cx| {
                accounts.begin_auth(Kind::Codex, accounts::DEFAULT, None, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(fake.asked("sign_in"), 1);
        assert_eq!(
            signin(&window, cx),
            Some((false, Some("Codex sign-in exited unexpectedly".into())))
        );
    }

    #[gpui::test]
    fn clear_footer_auth_keeps_inflight_signin_and_begin_auth_opens_modal_over_editor(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        );
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Accounts::new(PathBuf::from("/fixture"), Book::default(), store, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |accounts, _, cx| {
                accounts.begin_footer_auth(Kind::Codex, accounts::DEFAULT, cx);
                accounts.clear_footer_auth(cx);
                assert!(
                    accounts.has_footer_auth(Kind::Codex, accounts::DEFAULT, cx),
                    "dismissing footer while sign-in is waiting must preserve footer auth state"
                );
                accounts.data.update(cx, |data, _| {
                    data.signin.as_mut().unwrap().complete = true;
                });
                accounts.clear_footer_auth(cx);
                assert!(!accounts.has_footer_auth(Kind::Codex, accounts::DEFAULT, cx));
                assert!(accounts.data.read(cx).signin.is_none());
            })
            .unwrap();
        window
            .update(cx, |accounts, window, cx| {
                accounts.start_edit(Kind::Codex, None, false, window, cx);
                accounts.begin_auth(Kind::Codex, accounts::DEFAULT, None, cx);
                assert!(
                    accounts.has_modal_auth(cx),
                    "begin_auth must open modal auth even if an editor is open"
                );
            })
            .unwrap();
    }
}
