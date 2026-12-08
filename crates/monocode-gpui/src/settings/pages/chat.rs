//! The Chat page.
use crate::settings::SettingsView;
use gpui::{AnyElement, Context};

impl SettingsView {
    pub(super) fn chat_page(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = &self.prefs;
        let transcript = vec![
            self.row(
                Some("transcript-layout"),
                true,
                "Transcript layout",
                Some("Show prompts at full width or as right-aligned chat bubbles.".into()),
                vec![self.segmented(
                    "transcript-layout",
                    "Transcript layout",
                    p.transcript_layout_mode().id(),
                    &[
                        (crate::settings::TranscriptLayout::Full.id(), "Full width"),
                        (crate::settings::TranscriptLayout::Chat.id(), "Chat"),
                    ],
                    cx,
                    |this, v, cx| this.update(cx, |p| p.transcript_layout = v.into()),
                )],
            ),
            self.row(
                Some("anchor-prompts"),
                false,
                "Anchor prompts to top",
                Some("Place new prompts at the top, with replies below.".into()),
                self.toggle(
                    "anchor-prompts",
                    "Anchor prompts to top",
                    p.anchor_prompts,
                    false,
                    cx,
                    |this, on, cx| this.update(cx, |p| p.anchor_prompts = on),
                ),
            ),
            self.row(
                Some("paced-reveal"),
                false,
                "Smooth text reveal",
                Some("Reveal incoming text gradually.".into()),
                self.toggle(
                    "paced-reveal",
                    "Smooth text reveal",
                    p.paced_reveal,
                    false,
                    cx,
                    |this, on, cx| this.update(cx, |p| p.paced_reveal = on),
                ),
            ),
            self.row(
                Some("collapse-tool-groups"),
                false,
                "Collapse tool groups",
                Some("Keep tool groups closed, even while they run. Click a group to see its steps.".into()),
                self.toggle(
                    "collapse-tool-groups",
                    "Collapse tool groups",
                    p.collapse_tool_groups,
                    false,
                    cx,
                    |this, on, cx| this.update(cx, |p| p.collapse_tool_groups = on),
                ),
            ),
            self.row(
                Some("fold-finished-work"),
                false,
                "Fold finished work",
                Some("Fold a finished reply's tool calls under \"worked for\". Turn off to keep text and tool groups inline.".into()),
                self.toggle(
                    "fold-finished-work",
                    "Fold finished work",
                    p.fold_finished_work,
                    false,
                    cx,
                    |this, on, cx| this.update(cx, |p| p.fold_finished_work = on),
                ),
            ),
        ];
        let composer = vec![
            self.row(
                Some("follow-up"),
                true,
                "Follow-up behavior",
                Some("Queue follow-ups until the agent finishes, or steer the active turn immediately. Antigravity always queues; the alternate send steers it.".into()),
                vec![self.segmented(
                    "follow-up",
                    "Follow-up behavior",
                    p.follow_up_mode().id(),
                    &[
                        (crate::settings::FollowUpMode::Queue.id(), "Queue"),
                        (crate::settings::FollowUpMode::Steer.id(), "Steer"),
                    ],
                    cx,
                    |this, v, cx| this.update(cx, |p| p.follow_up = v.into()),
                )],
            ),
            self.row(
                Some("model-controls"),
                false,
                "Model controls",
                Some("Show model options beside the picker instead of inside the model menu.".into()),
                vec![self.segmented(
                    "model-controls",
                    "Model controls",
                    p.model_controls_mode().id(),
                    &[
                        (crate::settings::ModelControls::Menu.id(), "Menu"),
                        (crate::settings::ModelControls::Beside.id(), "Beside"),
                    ],
                    cx,
                    |this, v, cx| this.update(cx, |p| p.model_controls = v.into()),
                )],
            ),
            self.row(
                Some("composer-autocorrect"),
                false,
                "Autocorrect",
                Some("Spell check and autocorrect prompts.".into()),
                self.toggle(
                    "composer-autocorrect",
                    "Autocorrect",
                    p.autocorrect,
                    false,
                    cx,
                    |this, on, cx| this.update(cx, |p| p.autocorrect = on),
                ),
            ),
        ];
        let editor = vec![self.row(
            Some("format-on-save"),
            true,
            "Format on save",
            Some("Format supported files with Prettier before saving.".into()),
            self.toggle(
                "format-on-save",
                "Format on save",
                p.format_on_save,
                false,
                cx,
                |this, on, cx| this.update(cx, |p| p.format_on_save = on),
            ),
        )];
        let review = vec![self.row(
            Some("diff-view"),
            true,
            "Diff view",
            Some("Review changes in the editor or in a combined diff.".into()),
            vec![self.segmented(
                "diff-view",
                "Diff view",
                p.diff_view_mode().id(),
                &[
                    (crate::settings::DiffViewMode::Editor.id(), "Editor"),
                    (crate::settings::DiffViewMode::Unified.id(), "Unified"),
                ],
                cx,
                |this, v, cx| this.update(cx, |p| p.diff_view = v.into()),
            )],
        )];
        let extras = vec![
            self.row(
                Some("composer-mascot"),
                true,
                "Composer mascot",
                Some("Show the project mascot while an agent works.".into()),
                self.toggle(
                    "composer-mascot",
                    "Composer mascot",
                    p.composer_mascot,
                    false,
                    cx,
                    |this, on, cx| this.update(cx, |p| p.composer_mascot = on),
                ),
            ),
            self.row(
                Some("empty-session"),
                false,
                "Empty session",
                Some("Stir dithered ink, play a game, or leave it blank.".into()),
                vec![self.segmented(
                    "empty-session",
                    "Empty session",
                    p.empty_session_fill().id(),
                    &[
                        (crate::settings::EmptySession::Ink.id(), "Ink"),
                        (crate::settings::EmptySession::Games.id(), "Games"),
                        (crate::settings::EmptySession::None.id(), "Off"),
                    ],
                    cx,
                    |this, v, cx| this.update(cx, |p| p.empty_session = v.into()),
                )],
            ),
        ];
        vec![
            self.group(None, true, "Transcript", None, None, transcript),
            self.group(None, false, "Composer", None, None, composer),
            self.group(None, false, "Editor", None, None, editor),
            self.group(None, false, "Code review", None, None, review),
            self.group(None, false, "Extras", None, None, extras),
        ]
    }
}
