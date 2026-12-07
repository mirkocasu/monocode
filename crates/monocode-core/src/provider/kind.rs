//! Provider identity is shared by discovery, persistence, pickers and transports.
//! Every per-provider fact that is not wire-protocol behaviour lives in one row
//! of the table below, so adding a provider means adding one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Codex,
    Claude,
    Cursor,
    Grok,
    OpenCode,
    Antigravity,
    Pi,
    Omp,
    Fx,
    Hermes,
    Devin,
    /// A stored provider id this build does not know, for example a session
    /// written by a newer build. It can be shown but never launched.
    Unknown,
}

/// The transport a provider's CLI speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    /// Codex `app-server` JSON-RPC.
    Codex,
    /// Claude Code `stream-json` with its control protocol.
    Claude,
    /// Agent Client Protocol over stdio.
    Acp,
    /// Pi and omp NDJSON RPC.
    Pi,
    /// OpenCode HTTP and SSE.
    OpenCode,
    None,
}

/// Whether a provider's own MCP tools can draw the app's native visuals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualTools {
    Native,
    /// Only a context created with the tools has them; one the provider already
    /// holds from an earlier run needs the CLI hint.
    NewContextOnly,
    Missing,
}

/// Where the launch-time harness update checker looks for the latest version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateFeed {
    /// `https://registry.npmjs.org/<package>/latest` JSON with a `version` field.
    Npm(&'static str),
    /// Antigravity CLI's official platform release manifest JSON with a `version` field.
    AntigravityManifest,
}

pub struct Facts {
    pub id: &'static str,
    pub label: &'static str,
    pub binary: &'static str,
    pub wire: Wire,
    /// Home-relative directories searched before the common install locations.
    pub install_dirs: &'static [&'static str],
    /// The name shown when the binary is missing.
    pub install_name: &'static str,
    /// The install command shown in the hint, when there is one.
    pub install_command: Option<&'static str>,
    /// The control id the common effort switch is sent under, the same key the
    /// headless host adapters and `sessions.start` use.
    pub effort_key: &'static str,
    /// Control ids under which this provider's own catalog advertises effort.
    /// Empty when the provider is not known to use a particular one.
    pub catalog_effort_keys: &'static [&'static str],
    /// The provider's own small model for background text chores.
    pub quick_model: Option<&'static str>,
    /// Whether one-shot text jobs (titles, branch names, commit messages) run.
    pub quick_text: bool,
    /// Catalog ids tried in order for a Mono heartbeat's triage.
    pub triage_models: &'static [&'static str],
    /// Project- and home-relative directory holding this provider's skills.
    pub skills_dir: Option<&'static str>,
    /// Where the harness update checker finds the latest version.
    pub update_feed: Option<UpdateFeed>,
    /// Arguments of the CLI's own updater.
    pub update_args: Option<&'static [&'static str]>,
    /// Whether accounts are managed for this provider.
    pub accounts: bool,
    /// Whether more than the default account can be kept, each in its own directory.
    pub profiles: bool,
    pub sign_in: Option<&'static [&'static str]>,
    pub sign_out: Option<&'static [&'static str]>,
    /// Whether standing instructions can be passed outside the user message.
    pub system_instructions: bool,
    /// Whether `/btw` side questions can be answered by this provider.
    pub side_threads: bool,
    /// Whether the provider parses a leading slash command and its arguments
    /// itself, so local skill and mention expansion must not run ahead of it.
    pub own_slash_commands: bool,
    /// Whether files can be attached to a message.
    pub attachments: bool,
    /// Whether the user can choose between the app's access modes.
    pub access_modes: bool,
    /// What the effort control is called in menus.
    pub effort_noun: &'static str,
    pub visual_tools: VisualTools,
    /// Further names the CLI shows as a terminal's foreground program.
    pub cli_aliases: &'static [&'static str],
    /// Whether the account's rate limits can be reset from the app.
    pub usage_resets: bool,
    /// Catalog controls the app handles itself, never shown as model settings.
    pub hidden_controls: &'static [&'static str],
}

const BASE: Facts = Facts {
    id: "",
    label: "",
    binary: "",
    wire: Wire::None,
    install_dirs: &[],
    install_name: "",
    install_command: None,
    effort_key: "effort",
    catalog_effort_keys: &[],
    quick_model: None,
    quick_text: false,
    triage_models: &[],
    skills_dir: None,
    update_feed: None,
    update_args: None,
    accounts: false,
    profiles: false,
    sign_in: None,
    sign_out: None,
    system_instructions: false,
    side_threads: true,
    own_slash_commands: false,
    attachments: true,
    access_modes: true,
    effort_noun: "Effort",
    visual_tools: VisualTools::Native,
    cli_aliases: &[],
    usage_resets: false,
    hidden_controls: &[],
};

const CODEX: Facts = Facts {
    id: "codex",
    label: "Codex",
    binary: "codex",
    wire: Wire::Codex,
    install_name: "Codex CLI",
    effort_key: "reasoningEffort",
    catalog_effort_keys: &["reasoningEffort"],
    quick_model: Some("gpt-5.6-luna"),
    quick_text: true,
    triage_models: &["gpt-6-luna", "gpt-5.6-luna"],
    skills_dir: Some(".codex/skills"),
    update_feed: Some(UpdateFeed::Npm("@openai/codex")),
    update_args: Some(&["update"]),
    accounts: true,
    profiles: true,
    sign_in: Some(&["login"]),
    sign_out: Some(&["logout"]),
    system_instructions: true,
    effort_noun: "Reasoning",
    usage_resets: true,
    ..BASE
};
const CLAUDE: Facts = Facts {
    id: "claude",
    label: "Claude Code",
    binary: "claude",
    wire: Wire::Claude,
    install_name: "Claude Code CLI",
    catalog_effort_keys: &["effort"],
    quick_model: Some("claude-haiku-4-5"),
    quick_text: true,
    triage_models: &["haiku", "claude-haiku-5-5"],
    skills_dir: Some(".claude/skills"),
    update_feed: Some(UpdateFeed::Npm("@anthropic-ai/claude-code")),
    update_args: Some(&["update"]),
    accounts: true,
    profiles: true,
    sign_in: Some(&["auth", "login"]),
    sign_out: Some(&["auth", "logout"]),
    system_instructions: true,
    ..BASE
};
const CURSOR: Facts = Facts {
    id: "cursor",
    label: "Cursor",
    binary: "cursor-agent",
    wire: Wire::Acp,
    install_name: "Cursor CLI",
    catalog_effort_keys: &["reasoning", "reasoning_effort"],
    quick_text: true,
    triage_models: &["composer-2.5", "default"],
    skills_dir: Some(".cursor/skills"),
    sign_in: Some(&["login"]),
    sign_out: Some(&["logout"]),
    cli_aliases: &["cursor-agent", "agent"],
    ..BASE
};
const GROK: Facts = Facts {
    id: "grok",
    label: "Grok Build",
    binary: "grok",
    wire: Wire::Acp,
    install_dirs: &[".grok/bin"],
    install_name: "Grok Build CLI",
    install_command: Some("curl -fsSL https://x.ai/cli/install.sh | bash"),
    catalog_effort_keys: &["effort"],
    quick_text: true,
    skills_dir: Some(".grok/skills"),
    sign_in: Some(&["login", "--oauth"]),
    visual_tools: VisualTools::NewContextOnly,
    ..BASE
};
const OPENCODE: Facts = Facts {
    id: "opencode",
    label: "OpenCode",
    binary: "opencode",
    wire: Wire::OpenCode,
    install_dirs: &[".opencode/bin"],
    install_name: "OpenCode CLI",
    catalog_effort_keys: &["variant"],
    quick_text: true,
    skills_dir: Some(".opencode/skills"),
    update_feed: Some(UpdateFeed::Npm("opencode-ai")),
    update_args: Some(&["upgrade"]),
    visual_tools: VisualTools::Missing,
    hidden_controls: &["agent"],
    ..BASE
};
const ANTIGRAVITY: Facts = Facts {
    id: "antigravity",
    label: "Antigravity",
    #[cfg(windows)]
    binary: "agy_acp_server.exe",
    #[cfg(not(windows))]
    binary: "agy_acp_server.par",
    wire: Wire::Acp,
    install_dirs: &[".local/share/agy-acp", ".gemini/bin"],
    install_name: "Antigravity CLI (agy acp) or standalone ACP server",
    catalog_effort_keys: &["effort", "thought_level", "thinking_level"],
    update_feed: Some(UpdateFeed::AntigravityManifest),
    update_args: Some(&["update"]),
    side_threads: false,
    cli_aliases: &["agy"],
    ..BASE
};
const PI: Facts = Facts {
    id: "pi",
    label: "Pi",
    binary: "pi",
    wire: Wire::Pi,
    install_name: "Pi CLI",
    install_command: Some("npm i -g @earendil-works/pi-coding-agent"),
    catalog_effort_keys: &["thinking"],
    quick_text: true,
    triage_models: &["openai-codex/gpt-6-luna", "openai-codex/gpt-5.6-luna"],
    skills_dir: Some(".pi/skills"),
    update_feed: Some(UpdateFeed::Npm("@earendil-works/pi-coding-agent")),
    update_args: Some(&["update", "--self"]),
    access_modes: false,
    visual_tools: VisualTools::Missing,
    cli_aliases: &["pi-coding-agent"],
    ..BASE
};
const OMP: Facts = Facts {
    id: "omp",
    label: "omp",
    binary: "omp",
    wire: Wire::Pi,
    install_name: "omp CLI",
    install_command: Some("curl -fsSL https://omp.sh/install | sh"),
    catalog_effort_keys: &["thinking"],
    quick_text: true,
    triage_models: PI.triage_models,
    skills_dir: Some(".omp/skills"),
    own_slash_commands: true,
    access_modes: false,
    visual_tools: VisualTools::Missing,
    ..BASE
};
const FX: Facts = Facts {
    id: "fx",
    label: "fx",
    binary: "fx",
    wire: Wire::Acp,
    install_dirs: &[".fx/bin"],
    install_name: "fx CLI",
    install_command: Some("curl -fsSL https://fx.sh/setup.sh | bash"),
    catalog_effort_keys: &["effort"],
    triage_models: &["anthropic/claude-haiku-5.5", "openai/gpt-5.4-mini"],
    skills_dir: Some(".fx/skills"),
    sign_in: Some(&["login", "vercel"]),
    side_threads: false,
    attachments: false,
    access_modes: false,
    visual_tools: VisualTools::NewContextOnly,
    ..BASE
};
const HERMES: Facts = Facts {
    id: "hermes",
    label: "Hermes Agent",
    binary: "hermes",
    wire: Wire::Acp,
    install_dirs: &[
        ".hermes/hermes-agent/venv/bin",
        ".hermes/hermes-agent/.venv/bin",
    ],
    install_name: "Hermes Agent CLI",
    install_command: Some("Install from hermes-agent.nousresearch.com, then run hermes model"),
    triage_models: &[
        "anthropic:claude-haiku-5-5",
        "openrouter:anthropic/claude-haiku-5.5",
    ],
    skills_dir: Some(".hermes/skills"),
    side_threads: false,
    ..BASE
};
const DEVIN: Facts = Facts {
    id: "devin",
    label: "Devin",
    binary: "devin",
    wire: Wire::Acp,
    install_name: "Devin CLI",
    #[cfg(windows)]
    install_command: Some("irm https://static.devin.ai/cli/setup.ps1 | iex"),
    #[cfg(not(windows))]
    install_command: Some("curl -fsSL https://cli.devin.ai/install.sh | bash"),
    catalog_effort_keys: &["effort"],
    accounts: true,
    sign_in: Some(&["auth", "login"]),
    sign_out: Some(&["auth", "logout"]),
    own_slash_commands: true,
    ..BASE
};
const UNKNOWN: Facts = Facts {
    id: "unknown",
    label: "Unknown provider",
    install_name: "Unknown provider",
    side_threads: false,
    attachments: false,
    access_modes: false,
    ..BASE
};

impl Kind {
    /// The providers this build can run, in picker order.
    pub const ALL: [Self; 11] = [
        Self::Claude,
        Self::Antigravity,
        Self::Codex,
        Self::Cursor,
        Self::Grok,
        Self::OpenCode,
        Self::Pi,
        Self::Omp,
        Self::Fx,
        Self::Hermes,
        Self::Devin,
    ];
    pub const fn facts(self) -> &'static Facts {
        match self {
            Self::Codex => &CODEX,
            Self::Claude => &CLAUDE,
            Self::Cursor => &CURSOR,
            Self::Grok => &GROK,
            Self::OpenCode => &OPENCODE,
            Self::Antigravity => &ANTIGRAVITY,
            Self::Pi => &PI,
            Self::Omp => &OMP,
            Self::Fx => &FX,
            Self::Hermes => &HERMES,
            Self::Devin => &DEVIN,
            Self::Unknown => &UNKNOWN,
        }
    }
    pub fn id(self) -> &'static str {
        self.facts().id
    }
    pub fn label(self) -> &'static str {
        self.facts().label
    }
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.id() == id)
    }
    /// A stored id this build does not know reads as `Unknown`, never as
    /// another provider.
    pub fn from_id(id: &str) -> Self {
        Self::parse(id).unwrap_or(Self::Unknown)
    }
    /// The provider a terminal's foreground program is, by its CLI name.
    pub fn from_cli(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.id() == name || kind.facts().cli_aliases.contains(&name))
    }
    /// Approval modes this provider honors, in picker order. Read-only sits
    /// outside them. Pi, omp and fx have no approval levels.
    pub fn access_modes(self) -> &'static [crate::agent::AccessMode] {
        use crate::agent::AccessMode::*;
        const WITH_AUTO: &[crate::agent::AccessMode] =
            &[Supervised, AutoAcceptEdits, Auto, FullAccess];
        const WITHOUT_AUTO: &[crate::agent::AccessMode] =
            &[Supervised, AutoAcceptEdits, FullAccess];
        match self {
            Self::Claude | Self::Codex | Self::Devin | Self::Grok => WITH_AUTO,
            Self::Cursor | Self::OpenCode | Self::Antigravity | Self::Hermes => WITHOUT_AUTO,
            Self::Pi | Self::Omp | Self::Fx | Self::Unknown => &[],
        }
    }
    /// The access mode a turn runs with. Saved choices stay untouched; when
    /// this provider does not offer `access`, step down to the closest offered
    /// mode before it (Full access -> Auto -> Auto-accept edits -> Supervised).
    /// Read-only always applies.
    pub fn supported_access(self, access: crate::agent::AccessMode) -> crate::agent::AccessMode {
        use crate::agent::AccessMode::*;
        if access == ReadOnly {
            return ReadOnly;
        }
        const ORDER: &[crate::agent::AccessMode] = &[Supervised, AutoAcceptEdits, Auto, FullAccess];
        let offered = self.access_modes();
        ORDER
            .iter()
            .rev()
            .skip_while(|mode| **mode != access)
            .find(|mode| offered.contains(mode))
            .copied()
            .unwrap_or(Supervised)
    }
    /// The access mode's hint for this provider, which differs where the
    /// provider decides for itself what to confirm.
    pub fn access_hint(self, mode: crate::agent::AccessMode) -> &'static str {
        use crate::agent::AccessMode;
        match (self, mode) {
            (Self::Cursor, AccessMode::Supervised) => {
                "Confirm commands using Cursor's permission policy; Cursor may accept edits automatically."
            }
            (Self::Pi | Self::Omp, mode) if mode != AccessMode::ReadOnly => {
                "Tool confirmations follow this provider's configured extensions."
            }
            (_, mode) => mode.hint(),
        }
    }
    pub fn binary_name(self) -> &'static str {
        self.facts().binary
    }
    pub(super) fn install_dirs(self) -> &'static [&'static str] {
        self.facts().install_dirs
    }
    pub fn wire(self) -> Wire {
        self.facts().wire
    }
    pub fn is_acp(self) -> bool {
        self.wire() == Wire::Acp
    }
    pub fn is_pi(self) -> bool {
        self.wire() == Wire::Pi
    }
    /// Leading `/command` token that this provider's RPC cannot execute directly.
    /// For Pi, only `/skill:...` passes through raw `prompt` RPC (local skills
    /// are expanded before reaching the transport); paths like `/tmp/file.rs`
    /// contain `/` or `.` and return `None`.
    pub fn unsupported_slash_command(self, text: &str) -> Option<&str> {
        if self != Self::Pi {
            return None;
        }
        let rest = text.trim_start().strip_prefix('/')?;
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let name = &rest[..end];
        if name.is_empty()
            || name.contains(['/', '.', '\\', '@'])
            || !name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        {
            return None;
        }
        if name.len() >= 6 && name[..6].eq_ignore_ascii_case("skill:") {
            return None;
        }
        Some(name)
    }
    /// Built-in interactive TUI slash commands that have no RPC equivalent in
    /// this provider (e.g. Pi's `/reload`, `/clear`, `/theme`, `/settings`).
    pub fn is_tui_only_slash_command(self, name: &str) -> bool {
        if self != Self::Pi {
            return false;
        }
        const PI_TUI_COMMANDS: &[&str] = &[
            "reload",
            "clear",
            "new",
            "resume",
            "export",
            "copy",
            "settings",
            "theme",
            "hotkeys",
            "help",
            "login",
            "logout",
            "quit",
            "exit",
            "session",
            "tree",
            "fork",
            "clone",
            "name",
            "scoped-models",
            "thinking",
            "changelog",
            "share",
            "debug",
        ];
        PI_TUI_COMMANDS
            .iter()
            .any(|cmd| cmd.eq_ignore_ascii_case(name))
    }
    /// The "not found" copy. Only the binary's existence is checked, so the
    /// hint never mentions signing in.
    pub fn unavailable_hint(self) -> String {
        if self == Self::Unknown {
            return "This session uses a provider this version of MonoCode does not know. Update MonoCode to continue it.".into();
        }
        let name = self.facts().install_name;
        match self.facts().install_command {
            Some(install) => format!(
                "{name} not found (`{install}`). Install it, or restart MonoCode if it is already installed."
            ),
            None => format!(
                "{name} not found. Install it, or restart MonoCode if it is already installed."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_kind_parses_from_its_own_id() {
        for kind in Kind::ALL {
            assert_eq!(Kind::parse(kind.id()), Some(kind));
        }
        assert_eq!(Kind::parse("unknown"), None);
        assert_eq!(Kind::Cursor.binary_name(), "cursor-agent");
    }
    #[test]
    fn every_kind_has_a_complete_and_distinct_row() {
        let mut ids = std::collections::HashSet::new();
        for kind in Kind::ALL {
            let facts = kind.facts();
            assert!(ids.insert(facts.id), "duplicate id {}", facts.id);
            assert!(!facts.label.is_empty(), "{} has no label", facts.id);
            assert!(!facts.binary.is_empty(), "{} has no binary", facts.id);
            assert!(!facts.install_name.is_empty(), "{} has no name", facts.id);
            assert!(
                !facts.effort_key.is_empty(),
                "{} has no effort key",
                facts.id
            );
            assert_ne!(facts.wire, Wire::None, "{} has no transport", facts.id);
            assert_eq!(
                facts.update_feed.is_some(),
                facts.update_args.is_some(),
                "{} needs both an update feed and an updater",
                facts.id
            );
            assert!(!facts.profiles || facts.accounts, "{} profiles", facts.id);
            assert!(
                facts.sign_out.is_none() || facts.sign_in.is_some(),
                "{} signs out without signing in",
                facts.id
            );
        }
        assert_eq!(ids.len(), Kind::ALL.len());
    }
    #[test]
    fn capability_rows_keep_the_known_exceptions() {
        let without = |has: fn(&Facts) -> bool| {
            Kind::ALL
                .into_iter()
                .filter(|kind| !has(kind.facts()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            without(|f| f.side_threads),
            [Kind::Antigravity, Kind::Fx, Kind::Hermes]
        );
        assert_eq!(without(|f| f.attachments), [Kind::Fx]);
        assert_eq!(without(|f| f.access_modes), [Kind::Pi, Kind::Omp, Kind::Fx]);
        let own: Vec<_> = Kind::ALL
            .into_iter()
            .filter(|kind| kind.facts().own_slash_commands)
            .collect();
        assert_eq!(own, [Kind::Omp, Kind::Devin]);
        for kind in Kind::ALL {
            let noun = if kind == Kind::Codex {
                "Reasoning"
            } else {
                "Effort"
            };
            assert_eq!(kind.facts().effort_noun, noun, "{}", kind.id());
        }
        let visuals = |tools| {
            Kind::ALL
                .into_iter()
                .filter(|kind| kind.facts().visual_tools == tools)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            visuals(VisualTools::Missing),
            [Kind::OpenCode, Kind::Pi, Kind::Omp]
        );
        assert_eq!(visuals(VisualTools::NewContextOnly), [Kind::Grok, Kind::Fx]);
    }
    #[test]
    fn terminal_programs_resolve_to_their_provider() {
        assert_eq!(Kind::from_cli("claude"), Some(Kind::Claude));
        assert_eq!(Kind::from_cli("cursor-agent"), Some(Kind::Cursor));
        assert_eq!(Kind::from_cli("agent"), Some(Kind::Cursor));
        assert_eq!(Kind::from_cli("pi-coding-agent"), Some(Kind::Pi));
        assert_eq!(Kind::from_cli("unknown"), None);
        assert_eq!(Kind::from_cli("vim"), None);
        for kind in Kind::ALL {
            assert_eq!(Kind::from_cli(kind.id()), Some(kind));
        }
    }
    #[test]
    fn opencode_is_its_own_transport_not_acp() {
        assert_eq!(Kind::OpenCode.wire(), Wire::OpenCode);
        assert!(!Kind::OpenCode.is_acp());
        let acp: Vec<_> = Kind::ALL.into_iter().filter(|kind| kind.is_acp()).collect();
        assert_eq!(
            acp,
            [
                Kind::Antigravity,
                Kind::Cursor,
                Kind::Grok,
                Kind::Fx,
                Kind::Hermes,
                Kind::Devin
            ]
        );
    }
    #[test]
    fn an_unknown_id_is_never_another_provider() {
        assert_eq!(Kind::from_id("codex"), Kind::Codex);
        for id in ["", "newer-provider", "Codex", "unknown"] {
            assert_eq!(Kind::from_id(id), Kind::Unknown, "{id:?}");
        }
        assert!(!Kind::ALL.contains(&Kind::Unknown));
        let facts = Kind::Unknown.facts();
        assert_eq!(facts.wire, Wire::None);
        assert!(facts.binary.is_empty());
        assert!(!facts.quick_text && !facts.accounts && facts.sign_in.is_none());
        assert_eq!(crate::provider::resolve(Kind::Unknown), None);
        assert!(crate::mono::heartbeat::model("newer-provider", None, &[]).is_none());
        assert!(Kind::Unknown.unavailable_hint().contains("does not know"));
    }
    #[test]
    fn unavailable_hint_names_the_install_command_when_there_is_one() {
        assert_eq!(
            Kind::Antigravity.unavailable_hint(),
            "Antigravity CLI (agy acp) or standalone ACP server not found. Install it, or restart MonoCode if it is already installed."
        );
        assert_eq!(
            Kind::Pi.unavailable_hint(),
            "Pi CLI not found (`npm i -g @earendil-works/pi-coding-agent`). Install it, or restart MonoCode if it is already installed."
        );
        assert_eq!(
            Kind::Codex.unavailable_hint(),
            "Codex CLI not found. Install it, or restart MonoCode if it is already installed."
        );
    }

    #[test]
    fn access_modes_hide_auto_where_the_provider_does_not_support_it() {
        use crate::agent::AccessMode::*;
        for kind in [Kind::Claude, Kind::Codex, Kind::Devin, Kind::Grok] {
            assert_eq!(
                kind.access_modes(),
                [Supervised, AutoAcceptEdits, Auto, FullAccess],
                "{kind:?} should offer Auto"
            );
        }
        for kind in [
            Kind::Cursor,
            Kind::OpenCode,
            Kind::Antigravity,
            Kind::Hermes,
        ] {
            assert_eq!(
                kind.access_modes(),
                [Supervised, AutoAcceptEdits, FullAccess],
                "{kind:?} must hide Auto"
            );
        }
        for kind in [Kind::Pi, Kind::Omp, Kind::Fx, Kind::Unknown] {
            assert!(
                kind.access_modes().is_empty(),
                "{kind:?} has no approval modes"
            );
        }
    }

    #[test]
    fn unsupported_access_steps_down_to_the_closest_offered_mode() {
        use crate::agent::AccessMode::*;
        for kind in [
            Kind::Cursor,
            Kind::OpenCode,
            Kind::Antigravity,
            Kind::Hermes,
        ] {
            assert_eq!(kind.supported_access(Auto), AutoAcceptEdits, "{kind:?}");
            assert_eq!(kind.supported_access(FullAccess), FullAccess, "{kind:?}");
            assert_eq!(kind.supported_access(ReadOnly), ReadOnly, "{kind:?}");
        }
        for kind in [Kind::Pi, Kind::Omp, Kind::Fx] {
            assert_eq!(kind.supported_access(FullAccess), Supervised, "{kind:?}");
            assert_eq!(kind.supported_access(Auto), Supervised, "{kind:?}");
            assert_eq!(kind.supported_access(ReadOnly), ReadOnly, "{kind:?}");
        }
        for kind in [Kind::Claude, Kind::Codex, Kind::Devin, Kind::Grok] {
            assert_eq!(kind.supported_access(Auto), Auto, "{kind:?}");
        }
    }

    #[test]
    fn pi_identifies_unsupported_and_tui_only_slash_commands_without_catching_paths_or_skills() {
        assert_eq!(
            Kind::Pi.unsupported_slash_command("/reload"),
            Some("reload")
        );
        assert_eq!(
            Kind::Pi.unsupported_slash_command("  /model opus"),
            Some("model")
        );
        assert_eq!(Kind::Pi.unsupported_slash_command("/skill:review"), None);
        assert_eq!(Kind::Pi.unsupported_slash_command("/SKILL:Review"), None);
        assert_eq!(Kind::Pi.unsupported_slash_command("/tmp/foo.rs"), None);
        assert_eq!(Kind::Pi.unsupported_slash_command("/etc/hosts"), None);
        assert_eq!(Kind::Pi.unsupported_slash_command("hello /reload"), None);
        assert_eq!(Kind::Omp.unsupported_slash_command("/reload"), None);
        assert_eq!(Kind::Claude.unsupported_slash_command("/reload"), None);
        assert!(Kind::Pi.is_tui_only_slash_command("reload"));
        assert!(Kind::Pi.is_tui_only_slash_command("RELOAD"));
        assert!(!Kind::Pi.is_tui_only_slash_command("my-custom-skill"));
        assert!(!Kind::Omp.is_tui_only_slash_command("reload"));
    }
}
