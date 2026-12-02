//! The table's bindings in the live keymap. Each view binds the commands of its
//! own key context, and a change of the user's rebindings swaps only the
//! table's bindings, so bindings added at any time survive it.
use super::{ALL, Bind, Command, Overrides};
use gpui::{
    Action, App, DummyKeyboardMapper, Global, KeyBinding, KeyBindingContextPredicate,
    KeyBindingMetaIndex,
};
use std::collections::{BTreeSet, HashSet};

/// The view that binds a command's keys, with the rest of its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Scope {
    Workspace,
    FileEditor,
    ImageLightbox,
}

/// Which of the table's bindings are in the keymap, and with which overrides.
#[derive(Default)]
struct Installed {
    binds: BTreeSet<(usize, usize)>,
    overrides: Overrides,
}
impl Global for Installed {}

/// Marks the keymap entries the table owns.
const TABLE: KeyBindingMetaIndex = KeyBindingMetaIndex(u32::MAX);

pub(crate) fn bind(scope: Scope, cx: &mut App) {
    let installed = cx.default_global::<Installed>();
    let mut bindings = Vec::new();
    for (c, command) in ALL.iter().enumerate() {
        for (b, bind) in command.binds.iter().enumerate() {
            if bind.scope == scope {
                installed.binds.insert((c, b));
                bindings.extend(bound(command, bind, &installed.overrides));
            }
        }
    }
    cx.bind_keys(bindings);
}

/// Rebinds the table's commands with the user's overrides.
pub(crate) fn apply(overrides: &Overrides, cx: &mut App) {
    let installed = cx.default_global::<Installed>();
    if installed.overrides == *overrides {
        return;
    }
    installed.overrides = overrides.clone();
    let mut bindings: Vec<KeyBinding> = installed
        .binds
        .iter()
        .flat_map(|&(c, b)| bound(ALL[c], &ALL[c].binds[b], overrides))
        .collect();
    let keymap = cx.key_bindings();
    let others: Vec<KeyBinding> = keymap
        .borrow()
        .bindings()
        .filter(|binding| binding.meta() != Some(TABLE))
        .cloned()
        .collect();
    bindings.splice(0..0, others);
    cx.clear_key_bindings();
    cx.bind_keys(bindings);
}

fn bound(command: &Command, bind: &Bind, overrides: &Overrides) -> Vec<KeyBinding> {
    let load = |keys: &str, action| {
        let predicate = KeyBindingContextPredicate::parse(bind.context)
            .ok()
            .map(Into::into);
        KeyBinding::load(keys, action, predicate, false, None, &DummyKeyboardMapper)
            .ok()
            .map(|binding| binding.with_meta(TABLE))
    };
    match command.rebinding(overrides) {
        None => bind
            .keys
            .iter()
            .enumerate()
            .filter_map(|(ix, keys)| load(keys, (bind.action)(ix)))
            .collect(),
        Some(shortcut) => shortcut
            .as_deref()
            .and_then(|keys| load(keys, (bind.action)(0)))
            .into_iter()
            .collect(),
    }
}

/// The keys the live keymap binds to `action`, as shown. The latest binding
/// is the one a key press reaches first.
pub(crate) fn action_hint(action: &dyn Action, cx: &App) -> Option<String> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let binding = keymap.bindings_for_action(action).last()?;
    Some(super::keys_label(&strokes(binding)))
}

fn strokes(binding: &KeyBinding) -> String {
    binding
        .keystrokes()
        .iter()
        .map(|stroke| stroke.unparse())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the table binds this action: the workspace forwards these when
/// focus is lost.
pub(crate) fn is_command_action(action: &dyn Action) -> bool {
    thread_local! {
        static NAMES: HashSet<&'static str> = ALL
            .iter()
            .flat_map(|command| command.binds)
            .map(|bind| (bind.action)(0).name())
            .collect();
    }
    NAMES.with(|names| names.contains(action.name()))
}

/// Who already uses `keys` where `command` would: another command in the
/// table, or a binding in one of its key contexts or in no context.
pub(crate) fn conflict(
    command: &Command,
    keys: &str,
    overrides: &Overrides,
    cx: &App,
) -> Option<String> {
    let wanted = canonical(keys)?;
    if let Some(other) = ALL.iter().find(|other| {
        !std::ptr::eq(**other, command)
            && other
                .shortcuts(overrides)
                .iter()
                .any(|keys| canonical(keys).as_ref() == Some(&wanted))
    }) {
        return Some(other.name.into());
    }
    let contexts: Vec<_> = command
        .binds
        .iter()
        .filter_map(|bind| KeyBindingContextPredicate::parse(bind.context).ok())
        .collect();
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    keymap
        .bindings()
        .filter(|binding| binding.meta() != Some(TABLE))
        .find(|binding| {
            strokes(binding) == wanted
                && binding
                    .predicate()
                    .is_none_or(|predicate| contexts.contains(&predicate))
        })
        .map(|binding| action_label(binding.action().name()))
}

/// Keys spelled as the recorder spells them, so `secondary-k` equals `cmd-k`.
fn canonical(keys: &str) -> Option<String> {
    keys.split_whitespace()
        .map(|chord| gpui::Keystroke::parse(chord).ok().map(|k| k.unparse()))
        .collect::<Option<Vec<_>>>()
        .map(|chords| chords.join(" "))
}

/// `input::SelectAll` as `Input: Select All`.
pub(super) fn action_label(name: &str) -> String {
    let (namespace, action) = name.rsplit_once("::").unwrap_or(("", name));
    let mut words = String::new();
    for ch in action.chars() {
        if ch.is_uppercase() && !words.is_empty() {
            words.push(' ');
        }
        words.push(ch);
    }
    let namespace = namespace
        .rsplit("::")
        .next()
        .unwrap_or_default()
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ");
    if namespace.is_empty() {
        words
    } else {
        format!("{namespace}: {words}")
    }
}
