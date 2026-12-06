use super::Monos;
use crate::conversation::Conversation;
use gpui::{Context, Entity, Window};

impl Monos {
    pub(crate) fn search_conversations(&self) -> Vec<Entity<Conversation>> {
        self.roster
            .chats
            .values()
            .chain(self.scheduler.running.values().map(|r| &r.view))
            .cloned()
            .collect()
    }
    pub(crate) fn open_search_session(
        &mut self,
        session: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Conversation>> {
        let id = self.roster.data.of_session(session)?.id.clone();
        self.open(&id, window, cx);
        self.roster.chats.get(&id).cloned()
    }
}
