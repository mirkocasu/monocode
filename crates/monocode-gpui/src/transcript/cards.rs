//! The rows of a Mono's chat that only the Mono feature knows how to draw.
//! The host hands the chat its drawing functions, so the transcript names
//! nothing from it.
use super::*;
use gpui::AnyElement;
use serde_json::Value;

/// What a card asked for, as the Mono feature understands it.
pub(crate) struct CardAction(pub Value);
impl gpui::EventEmitter<CardAction> for TranscriptView {}

#[derive(Clone, Copy)]
pub(crate) struct Cards {
    /// A card the Mono posted, with the reply sent after it, if any.
    pub card: fn(&Value, Option<&str>, &mut Context<TranscriptView>) -> AnyElement,
    /// The card of a session the Mono launched.
    pub launch: fn(i64, Option<&LaunchView>, &mut Context<TranscriptView>) -> AnyElement,
    /// The Mono's mascot on its signature.
    pub avatar: fn(&str, u32) -> AnyElement,
}

/// Plain stand-ins, sized like the real cards.
#[cfg(test)]
pub(crate) fn stub() -> Cards {
    Cards {
        card: |value, _, _| {
            div()
                .debug_selector(|| "mono-artifact-card".into())
                .h(px(if value["type"] == "choices" { 24. } else { 38. }))
                .into_any_element()
        },
        launch: |id, _, _| {
            div()
                .debug_selector(move || format!("mono-launch-card-{id}"))
                .h(px(40.))
                .into_any_element()
        },
        avatar: |_, _| div().size(px(14.)).into_any_element(),
    }
}
