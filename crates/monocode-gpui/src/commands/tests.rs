use super::*;
use gpui::{KeyBinding, TestAppContext};
use std::collections::HashSet;

gpui::actions!(test_commands, [Late, Quit, Elsewhere]);

fn bind_all(cx: &mut App) {
    for scope in [Scope::Workspace, Scope::FileEditor, Scope::ImageLightbox] {
        bind(scope, cx);
    }
}

fn keys_of(action: &dyn Action, cx: &App) -> Vec<String> {
    cx.key_bindings()
        .borrow()
        .bindings_for_action(action)
        .map(|binding| {
            binding
                .keystrokes()
                .iter()
                .map(|stroke| stroke.unparse())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

fn canonical(keys: &str) -> String {
    gpui::Keystroke::parse(keys).unwrap().unparse()
}

#[test]
fn every_command_has_a_unique_name_and_its_own_keys() {
    let mut names = HashSet::new();
    let mut keys = HashSet::new();
    for command in ALL {
        assert!(
            names.insert(command.name),
            "{} is listed twice",
            command.name
        );
        for bind in command.binds {
            for key in bind.keys {
                assert!(
                    keys.insert((bind.context, canonical(key))),
                    "{key} in {} is bound twice",
                    bind.context
                );
            }
        }
    }
}

#[gpui::test]
fn every_row_resolves_to_a_live_binding_and_back(cx: &mut TestAppContext) {
    cx.update(|cx| {
        bind_all(cx);
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        for command in ALL {
            for bind in command.binds {
                for (ix, keys) in bind.keys.iter().enumerate() {
                    let action = (bind.action)(ix);
                    assert!(
                        keymap.bindings_for_action(action.as_ref()).any(|binding| {
                            binding.keystrokes().len() == 1
                                && binding.keystrokes()[0].unparse() == canonical(keys)
                        }),
                        "{} has no live {keys}",
                        command.name
                    );
                }
            }
        }
        for binding in keymap.bindings() {
            let strokes = binding.keystrokes()[0].unparse();
            assert!(
                ALL.iter().any(|command| command.binds.iter().any(|bind| {
                    bind.keys.iter().enumerate().any(|(ix, keys)| {
                        canonical(keys) == strokes && (bind.action)(ix).partial_eq(binding.action())
                    })
                })),
                "{} on {strokes} belongs to no command",
                binding.action().name()
            );
        }
    });
}

#[gpui::test]
fn rebinding_find_in_files_moves_its_live_binding(cx: &mut TestAppContext) {
    cx.update(|cx| {
        bind_all(cx);
        let mut overrides = Overrides::new();
        overrides.insert(FIND_IN_FILES.name.into(), Some("alt-shift-y".into()));
        apply(&overrides, cx);
        assert_eq!(keys_of(&SearchFiles, cx), ["alt-shift-y"]);
        overrides.insert(FIND_IN_FILES.name.into(), None);
        apply(&overrides, cx);
        assert!(keys_of(&SearchFiles, cx).is_empty());
        apply(&Overrides::new(), cx);
        assert_eq!(keys_of(&SearchFiles, cx), [canonical("secondary-shift-f")]);
    });
}

#[gpui::test]
fn bindings_added_after_an_apply_survive_the_next_one(cx: &mut TestAppContext) {
    cx.update(|cx| {
        bind(Scope::Workspace, cx);
        let mut overrides = Overrides::new();
        overrides.insert(TOGGLE_SIDEBAR.name.into(), Some("alt-shift-b".into()));
        apply(&overrides, cx);
        cx.bind_keys([KeyBinding::new("alt-shift-q", Late, None)]);
        bind(Scope::FileEditor, cx);
        overrides.insert(TOGGLE_SIDEBAR.name.into(), Some("alt-shift-c".into()));
        apply(&overrides, cx);
        assert_eq!(keys_of(&Late, cx), ["alt-shift-q"]);
        assert_eq!(keys_of(&ToggleSidebar, cx), ["alt-shift-c"]);
        assert_eq!(keys_of(&editor::Find, cx), [canonical("secondary-f")]);
    });
}

#[gpui::test]
fn a_shortcut_stored_for_a_fixed_command_leaves_its_keys_bound(cx: &mut TestAppContext) {
    cx.update(|cx| {
        bind(Scope::Workspace, cx);
        for stored in [Some("alt-shift-1".to_owned()), None] {
            let mut overrides = Overrides::new();
            overrides.insert(ACTIVATE_TAB.name.into(), stored);
            apply(&overrides, cx);
            assert_eq!(keys_of(&ActivateTab(0), cx), [canonical("secondary-1")]);
            assert_eq!(keys_of(&ActivateTab(7), cx), [canonical("secondary-8")]);
            assert_eq!(
                ACTIVATE_TAB.label(&overrides),
                ACTIVATE_TAB.label(&Overrides::new())
            );
        }
    });
}

#[gpui::test]
fn conflicts_come_from_the_live_keymap_in_the_commands_contexts(cx: &mut TestAppContext) {
    cx.update(|cx| {
        bind_all(cx);
        cx.bind_keys([
            KeyBinding::new("secondary-q", Quit, None),
            KeyBinding::new("secondary-shift-u", Elsewhere, Some("Explorer")),
        ]);
        let none = Overrides::new();
        let check = |keys: &str, cx: &App| conflict(&TOGGLE_SIDEBAR, &canonical(keys), &none, cx);
        assert_eq!(
            check("secondary-shift-l", cx).as_deref(),
            Some("View: Toggle Layout")
        );
        assert_eq!(
            check("secondary-q", cx).as_deref(),
            Some("Test Commands: Quit")
        );
        assert_eq!(check("secondary-n", cx).as_deref(), Some("Session: New"));
        assert_eq!(check("secondary-i", cx), None, "no phantom defaults");
        assert_eq!(check("secondary-shift-u", cx), None);
        let mut moved = Overrides::new();
        moved.insert(SEARCH.name.into(), Some(canonical("secondary-alt-k")));
        assert_eq!(
            conflict(&TOGGLE_SIDEBAR, &canonical("secondary-k"), &moved, cx),
            None
        );
        assert_eq!(
            conflict(&TOGGLE_SIDEBAR, &canonical("secondary-alt-k"), &moved, cx).as_deref(),
            Some("App: Search")
        );
    });
}

#[test]
fn labels_read_as_the_keybindings_page_always_showed_them() {
    let none = Overrides::new();
    let label = |command: &Command| command.label(&none).unwrap();
    if cfg!(target_os = "macos") {
        assert_eq!(label(&ACTIVATE_TAB), "⌘1 … ⌘8");
        assert_eq!(label(&ZOOM_IN), "⌘+");
        assert_eq!(label(&ZOOM_OUT), "⌘-");
        assert_eq!(label(&MOVE_PROJECT_BACK), "⌘⌥⇧←");
        assert_eq!(label(&CYCLE_PREVIOUS_TAB), "⌃⇧Tab");
        assert_eq!(label(&QUICK_COMPOSER), "⌘⇧Space");
        assert_eq!(label(&STOP_SESSION), "Esc");
        assert_eq!(label(&NEXT_TAB), "⌘⇧]");
    }
    let mut disabled = Overrides::new();
    disabled.insert(SETTINGS.name.into(), None);
    assert_eq!(SETTINGS.label(&disabled), None);
    assert_eq!(SETTINGS.titled("Settings", &disabled), "Settings");
}

#[test]
fn word_labels_never_mix_with_glyphs() {
    assert_eq!(
        label::words(&gpui::Keystroke::parse("ctrl-alt-shift-l").unwrap()),
        "Ctrl+Alt+Shift+L"
    );
}

#[test]
fn foreign_actions_read_as_words() {
    assert_eq!(
        keymap::action_label("input::SelectAll"),
        "Input: Select All"
    );
    assert_eq!(
        keymap::action_label("session_groups::RenameSidebarItem"),
        "Session Groups: Rename Sidebar Item"
    );
}

#[test]
fn only_the_tables_actions_are_forwarded_as_workspace_commands() {
    assert!(is_command_action(&ToggleSidebar));
    assert!(is_command_action(&ActivateTab(3)));
    assert!(is_command_action(&lightbox::ZoomIn));
    assert!(!is_command_action(&FocusNext));
    assert!(!is_command_action(&FocusPrevious));
    assert!(!is_command_action(&crate::ui::DismissMenu));
}
