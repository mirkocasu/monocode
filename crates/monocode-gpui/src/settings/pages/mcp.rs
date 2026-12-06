use crate::input::Input;
use crate::ui::secondary_button;
use crate::ui::{icon, provider_icon};
use crate::{
    settings::{Section, SettingsView, data::Part, management::Target, widgets::note},
    theme::*,
};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, SharedString, Task, div, prelude::*, px,
};
use monocode_core::accounts::Profile;
use monocode_core::mcp::{LoginEvent, LoginSession, Provider, Scope, ServerHealth};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

pub(in crate::settings) struct McpLogin {
    pub server: String,
    pub provider: Provider,
    pub auth_url: Option<String>,
    pub status: String,
    pub submit_error: Option<String>,
    pub redirect_input: Entity<Input>,
    pub session: LoginSession,
    pub _task: Task<()>,
}

pub(in crate::settings) struct McpState {
    pub(in crate::settings) show_all: bool,
    pub(in crate::settings) remove_scopes: HashMap<String, Scope>,
    pub(in crate::settings) busy: bool,
    pub(in crate::settings) login: Option<McpLogin>,
    pub(in crate::settings) health: Option<Task<()>>,
    pub(in crate::settings) health_cache: Option<McpHealth>,
    pub(in crate::settings) filter: String,
    /// The Claude and Codex accounts the selected project's servers were
    /// found with.
    pub(in crate::settings) accounts: (Profile, Profile),
}

impl McpState {
    pub(in crate::settings) fn new(accounts: (Profile, Profile)) -> Self {
        Self {
            show_all: false,
            remove_scopes: HashMap::new(),
            busy: false,
            login: None,
            health: None,
            health_cache: None,
            filter: "all".into(),
            accounts,
        }
    }
}

/// The Claude and Codex accounts `project` runs with.
pub(in crate::settings) fn mcp_profiles(cx: &App, project: &str) -> (Profile, Profile) {
    let accounts = crate::accounts::mcp_accounts(cx, project);
    (accounts.claude, accounts.codex)
}

/// How long one `claude mcp list` answer stands for the next.
pub(in crate::settings) const HEALTH_TTL: Duration = Duration::from_secs(120);

/// Claude's last answer about a project's servers.
pub(in crate::settings) struct McpHealth {
    pub cwd: String,
    /// The Claude account it ran with.
    pub account: Profile,
    pub at: Instant,
    pub result: Result<Vec<ServerHealth>, String>,
}

impl SettingsView {
    pub(super) fn mcp_page(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let project = self.project_picker(cx);
        let busy = self.mcp.busy
            || self.mcp.login.is_some()
            || self.management.editor.as_ref().is_some_and(|e| e.busy);
        let mut page = vec![
            div()
                .relative()
                .child(self.reveal_probe("mcp-servers"))
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .text_size(px(14.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("MCP connections"),
                                )
                                .child(project),
                        )
                        .child(
                            div()
                                .mt_1()
                                .text_size(px(12.))
                                .text_color(content(0.55))
                                .child("Servers for this project and your accounts."),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(self.refresh_button("refresh-mcp", "Refresh", cx))
                        .child(
                            secondary_button(
                                "mcp-show-all",
                                if self.mcp.show_all {
                                    "Show available providers"
                                } else {
                                    "Show all providers"
                                },
                                false,
                                false,
                            )
                            .child(icon("filter", 14.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.mcp.show_all = !this.mcp.show_all;
                                cx.notify();
                            })),
                        )
                        .child(
                            secondary_button("add-mcp", "Add MCP server", false, busy)
                                .debug_selector(|| "settings-add-mcp".into())
                                .child(icon("plus", 14.))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if !busy {
                                        this.open_management(Target::Mcp, window, cx);
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        ];
        let filter = self.mcp.filter.clone();
        let counts = std::iter::once(("all", "All"))
            .chain(
                Provider::ALL
                    .into_iter()
                    .filter(|p| {
                        self.mcp.show_all
                            || self.discovery.data.mcp.iter().any(|s| s.provider == *p)
                    })
                    .map(|p| (p.id(), p.label())),
            )
            .map(|(id, label)| {
                let count = self
                    .discovery
                    .data
                    .mcp
                    .iter()
                    .filter(|s| id == "all" || s.provider.id() == id)
                    .count();
                (id, format!("{label} {count}"))
            })
            .collect::<Vec<_>>();
        let options = counts
            .iter()
            .map(|(id, label)| (*id, label.as_str()))
            .collect::<Vec<_>>();
        page.push(
            div()
                .mt_6()
                .child(self.segmented(
                    "mcp-filter",
                    "Filter MCP servers by provider",
                    &filter,
                    &options,
                    cx,
                    |this, v, cx| {
                        this.mcp.filter = v.into();
                        cx.notify();
                    },
                ))
                .into_any_element(),
        );
        if let Some(card) = self.mcp_login_card(cx) {
            page.push(card);
        }
        if let Some(error) = &self.discovery.data.mcp_error {
            page.push(
                div()
                    .id("settings-page-error")
                    .role(gpui::Role::Alert)
                    .mt_3()
                    .text_size(px(12.))
                    .text_color(gpui::rgb(crate::ui::DANGER))
                    .child(error.clone())
                    .into_any_element(),
            );
        }
        if self.discovery_loading() {
            page.push(note("Checking servers…"));
            return page;
        }
        let servers = self
            .discovery
            .data
            .mcp
            .iter()
            .filter(|s| filter == "all" || filter == s.provider.id())
            .cloned()
            .collect::<Vec<_>>();
        if servers.is_empty() {
            page.push(note("No MCP servers configured for this provider."));
        } else {
            page.push(
                div()
                    .mt_6()
                    .overflow_hidden()
                    .rounded_xl()
                    .border_1()
                    .border_color(content(0.1))
                    .bg(content(0.03))
                    .children(servers.into_iter().enumerate().map(|(ix, server)| {
                        let mut row = div()
                            .id(SharedString::from(format!("mcp-server-{ix}")))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_3()
                            .px_4()
                            .py(px(14.))
                            .border_b_1()
                            .border_color(content(0.05))
                            .child(provider_icon(server.provider.kind().id(), 16.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .child(server.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .mt_1()
                                            .text_size(px(12.))
                                            .text_color(content(0.45))
                                            .child(format!(
                                                "{} · {} · {} · {}",
                                                server.provider.label(),
                                                server.scope,
                                                server.transport,
                                                server.status
                                            )),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.))
                                            .text_color(content(0.35))
                                            .child(server.path.display().to_string()),
                                    ),
                            );
                        if server.provider.can_sign_in(&server.transport) {
                            let login = server.clone();
                            row = row.child(
                                secondary_button(
                                    SharedString::from(format!("mcp-login-{ix}")),
                                    "Sign in",
                                    false,
                                    busy,
                                )
                                .child("Sign in")
                                .on_click(cx.listener(
                                    move |this, _, _, cx| this.start_mcp_login(login.clone(), cx),
                                )),
                            );
                        }
                        if server.provider.can_remove() {
                            let mut remove = server.clone();
                            if server.path.as_os_str().is_empty() {
                                let name = server.name.clone();
                                let scope = self
                                    .mcp
                                    .remove_scopes
                                    .get(&name)
                                    .copied()
                                    .unwrap_or(Scope::Local);
                                remove.scope = scope;
                                let options = Scope::ALL.map(|scope| (scope.id(), scope.label()));
                                row = row.child(self.segmented(
                                    "mcp-remove-scope",
                                    "Scope to remove this server from",
                                    scope.id(),
                                    &options,
                                    cx,
                                    move |this, value, cx| {
                                        if let Some(scope) = Scope::parse(value) {
                                            this.mcp.remove_scopes.insert(name.clone(), scope);
                                        }
                                        cx.notify();
                                    },
                                ));
                            }
                            row = row.child(
                                secondary_button(
                                    SharedString::from(format!("mcp-remove-{ix}")),
                                    "Remove",
                                    false,
                                    busy,
                                )
                                .child("Remove")
                                .on_click(cx.listener(
                                    move |_, _, window, cx| {
                                        let prompt = window.prompt(
                                            gpui::PromptLevel::Critical,
                                            "Remove MCP server",
                                            Some(&format!(
                                                "Remove {} from {} scope?",
                                                remove.name, remove.scope
                                            )),
                                            &["Remove", "Cancel"],
                                            cx,
                                        );
                                        let server = remove.clone();
                                        cx.spawn(async move |this, cx| {
                                            if prompt.await == Ok(0) {
                                                let _ = this.update(cx, |this, cx| {
                                                    this.remove_mcp_server(server, cx)
                                                });
                                            }
                                        })
                                        .detach();
                                    },
                                )),
                            );
                        } else {
                            let path = server.path;
                            row = row.child(
                                secondary_button(
                                    SharedString::from(format!("mcp-show-{ix}")),
                                    "Show config",
                                    false,
                                    false,
                                )
                                .child("Show config")
                                .on_click(move |_, _, cx| {
                                    crate::file_editor::reveal(&path, cx).detach()
                                }),
                            );
                        }
                        row
                    }))
                    .into_any_element(),
            );
        }
        page.push(note("Live connection status is available for Claude Code."));
        page
    }
    /// Shows Claude's view of its servers for the selected project. A fresh
    /// answer is reused: `claude mcp list` starts every stdio server it checks.
    pub(crate) fn mcp_health(&mut self, cx: &mut Context<Self>) {
        let accounts = crate::accounts::mcp_accounts(cx, &self.discovery.selected_project);
        if self.mcp.health_cache.as_ref().is_some_and(|cache| {
            cache.cwd == self.discovery.selected_project
                && cache.account == accounts.claude
                && cache.at.elapsed() < HEALTH_TTL
        }) {
            self.apply_mcp_health();
            return;
        }
        if self.mcp.health.is_some() || !self.discovery.reads_machine {
            return;
        }
        #[cfg(test)]
        {
            self.discovery.machine_asks += 1;
        }
        let cwd = self.discovery.selected_project.clone();
        let expected = cwd.clone();
        let account = accounts.claude.clone();
        let work = cx
            .background_executor()
            .spawn(async move { monocode_core::mcp::claude_health(&cwd, &accounts) });
        self.mcp.health = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.mcp.health = None;
                if this.discovery.selected_project != expected {
                    return;
                }
                this.mcp.health_cache = Some(McpHealth {
                    cwd: expected,
                    account,
                    at: Instant::now(),
                    result,
                });
                this.apply_mcp_health();
                cx.notify();
            });
        }));
    }
    /// A project's servers live in its accounts' configs, so a switch of
    /// account while Settings is open finds them, and asks Claude, again.
    pub(in crate::settings) fn mcp_accounts_changed(&mut self, cx: &mut Context<Self>) {
        let accounts = mcp_profiles(cx, &self.discovery.selected_project);
        if accounts == self.mcp.accounts {
            return;
        }
        self.mcp.accounts = accounts;
        self.mcp.login = None;
        self.mcp.health = None;
        self.discovery.discovered.remove(&Part::Mcp);
        if self.discovery.discovering == Some(Part::Mcp) {
            self.discovery.discovering = None;
            self.discovery.task = None;
        }
        if self.section == Section::Mcp {
            self.discover_page(cx);
            self.mcp_health(cx);
        }
        cx.notify();
    }
    fn apply_mcp_health(&mut self) {
        let Some(cache) = &self.mcp.health_cache else {
            return;
        };
        let servers = match &cache.result {
            Ok(servers) => servers,
            Err(e) => {
                self.discovery.data.mcp_error =
                    Some(format!("Claude connection status unavailable: {e}"));
                return;
            }
        };
        for health in servers {
            let mut found = false;
            for server in &mut self.discovery.data.mcp {
                if server.provider == Provider::Claude && server.name == health.name {
                    if server.status != super::super::data::McpStatus::Disabled {
                        server.status = super::super::data::McpStatus::Live(health.status);
                    }
                    found = true;
                }
            }
            if !found {
                self.discovery.data.mcp.push(super::super::data::McpServer {
                    name: health.name.clone(),
                    provider: Provider::Claude,
                    scope: Scope::Local,
                    path: Default::default(),
                    transport: if health.http { "http" } else { "" }.into(),
                    status: super::super::data::McpStatus::Live(health.status),
                });
            }
        }
    }
    fn mcp_login_card(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let login = self.mcp.login.as_ref()?;
        let title = format!("Signing in to {} ({})", login.server, login.provider.label());
        let status = login.status.clone();
        let auth_url = login.auth_url.clone();
        let submit_error = login.submit_error.clone();
        let redirect_input = login.redirect_input.clone();
        let mut card = div()
            .id("mcp-login-card")
            .mt_4()
            .rounded_xl()
            .border_1()
            .border_color(content(0.14))
            .bg(content(0.04))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .mt_1()
                                    .text_size(px(12.))
                                    .text_color(content(0.55))
                                    .child(status),
                            ),
                    )
                    .child(
                        secondary_button("mcp-login-cancel", "Cancel sign-in", false, false)
                            .child("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_mcp_login(cx);
                            })),
                    ),
            );
        if let Some(url) = auth_url {
            let open_url = url.clone();
            let copy_url = url.clone();
            let preview = display_url_preview(&url);
            card = card.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(content(0.55))
                            .child(preview),
                    )
                    .child(
                        secondary_button("mcp-login-open-url", "Open sign-in link", false, false)
                            .child("Open link")
                            .on_click(move |_, _, cx| cx.open_url(&open_url)),
                    )
                    .child(
                        secondary_button("mcp-login-copy-url", "Copy sign-in link", false, false)
                            .child("Copy link")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_url.clone()));
                            }),
                    ),
            );
        }
        card = card.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .rounded_md()
                        .border_1()
                        .border_color(content(0.12))
                        .bg(content(0.05))
                        .px_2()
                        .py(px(6.))
                        .child(redirect_input),
                )
                .child(
                    secondary_button("mcp-login-submit", "Submit redirect URL", false, false)
                        .child("Submit")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.submit_mcp_login_redirect(cx);
                        })),
                ),
        );
        if let Some(error) = submit_error {
            card = card.child(
                div()
                    .text_size(px(11.))
                    .text_color(gpui::rgb(crate::ui::DANGER))
                    .child(error),
            );
        }
        Some(card.into_any_element())
    }
    fn start_mcp_login(&mut self, server: super::super::data::McpServer, cx: &mut Context<Self>) {
        if self.mcp.busy || self.mcp.login.is_some() {
            return;
        }
        self.mcp.busy = true;
        self.discovery.data.mcp_error = None;
        cx.notify();
        let cwd = self.discovery.selected_project.clone();
        let expected = cwd.clone();
        let accounts = crate::accounts::mcp_accounts(cx, &cwd);
        let provider = server.provider;
        let name = server.name.clone();
        let work = cx
            .background_executor()
            .spawn(async move { monocode_core::mcp::start_login(&cwd, &accounts, provider, &name) });
        cx.spawn(async move |this, cx| {
            let started = work.await;
            let _ = this.update(cx, |this, cx| {
                this.mcp.busy = false;
                if this.discovery.selected_project != expected {
                    cx.notify();
                    return;
                }
                let session = match started {
                    Ok(session) => session,
                    Err(e) => {
                        this.discovery.data.mcp_error = Some(e);
                        cx.notify();
                        return;
                    }
                };
                let events = session.events();
                let redirect_input = cx.new(|cx| {
                    let mut input = Input::field(
                        "Redirect URL or code",
                        "Paste redirect URL or code if prompted…",
                        content(0.35),
                        cx,
                    );
                    input.set_font_size(12.);
                    input
                });
                let task = cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        let done = matches!(event, LoginEvent::Completed(_));
                        let updated = this.update(cx, |this, cx| {
                            match event {
                                LoginEvent::AuthUrl(url) => {
                                    if let Some(login) = &mut this.mcp.login {
                                        login.auth_url = Some(url);
                                    }
                                }
                                LoginEvent::Status(status) => {
                                    if let Some(login) = &mut this.mcp.login {
                                        login.status = status;
                                    }
                                }
                                LoginEvent::Completed(Ok(())) => {
                                    this.mcp.login = None;
                                    this.mcp.health_cache = None;
                                    this.discovery.data.mcp_error = None;
                                    this.refresh(cx);
                                }
                                LoginEvent::Completed(Err(err)) => {
                                    this.mcp.login = None;
                                    this.discovery.data.mcp_error = Some(err);
                                }
                            }
                            cx.notify();
                        });
                        if done || updated.is_err() {
                            break;
                        }
                    }
                });
                this.mcp.login = Some(McpLogin {
                    server: server.name,
                    provider: server.provider,
                    auth_url: None,
                    status: "Waiting for sign-in…".into(),
                    submit_error: None,
                    redirect_input,
                    session,
                    _task: task,
                });
                cx.notify();
            });
        })
        .detach();
    }
    fn submit_mcp_login_redirect(&mut self, cx: &mut Context<Self>) {
        let Some(login) = &mut self.mcp.login else {
            return;
        };
        let value = login.redirect_input.read(cx).text().to_owned();
        match login.session.send_input(&value) {
            Ok(()) => {
                login.submit_error = None;
                login.status = "Submitted redirect, finishing sign-in…".into();
                login
                    .redirect_input
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
            }
            Err(error) => {
                login.submit_error = Some(error);
            }
        }
        cx.notify();
    }
    fn cancel_mcp_login(&mut self, cx: &mut Context<Self>) {
        if let Some(login) = self.mcp.login.take() {
            login.session.cancel();
            cx.notify();
        }
    }
    fn remove_mcp_server(&mut self, server: super::super::data::McpServer, cx: &mut Context<Self>) {
        if self.mcp.busy {
            return;
        }
        self.mcp.busy = true;
        let cwd = self.discovery.selected_project.clone();
        let expected = cwd.clone();
        let accounts = crate::accounts::mcp_accounts(cx, &cwd);
        let work = cx.background_executor().spawn(async move {
            monocode_core::mcp::remove(
                &cwd,
                &accounts,
                server.provider,
                server.scope,
                &server.name,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.mcp.busy = false;
                if this.discovery.selected_project != expected {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(()) => this.refresh(cx),
                    Err(e) => this.discovery.data.mcp_error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Compact display label for an OAuth authorization URL (host + path only,
/// keeping state/challenge query parameters out of the visual preview).
fn display_url_preview(raw: &str) -> String {
    let Ok(parsed) = monocode_core::mcp::preview_auth_url(raw) else {
        return "Authorization link ready".into();
    };
    parsed
}

#[cfg(test)]
mod tests {
    use super::display_url_preview;

    #[test]
    fn display_url_preview_hides_query_parameters() {
        assert_eq!(
            display_url_preview("https://auth.atlassian.com/authorize?state=secret&code_challenge=xyz"),
            "auth.atlassian.com/authorize"
        );
        assert_eq!(
            display_url_preview("not a url"),
            "Authorization link ready"
        );
    }
}
