//! The composer toolbar pieces the session and Mono composers share.
use super::*;
use crate::ui::{fast_bolt, icon, provider_icon};

fn access_icon(mode: AccessMode) -> &'static str {
    ACCESS_MODES
        .iter()
        .find(|(id, ..)| *id == mode.id())
        .map_or("square-lock", |(.., glyph)| glyph)
}

impl Conversation {
    /// The model pill, its setting pills when they sit beside it, and the
    /// access pill.
    pub(super) fn model_and_access_pills(
        &mut self,
        model_id: &'static str,
        access_id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let beside = cx
            .try_global::<crate::settings::Preferences>()
            .is_some_and(|p| p.model_controls == "beside");
        let trigger_effort = (!beside).then(|| self.trigger_effort_label()).flatten();
        let trigger_fast = self.trigger_fast(beside);
        let controls = if beside {
            self.model_controls(cx)
        } else {
            Vec::new()
        };
        let kind = Kind::from_id(&self.summary.provider);
        let models_open = self.menu_is(ComposerMenu::Model)
            || self.menu_is(ComposerMenu::Recent)
            || self.mono_ui.models.is_some();
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap_1()
            .child(
                tool_pill(model_id, "Model")
                    .debug_selector(move || model_id.into())
                    .min_w_0()
                    .max_w(px(220.))
                    .flex_shrink(1.)
                    .aria_label(format!(
                        "{}, {}{}",
                        kind.label(),
                        self.model_label(),
                        trigger_effort
                            .as_ref()
                            .map(|effort| format!(", effort {effort}"))
                            .unwrap_or_default()
                    ))
                    .aria_expanded(models_open)
                    .child(self.model_anchor.probe())
                    .on_click(cx.listener(|this, _, window, cx| {
                        // A Mono's trigger always opens its list afresh.
                        if this.settings.mono.is_some() {
                            this.mono_ui.models = None;
                        }
                        this.toggle_menu(ComposerMenu::Model, window, cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_recent_models(window, cx)
                        }),
                    )
                    .child(provider_icon(&self.summary.provider, 16.))
                    .child(pill_label(self.model_label()))
                    .when_some(trigger_effort, |d, effort| {
                        d.child(
                            div()
                                .debug_selector(move || format!("{model_id}-effort"))
                                .flex_shrink_0()
                                .text_size(px(11.))
                                .text_color(content(0.5))
                                .child(effort),
                        )
                    })
                    .when(trigger_fast, |d| d.child(fast_bolt()))
                    .child(icon("chevron-down", 12.)),
            )
            .children(controls)
            .child(
                tool_pill(access_id, "Access")
                    .aria_label(format!("Access, {}", self.settings.access.label()))
                    .aria_expanded(self.menu_is(ComposerMenu::Access))
                    .child(self.access_anchor.probe())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_menu(ComposerMenu::Access, window, cx)
                    }))
                    .child(icon(access_icon(self.settings.access), 14.).text_color(
                        if self.settings.access == AccessMode::FullAccess {
                            crate::ui::tinted(crate::ui::WARNING, 0.9)
                        } else {
                            content(1.)
                        },
                    ))
                    .child(pill_label(self.settings.access.label()))
                    .child(icon("chevron-down", 12.)),
            )
    }

    /// The context ring with its hover tooltip.
    pub(super) fn context_meter(
        &self,
        id: &'static str,
        tooltip: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let ratio = self.context.and_then(|usage| usage.ratio());
        let headline = ratio
            .map(|r| format!("{:.0}% context used", r * 100.))
            .unwrap_or_else(|| "No context used yet".into());
        let detail = self.context.map(|usage| {
            format!(
                "{} / {} tokens",
                monocode_core::context::format_tokens(usage.used),
                monocode_core::context::format_tokens(usage.window.unwrap_or(0))
            )
        });
        div()
            .id(id)
            .role(Role::Image)
            .aria_label(format!(
                "{headline}{}",
                detail
                    .as_ref()
                    .map(|s| format!(", {s}"))
                    .unwrap_or_default()
            ))
            .child(self.context_anchor.probe())
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.context_hovered = *hovered;
                cx.notify();
            }))
            .child(crate::context_meter::ring(ratio.unwrap_or(0.)))
            .when(self.context_hovered, |d| {
                d.child(
                    popover(tooltip, Anchor::Slot(self.context_anchor.clone()))
                        .side(Side::Top)
                        .align(Align::End)
                        .max_width(240.)
                        .padding(10.)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .text_color(content(1.))
                                .child(headline)
                                .when_some(detail, |d, detail| {
                                    d.child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(content(0.5))
                                            .child(detail),
                                    )
                                }),
                        ),
                )
            })
    }
}
