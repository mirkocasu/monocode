//! Every keyboard command in one table: the name the Keybindings page shows
//! (also the key of a user's override), when it applies, its default keys,
//! key context and action. The keymap, the Keybindings page and its conflict
//! check, and every shortcut hint read this table. `secondary` is ⌘ on macOS
//! and Ctrl elsewhere.
pub(crate) mod actions;
mod keymap;
mod label;

use actions::*;
use gpui::{Action, App};
use std::collections::HashMap;

pub(crate) use keymap::{Scope, action_hint, apply, bind, conflict, is_command_action};
pub(crate) use label::{REVEAL_LABEL, keys_label};

/// A user's rebindings by command name; `None` disables a command.
pub(crate) type Overrides = HashMap<String, Option<String>>;

pub(crate) struct Command {
    pub(crate) name: &'static str,
    pub(crate) when: &'static str,
    binds: &'static [Bind],
    /// Keys its feature registers itself, outside the keymap.
    external: Option<&'static str>,
    /// Shown, but not rebindable.
    pub(crate) fixed: bool,
}

/// Default keys bound in one key context. An override replaces all of them
/// with one binding of the action built for the first key.
struct Bind {
    scope: Scope,
    context: &'static str,
    keys: &'static [&'static str],
    action: fn(usize) -> Box<dyn Action>,
}

/// Scoped to the shell, so the focused composer, menus and pickers outrank
/// these: GPUI ranks an unscoped binding above every context.
const WORKSPACE: &str = "Workspace";

const fn workspace(keys: &'static [&'static str], action: fn(usize) -> Box<dyn Action>) -> Bind {
    Bind {
        scope: Scope::Workspace,
        context: WORKSPACE,
        keys,
        action,
    }
}

const fn command(name: &'static str, binds: &'static [Bind]) -> Command {
    Command {
        name,
        when: "Always",
        binds,
        external: None,
        fixed: false,
    }
}

const fn in_context(when: &'static str, command: Command) -> Command {
    Command { when, ..command }
}

/// No overlay is open, and no text field has focus unless it is an empty composer.
const NAVIGATION: &str = "!overlay && (!textFocus || emptyComposer)";

pub(crate) static SETTINGS: Command = command(
    "App: Settings",
    &[workspace(&["secondary-,"], |_| Box::new(OpenSettings))],
);
pub(crate) static SEARCH: Command = command(
    "App: Search",
    &[workspace(&["secondary-k"], |_| Box::new(FocusSearch))],
);
pub(crate) static GO_TO_FILE: Command = command(
    "App: Go to File",
    &[workspace(&["secondary-p"], |_| Box::new(GoToFile))],
);
pub(crate) static COMMAND_PALETTE: Command = command(
    "App: Command Palette",
    &[workspace(&["secondary-shift-p"], |_| {
        Box::new(OpenCommandPalette)
    })],
);
pub(crate) static FIND_IN_FILES: Command = command(
    "App: Find in Files",
    &[workspace(&["secondary-shift-f"], |_| Box::new(SearchFiles))],
);
pub(crate) static OPEN_PROJECT: Command = command(
    "App: Open Project",
    &[workspace(&["secondary-o"], |_| Box::new(OpenProject))],
);
pub(crate) static NEW_IN_PROJECT: Command = command(
    "App: New Conversation in Project",
    &[workspace(&["secondary-shift-n"], |_| {
        Box::new(NewInProject)
    })],
);
/// The system-wide hotkey the quick composer registers with macOS.
pub(crate) static QUICK_COMPOSER: Command = Command {
    when: "Anywhere",
    external: Some("cmd-shift-space"),
    ..command("App: Quick Composer", &[])
};
pub(crate) static TOGGLE_SIDEBAR: Command = command(
    "App: Toggle Sidebar",
    &[workspace(&["secondary-b"], |_| Box::new(ToggleSidebar))],
);
pub(crate) static TOGGLE_RIGHT_PANEL: Command = command(
    "App: Toggle Session Sidebar",
    &[workspace(&["secondary-shift-b"], |_| {
        Box::new(ToggleRightPanel)
    })],
);
pub(crate) static SWITCH_MODEL: Command = command(
    "App: Switch Model",
    &[Bind {
        scope: Scope::Workspace,
        // The floating Mono chat is its own window, outside the workspace.
        context: "Workspace || MonoFloating",
        keys: &["secondary-."],
        action: |_| Box::new(SwitchModel),
    }],
);
pub(crate) static CHANGE_EFFORT: Command = command(
    "App: Change Effort",
    &[Bind {
        scope: Scope::Workspace,
        // The floating Mono chat is its own window, outside the workspace.
        context: "Workspace || MonoFloating",
        keys: &["secondary-/"],
        action: |_| Box::new(ChangeEffort),
    }],
);
pub(crate) static RELOAD: Command = command(
    "View: Reload",
    &[workspace(&["secondary-shift-r"], |_| Box::new(Reload))],
);
pub(crate) static ZOOM_IN: Command = command(
    "View: Zoom In",
    &[
        workspace(&["secondary-+", "secondary-="], |_| Box::new(ZoomIn)),
        lightbox(&["cmd-+", "cmd-=", "ctrl-+", "ctrl-="], |_| {
            Box::new(lightbox::ZoomIn)
        }),
    ],
);
pub(crate) static ZOOM_OUT: Command = command(
    "View: Zoom Out",
    &[
        workspace(&["secondary--"], |_| Box::new(ZoomOut)),
        lightbox(&["cmd--", "ctrl--"], |_| Box::new(lightbox::ZoomOut)),
    ],
);
pub(crate) static RESET_ZOOM: Command = command(
    "View: Reset Zoom",
    &[
        workspace(&["secondary-0"], |_| Box::new(ResetZoom)),
        lightbox(&["cmd-0", "ctrl-0"], |_| Box::new(lightbox::ResetZoom)),
    ],
);
pub(crate) static TOGGLE_LAYOUT: Command = command(
    "View: Toggle Layout",
    &[workspace(&["secondary-shift-l"], |_| {
        Box::new(ToggleLayout)
    })],
);
pub(crate) static TOGGLE_WORKSPACE_STYLE: Command = command(
    "View: Toggle Workspace Style",
    &[workspace(&["secondary-alt-l"], |_| {
        Box::new(ToggleWorkspaceStyle)
    })],
);
pub(crate) static NEW_TAB: Command = command(
    "Tab: New",
    &[workspace(&["secondary-t"], |_| Box::new(NewCodex))],
);
pub(crate) static NEW_CLAUDE_TAB: Command = command(
    "Tab: New Claude",
    &[workspace(&[], |_| Box::new(NewClaude))],
);
pub(crate) static CLOSE_OTHER_TABS: Command = command(
    "Tab: Close Others",
    &[workspace(&["secondary-alt-t"], |_| {
        Box::new(CloseOtherTabs)
    })],
);
pub(crate) static CLOSE_ALL_TABS: Command = command(
    "Tab: Close All",
    &[workspace(&["secondary-shift-w"], |_| {
        Box::new(CloseAllTabs)
    })],
);
pub(crate) static NEXT_TAB: Command = command(
    "Tab: Next",
    &[workspace(&["secondary-shift-]", "secondary-}"], |_| {
        Box::new(NextTab)
    })],
);
pub(crate) static PREVIOUS_TAB: Command = command(
    "Tab: Previous",
    &[workspace(&["secondary-shift-[", "secondary-{"], |_| {
        Box::new(PreviousTab)
    })],
);
pub(crate) static CYCLE_NEXT_TAB: Command = command(
    "Tab: Cycle Next",
    &[workspace(&["ctrl-tab"], |_| Box::new(NextTab))],
);
pub(crate) static CYCLE_PREVIOUS_TAB: Command = command(
    "Tab: Cycle Previous",
    &[workspace(&["ctrl-shift-tab"], |_| Box::new(PreviousTab))],
);
pub(crate) static VISIT_BACK: Command = command(
    "Tab: Back",
    &[workspace(&["secondary-["], |_| Box::new(VisitBack))],
);
pub(crate) static VISIT_FORWARD: Command = command(
    "Tab: Forward",
    &[workspace(&["secondary-]"], |_| Box::new(VisitForward))],
);
/// One binding per slot, so it can't take a single replacement shortcut.
pub(crate) static ACTIVATE_TAB: Command = Command {
    fixed: true,
    ..command(
        "Tab: Activate 1–8",
        &[workspace(
            &[
                "secondary-1",
                "secondary-2",
                "secondary-3",
                "secondary-4",
                "secondary-5",
                "secondary-6",
                "secondary-7",
                "secondary-8",
            ],
            |slot| Box::new(ActivateTab(slot as isize)),
        )],
    )
};
pub(crate) static ACTIVATE_LAST_TAB: Command = command(
    "Tab: Activate Last",
    &[workspace(&["secondary-9"], |_| Box::new(ActivateTab(-1)))],
);
pub(crate) static NEW_SESSION: Command = command(
    "Session: New",
    &[workspace(&["secondary-n"], |_| Box::new(NewCodex))],
);
pub(crate) static ARCHIVE_SESSION: Command = in_context(
    "sessionFocus && !overlay",
    command(
        "Session: Archive",
        &[Bind {
            scope: Scope::Workspace,
            context: "Session > (Composer || TranscriptSelection) && !CodeEditor && !Completion && !PopoverMenu && !Prompt",
            keys: &["secondary-shift-a"],
            action: |_| Box::new(ArchiveSession),
        }],
    ),
);
/// The conversation handles Escape itself while a turn runs.
pub(crate) static STOP_SESSION: Command = Command {
    when: "sessionBusy && !terminalFocus",
    external: Some("escape"),
    fixed: true,
    ..command("Session: Stop", &[])
};
pub(crate) static PREVIOUS_SESSION: Command = in_context(
    NAVIGATION,
    command(
        "Session: Previous",
        &[workspace(&["secondary-shift-up"], |_| {
            Box::new(PreviousSession)
        })],
    ),
);
pub(crate) static NEXT_SESSION: Command = in_context(
    NAVIGATION,
    command(
        "Session: Next",
        &[workspace(&["secondary-shift-down"], |_| {
            Box::new(NextSession)
        })],
    ),
);
pub(crate) static PREVIOUS_SESSION_IN_TAB: Command = in_context(
    NAVIGATION,
    command(
        "Session: Previous in Current Tab",
        &[workspace(&["secondary-up"], |_| {
            Box::new(PreviousSessionInTab)
        })],
    ),
);
pub(crate) static NEXT_SESSION_IN_TAB: Command = in_context(
    NAVIGATION,
    command(
        "Session: Next in Current Tab",
        &[workspace(&["secondary-down"], |_| {
            Box::new(NextSessionInTab)
        })],
    ),
);
pub(crate) static PREVIOUS_PROJECT: Command = in_context(
    NAVIGATION,
    command(
        "Project: Previous",
        &[workspace(&["secondary-shift-left"], |_| {
            Box::new(PreviousProject)
        })],
    ),
);
pub(crate) static NEXT_PROJECT: Command = in_context(
    NAVIGATION,
    command(
        "Project: Next",
        &[workspace(&["secondary-shift-right"], |_| {
            Box::new(NextProject)
        })],
    ),
);
pub(crate) static MOVE_PROJECT_BACK: Command = in_context(
    NAVIGATION,
    command(
        "Project: Move Back",
        &[workspace(&["secondary-alt-shift-left"], |_| {
            Box::new(MoveProjectBack)
        })],
    ),
);
pub(crate) static MOVE_PROJECT_FORWARD: Command = in_context(
    NAVIGATION,
    command(
        "Project: Move Forward",
        &[workspace(&["secondary-alt-shift-right"], |_| {
            Box::new(MoveProjectForward)
        })],
    ),
);
pub(crate) static CLOSE_PANE: Command = command(
    "Pane: Close",
    &[workspace(&["secondary-w"], |_| Box::new(CloseTab))],
);
pub(crate) static SPLIT_RIGHT: Command = in_context(
    "!editorFocus",
    command(
        "Pane: Split Right",
        &[workspace(&["secondary-d"], |_| Box::new(SplitRight))],
    ),
);
pub(crate) static SPLIT_DOWN: Command = in_context(
    "!editorFocus",
    command(
        "Pane: Split Down",
        &[workspace(&["secondary-shift-d"], |_| Box::new(SplitDown))],
    ),
);
pub(crate) static FOCUS_PANE_LEFT: Command = command(
    "Pane: Focus Left",
    &[workspace(&["secondary-alt-left"], |_| {
        Box::new(FocusPaneLeft)
    })],
);
pub(crate) static FOCUS_PANE_RIGHT: Command = command(
    "Pane: Focus Right",
    &[workspace(&["secondary-alt-right"], |_| {
        Box::new(FocusPaneRight)
    })],
);
pub(crate) static FOCUS_PANE_UP: Command = command(
    "Pane: Focus Up",
    &[workspace(&["secondary-alt-up"], |_| Box::new(FocusPaneUp))],
);
pub(crate) static FOCUS_PANE_DOWN: Command = command(
    "Pane: Focus Down",
    &[workspace(&["secondary-alt-down"], |_| {
        Box::new(FocusPaneDown)
    })],
);
pub(crate) static NEW_TERMINAL: Command = command(
    "Terminal: New",
    &[workspace(&["secondary-`"], |_| Box::new(NewTerminal))],
);
pub(crate) static SPLIT_TERMINAL: Command = command(
    "Terminal: Split Right",
    &[workspace(&["secondary-shift-j"], |_| {
        Box::new(SplitTerminal)
    })],
);
pub(crate) static TOGGLE_TERMINAL: Command = command(
    "Terminal: Toggle Dock",
    &[workspace(&["secondary-j"], |_| Box::new(ToggleTerminal))],
);
pub(crate) static EDITOR_FIND: Command = in_context(
    "editorFocus",
    command(
        "Editor: Find",
        &[editor(&["secondary-f"], |_| Box::new(editor::Find))],
    ),
);
pub(crate) static EDITOR_REPLACE: Command = in_context(
    "editorFocus",
    command(
        "Editor: Replace",
        &[editor(&["secondary-alt-f"], |_| Box::new(editor::Replace))],
    ),
);

const fn editor(keys: &'static [&'static str], action: fn(usize) -> Box<dyn Action>) -> Bind {
    Bind {
        scope: Scope::FileEditor,
        context: "FileEditor",
        keys,
        action,
    }
}

const fn lightbox(keys: &'static [&'static str], action: fn(usize) -> Box<dyn Action>) -> Bind {
    Bind {
        scope: Scope::ImageLightbox,
        context: "ImageLightbox",
        keys,
        action,
    }
}

/// The Keybindings page's rows, in order.
pub(crate) static ALL: &[&Command] = &[
    &SETTINGS,
    &SEARCH,
    &GO_TO_FILE,
    &COMMAND_PALETTE,
    &FIND_IN_FILES,
    &OPEN_PROJECT,
    &NEW_IN_PROJECT,
    &QUICK_COMPOSER,
    &TOGGLE_SIDEBAR,
    &TOGGLE_RIGHT_PANEL,
    &SWITCH_MODEL,
    &CHANGE_EFFORT,
    &RELOAD,
    &ZOOM_IN,
    &ZOOM_OUT,
    &RESET_ZOOM,
    &TOGGLE_LAYOUT,
    &TOGGLE_WORKSPACE_STYLE,
    &NEW_TAB,
    &NEW_CLAUDE_TAB,
    &CLOSE_OTHER_TABS,
    &CLOSE_ALL_TABS,
    &NEXT_TAB,
    &PREVIOUS_TAB,
    &CYCLE_NEXT_TAB,
    &CYCLE_PREVIOUS_TAB,
    &VISIT_BACK,
    &VISIT_FORWARD,
    &ACTIVATE_TAB,
    &ACTIVATE_LAST_TAB,
    &NEW_SESSION,
    &ARCHIVE_SESSION,
    &STOP_SESSION,
    &PREVIOUS_SESSION,
    &NEXT_SESSION,
    &PREVIOUS_SESSION_IN_TAB,
    &NEXT_SESSION_IN_TAB,
    &PREVIOUS_PROJECT,
    &NEXT_PROJECT,
    &MOVE_PROJECT_BACK,
    &MOVE_PROJECT_FORWARD,
    &CLOSE_PANE,
    &SPLIT_RIGHT,
    &SPLIT_DOWN,
    &FOCUS_PANE_LEFT,
    &FOCUS_PANE_RIGHT,
    &FOCUS_PANE_UP,
    &FOCUS_PANE_DOWN,
    &NEW_TERMINAL,
    &SPLIT_TERMINAL,
    &TOGGLE_TERMINAL,
    &EDITOR_FIND,
    &EDITOR_REPLACE,
];

impl Command {
    pub(crate) fn named(name: &str) -> Option<&'static Command> {
        ALL.iter().copied().find(|command| command.name == name)
    }
    /// The user's rebinding, if any. A fixed command keeps its defaults even
    /// when an older version stored one for it.
    fn rebinding<'a>(&self, overrides: &'a Overrides) -> Option<&'a Option<String>> {
        if self.fixed {
            None
        } else {
            overrides.get(self.name)
        }
    }
    fn default_keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.external
            .into_iter()
            .chain(self.binds.iter().flat_map(|bind| bind.keys.iter().copied()))
    }
    /// The keys in effect: the user's shortcut, or every default key.
    /// Empty once the user disabled the command.
    pub(crate) fn shortcuts(&self, overrides: &Overrides) -> Vec<String> {
        match self.rebinding(overrides) {
            Some(shortcut) => shortcut.iter().cloned().collect(),
            None => self.default_keys().map(str::to_owned).collect(),
        }
    }
    /// The quick composer's hotkey, which macOS registers outside the keymap.
    pub(crate) fn external_shortcut(&self, overrides: &Overrides) -> Option<String> {
        match self.rebinding(overrides) {
            Some(shortcut) => shortcut.clone(),
            None => self.external.map(str::to_owned),
        }
    }
    /// The shortcut as shown, honouring the user's rebinding; `None` once
    /// they have disabled it.
    pub(crate) fn label(&self, overrides: &Overrides) -> Option<String> {
        if let Some(shortcut) = self.rebinding(overrides) {
            return shortcut.as_deref().map(keys_label);
        }
        if let Some(keys) = self.external {
            return Some(keys_label(keys));
        }
        let keys = self.binds.first()?.keys;
        Some(match keys {
            [first, .., last] if keys.len() > 2 => {
                format!("{} … {}", keys_label(first), keys_label(last))
            }
            [first, ..] => keys_label(first),
            [] => return None,
        })
    }
    /// [`Self::label`] with the overrides in the preferences global.
    pub(crate) fn hint(&self, cx: &App) -> Option<String> {
        match cx.try_global::<crate::settings::Preferences>() {
            Some(prefs) => self.label(&prefs.keybindings),
            None => self.label(&Overrides::new()),
        }
    }
    /// [`Self::titled`] with the overrides in the preferences global.
    pub(crate) fn titled_in(&self, text: &str, cx: &App) -> String {
        match self.hint(cx) {
            Some(keys) => format!("{text} ({keys})"),
            None => text.to_owned(),
        }
    }
    /// `"Toggle Sidebar (⌘B)"`, or the plain text when the command is disabled.
    pub(crate) fn titled(&self, text: &str, overrides: &Overrides) -> String {
        match self.label(overrides) {
            Some(keys) => format!("{text} ({keys})"),
            None => text.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests;
