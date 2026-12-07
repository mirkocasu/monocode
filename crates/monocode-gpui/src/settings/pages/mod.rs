//! One file per Settings page.
mod appearance;
mod archive;
mod chat;
mod connections;
mod general;
mod inbox;
mod keybindings;
mod mcp;
mod mobile;
mod monos;
mod permissions;
mod providers;
mod skills;
mod worktrees;

pub(super) use appearance::AppearanceState;
pub(crate) use appearance::{ACCENTS, swatch};
pub(super) use connections::ConnectionsState;
pub(super) use keybindings::KeybindingsState;
#[cfg(test)]
pub(super) use mcp::{HEALTH_TTL, McpHealth};
pub(super) use mcp::{McpState, mcp_profiles};
pub(super) use mobile::MobileState;
pub(super) use permissions::PermissionsState;
pub(super) use providers::ProvidersState;
pub(super) use skills::SkillsState;

use super::{Section, SettingsView};
use gpui::{AnyElement, Context, Window};

impl SettingsView {
    /// Starts what the page on show keeps live while it shows.
    pub(super) fn enter_page(&mut self, cx: &mut Context<Self>) {
        self.discover_page(cx);
        match self.section {
            Section::Connections => {
                self.watch_mobile(cx);
                self.watch_connections(cx);
            }
            Section::Providers => self.watch_providers(cx),
            Section::Mcp => self.mcp_health(cx),
            Section::Permissions => self.refresh_grants(cx),
            // The background may have moved since the page last showed.
            Section::Appearance => drop(self.appearance.chat_background_file.take()),
            _ => {}
        }
    }
    /// Stops it again as another page takes over.
    pub(super) fn leave_page(&mut self, cx: &mut Context<Self>) {
        if self.section == Section::Connections {
            self.leave_mobile(cx);
            self.pause_connections(cx);
        }
        if self.section == Section::Providers {
            self.providers.poll = None;
            self.providers.accounts = None;
            self.providers.usage.clear();
        }
    }
    pub(super) fn page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        match self.section {
            Section::General => self.general_page(cx),
            Section::Connections => {
                // As on the earlier desktop and in the phone app's copy:
                // Settings → Connections holds both machines and phones.
                let mut page = self.connections_page(cx);
                page.extend(self.mobile_page(cx));
                page
            }
            Section::Appearance => self.appearance_page(window, cx),
            Section::Keybindings => self.keybindings_page(cx),
            Section::Chat => self.chat_page(cx),
            Section::Providers => self.providers_page(cx),
            Section::Mcp => self.mcp_page(cx),
            Section::Permissions => self.permissions_page(cx),
            Section::Skills => self.skills_page(cx),
            Section::Monos => self.monos_page(cx),
            Section::Inbox => self.inbox_page(cx),
            Section::Archive => self.archive_page(cx),
            Section::Worktrees => self.worktrees_page(cx),
        }
    }
}
