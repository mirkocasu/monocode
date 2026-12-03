//! The names the desktop app stores its settings under in its `localStorage`,
//! which the import reads. Each name is spelled here only.

pub const ACCENT_COLOR: &str = "monocode.accentColor";
pub const ARCHIVED_PROJECTS: &str = "monocode.archivedProjects";
pub const CHANGES_VIEW: &str = "monocode.changesView";
pub const CHAT_BACKGROUND_PATH: &str = "monocode.chatBackgroundPath";
pub const CHAT_BACKGROUND_SCOPE: &str = "monocode.chatBackgroundScope";
pub const COMPOSER_EFFORT_VISIBLE: &str = "monocode.composerEffortVisible";
pub const DEFAULT_MODELS: &str = "monocode.defaultModels";
pub const DISABLED_SKILL_PATHS: &str = "monocode.disabledSkillPaths";
pub const FAVORITE_MODELS: &str = "monocode.favoriteModels";
pub const HIDDEN_PICKER_PROVIDERS: &str = "monocode.hiddenPickerProviders";
pub const INBOX_FILTERS: &str = "monocode.inboxFilters";
pub const INBOX_SEEN: &str = "monocode.inboxSeen";
pub const INBOX_SOURCE: &str = "monocode.inboxSource";
pub const JIRA_HIDDEN_PROJECTS: &str = "monocode.jiraHiddenProjects";
pub const KEYBINDING_OVERRIDES: &str = "monocode.keybindingOverrides";
pub const LAST_MODEL: &str = "monocode.lastModel";
pub const LAST_MODEL_SETTINGS: &str = "monocode.lastModelSettings";
pub const LINEAR_HIDDEN_TEAMS: &str = "monocode.linearHiddenTeams";
pub const LINKED_SESSION_SEEN: &str = "monocode.linkedSessionSeen";
pub const MODEL_CONTROLS: &str = "monocode.modelControls";
pub const MODEL_PICKER_TAB: &str = "monocode.modelPickerTab";
pub const MONO_ROSTER: &str = "monocode:mono-roster";
pub const NOTIFICATION_PROJECTS_V2: &str = "monocode.notificationProjects.v2";
pub const PINNED_SESSIONS_COLLAPSED: &str = "monocode.pinnedSessionsCollapsed";
pub const PROJECT_CHAT_BACKGROUNDS: &str = "monocode:project-chat-backgrounds";
pub const PROJECT_NOTIFICATIONS_V1: &str = "monocode.projectNotifications.v1";
pub const PROJECT_PROVIDER_SETTINGS_V1: &str = "monocode.projectProviderSettings.v1";
pub const PROJECT_RAIL_ORDER: &str = "monocode.projectRailOrder";
pub const PROJECT_RAIL_PINNED: &str = "monocode.projectRailPinned";
pub const PROVIDER_ACCOUNTS_V1: &str = "monocode.providerAccounts.v1";
pub const PROVIDER_ACCOUNT_SELECTIONS_V1: &str = "monocode.providerAccountSelections.v1";
pub const PROVIDER_BINARY_PATHS_V1: &str = "monocode.providerBinaryPaths.v1";
pub const RECENT_MODELS: &str = "monocode.recentModels";
pub const RECENT_PROJECTS: &str = "monocode.recentProjects";
pub const REMINDER_SESSIONS_COLLAPSED: &str = "monocode.reminderSessionsCollapsed";
pub const REMOTE_PENDING_WORKTREES_V1: &str = "monocode.remote-pending-worktrees.v1";
pub const REMOTE_PROJECTS_V2: &str = "monocode.remote-projects.v2";
pub const REMOTE_TABS_V2: &str = "monocode.remote-tabs.v2";
pub const RIGHT_PANEL_TAB: &str = "monocode.rightPanelTab";
pub const RIGHT_PANEL_TAB_ORDER: &str = "monocode.rightPanelTabOrder";
pub const SESSION_FOLDERS: &str = "monocode.sessionFolders";
pub const SESSION_SIDEBAR_FILTERS: &str = "monocode.sessionSidebarFilters";
pub const SIDEBAR_TAB_ORDER: &str = "monocode.sidebarTabOrder";
pub const TAB_GROUPS_COLLAPSED: &str = "monocode:tab-groups:collapsed";

/// Names that continue with an id: a tab-group record, a remote project's
/// history, and a remote project's queued commands.
pub const TAB_GROUP_PREFIX: &str = "monocode:tab-group:";
pub const REMOTE_HISTORY_PREFIX: &str = "monocode.remote-history.v2:";
pub const REMOTE_COMMAND_PREFIX: &str = "monocode.remote-command.v1:";
