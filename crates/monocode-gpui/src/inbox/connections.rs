use super::{
    Inbox,
    ui::{action, caption, error, provider_mark},
};
use crate::{
    input::Input,
    popover::{Anchor, popover},
    theme::*,
    ui::{AnchorSlot, icon_button},
};
use gpui::{AnyElement, Context, Entity, FontWeight, Role, SharedString, div, prelude::*, px, rgb};
use monocode_core::inbox::{Credentials, Provider};

pub(super) struct State {
    pub(super) menu_open: bool,
    pub(super) anchor: AnchorSlot,
    pub(super) provider: Option<Provider>,
    pub(super) url: Entity<Input>,
    pub(super) email: Entity<Input>,
    pub(super) token: Entity<Input>,
    pub(super) connecting: bool,
    pub(super) error: Option<String>,
}

impl Inbox {
    pub(crate) fn open_connection(&mut self, provider: Provider, cx: &mut Context<Self>) {
        self.connections.menu_open = false;
        self.connections.error = None;
        let status = self
            .list
            .snapshot
            .connections
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        let url = if !status.site.is_empty() {
            status.site
        } else if !status.url.is_empty() {
            status.url
        } else if !status.organization.is_empty() {
            status.organization
        } else if provider == Provider::GitLab {
            "https://gitlab.com".into()
        } else {
            String::new()
        };
        self.connections
            .url
            .update(cx, |input, cx| input.set_text(url, cx));
        self.connections
            .email
            .update(cx, |input, cx| input.set_text(status.email, cx));
        self.connections
            .token
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.connections.provider = Some(provider);
        cx.notify();
    }
    pub(super) fn connect(&mut self, disconnect: bool, cx: &mut Context<Self>) {
        if self.connections.connecting {
            return;
        }
        let Some(provider) = self.connections.provider else {
            return;
        };
        let credentials = Credentials {
            url: self.connections.url.read(cx).text().to_string(),
            email: self.connections.email.read(cx).text().to_string(),
            token: self.connections.token.read(cx).text().to_string(),
        };
        if provider != Provider::GitHub && !disconnect && credentials.token.trim().is_empty() {
            self.connections.error = Some("Enter an API token".into());
            cx.notify();
            return;
        }
        self.connections.connecting = true;
        self.connections.error = None;
        let service = self.service.clone();
        let task = cx.background_executor().spawn(async move {
            if disconnect {
                service.disconnect(provider, &credentials.url)
            } else {
                service.connect(provider, credentials)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.connections.connecting = false;
                match result {
                    Ok(status) => {
                        let connected = status.connected;
                        this.connections_service
                            .update(cx, |connections, cx| connections.set(provider, &status, cx));
                        this.list.snapshot.connections.insert(provider, status);
                        this.connections.token.update(cx, |input, cx| input.set_text(String::new(), cx));
                        if connected || disconnect {
                            this.connections.provider = None;
                            if connected { this.change_source(provider, cx); }
                            this.refresh(cx);
                        } else { this.connections.error = Some("GitHub is not connected. Run gh auth login in a terminal, then check again.".into()); }
                    }
                    Err(error) => this.connections.error = Some(error),
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    pub(super) fn connection_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        popover(
            "inbox-connections-menu",
            Anchor::Slot(self.connections.anchor.clone()),
        )
        .width(272.)
        .padding(4.)
        .on_dismiss(move |_, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.connections.menu_open = false;
                cx.notify();
            });
        })
        .child(caption("CONNECTIONS"))
        .children(Provider::ALL.into_iter().map(|provider| {
            let connected = self
                .list
                .snapshot
                .connections
                .get(&provider)
                .is_some_and(|s| s.connected);
            let label = format!(
                "{} {}",
                if connected { "Manage" } else { "Connect" },
                provider.label()
            );
            div()
                .id(SharedString::from(format!(
                    "inbox-connect-{}",
                    provider.id()
                )))
                .role(Role::Button)
                .aria_label(label.clone())
                .w_full()
                .h(px(28.))
                .px(px(10.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(6.))
                .text_size(px(12.))
                .text_color(content(0.7))
                .cursor_pointer()
                .hover(|s| s.bg(content(0.07)).text_color(content(1.)))
                .child(provider_mark(provider))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| this.open_connection(provider, cx)))
        }))
        .into_any_element()
    }

    pub(super) fn connection_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let provider = self.connections.provider.unwrap_or_default();
        let connected = self
            .list
            .snapshot
            .connections
            .get(&provider)
            .is_some_and(|s| s.connected);
        let title = format!(
            "{} {}",
            if connected { "Manage" } else { "Connect" },
            provider.label()
        );
        let hint = match provider {
            Provider::GitHub => {
                "Install GitHub CLI, then run gh auth login in a terminal. Check again when signed in."
            }
            Provider::Linear => {
                "Create a personal API key in Linear → Settings → Security & Access."
            }
            Provider::Jira => {
                "Connect your Jira Cloud site with your Atlassian email and an API token."
            }
            Provider::GitLab => {
                "Connect GitLab.com or your GitLab instance with a personal access token with API access."
            }
            Provider::AzureDevOps => {
                "Connect your ADO organization using a personal access token with Boards and Repos read & write access."
            }
        };
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .child(crate::modal::scrim("inbox-connect-scrim"))
            .child(crate::modal::enter(
                "inbox-connect-card",
                div()
                    .relative()
                    .w(px(440.))
                    .max_w_full()
                    .p(px(24.))
                    .rounded(px(crate::modal::RADIUS))
                    .border_1()
                    .border_color(content(crate::modal::BORDER))
                    .child(crate::modal::surface(crate::modal::RADIUS - 1.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(provider_mark(provider))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(content(1.))
                                    .child(title),
                            )
                            .child(
                                icon_button("inbox-close-connect", "Close connection", "close")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.connections.connecting {
                                            this.connections.provider = None;
                                            this.connections.token.update(cx, |input, cx| {
                                                input.set_text(String::new(), cx)
                                            });
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(19.))
                            .text_color(content(0.5))
                            .child(hint),
                    )
                    .when(
                        !matches!(provider, Provider::GitHub | Provider::Linear),
                        |d| {
                            d.child(
                                div()
                                    .px(px(10.))
                                    .py(px(8.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(content(0.1))
                                    .child(self.connections.url.clone()),
                            )
                        },
                    )
                    .when(provider == Provider::Jira, |d| {
                        d.child(
                            div()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(content(0.1))
                                .child(self.connections.email.clone()),
                        )
                    })
                    .when(provider != Provider::GitHub, |d| {
                        d.child(
                            div()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(content(0.1))
                                .child(self.connections.token.clone()),
                        )
                    })
                    .when_some(self.connections.error.clone(), |d, text| {
                        d.child(error(text))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .when(connected && provider != Provider::GitHub, |d| {
                                d.child(
                                    action("inbox-disconnect", "Disconnect")
                                        .text_color(rgb(crate::ui::DANGER))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.connect(true, cx)),
                                        ),
                                )
                            })
                            .when(provider == Provider::GitHub, |d| {
                                d.child(
                                    action("inbox-gh-guide", "Installation guide").on_click(
                                        |_, _, cx| cx.open_url("https://cli.github.com/"),
                                    ),
                                )
                            })
                            .child(div().flex_1())
                            .child(
                                crate::modal::disabled(
                                    crate::modal::primary_button(
                                        "inbox-connect-submit",
                                        if self.connections.connecting {
                                            "Connecting…"
                                        } else if provider == Provider::GitHub {
                                            "Check again"
                                        } else {
                                            "Connect"
                                        },
                                    ),
                                    self.connections.connecting,
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.connect(false, cx))),
                            ),
                    ),
            ))
            .into_any_element()
    }
}
