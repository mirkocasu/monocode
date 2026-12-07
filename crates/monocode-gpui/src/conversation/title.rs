//! Background session names never join or rewrite the user's provider history.
use super::{Conversation, SessionChanged};
use gpui::Context;
use monocode_core::{
    provider::Kind,
    session_title::{TextModel, display_title},
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// The title a session is created with and keeps until it is named.
pub(super) fn placeholder(kind: Kind) -> String {
    format!("New {} session", kind.label())
}

impl Conversation {
    /// Every form `display_title` shows as "New session": older stores named
    /// a new session after its provider alone.
    pub(super) fn untitled(&self) -> bool {
        let kind = Kind::from_id(&self.summary.provider);
        let title = &self.summary.title;
        *title == self.summary.provider || title == kind.label() || *title == placeholder(kind)
    }
    /// The background model picked in Settings, else this session's harness.
    /// Only the session's own provider reuses the session's account.
    pub(super) fn background_text_model(&self, cx: &gpui::App) -> TextModel {
        let kind = Kind::from_id(&self.summary.provider);
        let account = self.settings.account.clone();
        let chosen = cx
            .try_global::<crate::settings::Preferences>()
            .and_then(|p| p.background_text_model());
        match chosen {
            Some((chosen, model)) => TextModel {
                account: if chosen == kind {
                    account
                } else {
                    crate::accounts::get(cx)
                        .map(|center| center.read(cx).selected(chosen, &self.summary.cwd))
                        .unwrap_or_default()
                },
                kind: chosen,
                model,
            },
            None => TextModel::automatic(kind, account),
        }
    }
    /// The harness prefix belongs to persistence, while every conversation
    /// headline shows only the user's title.
    pub(crate) fn display_title(&self) -> String {
        display_title(&self.summary.title, &self.summary.provider).replace('\n', " ")
    }
    pub(crate) fn rename(&mut self, title: String, cx: &mut Context<Self>) {
        self.cancel_title_generation();
        self.summary.title = title;
        cx.emit(SessionChanged::Title);
        cx.notify();
    }
    pub(super) fn cancel_title_generation(&mut self) {
        self.turn.cancel_title();
    }
    pub(super) fn generate_title(&mut self, message: &str, cx: &mut Context<Self>) {
        if self.summary.has_messages || self.mono.is_active() || !self.untitled() {
            return;
        }
        self.cancel_title_generation();
        let placeholder = self.summary.title.clone();
        let seed = message
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(42)
            .collect::<String>();
        if seed.is_empty() {
            return;
        }
        self.summary.title = seed.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.turn.set_title_cancel(cancel.clone());
        let text = self.background_text_model(cx);
        let cwd = self.execution_cwd().to_owned();
        let message = message.to_owned();
        let id = self.summary.id;
        let store = self.store.clone();
        let outside = crate::outside::get(cx);
        let expected = seed.clone();
        let flag = cancel.clone();
        let work = cx.background_executor().spawn(async move {
            // Persist the fallback before generation so a fast response cannot
            // race its initial write, and never overwrite a saved manual name.
            let titled = store
                .remote()
                .replace_title(id, &placeholder, &expected)
                .unwrap_or(false);
            let generated = outside
                .as_ref()
                .filter(|_| titled)
                .and_then(|outside| outside.title(text, Path::new(&cwd), &message, flag));
            // A pasted issue or PR links the session even when a manual name
            // kept the title.
            let linked = match &outside {
                Some(outside) => outside.work_item(
                    &message,
                    Path::new(&cwd),
                    generated.as_ref().and_then(|g| g.work_item.as_ref()),
                ),
                None => monocode_core::session_groups::parse_github_work_item(&message),
            };
            (generated, linked)
        });
        cx.spawn(async move |this, cx| {
            let (generated, linked) = work.await;
            let _ = this.update(cx, |this, cx| {
                if !cancel.load(Ordering::Relaxed)
                    && let Some(generated) = generated
                {
                    this.apply_generated_title(&seed, generated.title, cx);
                }
                if let Some(item) = linked {
                    this.link_first_work_item(item, cx);
                }
            });
        })
        .detach();
    }
    /// Links only an unlinked session: a manual or inbox link always wins.
    pub(super) fn link_first_work_item(
        &mut self,
        item: monocode_core::session_groups::WorkItem,
        cx: &mut Context<Self>,
    ) {
        if self.summary.work_item.is_some() {
            return;
        }
        self.save_work_item(item, cx);
    }
    /// Links the session to a pull request opened by a completed tool call in
    /// `update`, before `apply_update` moves `update.rows` into the transcript.
    pub(super) fn link_opened_pull_request_from_update(
        &mut self,
        update: &crate::runtime::Update,
        run: &super::Run,
        cx: &mut Context<Self>,
    ) {
        if self.turn.submission_generation() != run.generation {
            return;
        }
        if self.turn.stopping() && !update.finished() {
            return;
        }
        let opened = update
            .rows
            .iter()
            .filter(|row| row.role == monocode_core::transcript::Role::Tool)
            .filter_map(|row| serde_json::from_str(&row.text).ok())
            .find_map(|tool| monocode_core::session_groups::opened_pull_request(&tool));
        if let Some(item) = opened {
            self.link_opened_pull_request(item, cx);
        }
    }
    /// A pull request the agent opened outranks an issue link but never
    /// another pull request: the first one stays.
    pub(super) fn link_opened_pull_request(
        &mut self,
        item: monocode_core::session_groups::WorkItem,
        cx: &mut Context<Self>,
    ) {
        if self
            .summary
            .work_item
            .as_ref()
            .is_some_and(|linked| linked.kind == "pr")
        {
            return;
        }
        self.save_work_item(item, cx);
    }
    fn save_work_item(
        &mut self,
        item: monocode_core::session_groups::WorkItem,
        cx: &mut Context<Self>,
    ) {
        self.summary.work_item = Some(item.clone());
        let (done_tx, done_rx) = async_channel::bounded(1);
        let prev = self.work_item_write.replace(done_rx);
        let store = self.store.clone();
        let id = self.summary.id;
        cx.background_executor()
            .spawn(async move {
                if let Some(prev) = prev {
                    let _ = prev.recv().await;
                }
                let _ = store.remote().set_work_item(id, Some(&item));
                drop(done_tx);
            })
            .detach();
        cx.emit(SessionChanged::Summary);
        cx.notify();
    }
    pub(super) fn apply_generated_title(
        &mut self,
        seed: &str,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if self.summary.title != seed {
            return;
        }
        self.summary.title = title.clone();
        let store = self.store.clone();
        let id = self.summary.id;
        let seed = seed.to_owned();
        cx.background_executor()
            .spawn(async move {
                let _ = store.remote().replace_title(id, &seed, &title);
            })
            .detach();
        cx.emit(SessionChanged::Title);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::Conversation;
    use crate::store::{Database, locked};
    use gpui::prelude::*;
    use monocode_core::session_title::display_title;
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    #[test]
    fn presentation_removes_only_the_sessions_own_canonical_provider_prefix() {
        assert_eq!(display_title("codex · Fix sidebar", "codex"), "Fix sidebar");
        assert_eq!(
            display_title("claude · Fix sidebar", "claude"),
            "Fix sidebar"
        );
        assert_eq!(
            display_title("claude · Notes about Claude", "codex"),
            "claude · Notes about Claude"
        );
        assert_eq!(
            display_title("My codex · notes", "codex"),
            "My codex · notes"
        );
        assert_eq!(
            display_title("New feature proposal", "codex"),
            "New feature proposal"
        );
        for title in ["codex", "Codex", "New Codex session"] {
            assert_eq!(display_title(title, "codex"), "New session");
        }
    }
    #[gpui::test]
    fn a_named_title_and_linked_issue_come_from_the_outside_services(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store).unwrap().create("codex", "/tmp").unwrap();
        cx.update(|cx| {
            crate::outside::install(
                Arc::new(crate::outside::fake::Fake {
                    title: Some("Fix the login redirect".into()),
                    ..Default::default()
                }),
                cx,
            )
        });
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        view.update(cx, |v, cx| {
            v.generate_title("login sends me home https://github.com/a/b/issues/7", cx);
            assert_eq!(
                v.summary.title,
                "login sends me home https://github.com/a/b"
            );
        });
        cx.run_until_parked();
        view.update(cx, |v, _| {
            assert_eq!(v.summary.title, "Fix the login redirect");
            assert_eq!(v.summary.work_item.as_ref().map(|i| i.number), Some(7));
        });
    }
    #[gpui::test]
    fn without_the_outside_services_the_seed_stays_and_only_pasted_links_attach(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store).unwrap().create("codex", "/tmp").unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        view.update(cx, |v, cx| {
            v.generate_title("see https://github.com/a/b/pull/9", cx)
        });
        cx.run_until_parked();
        view.update(cx, |v, _| {
            assert_eq!(v.summary.title, "see https://github.com/a/b/pull/9");
            assert_eq!(v.summary.work_item.as_ref().map(|i| i.number), Some(9));
        });
    }
    #[gpui::test]
    fn late_generated_titles_preserve_manual_names_and_conversation_history(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store).unwrap().create("codex", "/tmp").unwrap();
        let id = summary.id;
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        view.update(cx, |v, cx| {
            v.summary.title = "The first prompt".into();
            v.apply_generated_title("The first prompt", "Improve session filtering".into(), cx);
        });
        cx.run_until_parked();
        view.update(cx, |v, cx| {
            assert_eq!(v.summary.title, "Improve session filtering");
            let cancelled = Arc::new(AtomicBool::new(false));
            v.turn.set_title_cancel(cancelled.clone());
            v.rename("My session name".into(), cx);
            assert!(cancelled.load(Ordering::Relaxed));
            v.apply_generated_title(
                "Improve session filtering",
                "Late generated title".into(),
                cx,
            );
            assert_eq!(v.summary.title, "My session name");
        });
        assert!(locked(&store).unwrap().load(id).unwrap().rows.is_empty());
    }
    #[gpui::test]
    fn first_prompts_link_a_pasted_pull_request_without_replacing_a_link(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let prompt = "hey lets review this pr\n\nhttps://github.com/acme/app/pull/1142 its for the native one";
        let fresh = |cx: &mut gpui::TestAppContext| {
            let mut summary = locked(&store).unwrap().create("codex", "/tmp").unwrap();
            summary.title = "New Codex session".into();
            locked(&store)
                .unwrap()
                .title(summary.id, &summary.title)
                .unwrap();
            cx.new(|cx| Conversation::new(summary, store.clone(), cx))
        };

        let view = fresh(cx);
        view.update(cx, |v, cx| v.generate_title(prompt, cx));
        cx.run_until_parked();
        let id = view.read_with(cx, |v, _| v.summary.id);
        let linked = view
            .read_with(cx, |v, _| v.summary.work_item.clone())
            .unwrap();
        assert_eq!((linked.kind.as_str(), linked.number), ("pr", 1142));
        assert_eq!(linked.url, "https://github.com/acme/app/pull/1142");
        let saved = locked(&store).unwrap().sessions().unwrap();
        let saved = saved.into_iter().find(|s| s.id == id).unwrap();
        assert_eq!(saved.work_item, Some(linked));

        let view = fresh(cx);
        let manual = monocode_core::session_groups::parse_github_work_item(
            "https://github.com/a/b/issues/7",
        );
        view.update(cx, |v, cx| {
            v.summary.work_item = manual.clone();
            v.generate_title(prompt, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.summary.work_item.clone()),
            manual
        );
    }
    #[gpui::test]
    fn an_opened_pull_request_replaces_an_issue_link_but_not_an_earlier_pull_request(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store).unwrap().create("claude", "/tmp").unwrap();
        let id = summary.id;
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        let item = |url: &str| monocode_core::session_groups::parse_github_work_item(url).unwrap();
        let (issue, first, second) = (
            item("https://github.com/acme/app/issues/7"),
            item("https://github.com/acme/app/pull/12"),
            item("https://github.com/acme/app/pull/13"),
        );
        view.update(cx, |v, cx| {
            // Queue both an issue write and a PR write back to back; serialized
            // writes guarantee the PR link wins in storage too.
            v.link_first_work_item(issue, cx);
            v.link_opened_pull_request(first.clone(), cx);
            v.link_opened_pull_request(second, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.summary.work_item.clone()),
            Some(first.clone())
        );
        let saved = locked(&store).unwrap().sessions().unwrap();
        let saved = saved.into_iter().find(|s| s.id == id).unwrap();
        assert_eq!(saved.work_item, Some(first));
    }
    #[gpui::test]
    fn opened_pull_request_from_update_links_completed_tool_row(cx: &mut gpui::TestAppContext) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        let summary = locked(&store).unwrap().create("claude", "/tmp").unwrap();
        let id = summary.id;
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        let mut tool = monocode_core::tool::ToolCall::new("t1", "Bash");
        tool.input = serde_json::json!({"command": "gh pr create --fill"}).to_string();
        tool.output = "https://github.com/acme/app/pull/99\n".into();
        tool.state = monocode_core::tool::ToolState::Completed;
        let row = monocode_core::transcript::Row {
            role: monocode_core::transcript::Role::Tool,
            text: serde_json::to_string(&tool).unwrap(),
            first: true,
            sent_at: None,
            action: None,
        };
        let update = crate::runtime::Update::rows(0, &[row], "Working…");
        view.update(cx, |v, cx| {
            let run = crate::conversation::Run {
                generation: v.turn.submission_generation(),
                source_provider: "claude".into(),
                source_account: String::new(),
                worktree_message: String::new(),
                model_id: None,
            };
            v.link_opened_pull_request_from_update(&update, &run, cx);
        });
        cx.run_until_parked();
        let expected = monocode_core::session_groups::parse_github_work_item(
            "https://github.com/acme/app/pull/99",
        )
        .unwrap();
        assert_eq!(
            view.read_with(cx, |v, _| v.summary.work_item.clone()),
            Some(expected.clone())
        );
        let saved = locked(&store).unwrap().sessions().unwrap();
        let saved = saved.into_iter().find(|s| s.id == id).unwrap();
        assert_eq!(saved.work_item, Some(expected));
    }
}
