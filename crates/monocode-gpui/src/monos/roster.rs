use super::Monos;
use crate::conversation::Conversation;
use gpui::{Context, Entity, Subscription, WeakEntity};
use monocode_core::mono::{Message, Mono, Roster};
use std::collections::{HashMap, HashSet};

/// Store writes that land in the order they were made. A bridge call's
/// receipt and reply queue behind the roster save that call made, so an agent
/// only hears a change succeeded once that change is on disk.
#[derive(Default)]
pub(super) struct Writes(Option<gpui::Task<()>>);

impl Writes {
    pub(super) fn push(
        &mut self,
        cx: &mut Context<Monos>,
        write: impl AsyncFnOnce(WeakEntity<Monos>, &mut gpui::AsyncApp) + 'static,
    ) {
        let previous = self.0.take();
        self.0 = Some(cx.spawn(async move |this, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            write(this, cx).await;
        }));
    }
}

/// Mono identities, active selection, live chat entities and message delivery state.
pub(super) struct State {
    pub(super) data: Roster,
    /// False if loading the persisted roster failed, so image sweeps do not
    /// delete Mono backgrounds they could not read.
    pub(super) loaded: bool,
    pub(super) active: Option<String>,
    pub(super) chats: HashMap<String, Entity<Conversation>>,
    /// What each open chat's events drive, dropped with the chat.
    chat_observations: HashMap<String, Vec<Subscription>>,
    pub(super) loading_chats: HashSet<String>,
    /// Bumped when a Mono's chat is replaced, so a load begun before is dropped.
    pub(super) chat_loads: HashMap<String, u64>,
    pub(super) writes: Writes,
    /// Edits the next roster write has not yet taken.
    pub(super) unsaved: bool,
    /// Discarded outbox entries whose `pending_mono_steers` holds may release
    /// only after the roster write removing them lands on disk.
    pub(super) discarded_steers: Vec<(i64, String)>,
    /// Roster writes sent to the store.
    #[cfg(test)]
    pub(super) writes_sent: usize,
    pub(super) persisted_messages: HashSet<String>,
    /// Failed messages the user retried: each waits for the running turn to
    /// finish and goes out as its own turn, never steered into a newer one.
    pub(super) retried: HashSet<String>,
    pub(super) failed_reports: HashSet<String>,
    pub(super) inflight: HashMap<String, Message>,
}

impl State {
    pub(super) fn new(data: Roster, active: Option<String>, loaded: bool) -> Self {
        let persisted_messages = data
            .monos
            .iter()
            .flat_map(|m| m.outbox.iter().map(|q| q.id.clone()))
            .collect();
        Self {
            data,
            loaded,
            active,
            chats: HashMap::new(),
            chat_observations: HashMap::new(),
            loading_chats: HashSet::new(),
            chat_loads: HashMap::new(),
            writes: Writes::default(),
            unsaved: false,
            discarded_steers: Vec::new(),
            #[cfg(test)]
            writes_sent: 0,
            persisted_messages,
            retried: HashSet::new(),
            failed_reports: HashSet::new(),
            inflight: HashMap::new(),
        }
    }

    pub(super) fn insert_chat(
        &mut self,
        id: String,
        view: Entity<Conversation>,
        observations: Vec<Subscription>,
    ) {
        self.chat_observations.insert(id.clone(), observations);
        self.chats.insert(id, view);
    }

    pub(super) fn remove_chat(&mut self, id: &str) -> Option<Entity<Conversation>> {
        self.chat_observations.remove(id);
        self.chats.remove(id)
    }

    #[cfg(test)]
    pub(super) fn chat_observation_count(&self) -> usize {
        self.chat_observations.values().map(Vec::len).sum()
    }

    pub(super) fn get(&self, id: &str) -> Option<&Mono> {
        self.data.get(id)
    }

    pub(super) fn get_mut(&mut self, id: &str) -> Option<&mut Mono> {
        self.data.get_mut(id)
    }

    pub(super) fn current(&self) -> Option<&Mono> {
        self.active.as_deref().and_then(|id| self.data.get(id))
    }

    pub(super) fn chat(&self) -> Option<Entity<Conversation>> {
        self.active
            .as_ref()
            .and_then(|id| self.chats.get(id))
            .cloned()
    }

    pub(super) fn open_chat(&self, id: &str) -> Option<Entity<Conversation>> {
        self.chats.get(id).cloned()
    }
}
