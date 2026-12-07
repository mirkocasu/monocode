//! The slash/@ layer lives beside Input, so typing never rebuilds the transcript
//! or shell. Its popover keeps native text/IME focus in the composer.
use crate::ui::AnchorSlot;
use crate::ui::icon;
use crate::{
    input,
    popover::{Anchor, Side, popover},
    search::SearchGate,
    session_work::GitAction,
    theme::*,
};
use gpui::{
    App, Context, Entity, EventEmitter, Focusable, KeyBinding, MouseButton, Role, SharedString,
    Subscription, Window, actions, div, prelude::*, px,
};
use monocode_core::util::paths::is_remote_path;
use monocode_core::{
    composer::{self, Token, Trigger},
    files::ProjectIndex,
    inbox::Item,
    search,
    skills::DiscoveredSkill,
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

actions!(completion, [Accept, Dismiss]);
pub(crate) fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", Accept, Some("Completion")),
        KeyBinding::new("escape", Dismiss, Some("Completion")),
    ]);
}
pub(crate) struct ModePicked(pub Builtin);
#[derive(Clone)]
struct Choice {
    label: String,
    detail: String,
    insertion: String,
    builtin: Option<Builtin>,
    mode: Option<Builtin>,
    file: bool,
    server: Option<monocode_core::mcp::McpConnection>,
    item: Option<Item>,
}
/// How a built-in command's row icon looks.
#[derive(Clone, Copy)]
enum Glyph {
    /// A composer mode draws its own icon and tint.
    Mode(input::Command),
    /// An icon tinted per theme: dark, then light.
    Tinted(&'static str, u32, u32),
    Git(GitAction, u32, u32),
    Accent(&'static str),
    Plain,
}

/// The composer's own slash commands.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Builtin {
    Draft,
    Orchestrator,
    Operator,
    Plan,
    Btw,
    Compact,
    AddToFolder,
    Mcp,
    Stage,
    Commit,
    Visualize,
    Pr,
    Model,
}

impl Builtin {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Orchestrator => "orchestrator",
            Self::Operator => "operator",
            Self::Plan => "plan",
            Self::Btw => "btw",
            Self::Compact => "compact",
            Self::AddToFolder => "add-to-folder",
            Self::Mcp => "mcp",
            Self::Stage => "stage",
            Self::Commit => "commit",
            Self::Visualize => "visualize",
            Self::Pr => "pr",
            Self::Model => "model",
        }
    }

    /// What follows the command when `text` starts with it.
    pub(crate) fn consume(self, text: &str) -> Option<&str> {
        monocode_core::composer::consume_command(text, self.name())
    }

    /// Whether `text` is the command alone.
    pub(crate) fn is_typed(self, text: &str) -> bool {
        text.eq_ignore_ascii_case(&format!("/{}", self.name()))
    }

    /// The composer mode picking this command turns on.
    pub(crate) fn mode(self) -> Option<input::Command> {
        match self {
            Self::Draft => Some(input::Command::Draft),
            Self::Orchestrator => Some(input::Command::Orchestrator),
            Self::Operator => Some(input::Command::Operator),
            Self::Plan => Some(input::Command::Plan),
            _ => None,
        }
    }
}

/// How one built-in appears in the slash menu.
struct Entry {
    id: Builtin,
    label: &'static str,
    detail: &'static str,
    /// Picking it emits [`ModePicked`] rather than only inserting `/name`.
    mode: bool,
    /// Typed out, it is highlighted as a command.
    known: bool,
    /// A skill of the same name stays out of the menu.
    reserved: bool,
    /// A project command of the same name replaces it.
    yields: bool,
    glyph: Glyph,
}

const fn entry(id: Builtin, label: &'static str, detail: &'static str) -> Entry {
    Entry {
        id,
        label,
        detail,
        mode: false,
        known: true,
        reserved: true,
        yields: false,
        glyph: Glyph::Plain,
    }
}

/// In the bare slash menu's order.
const BUILTINS: &[Entry] = &[
    Entry {
        mode: true,
        known: false,
        glyph: Glyph::Mode(input::Command::Draft),
        ..entry(
            Builtin::Draft,
            "Draft",
            "Save this message without starting the agent",
        )
    },
    Entry {
        mode: true,
        glyph: Glyph::Mode(input::Command::Orchestrator),
        ..entry(
            Builtin::Orchestrator,
            "Orchestrator",
            "Plan and coordinate agent work",
        )
    },
    Entry {
        mode: true,
        glyph: Glyph::Mode(input::Command::Operator),
        ..entry(
            Builtin::Operator,
            "Operator",
            "Give this thread access to MonoCode",
        )
    },
    Entry {
        mode: true,
        glyph: Glyph::Mode(input::Command::Plan),
        ..entry(Builtin::Plan, "Plan mode", "Review a plan before building")
    },
    Entry {
        glyph: Glyph::Tinted("command-btw", 0x99f6e4, 0x0f766e),
        ..entry(
            Builtin::Btw,
            "Side question",
            "Ask a read-only side question about the current turn",
        )
    },
    Entry {
        glyph: Glyph::Tinted("command-compact", 0xc4b5fd, 0x6d28d9),
        ..entry(
            Builtin::Compact,
            "Compact context",
            "Summarize older conversation context to free space",
        )
    },
    Entry {
        mode: true,
        known: false,
        ..entry(
            Builtin::AddToFolder,
            "Add to folder",
            "Place this session in an existing or new sidebar folder",
        )
    },
    Entry {
        mode: true,
        ..entry(
            Builtin::Mcp,
            "MCP server",
            "Find an MCP server for this message",
        )
    },
    Entry {
        reserved: false,
        yields: true,
        glyph: Glyph::Git(GitAction::Stage, 0xbbf7d0, 0x15803d),
        ..entry(Builtin::Stage, "Stage", "Stage only this session's changes")
    },
    Entry {
        reserved: false,
        yields: true,
        glyph: Glyph::Git(GitAction::Commit, 0xfed7aa, 0xc2410c),
        ..entry(
            Builtin::Commit,
            "Commit",
            "Stage and commit this session's changes",
        )
    },
    Entry {
        reserved: false,
        glyph: Glyph::Accent("command-visualize"),
        ..entry(
            Builtin::Visualize,
            "Visualize",
            "Create an inline visual of this topic or a specific request",
        )
    },
    Entry {
        reserved: false,
        yields: true,
        ..entry(
            Builtin::Pr,
            "Open pull request",
            "Push this branch and open a GitHub pull request",
        )
    },
    Entry {
        mode: true,
        reserved: false,
        yields: true,
        ..entry(Builtin::Model, "Model", "Switch provider or model")
    },
];

/// The built-ins typed out in full, as composer tokens.
fn known_builtins() -> impl Iterator<Item = String> {
    BUILTINS
        .iter()
        .filter(|builtin| builtin.known)
        .map(|builtin| format!("/{}", builtin.id.name()))
}

/// Skill names the menu leaves out: built-ins and the app's own name.
fn reserved_name(name: &str) -> bool {
    matches!(name, "mono" | "monocode")
        || BUILTINS
            .iter()
            .any(|builtin| builtin.reserved && builtin.id.name() == name)
}

impl Choice {
    fn icon(&self) -> (&'static str, gpui::Hsla) {
        let glyph = BUILTINS
            .iter()
            .find(|builtin| Some(builtin.id) == self.builtin)
            .map_or(Glyph::Plain, |builtin| builtin.glyph);
        let (path, dark, light) = match glyph {
            Glyph::Mode(command) => return (command.icon(), command.color()),
            Glyph::Tinted(path, dark, light) => (path, dark, light),
            Glyph::Git(action, dark, light) => (action.icon(), dark, light),
            Glyph::Accent(path) => return (path, accent_color()),
            Glyph::Plain => {
                return (
                    if self.insertion.starts_with("@note/") {
                        "note"
                    } else {
                        "sparkles"
                    },
                    accent_color(),
                );
            }
        };
        let dark_theme = content(1.).l > 0.5;
        let mut color: gpui::Hsla = gpui::rgb(if dark_theme { dark } else { light }).into();
        if dark_theme {
            color.a = 0.9;
        }
        (path, color)
    }
}
pub(crate) struct Completion {
    input: Entity<input::Input>,
    store: Option<crate::store::Database>,
    notes: Vec<monocode_core::notes::Note>,
    cwd: String,
    token: Option<Token>,
    dismissed: Option<Token>,
    skills: Vec<DiscoveredSkill>,
    provider: monocode_core::provider::Kind,
    native_commands: Vec<monocode_core::provider::NativeCommand>,
    native_loading: bool,
    native_revision: usize,
    mcp: Vec<monocode_core::mcp::McpConnection>,
    selected_mcp: Vec<(String, monocode_core::mcp::McpConnection)>,
    items: Arc<Vec<Item>>,
    selected_items: Vec<(String, Item)>,
    items_loading: bool,
    mcp_open: bool,
    disabled_paths: Vec<String>,
    known: std::collections::HashSet<String>,
    index: Option<Arc<ProjectIndex>>,
    highlighted_revision: Option<u64>,
    choices: Vec<Choice>,
    active: usize,
    scroll: gpui::ScrollHandle,
    loading: bool,
    loaded: Option<Instant>,
    error: Option<String>,
    generation: usize,
    load_gate: SearchGate,
    rank_gate: SearchGate,
    #[cfg(test)]
    highlight_runs: usize,
    anchor: AnchorSlot,
    composer_anchor: AnchorSlot,
    container_anchor: AnchorSlot,
    inline_field: bool,
    _observe: Subscription,
    _catalog: Subscription,
}
impl EventEmitter<ModePicked> for Completion {}
/// Rows the slash menu builds; typing narrows the rest into view.
const MAX_COMMAND_CHOICES: usize = 60;
impl Completion {
    pub(crate) fn new(input: Entity<input::Input>, cwd: String, cx: &mut Context<Self>) -> Self {
        input.update(cx, |input, cx| input.enable_inline_commands(cx));
        // The caret moves the token as much as typing does; focus,
        // placeholder and layout notifies change neither.
        let mut seen = None;
        let observe = cx.observe(&input, move |this, input, cx| {
            let input = input.read(cx);
            let caret = (
                input.text_revision(),
                input.selection_range(),
                input.is_composing(),
                input.shell_mode(),
            );
            if seen.as_ref() != Some(&caret) {
                seen = Some(caret);
                this.sync(cx);
            }
        });
        let catalog = cx.observe_global::<crate::inbox::Catalog>(|this, cx| {
            this.items = cx.global::<crate::inbox::Catalog>().items.clone();
            if this
                .token
                .as_ref()
                .is_some_and(|token| token.trigger == Trigger::WorkItem)
            {
                this.rank(cx);
                cx.notify();
            }
        });
        let items = cx
            .try_global::<crate::inbox::Catalog>()
            .map(|catalog| catalog.items.clone())
            .unwrap_or_default();
        let index = monocode_core::files::cached_project_index(&cwd);
        Self {
            input,
            store: None,
            notes: Vec::new(),
            cwd,
            token: None,
            dismissed: None,
            skills: Vec::new(),
            provider: monocode_core::provider::Kind::Codex,
            native_commands: Vec::new(),
            native_loading: false,
            native_revision: 0,
            mcp: Vec::new(),
            selected_mcp: Vec::new(),
            items,
            selected_items: Vec::new(),
            items_loading: false,
            mcp_open: false,
            disabled_paths: Vec::new(),
            known: known_builtins().collect(),
            index,
            highlighted_revision: None,
            choices: Vec::new(),
            active: 0,
            scroll: gpui::ScrollHandle::new(),
            loading: false,
            loaded: None,
            error: None,
            generation: 0,
            load_gate: SearchGate::default(),
            rank_gate: SearchGate::default(),
            #[cfg(test)]
            highlight_runs: 0,
            anchor: AnchorSlot::default(),
            composer_anchor: AnchorSlot::default(),
            container_anchor: AnchorSlot::default(),
            inline_field: false,
            _observe: observe,
            _catalog: catalog,
        }
    }
    pub(crate) fn with_store(mut self, store: crate::store::Database) -> Self {
        self.store = Some(store);
        self
    }
    /// Growing document fields anchor suggestions beside the visible caret.
    pub(crate) fn inline_field(mut self) -> Self {
        self.inline_field = true;
        self
    }
    /// Keep composer suggestions inside the conversation, below its tabs.
    pub(crate) fn container_probe(&self) -> impl IntoElement {
        self.container_anchor.layout_probe()
    }
    pub(crate) fn composer_probe(&self) -> impl IntoElement {
        // Include the composer's 1px border instead of measuring its padded
        // text area, so the menu's edges align with the whole input box.
        div()
            .absolute()
            .inset(px(-1.))
            .child(self.composer_anchor.layout_probe())
    }
    #[cfg(test)]
    pub(crate) fn cwd(&self) -> &str {
        &self.cwd
    }
    pub(crate) fn set_cwd(&mut self, cwd: &str, cx: &mut Context<Self>) {
        if self.cwd == cwd {
            return;
        }
        self.load_gate.reset();
        self.rank_gate.reset();
        self.generation += 1;
        self.cwd = cwd.into();
        self.skills.clear();
        self.native_commands.clear();
        self.native_loading = false;
        self.native_revision = self.native_revision.wrapping_add(1);
        self.mcp.clear();
        self.selected_mcp.clear();
        self.mcp_open = false;
        self.selected_items.clear();
        self.index = monocode_core::files::cached_project_index(cwd);
        self.highlighted_revision = None;
        self.notes.clear();
        self.known = known_builtins().collect();
        self.loaded = None;
        self.loading = false;
        self.token = None;
        self.dismissed = None;
        self.sync(cx);
    }
    pub(crate) fn set_provider(&mut self, provider: &str, cx: &mut Context<Self>) {
        let provider = monocode_core::provider::Kind::from_id(provider);
        if self.provider != provider {
            for command in &self.native_commands {
                self.known.remove(&format!("/{}", command.invocation));
            }
            for (token, _) in &self.selected_mcp {
                self.known.remove(token);
            }
            self.provider = provider;
            self.native_commands.clear();
            self.native_loading = false;
            self.native_revision = self.native_revision.wrapping_add(1);
            self.selected_mcp.clear();
            if self.token.is_some() {
                self.load_native(cx);
            }
            self.highlight(cx);
            self.rank(cx);
            cx.notify();
        }
    }
    pub(crate) fn set_native_commands(
        &mut self,
        commands: Vec<monocode_core::provider::NativeCommand>,
        cx: &mut Context<Self>,
    ) {
        self.native_revision = self.native_revision.wrapping_add(1);
        for command in &self.native_commands {
            self.known.remove(&format!("/{}", command.invocation));
        }
        self.native_commands = commands
            .into_iter()
            .filter(|command| command.source == self.provider)
            .collect();
        self.known.extend(
            self.native_commands
                .iter()
                .map(|command| format!("/{}", command.invocation)),
        );
        self.highlight(cx);
        self.rank(cx);
        cx.notify();
    }
    /// A skill or provider command already named `/{name}`, which wins over
    /// MonoCode's own command of the same name.
    pub(crate) fn has_user_command(&self, name: &str) -> bool {
        self.skills
            .iter()
            .map(|skill| skill.name.as_str())
            .chain(self.native_commands.iter().flat_map(|c| {
                std::iter::once(c.invocation.as_str())
                    .chain(std::iter::once(c.name.as_str()))
                    .chain(c.aliases.iter().map(String::as_str))
            }))
            .any(|command| command.trim_start_matches('/').eq_ignore_ascii_case(name))
    }
    pub(crate) fn is_loaded(&self) -> bool {
        self.loaded.is_some()
    }
    pub(crate) fn is_open(&self) -> bool {
        self.showing()
    }
    /// The first picked `#` item `text` still mentions: the one a send links
    /// the thread to.
    pub(crate) fn picked_item(&self, text: &str) -> Option<&Item> {
        let live = composer::live_text(text);
        self.selected_items
            .iter()
            .find(|(token, _)| mentions_token(&live, text, token))
            .map(|(_, item)| item)
    }
    pub(crate) fn open_mcp(&mut self, cx: &mut Context<Self>) {
        let content = &self.input.read(cx).text();
        self.token = composer::token_at(content, content.trim_end().len());
        self.dismissed = None;
        self.mcp_open = true;
        if !self.loading {
            self.load(cx);
        }
        self.rank(cx);
        cx.notify();
    }
    pub(crate) fn prepare_prompt(&self, text: &str) -> String {
        if is_remote_path(&self.cwd) {
            return text.to_owned();
        }
        let text = self.expand_mentions(text);
        let text = monocode_core::provider::native_prompt(self.provider, &text);
        let text = if monocode_core::notes::slugs_in_text(&text).is_empty() {
            text
        } else {
            self.store
                .as_ref()
                .and_then(|store| store.apply_notes_to_turn_cached(&text))
                .unwrap_or(text)
        };
        let live = composer::live_text(&text);
        let servers = self
            .selected_mcp
            .iter()
            .filter(|(token, _)| mentions_token(&live, &text, token))
            .map(|(_, server)| {
                format!(
                    "{} ({})",
                    serde_json::to_string(&server.name).unwrap_or_default(),
                    server.provider
                )
            })
            .collect::<Vec<_>>();
        let items = self
            .selected_items
            .iter()
            .filter(|(token, _)| mentions_token(&live, &text, token))
            .map(|(token, item)| {
                format!(
                    "- {token}: {} {} {}{}: {} ({})",
                    item.provider.label(),
                    if item.kind == "pr" {
                        "pull request"
                    } else {
                        "issue"
                    },
                    item.reference(),
                    if item.repo.is_empty() {
                        String::new()
                    } else {
                        format!(" in {}", item.repo)
                    },
                    item.title,
                    item.url
                )
            })
            .collect::<Vec<_>>();
        let text = if items.is_empty() {
            text
        } else {
            format!(
                "Work items referenced in this message:\n{}\n\n{text}",
                items.join("\n")
            )
        };
        if servers.is_empty() {
            text
        } else {
            composer::with_mcp_context(&servers, &text)
        }
    }
    /// Short `@name` labels back to the project-relative paths the prompt
    /// resolves.
    pub(crate) fn expand_mentions(&self, text: &str) -> String {
        let Some(index) = &self.index else {
            return text.to_owned();
        };
        let shorts = index.short_mentions();
        if shorts.is_empty() {
            return text.to_owned();
        }
        let mut text = text.to_owned();
        for range in composer::highlight_ranges_with(&text, |token| shorts.contains_key(token))
            .into_iter()
            .rev()
        {
            let full = &shorts[&text[range.clone()]];
            text.replace_range(range, full);
        }
        text
    }
    pub(crate) fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.mcp_open = false;
        self.dismissed = self.token.take();
        cx.notify();
    }
    fn sync(&mut self, cx: &mut Context<Self>) {
        // A `!command` is passed to the shell as typed.
        if is_remote_path(&self.cwd) || self.input.read(cx).shell_mode() {
            self.choices.clear();
            self.token = None;
            self.input.update(cx, |input, cx| {
                input.highlight_composer_tokens(Vec::new(), cx)
            });
            return;
        }
        let prefs_disabled = cx
            .try_global::<crate::settings::Preferences>()
            .map(|p| p.disabled_skill_paths.as_slice())
            .unwrap_or(&[]);
        if self.disabled_paths.as_slice() != prefs_disabled {
            self.disabled_paths = prefs_disabled.to_vec();
            self.loaded = None;
            self.token = None;
        }
        let text_rev = self.input.read(cx).text_revision();
        if self.highlighted_revision != Some(text_rev) {
            self.highlight(cx);
        }
        let token = self.input.read(cx).completion_token();
        if token.is_some() && token == self.dismissed {
            return;
        }
        // An empty caret token closes the picker and clears an earlier Escape
        // dismissal, so deleting and retyping the same command can reopen it.
        self.dismissed = None;
        let close_mcp = self.mcp_open
            && token.as_ref().is_none_or(|token| {
                token.trigger != Trigger::Skill || token.query != Builtin::Mcp.name()
            });
        if close_mcp {
            self.mcp_open = false;
        }
        if token == self.token {
            if close_mcp {
                cx.notify();
            }
            return;
        }
        self.token = token;
        self.active = 0;
        if self
            .token
            .as_ref()
            .is_some_and(|token| token.trigger == Trigger::WorkItem)
        {
            self.load_items(cx);
        }
        if self.token.is_some() {
            if let Some(cached) = monocode_core::files::cached_project_index(&self.cwd)
                && self
                    .index
                    .as_ref()
                    .is_none_or(|cur| !Arc::ptr_eq(cur, &cached))
            {
                self.index = Some(cached);
                self.highlight(cx);
            }
            let index_stale = self
                .index
                .as_ref()
                .is_some_and(|idx| !monocode_core::files::is_index_current(&self.cwd, idx));
            if !self.loading
                && (self
                    .loaded
                    .is_none_or(|at| at.elapsed() > Duration::from_secs(30))
                    || index_stale)
            {
                self.load(cx);
            }
        }
        self.rank(cx);
        cx.notify();
    }
    fn load_native(&mut self, cx: &mut Context<Self>) {
        if self.native_loading
            || !matches!(
                self.provider,
                monocode_core::provider::Kind::Pi | monocode_core::provider::Kind::Omp
            )
        {
            return;
        }
        self.native_loading = true;
        let native_revision = self.native_revision;
        let provider = self.provider;
        let cwd = self.cwd.clone();
        let generation = self.generation;
        let cancel = self.load_gate.token();
        let outside = crate::outside::get(cx);
        let work = cx.background_executor().spawn(async move {
            if cancel.load(Ordering::Relaxed) {
                return Err(monocode_core::provider::STOPPED.into());
            }
            let Some(outside) = outside else {
                return Ok(Vec::new());
            };
            outside.commands(provider, std::path::Path::new(&cwd), cancel)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation || this.provider != provider {
                    return;
                }
                this.native_loading = false;
                if this.native_revision != native_revision {
                    return;
                }
                match result {
                    Ok(commands) => this.set_native_commands(commands, cx),
                    Err(error) => {
                        this.error = Some(error);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    /// The Inbox keeps the catalog fresh while it runs. Without one, `#` fetches
    /// this project's rows itself, the same way the Inbox would.
    fn load_items(&mut self, cx: &mut Context<Self>) {
        if let Some(catalog) = cx.try_global::<crate::inbox::Catalog>() {
            self.items = catalog.items.clone();
            if catalog.at.elapsed() < Duration::from_secs(300) {
                return;
            }
        }
        if self.items_loading {
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        let Some(outside) = crate::outside::get(cx) else {
            return;
        };
        self.items_loading = true;
        let cwd = std::path::PathBuf::from(&self.cwd);
        let work = cx.background_executor().spawn(async move {
            let (state, data_dir) = store
                .read(|db| {
                    Ok((
                        monocode_core::inbox::ViewState::load(db),
                        db.data_dir().map(std::path::PathBuf::from),
                    ))
                })
                .ok()?;
            let service = monocode_core::inbox::Service {
                data_dir: data_dir.unwrap_or_else(|| cwd.clone()),
                cwd: cwd.clone(),
            };
            Some(outside.inbox_list(&service, &[cwd], &state).items)
        });
        cx.spawn(async move |this, cx| {
            let items = work.await;
            let _ = this.update(cx, |this, cx| {
                this.items_loading = false;
                // A running Inbox may have published a fuller list meanwhile.
                let fresher = cx
                    .try_global::<crate::inbox::Catalog>()
                    .is_some_and(|catalog| catalog.at.elapsed() < Duration::from_secs(300));
                match items {
                    Some(items) if !fresher => cx.set_global(crate::inbox::Catalog {
                        items: items.into(),
                        at: Instant::now(),
                    }),
                    _ => {
                        this.rank(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    fn load(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        let cancel = self.load_gate.reset();
        self.load_native(cx);
        let cwd = self.cwd.clone();
        let generation = self.generation;
        let disabled = self.disabled_paths.clone();
        let store = self.store.clone();
        let accounts = crate::accounts::mcp_accounts(cx, &cwd);
        let outside = crate::outside::get(cx);
        let work = cx.background_executor().spawn(async move {
            let notes = store
                .and_then(|s| s.read(|s| s.list_notes()).ok())
                .unwrap_or_default();
            let skills = outside
                .as_ref()
                .map(|outside| outside.skills(&cwd, Some(disabled)))
                .unwrap_or_default();
            let index = monocode_core::files::project_index(&cwd, Some(&cancel));
            let mcp = outside
                .and_then(|outside| outside.mcp_discover(&cwd, &accounts).ok())
                .unwrap_or_default();
            (skills, index, notes, mcp)
        });
        cx.spawn(async move |this, cx| {
            let (skills, index, notes, mcp) = work.await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                this.loading = false;
                this.loaded = Some(Instant::now());
                this.skills = skills;
                this.mcp = mcp;
                this.notes = notes;
                match index {
                    Ok(index) => this.index = Some(index),
                    Err(error) => this.error = Some(error),
                }
                this.known = known_builtins()
                    .chain(
                        this.native_commands
                            .iter()
                            .map(|c| format!("/{}", c.invocation)),
                    )
                    .chain(this.selected_mcp.iter().map(|(token, _)| token.clone()))
                    .chain(this.selected_items.iter().map(|(token, _)| token.clone()))
                    .chain(this.skills.iter().map(|s| format!("/{}", s.name)))
                    .chain(this.notes.iter().map(|n| format!("@note/{}", n.slug)))
                    .collect();
                this.highlight(cx);
                this.rank(cx);
                cx.notify();
            });
        })
        .detach();
    }
    fn highlight(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.highlight_runs += 1;
        }
        let rev = self.input.read(cx).text_revision();
        self.highlighted_revision = Some(rev);
        let ranges = composer::highlight_ranges_with(self.input.read(cx).text(), |token| {
            self.known.contains(token)
                || self
                    .index
                    .as_ref()
                    .is_some_and(|index| index.has_mention(token))
        });
        self.input
            .update(cx, |input, cx| input.highlight_composer_tokens(ranges, cx));
    }
    fn rank(&mut self, cx: &mut Context<Self>) {
        self.rank_gate.reset();
        let Some(token) = self.token.clone() else {
            self.choices.clear();
            return;
        };
        if self.mcp_open {
            let mut servers = self.mcp.clone();
            servers.sort_by_key(|server| {
                (
                    server.provider.id() != self.provider.id() || !server.enabled,
                    server.name.to_lowercase(),
                    server.provider,
                )
            });
            self.choices = servers
                .into_iter()
                .map(|server| Choice {
                    label: server.name.clone(),
                    detail: format!(
                        "{} · {} · {}",
                        server.provider,
                        server.scope,
                        if server.provider.id() != self.provider.id() {
                            "Different provider"
                        } else if !server.enabled {
                            "Disabled in provider configuration"
                        } else {
                            "Configured for this provider"
                        }
                    ),
                    insertion: String::new(),
                    builtin: None,
                    mode: None,
                    file: false,
                    server: Some(server),
                    item: None,
                })
                .collect();
        } else if token.trigger == Trigger::WorkItem {
            let fq = search::FuzzyQuery::new(&token.query);
            let here = monocode_core::files::path_key(&self.cwd);
            let mut choices: Vec<_> = self
                .items
                .iter()
                .filter_map(|item| {
                    let reference = item.reference();
                    let score = fq
                        .score(reference.trim_start_matches('#'))
                        .map(|score| score + 1_000)
                        .max(fq.score(&format!(
                            "{} {} {} {}",
                            item.title, item.repo, item.team_name, item.project_name
                        )))?;
                    let boost = if matches!(
                        item.status(),
                        monocode_core::inbox::ItemStatus::Open
                            | monocode_core::inbox::ItemStatus::Draft
                    ) {
                        200
                    } else {
                        0
                    } + if monocode_core::files::path_key(&item.project_path) == here {
                        100
                    } else {
                        0
                    };
                    Some((score + boost, item))
                })
                .collect();
            // Stable, so equal scores keep the most recently updated first.
            choices.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
            self.choices = choices
                .into_iter()
                .take(60)
                .map(|(_, item)| Choice {
                    label: item.title.clone(),
                    detail: [
                        format!(
                            "{} {}",
                            item.provider.label(),
                            if item.kind == "pr" { "PR" } else { "Issue" }
                        ),
                        item.reference(),
                        if item.repo.is_empty() {
                            item.team_name.clone()
                        } else {
                            item.repo.clone()
                        },
                        item.status().label().into(),
                    ]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · "),
                    insertion: String::new(),
                    builtin: None,
                    mode: None,
                    file: false,
                    server: None,
                    item: Some(item.clone()),
                })
                .collect();
        } else if token.trigger == Trigger::Mention {
            let note_query = token
                .query
                .strip_prefix("note/")
                .unwrap_or(&token.query)
                .trim_end_matches('/');
            let note_fq = search::FuzzyQuery::new(note_query);
            let tag_fq = search::FuzzyQuery::new(note_query.trim_start_matches('#'));
            let mut notes: Vec<_> = self
                .notes
                .iter()
                .filter_map(|note| {
                    let title = note_fq.score(&note.title).map(|score| score + 400);
                    let slug = note_fq.score(&note.slug);
                    let tag = note
                        .tags
                        .iter()
                        .filter_map(|tag| tag_fq.score(tag))
                        .max()
                        .map(|score| score + 200);
                    title.or(slug).or(tag).map(|score| (score, note))
                })
                .collect();
            notes.sort_by(|(a_score, a), (b_score, b)| {
                b_score.cmp(a_score).then(b.updated_at.cmp(&a.updated_at))
            });
            let note_choices: Vec<Choice> = notes
                .into_iter()
                .take(8)
                .map(|(_, note)| Choice {
                    label: note.title.clone(),
                    detail: format!("note/{}", note.slug),
                    insertion: format!("@note/{}", note.slug),
                    builtin: None,
                    mode: None,
                    file: false,
                    server: None,
                    item: None,
                })
                .collect();
            if token.query.starts_with("note/") {
                self.choices = note_choices;
            } else if let Some(index) = self.index.clone()
                && !index.is_empty()
            {
                if self
                    .choices
                    .iter()
                    .any(|c| !c.file && !c.insertion.starts_with("@note/"))
                {
                    self.choices.clear();
                }
                let flag = self.rank_gate.reset();
                let check = flag.clone();
                let expected = token.clone();
                let work = cx.background_executor().spawn(async move {
                    search::rank_files(&index, &expected.query, 60, Some(&flag))
                        .into_iter()
                        .map(|file| Choice {
                            label: file.name().to_owned(),
                            detail: file.relative().to_owned(),
                            insertion: index.mention_label(file),
                            builtin: None,
                            mode: None,
                            file: true,
                            server: None,
                            item: None,
                        })
                        .collect::<Vec<_>>()
                });
                cx.spawn(async move |this, cx| {
                    let mut file_choices = work.await;
                    if check.load(Ordering::Acquire) {
                        return;
                    }
                    let _ = this.update(cx, |this, cx| {
                        if this.token.as_ref() != Some(&token) || this.mcp_open {
                            return;
                        }
                        file_choices.extend(note_choices);
                        this.choices = file_choices;
                        this.active = this.active.min(this.choices.len().saturating_sub(1));
                        this.scroll.scroll_to_item(this.active);
                        cx.notify();
                    });
                })
                .detach();
                return;
            } else {
                self.choices = note_choices;
            }
        } else if token.trigger == Trigger::SkillSearch {
            let fq = search::FuzzyQuery::new(&token.query);
            let mut choices = self.skill_choices(&fq);
            choices.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.label.cmp(&y.label)));
            self.choices = choices
                .into_iter()
                .take(MAX_COMMAND_CHOICES)
                .map(|(_, c)| c)
                .collect();
        } else {
            let fq = search::FuzzyQuery::new(&token.query);
            let mut choices = Vec::new();
            for (order, builtin) in BUILTINS.iter().enumerate() {
                let id = builtin.id;
                let name = id.name();
                if builtin.yields && self.has_user_command(name) {
                    continue;
                }
                if id == Builtin::Btw && !crate::conversation::btw_supported(self.provider) {
                    continue;
                }
                if let Some(score) = fq.score(&format!("{name} {}", builtin.label)) {
                    // Only the bare slash menu uses the fixed command order.
                    let priority = if token.query.is_empty() {
                        100 - order as i64
                    } else if name
                        .get(..token.query.len())
                        .is_some_and(|head| head.eq_ignore_ascii_case(&token.query))
                    {
                        150
                    } else {
                        100
                    };
                    choices.push((
                        score + priority,
                        Choice {
                            label: builtin.label.into(),
                            detail: builtin.detail.into(),
                            insertion: format!("/{name}"),
                            builtin: Some(id),
                            mode: builtin.mode.then_some(id),
                            file: false,
                            server: None,
                            item: None,
                        },
                    ));
                }
            }
            for command in &self.native_commands {
                if let Some(score) = fq.score(&format!(
                    "{} {} {}",
                    command.invocation,
                    command.description,
                    command.aliases.join(" ")
                )) {
                    choices.push((
                        score,
                        Choice {
                            label: command.invocation.trim_start_matches('/').into(),
                            detail: {
                                let hint = command.input_hint.clone().unwrap_or_else(|| {
                                    command
                                        .subcommands
                                        .iter()
                                        .map(|subcommand| {
                                            subcommand.usage.as_deref().unwrap_or(&subcommand.name)
                                        })
                                        .collect::<Vec<_>>()
                                        .join(" · ")
                                });
                                [command.description.clone(), hint]
                                    .into_iter()
                                    .filter(|part| !part.is_empty())
                                    .collect::<Vec<_>>()
                                    .join(" · ")
                            },
                            insertion: format!("/{}", command.invocation),
                            builtin: None,
                            mode: None,
                            file: false,
                            server: None,
                            item: None,
                        },
                    ));
                }
            }
            choices.extend(self.skill_choices(&fq));
            choices.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.label.cmp(&y.label)));
            self.choices = choices
                .into_iter()
                .take(MAX_COMMAND_CHOICES)
                .map(|(_, c)| c)
                .collect();
        }
        self.active = self.active.min(self.choices.len().saturating_sub(1));
        self.scroll.scroll_to_item(self.active);
    }
    /// Skills insert their `/name`, so names MonoCode's own commands own are
    /// left out wherever skills are listed.
    fn skill_choices(&self, fq: &search::FuzzyQuery) -> Vec<(i64, Choice)> {
        self.skills
            .iter()
            .filter(|skill| !reserved_name(&skill.name))
            .filter_map(|skill| {
                let score = fq.score(&format!("{} {}", skill.name, skill.description))?;
                Some((
                    score,
                    Choice {
                        label: skill.name.trim_start_matches('/').into(),
                        detail: if skill.description.is_empty() {
                            match skill.origin {
                                Some(origin) => format!("{} · {}", skill.source, origin),
                                None => format!("{} · {}", skill.scope, skill.source),
                            }
                        } else {
                            skill.description.clone()
                        },
                        insertion: format!("/{}", skill.name),
                        builtin: None,
                        mode: None,
                        file: false,
                        server: None,
                        item: None,
                    },
                ))
            })
            .collect()
    }
    /// A `$` that finds no skill or a `#` that finds no work item stays
    /// ordinary text, so it neither shows the menu nor holds back Enter and the
    /// arrow keys. A bare `#` still shows the first fetch.
    fn showing(&self) -> bool {
        self.token
            .as_ref()
            .is_some_and(|token| match token.trigger {
                Trigger::SkillSearch => !self.choices.is_empty(),
                Trigger::WorkItem => {
                    !self.choices.is_empty() || (self.items_loading && token.query.is_empty())
                }
                _ => true,
            })
    }
    /// `#ENG-12` or `#34`; another repository's `#34` is spelled `#owner/repo#34`.
    fn item_token(&mut self, item: &Item) -> String {
        let key = item.key();
        if let Some((token, _)) = self.selected_items.iter().find(|(_, i)| i.key() == key) {
            return token.clone();
        }
        let reference = item.reference();
        let mut token = format!("#{}", reference.trim_start_matches('#'));
        if self.selected_items.iter().any(|(known, _)| known == &token) && !item.repo.is_empty() {
            token = format!("#{}{reference}", item.repo);
        }
        let base = token.clone();
        let mut suffix = 2;
        while self.selected_items.iter().any(|(known, _)| known == &token) {
            token = format!("{base}-{suffix}");
            suffix += 1;
        }
        self.selected_items.push((token.clone(), item.clone()));
        token
    }
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.choices.is_empty() {
            self.active =
                (self.active as isize + delta).rem_euclid(self.choices.len() as isize) as usize;
            self.scroll.scroll_to_item(self.active);
            cx.notify();
        }
    }
    fn pick(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(choice) = self.choices.get(ix).cloned() else {
            return;
        };
        let Some(token) = self.token.take() else {
            return;
        };
        // Validate against the live caret; an asynchronously loaded catalog must
        // never replace a stale range after a move or IME composition.
        let live = self.input.read(cx);
        let current_token = live.completion_token().or_else(|| {
            self.mcp_open
                .then(|| composer::token_at(live.text(), live.text().trim_end().len()))
                .flatten()
        });
        if current_token.as_ref() != Some(&token) {
            self.mcp_open = false;
            return;
        }
        if choice.mode == Some(Builtin::Mcp) {
            self.token = Some(token);
            self.mcp_open = true;
            if !self.loading {
                self.load(cx);
            }
            self.rank(cx);
            cx.notify();
            return;
        }
        if choice.mode == Some(Builtin::Model) {
            self.mcp_open = false;
            let mut range = token.range;
            if self.input.read(cx).text()[range.end..].starts_with(' ') {
                range.end += 1;
            }
            self.input.update(cx, |input, cx| {
                input.replace_completion(range, "", window, cx)
            });
            self.token = None;
            cx.emit(ModePicked(Builtin::Model));
            cx.notify();
            return;
        }
        let insertion = if let Some(server) = &choice.server {
            let base = format!("@mcp/{}", server.name);
            let mut token = base.clone();
            if self.selected_mcp.iter().any(|(known, _)| known == &token) {
                token = format!("@mcp/{}/{}", server.provider, server.name);
            }
            if self.selected_mcp.iter().any(|(known, _)| known == &token) {
                token = format!("@mcp/{}/{}/{}", server.provider, server.scope, server.name);
            }
            let disambiguated = token.clone();
            let mut suffix = 2;
            while self.selected_mcp.iter().any(|(known, _)| known == &token) {
                token = format!("{disambiguated}-{suffix}");
                suffix += 1;
            }
            self.selected_mcp.push((token.clone(), server.clone()));
            self.known.insert(token.clone());
            format!("{token} ")
        } else if let Some(item) = &choice.item {
            let token = self.item_token(item);
            self.known.insert(token.clone());
            format!("{token} ")
        } else {
            match choice.mode {
                Some(mode) => format!("/{} ", mode.name()),
                None => format!("{} ", choice.insertion),
            }
        };
        self.mcp_open = false;
        let mut range = token.range;
        if self.input.read(cx).text()[range.end..].starts_with(' ') {
            range.end += 1;
        }
        self.input.update(cx, |input, cx| {
            input.replace_completion(range, &insertion, window, cx)
        });
        self.token = None;
        if let Some(mode) = choice.mode {
            cx.emit(ModePicked(mode));
        }
        window.focus(&self.input.focus_handle(cx), cx);
        cx.notify();
    }
}
/// A picked token counts only where it stands as its own word outside inert text.
fn mentions_token(live: &str, text: &str, token: &str) -> bool {
    live.match_indices(token).any(|(start, _)| {
        let end = start + token.len();
        let before = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || "([{ ".contains(c));
        let after = text[end..]
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || ")]}.!?;,".contains(c));
        before && after
    })
}
impl Render for Completion {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.showing() && self.input.focus_handle(cx).is_focused(window);
        let mut root = div()
            .debug_selector(|| "composer-text-field".into())
            .relative()
            .w_full()
            .child(self.anchor.layout_probe())
            .key_context(if open { "Completion" } else { "" })
            .capture_action(cx.listener(|this, _: &input::Up, _, cx| {
                if this.showing() && !this.input.read(cx).is_composing() {
                    this.step(-1, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &input::Down, _, cx| {
                if this.showing() && !this.input.read(cx).is_composing() {
                    this.step(1, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &input::Submit, window, cx| {
                if this.showing() && !this.input.read(cx).is_composing() {
                    if !this.choices.is_empty() {
                        this.pick(this.active, window, cx);
                    } else {
                        this.dismiss(cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|this, _: &Accept, window, cx| {
                this.pick(this.active, window, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
                this.dismiss(cx);
                cx.stop_propagation();
            }))
            .child(self.input.clone());
        if open {
            let rows: Vec<_> = self
                .choices
                .iter()
                .enumerate()
                .map(|(ix, choice)| {
                    let (icon_path, icon_color) = choice.icon();
                    div()
                        .id(("completion-row", ix))
                        .role(Role::ListItem)
                        .aria_label(choice.label.clone())
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .flex()
                        .items_center()
                        .gap_2()
                        .bg(if ix == self.active {
                            content(0.1)
                        } else {
                            content(0.)
                        })
                        .hover(|s| s.bg(content(0.08)))
                        .child(
                            div()
                                .size(px(30.))
                                .flex_shrink_0()
                                .rounded(px(6.))
                                .bg(content(0.05))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(if let Some(item) = &choice.item {
                                    crate::inbox::provider_mark(item.provider).into_any_element()
                                } else if choice.file {
                                    crate::file_icons::file_type_icon(
                                        &choice.label,
                                        false,
                                        false,
                                        16.,
                                    )
                                } else {
                                    icon(icon_path, 16.)
                                        .text_color(icon_color)
                                        .into_any_element()
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .truncate()
                                        .child(choice.label.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(content(0.45))
                                        .truncate()
                                        .child(choice.detail.clone()),
                                ),
                        )
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| this.pick(ix, window, cx)))
                        .into_any_element()
                })
                .collect();
            let weak = cx.weak_entity();
            let title = if self.mcp_open {
                "MCP SERVERS"
            } else {
                match self.token.as_ref().map(|t| t.trigger) {
                    Some(Trigger::Mention) => "FILES & NOTES",
                    Some(Trigger::SkillSearch) => "SKILLS",
                    Some(Trigger::WorkItem) => "INBOX",
                    _ => "SKILLS & COMMANDS",
                }
            };
            let anchor = if self.composer_anchor.get().is_some() {
                self.composer_anchor.clone()
            } else {
                self.anchor.clone()
            };
            let bounds = anchor.get().unwrap_or_default();
            let width = bounds
                .size
                .width
                .as_f32()
                .min((window.viewport_size().width.as_f32() - 16.).max(0.));
            let gap = 6.;
            // Measure from the conversation's top, rather than the window's,
            // so a centered composer's menu cannot cover the session tabs.
            let top = self.container_anchor.get().map_or(0., |b| b.top().as_f32());
            let max_height = (bounds.top().as_f32() - top - gap - 8.).clamp(0., 400.);
            let (anchor, side, width, max_height) = if self.inline_field {
                let caret = self.input.read(cx).cursor_anchor().unwrap_or(bounds);
                let above = (caret.top().as_f32() - gap - 8.).max(0.);
                let below =
                    (window.viewport_size().height.as_f32() - caret.bottom().as_f32() - gap - 8.)
                        .max(0.);
                let (y, side, room) = if below >= above {
                    (caret.bottom(), Side::Bottom, below)
                } else {
                    (caret.top(), Side::Top, above)
                };
                (
                    Anchor::Point(gpui::point(caret.left(), y)),
                    side,
                    width.min(400.),
                    room.min(400.),
                )
            } else {
                (Anchor::Slot(anchor), Side::Top, width, max_height)
            };
            root = root.child(
                popover("composer-completions", anchor)
                    .side(side)
                    .gap(gap)
                    .width(width)
                    .max_height(max_height)
                    .on_dismiss(move |_, cx| {
                        let _ = weak.update(cx, |this, cx| this.dismiss(cx));
                    })
                    .child(
                        div()
                            .id("composer-completion-list")
                            .debug_selector(|| "composer-completion-list".into())
                            .role(Role::ListBox)
                            .aria_label(title)
                            .p_2()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_2()
                                    .py_1()
                                    .text_size(px(10.))
                                    .text_color(content(0.4))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .id("composer-completion-rows")
                                    .min_h_0()
                                    .max_h(px(320.))
                                    .pr_1()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.scroll)
                                    .children(rows),
                            )
                            .when(self.choices.is_empty(), |d| {
                                d.child(
                                    div()
                                        .px_2()
                                        .py_3()
                                        .text_size(px(12.))
                                        .text_color(content(0.45))
                                        .child(SharedString::from(
                                            if self.loading || self.items_loading {
                                                "Loading…".to_owned()
                                            } else {
                                                self.error
                                                    .clone()
                                                    .unwrap_or_else(|| "No matches".into())
                                            },
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .mt_1()
                                    .px_2()
                                    .pt_1p5()
                                    .pb_1()
                                    .border_t_1()
                                    .border_color(content(0.07))
                                    .text_size(px(10.))
                                    .text_color(content(0.35))
                                    .child("↑ ↓ navigate    ↵ / Tab select    Esc dismiss"),
                            ),
                    ),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_composer_mode_is_a_builtin_with_its_own_icon() {
        for mode in input::Command::ALL {
            let builtin = BUILTINS
                .iter()
                .find(|builtin| builtin.id.name() == mode.name())
                .unwrap();
            assert!(builtin.mode && builtin.reserved);
            assert_eq!(builtin.id.mode(), Some(mode));
            assert!(matches!(builtin.glyph, Glyph::Mode(m) if m == mode));
        }
        for builtin in BUILTINS {
            assert_eq!(
                builtin.id.mode().is_some(),
                input::Command::from_name(builtin.id.name()).is_some()
            );
        }
        let names: std::collections::HashSet<_> = BUILTINS.iter().map(|b| b.id).collect();
        assert_eq!(names.len(), BUILTINS.len());
    }
    #[test]
    fn a_builtin_reads_its_own_command_from_typed_text() {
        assert_eq!(Builtin::Btw.consume("  /BTW  why"), Some("why"));
        assert_eq!(Builtin::Btw.consume("/btwx why"), None);
        assert_eq!(Builtin::Visualize.consume("/visualize"), Some(""));
        assert_eq!(
            Builtin::AddToFolder.consume("/add-to-folder  Work"),
            Some("Work")
        );
        assert_eq!(Builtin::Draft.consume("/drafts"), None);
        assert!(Builtin::Compact.is_typed("/Compact"));
        assert!(!Builtin::Compact.is_typed("/compact now"));
        assert!(Builtin::Mcp.is_typed("/mcp"));
        for builtin in BUILTINS {
            assert_eq!(
                builtin.id.consume(&format!("/{} x", builtin.id.name())),
                Some("x")
            );
        }
    }
    use gpui::{TestAppContext, WindowHandle};
    fn window(cx: &mut TestAppContext) -> WindowHandle<Completion> {
        let window = cx.update(|cx| {
            input::bind(cx);
            bind(cx);
            crate::popover::bind(cx);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let input = cx.new(input::Input::new);
                    let mut completion = Completion::new(input, "/not-a-real-project".into(), cx);
                    completion.loaded = Some(Instant::now());
                    completion
                })
            })
            .unwrap()
        });
        window
            .update(cx, |v, w, cx| w.focus(&v.input.focus_handle(cx), cx))
            .unwrap();
        cx.run_until_parked();
        window
    }
    fn command(name: &str) -> monocode_core::provider::NativeCommand {
        monocode_core::provider::NativeCommand {
            name: name.into(),
            description: String::new(),
            invocation: name.into(),
            source: monocode_core::provider::Kind::Pi,
            origin: None,
            aliases: Vec::new(),
            input_hint: None,
            subcommands: Vec::new(),
        }
    }
    #[gpui::test]
    fn skills_mcp_and_commands_are_discovered_through_the_seam(cx: &mut TestAppContext) {
        let fake = Arc::new(crate::outside::fake::Fake {
            skills: vec![DiscoveredSkill {
                name: "review".into(),
                description: String::new(),
                path: "/fake/review/SKILL.md".into(),
                scope: "user".into(),
                source: "claude".into(),
                origin: None,
            }],
            commands: vec![command("fake-command")],
            ..Default::default()
        });
        cx.update(|cx| crate::outside::install(fake.clone(), cx));
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                view.provider = monocode_core::provider::Kind::Pi;
                view.load(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.skills.len(), 1);
                assert_eq!(view.skills[0].name, "review");
                assert_eq!(view.native_commands, vec![command("fake-command")]);
            })
            .unwrap();
        assert_eq!(fake.asked("skills"), 1);
        assert_eq!(fake.asked("mcp_discover"), 1);
        assert_eq!(fake.asked("commands"), 1);
    }
    #[gpui::test]
    fn without_a_seam_discovery_finds_nothing(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                view.provider = monocode_core::provider::Kind::Pi;
                view.load(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.skills.is_empty());
                assert!(view.mcp.is_empty());
                assert!(view.native_commands.is_empty());
            })
            .unwrap();
    }
    #[gpui::test]
    fn bare_slash_prioritizes_local_modes_and_typing_filters_skills(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                view.skills = ["zebra", "alpha"]
                    .into_iter()
                    .map(|name| DiscoveredSkill {
                        name: name.into(),
                        description: String::new(),
                        path: format!("/skills/{name}/SKILL.md"),
                        scope: "project".into(),
                        source: "codex".into(),
                        origin: None,
                    })
                    .collect();
                view.input
                    .update(cx, |input, cx| input.set_text("/".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let commands: Vec<_> = view.choices.iter().map(|c| c.insertion.as_str()).collect();
                assert_eq!(
                    commands,
                    [
                        "/draft",
                        "/orchestrator",
                        "/operator",
                        "/plan",
                        "/btw",
                        "/compact",
                        "/add-to-folder",
                        "/mcp",
                        "/stage",
                        "/commit",
                        "/visualize",
                        "/pr",
                        "/model",
                        "/alpha",
                        "/zebra",
                    ]
                );
                view.input
                    .update(cx, |input, cx| input.set_text("/alpha".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.choices.len(), 1);
                assert_eq!(view.choices[0].insertion, "/alpha");
            })
            .unwrap();
        window
            .update(cx, |view, _, cx| {
                view.input
                    .update(cx, |input, cx| input.set_text("/o".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.choices[0].insertion, "/operator");
                assert_eq!(view.choices[1].insertion, "/orchestrator");
            })
            .unwrap();
    }
    #[gpui::test]
    fn dollar_lists_only_skills_and_stays_text_when_none_match(cx: &mut TestAppContext) {
        let window = window(cx);
        let submitted = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = submitted.clone();
        let _submission = window
            .update(cx, |v, _, cx| {
                cx.subscribe(&v.input, move |_, _, _: &input::Submitted, _| {
                    count.set(count.get() + 1)
                })
            })
            .unwrap();
        window
            .update(cx, |view, _, cx| {
                view.skills = ["zebra", "alpha", "plan", "draft"]
                    .into_iter()
                    .map(|name| DiscoveredSkill {
                        name: name.into(),
                        description: String::new(),
                        path: format!("/skills/{name}/SKILL.md"),
                        scope: "project".into(),
                        source: "codex".into(),
                        origin: None,
                    })
                    .collect();
                view.input
                    .update(cx, |input, cx| input.set_text("$".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let skills: Vec<_> = view.choices.iter().map(|c| c.insertion.as_str()).collect();
                assert_eq!(skills, ["/alpha", "/zebra"]);
                view.input
                    .update(cx, |input, cx| input.set_text("Try $zeb".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.input.read(cx).text(), "Try /zebra ");
                view.input
                    .update(cx, |input, cx| input.set_text("echo $HOME".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(submitted.get(), 0);
        window
            .update(cx, |view, _, _| assert!(!view.showing()))
            .unwrap();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        assert_eq!(submitted.get(), 1);
    }
    #[gpui::test]
    fn hash_lists_inbox_items_and_adds_the_picked_one_to_the_prompt(cx: &mut TestAppContext) {
        let window = window(cx);
        let item = |provider: monocode_core::inbox::Provider,
                    kind: &str,
                    repo: &str,
                    identifier: &str,
                    number,
                    title: &str| Item {
            provider,
            kind: kind.into(),
            repo: repo.into(),
            identifier: identifier.into(),
            number,
            title: title.into(),
            url: format!("https://example.com/{number}"),
            state: "open".into(),
            ..Default::default()
        };
        cx.update(|cx| {
            cx.set_global(crate::inbox::Catalog {
                items: vec![
                    item(
                        monocode_core::inbox::Provider::Linear,
                        "issue",
                        "",
                        "ENG-12",
                        12,
                        "Crash on launch",
                    ),
                    item(
                        monocode_core::inbox::Provider::GitHub,
                        "pr",
                        "acme/app",
                        "",
                        34,
                        "Fix the sidebar",
                    ),
                    item(
                        monocode_core::inbox::Provider::GitHub,
                        "issue",
                        "acme/web",
                        "",
                        34,
                        "Sidebar is blank",
                    ),
                ]
                .into(),
                at: Instant::now(),
            })
        });
        window
            .update(cx, |view, _, cx| {
                view.input
                    .update(cx, |input, cx| input.set_text("#".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.showing());
                assert_eq!(view.choices.len(), 3);
                view.input
                    .update(cx, |input, cx| input.set_text("see #fix".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.input.read(cx).text(), "see #34 ");
                view.input.update(cx, |input, cx| {
                    input.set_text("see #34 and #blank".into(), cx)
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let text = view.input.read(cx).text().to_string();
                assert_eq!(text, "see #34 and #acme/web#34 ");
                let prompt = view.prepare_prompt(&text);
                assert!(prompt.starts_with("Work items referenced in this message:\n"));
                assert!(
                    prompt.contains("- #34: GitHub pull request #34 in acme/app: Fix the sidebar")
                );
                assert!(
                    prompt
                        .contains("- #acme/web#34: GitHub issue #34 in acme/web: Sidebar is blank")
                );
                assert!(!view.prepare_prompt("> #34 quoted").contains("Work items"));
                let linked = |text: &str| view.picked_item(text).map(|item| item.title.as_str());
                assert_eq!(linked(&text), Some("Fix the sidebar"));
                assert_eq!(linked("only #acme/web#34"), Some("Sidebar is blank"));
                assert_eq!(linked("> #34 quoted"), None);
                view.input.update(cx, |input, cx| {
                    input.set_text("#nothing-matches".into(), cx)
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(!view.showing()))
            .unwrap();
    }
    #[gpui::test]
    fn the_slash_menu_builds_a_bounded_list_however_many_commands_exist(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                view.provider = monocode_core::provider::Kind::Claude;
                let commands = (0..200)
                    .map(|n| monocode_core::provider::NativeCommand {
                        name: format!("cmd{n:03}"),
                        description: String::new(),
                        invocation: format!("cmd{n:03}"),
                        source: monocode_core::provider::Kind::Claude,
                        origin: None,
                        aliases: Vec::new(),
                        input_hint: None,
                        subcommands: Vec::new(),
                    })
                    .collect();
                view.set_native_commands(commands, cx);
                view.input
                    .update(cx, |input, cx| input.set_text("/".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.choices.len(), MAX_COMMAND_CHOICES);
                view.input
                    .update(cx, |input, cx| input.set_text("/cmd199".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.choices[0].insertion, "/cmd199");
            })
            .unwrap();
    }
    #[gpui::test]
    fn a_send_without_note_mentions_does_not_wait_for_the_store(cx: &mut TestAppContext) {
        let window = window(cx);
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        );
        window
            .update(cx, |view, _, _| view.store = Some(store.clone()))
            .unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let store = store.clone();
            move || {
                let _guard = store.lock().unwrap();
                held_tx.send(()).unwrap();
                done_rx.recv_timeout(Duration::from_secs(5)).is_ok()
            }
        });
        held_rx.recv().unwrap();
        let prepared = window
            .update(cx, |view, _, _| view.prepare_prompt("Ordinary request"))
            .unwrap();
        done_tx.send(()).unwrap();
        assert!(
            holder.join().unwrap(),
            "prepare_prompt waited for the store lock"
        );
        assert_eq!(prepared, "Ordinary request");
    }
    #[gpui::test]
    fn note_mention_prompt_uses_read_cache_without_locking_store(cx: &mut TestAppContext) {
        let window = window(cx);
        let store = crate::store::Database::new(
            monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        );
        let note = crate::store::locked(&store)
            .unwrap()
            .create_note(Some("/work".into()))
            .unwrap();
        let mut upsert = note.upsert(true);
        upsert.title = "Runbook".into();
        upsert.body = "Follow these steps".into();
        crate::store::locked(&store)
            .unwrap()
            .upsert_note(&upsert)
            .unwrap();
        window
            .update(cx, |view, _, _| view.store = Some(store.clone()))
            .unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let store = store.clone();
            move || {
                let _guard = store.lock().unwrap();
                held_tx.send(()).unwrap();
                done_rx.recv().unwrap();
            }
        });
        held_rx.recv().unwrap();
        let prepared = crate::store::forbid_store_locks(|| {
            window
                .update(cx, |view, _, _| view.prepare_prompt("Check @note/runbook"))
                .unwrap()
        });
        done_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(prepared.contains("Follow these steps"));
    }
    #[gpui::test]
    fn notifies_that_keep_the_text_and_caret_do_not_rescan_the_draft(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                view.input
                    .update(cx, |input, cx| input.set_text("hello".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        let disabled = vec!["/skills/alpha/SKILL.md".to_owned()];
        cx.update(|cx| {
            cx.set_global(crate::settings::Preferences::from(
                monocode_core::prefs_schema::Preferences {
                    disabled_skill_paths: disabled.clone(),
                    ..Default::default()
                },
            ))
        });
        window
            .update(cx, |view, _, cx| {
                view.input
                    .update(cx, |input, cx| input.set_placeholder("Ask anything", cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.disabled_paths.is_empty());
                view.input
                    .update(cx, |input, cx| input.set_text("/".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert_eq!(view.disabled_paths, disabled))
            .unwrap();
    }
    #[gpui::test]
    fn a_users_skill_wins_over_the_git_command_of_its_name(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                assert!(!view.has_user_command("commit"));
                view.skills = vec![DiscoveredSkill {
                    name: "commit".into(),
                    description: "My own commit flow".into(),
                    path: "/skills/commit/SKILL.md".into(),
                    scope: "project".into(),
                    source: "claude".into(),
                    origin: None,
                }];
                assert!(view.has_user_command("Commit"));
                assert!(!view.has_user_command("stage"));
                view.input
                    .update(cx, |input, cx| input.set_text("/commit".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                let commit: Vec<_> = view
                    .choices
                    .iter()
                    .filter(|c| c.insertion == "/commit")
                    .map(|c| c.detail.as_str())
                    .collect();
                assert_eq!(commit, ["My own commit flow"]);
            })
            .unwrap();
    }
    #[gpui::test]
    fn slash_accept_keeps_input_focus_and_does_not_submit(cx: &mut TestAppContext) {
        let window = window(cx);
        let submitted = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = submitted.clone();
        let _submission = window
            .update(cx, |v, _, cx| {
                cx.subscribe(&v.input, move |_, _, _: &input::Submitted, _| {
                    count.set(count.get() + 1)
                })
            })
            .unwrap();
        window
            .update(cx, |v, _, cx| {
                v.input.update(cx, |i, cx| i.set_text("/pla".into(), cx))
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |v, w, cx| {
                assert_eq!(v.input.read(cx).text(), "/plan ");
                assert!(v.token.is_none());
                assert!(v.input.focus_handle(cx).is_focused(w));
            })
            .unwrap();
        assert_eq!(submitted.get(), 0);
    }
    #[gpui::test]
    fn visualize_completion_inserts_a_command_without_selecting_a_mode(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                view.input
                    .update(cx, |input, cx| input.set_text("/vis".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.choices[0].insertion, "/visualize");
                assert_eq!(view.choices[0].mode, None);
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.input.read(cx).text(), "/visualize ");
            })
            .unwrap();
    }
    #[gpui::test]
    fn compact_completion_inserts_a_local_command_without_mode_selection(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                view.input
                    .update(cx, |input, cx| input.set_text("/comp".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.input.read(cx).text(), "/compact ")
            })
            .unwrap();
    }
    #[gpui::test]
    fn mcp_selection_replaces_the_command_and_only_present_tags_add_context(
        cx: &mut TestAppContext,
    ) {
        let window = window(cx);
        window
            .update(cx, |view, window, cx| {
                view.input
                    .update(cx, |input, cx| input.set_text("/mcp".into(), cx));
                view.loading = true;
                view.mcp = vec![monocode_core::mcp::McpConnection {
                    provider: monocode_core::mcp::Provider::Codex,
                    name: "docs".into(),
                    scope: monocode_core::mcp::Scope::Project,
                    config_path: "/repo/config.toml".into(),
                    transport: "stdio".into(),
                    enabled: true,
                }];
                view.open_mcp(cx);
                view.pick(0, window, cx);
                assert_eq!(view.input.read(cx).text(), "@mcp/docs ");
                assert!(
                    view.prepare_prompt("Use @mcp/docs.")
                        .starts_with("MCP context: Use the configured server ")
                );
                assert_eq!(
                    view.prepare_prompt("Use @mcp/docs-extra"),
                    "Use @mcp/docs-extra"
                );
                assert_eq!(view.prepare_prompt("Ordinary request"), "Ordinary request");
                assert_eq!(view.prepare_prompt("> Use @mcp/docs"), "> Use @mcp/docs");
                assert_eq!(
                    view.prepare_prompt("Quote:\n  > @mcp/docs\nOrdinary request"),
                    "Quote:\n  > @mcp/docs\nOrdinary request"
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn ime_composition_does_not_open_a_picker_or_send(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;
        let window = window(cx);
        window
            .update(cx, |v, w, cx| {
                v.input.update(cx, |i, cx| {
                    i.replace_and_mark_text_in_range(None, "/pla", None, w, cx)
                })
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |v, _, cx| {
                assert!(v.input.read(cx).is_composing());
                assert!(v.token.is_none());
                assert_eq!(v.input.read(cx).text(), "/pla");
            })
            .unwrap();
    }
    #[gpui::test]
    fn mention_accept_replaces_only_the_caret_token_and_escape_dismisses(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |v, _, cx| {
                v.index = Some(Arc::new(ProjectIndex::from_project_files(
                    "/repo",
                    vec![monocode_core::files::ProjectFile {
                        name: "my file.rs".into(),
                        relative: "src/my file.rs".into(),
                        path: "/repo/src/my file.rs".into(),
                    }],
                )));
                v.input.update(cx, |i, cx| {
                    i.set_text("Use @my trailing".into(), cx);
                    i.select_range(7..7, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "tab");
        cx.run_until_parked();
        window
            .update(cx, |v, _, cx| {
                assert_eq!(v.input.read(cx).text(), "Use @\"src/my file.rs\" trailing");
                v.input.update(cx, |i, cx| i.set_text("@my".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "escape");
        cx.run_until_parked();
        window
            .update(cx, |v, _, cx| {
                assert_eq!(v.input.read(cx).text(), "@my");
                assert!(v.token.is_none());
            })
            .unwrap();
    }
    #[gpui::test]
    fn unique_file_names_insert_short_and_expand_on_send(cx: &mut TestAppContext) {
        let window = window(cx);
        let file = |relative: &str| monocode_core::files::ProjectFile {
            name: relative.rsplit('/').next().unwrap().into(),
            relative: relative.into(),
            path: format!("/repo/{relative}"),
        };
        window
            .update(cx, |v, _, cx| {
                v.index = Some(Arc::new(ProjectIndex::from_project_files(
                    "/repo",
                    vec![
                        file("app/apps/README.md"),
                        file("src/mod.rs"),
                        file("lib/mod.rs"),
                    ],
                )));
                v.input.update(cx, |i, cx| {
                    i.set_text("@READ".into(), cx);
                    i.select_range(5..5, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "tab");
        cx.run_until_parked();
        window
            .update(cx, |v, _, cx| {
                assert_eq!(v.input.read(cx).text().trim_end(), "@README.md");
                let index = v.index.as_ref().unwrap();
                assert_eq!(index.mention_label(&index.files()[1]), "@src/mod.rs");
                assert_eq!(
                    v.expand_mentions("see @README.md and @src/mod.rs\n> @README.md"),
                    "see @app/apps/README.md and @src/mod.rs\n> @README.md"
                );
            })
            .unwrap();
    }
    #[gpui::test]
    fn conversations_share_one_project_index_and_caret_moves_skip_highlighting(
        cx: &mut TestAppContext,
    ) {
        let dir = std::env::temp_dir().join(format!(
            "monocode-completion-shared-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("shared_file.rs"), "fn main() {}").unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        let (first_win, second_win) = cx.update(|cx| {
            input::bind(cx);
            bind(cx);
            crate::popover::bind(cx);
            let first = cx
                .open_window(Default::default(), |_, cx| {
                    cx.new(|cx| Completion::new(cx.new(input::Input::new), cwd.clone(), cx))
                })
                .unwrap();
            let second = cx
                .open_window(Default::default(), |_, cx| {
                    cx.new(|cx| Completion::new(cx.new(input::Input::new), cwd.clone(), cx))
                })
                .unwrap();
            (first, second)
        });
        first_win
            .update(cx, |v, _, cx| {
                v.input.update(cx, |i, cx| i.set_text("@shared".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        second_win
            .update(cx, |v, _, cx| {
                v.input
                    .update(cx, |i, cx| i.set_text("hello @sha".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        let first_idx = first_win
            .update(cx, |v, _, _| {
                assert!(!v.known.iter().any(|k| k.contains("shared_file.rs")));
                v.index.clone().unwrap()
            })
            .unwrap();
        let runs_before = second_win
            .update(cx, |v, _, cx| {
                assert!(Arc::ptr_eq(&first_idx, v.index.as_ref().unwrap()));
                let runs = v.highlight_runs;
                v.input.update(cx, |i, cx| i.select_range(2..2, cx));
                runs
            })
            .unwrap();
        cx.run_until_parked();
        second_win
            .update(cx, |v, _, _| {
                assert_eq!(v.highlight_runs, runs_before);
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn slash_picker_labels_plugin_and_synced_skills_by_origin(cx: &mut TestAppContext) {
        let window = window(cx);
        window
            .update(cx, |view, _, cx| {
                view.skills = vec![
                    DiscoveredSkill {
                        name: "eng:open-pr".into(),
                        description: String::new(),
                        path: "/home/test/.claude/plugins/synced/org_u/eng/skills/open-pr/SKILL.md"
                            .into(),
                        scope: "user".into(),
                        source: "claude".into(),
                        origin: Some("plugin"),
                    },
                    DiscoveredSkill {
                        name: "anthropic-skills:pdf".into(),
                        description: String::new(),
                        path: "/home/test/.claude/skills/synced/org_u/pdf/SKILL.md".into(),
                        scope: "user".into(),
                        source: "claude".into(),
                        origin: Some("synced"),
                    },
                ];
                view.input
                    .update(cx, |input, cx| input.set_text("/".into(), cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                let detail = |insertion: &str| {
                    view.choices
                        .iter()
                        .find(|choice| choice.insertion == insertion)
                        .map(|choice| choice.detail.as_str())
                };
                assert_eq!(detail("/eng:open-pr"), Some("claude · plugin"));
                assert_eq!(detail("/anthropic-skills:pdf"), Some("claude · synced"));
            })
            .unwrap();
    }
}
