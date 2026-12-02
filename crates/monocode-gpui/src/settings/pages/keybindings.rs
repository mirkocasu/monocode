//! The command table's rows, filter and shortcut recorder.
use crate::ui::icon;
use crate::{
    commands::{self, Command},
    input::Input,
    settings::{Preferences, SettingsView},
    theme::*,
};
use gpui::{AnyElement, Context, Entity, FocusHandle, FontWeight, Role, div, prelude::*, px};

pub(in crate::settings) struct KeybindingsState {
    pub(in crate::settings) filter: Entity<Input>,
    pub(in crate::settings) query: String,
    pub(in crate::settings) recording: Option<String>,
    pub(in crate::settings) preview: String,
    pub(in crate::settings) recorder_focus: FocusHandle,
    pub(in crate::settings) error: Option<String>,
}
/// What General tells the user to press for the quick composer.
pub(super) fn quick_composer_note(p: &Preferences) -> String {
    match commands::QUICK_COMPOSER.label(&p.keybindings) {
        Some(keys) => format!(
            "Press {keys} from any app. Return starts a session in the background; ⌘Return opens it. Change the shortcut in Keybindings."
        ),
        None => "Its shortcut is disabled. Return starts a session in the background; ⌘Return opens it. Set a shortcut in Keybindings.".into(),
    }
}
impl SettingsView {
    pub(super) fn keybindings_page(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let query = self.keybindings.query.trim().to_lowercase();
        let rows: Vec<&'static Command> = commands::ALL
            .iter()
            .copied()
            .filter(|r| cfg!(target_os = "macos") || !std::ptr::eq(*r, &commands::QUICK_COMPOSER))
            .filter(|r| {
                format!("{} {} {}", r.name, self.binding_label(r), r.when)
                    .to_lowercase()
                    .contains(&query)
            })
            .collect();
        let action = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(content(0.4))
                    .child(format!(
                        "{} {}",
                        rows.len(),
                        if rows.len() == 1 {
                            "binding"
                        } else {
                            "bindings"
                        }
                    )),
            )
            .child(
                div()
                    .h(px(28.))
                    .w(px(176.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(content(0.1))
                    .px_2()
                    .child(icon("search-01", 14.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(self.keybindings.filter.clone()),
                    ),
            )
            .into_any_element();
        let mut children = vec![
            div()
                .flex()
                .items_center()
                .border_b_1()
                .border_color(content(0.1))
                .bg(content(0.05))
                .px_4()
                .py_2()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(content(0.4))
                .child(div().min_w_0().flex_1().child("COMMAND"))
                .child(div().w(px(160.)).flex_shrink_0().child("KEYBINDING"))
                .child(div().w(px(112.)).flex_shrink_0().child("WHEN"))
                .into_any_element(),
        ];
        if rows.is_empty() {
            children.push(super::super::widgets::note("No matching bindings"));
        }
        for row in rows {
            let command = row.name;
            let recording = self.keybindings.recording.as_deref() == Some(command);
            let modified = !row.fixed && self.prefs.keybindings.contains_key(command);
            let disabled = !row.fixed && self.prefs.keybindings.get(command) == Some(&None);
            let label = if recording {
                if self.keybindings.preview.is_empty() {
                    "Record…".into()
                } else {
                    self.keybindings.preview.clone()
                }
            } else {
                self.binding_label(row)
            };
            children.push(
                div()
                    .h(px(44.))
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(content(0.05))
                    .px_4()
                    .text_size(px(12.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_color(content(if disabled { 0.45 } else { 1. }))
                            .child(command),
                    )
                    .child(
                        div()
                            .w(px(160.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .child(
                                div()
                                    .id(gpui::SharedString::from(format!("shortcut-{command}")))
                                    .debug_selector(move || format!("shortcut-{command}"))
                                    .role(if row.fixed { Role::Label } else { Role::Button })
                                    .aria_label(format!("Change {command} shortcut"))
                                    .h(px(24.))
                                    .w(px(112.))
                                    .flex()
                                    .items_center()
                                    .truncate()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(if recording {
                                        accent_color()
                                    } else {
                                        content(0.15)
                                    })
                                    .px(px(6.))
                                    .font_family(crate::fonts::mono())
                                    .text_size(px(11.))
                                    .text_color(content(if disabled {
                                        0.35
                                    } else if row.fixed {
                                        0.6
                                    } else {
                                        0.8
                                    }))
                                    .child(label)
                                    .when(!row.fixed, |d| {
                                        d.cursor_pointer().hover(|s| s.bg(content(0.1))).on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.keybindings.recording = Some(command.into());
                                                this.keybindings.preview.clear();
                                                this.keybindings.error = None;
                                                window.focus(&this.keybindings.recorder_focus, cx);
                                                cx.notify();
                                            }),
                                        )
                                    }),
                            )
                            .when(modified, |d| {
                                d.child(
                                    div()
                                        .id(gpui::SharedString::from(format!("reset-{command}")))
                                        .debug_selector(move || format!("reset-shortcut-{command}"))
                                        .role(Role::Button)
                                        .aria_label(format!("Reset {command} shortcut"))
                                        .p_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(content(0.1)))
                                        .child(icon("rotate-ccw", 14.))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.update(cx, |p| {
                                                p.keybindings.remove(command);
                                            })
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w(px(112.))
                            .flex_shrink_0()
                            .truncate()
                            .font_family(crate::fonts::mono())
                            .text_size(px(11.))
                            .text_color(content(0.4))
                            .child(row.when),
                    )
                    .into_any_element(),
            );
        }
        if let Some(error) = &self.keybindings.error {
            children.push(
                div()
                    .px_4()
                    .py_2()
                    .text_size(px(11.))
                    .text_color(gpui::rgb(crate::ui::DANGER))
                    .child(error.clone())
                    .into_any_element(),
            );
        }
        vec![self.group(None,true,"Shortcuts",Some("Click a shortcut to record new keys. Press Delete while recording to disable it.".into()),Some(action),children)]
    }
    fn binding_label(&self, row: &Command) -> String {
        row.label(&self.prefs.keybindings)
            .unwrap_or_else(|| "Disabled".into())
    }
    pub(in crate::settings) fn record_key(
        &mut self,
        key: &gpui::Keystroke,
        cx: &mut Context<Self>,
    ) {
        let Some(command) = self.keybindings.recording.clone() else {
            return;
        };
        cx.stop_propagation();
        if key.key == "escape" || key.key == "tab" {
            self.keybindings.recording = None;
            cx.notify();
            return;
        }
        if matches!(
            key.key.as_str(),
            "platform" | "control" | "alt" | "shift" | "function"
        ) {
            return;
        }
        let bare = !key.modifiers.platform
            && !key.modifiers.control
            && !key.modifiers.alt
            && !key.modifiers.shift;
        if bare && matches!(key.key.as_str(), "backspace" | "delete") {
            self.keybindings.recording = None;
            self.update(cx, |p| {
                p.keybindings.insert(command, None);
            });
            return;
        }
        let shortcut = key.unparse();
        self.keybindings.preview = commands::keys_label(&shortcut);
        if bare || (!key.modifiers.platform && !key.modifiers.control && !key.modifiers.alt) {
            self.keybindings.error = Some("Use Command, Control, or Option with a key.".into());
            cx.notify();
            return;
        }
        let Some(row) = Command::named(&command) else {
            self.keybindings.recording = None;
            cx.notify();
            return;
        };
        if let Some(other) = commands::conflict(row, &shortcut, &self.prefs.keybindings, cx) {
            self.keybindings.error = Some(format!("Already used by {other}"));
            cx.notify();
            return;
        }
        self.keybindings.recording = None;
        self.keybindings.error = None;
        self.update(cx, |p| {
            p.keybindings.insert(command, Some(shortcut));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disabled_quick_composer_shortcut_reads_as_disabled() {
        let mut prefs = Preferences::default();
        assert!(quick_composer_note(&prefs).starts_with("Press "));
        prefs
            .keybindings
            .insert(commands::QUICK_COMPOSER.name.into(), None);
        let note = quick_composer_note(&prefs);
        assert!(note.starts_with("Its shortcut is disabled."), "{note}");
        assert!(!note.contains("Space"));
    }
}
