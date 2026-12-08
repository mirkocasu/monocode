//! What a turn's worker tells the conversation, and how a burst of it is folded
//! into one change.
use monocode_core::{
    agent::{Approval, Handoff, Question, TurnMetrics},
    context::Usage,
    provider,
    transcript::Row,
    usage::Limit,
};
use std::collections::HashMap;

/// How a turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// Finished or stopped cleanly; queued messages may carry on.
    Ready,
    /// Failed or could not be saved; queued messages stay paused.
    Failed,
}

#[derive(Default)]
pub(crate) struct Update {
    pub(crate) worktree_cwd: Option<String>,
    pub(crate) commands: Option<Vec<provider::NativeCommand>>,
    pub(crate) provider_turn_id: Option<String>,
    pub(crate) turn_ready: bool,
    pub(crate) follow_up_delivered: Vec<String>,
    pub(crate) follow_up_refused: Vec<String>,
    pub(crate) follow_up_errors: Vec<(String, String)>,
    pub(crate) delivered: Option<String>,
    /// The first row of `rows`, which run to the end of the transcript.
    pub(crate) start: usize,
    pub(crate) rows: Vec<Row>,
    /// Rows the host removed: the transcript ends after this many rows.
    pub(crate) truncate: Option<usize>,
    pub(crate) provider_id: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) config_model: Option<String>,
    pub(crate) config_settings: Option<HashMap<String, String>>,
    /// A title the host changed since the last update; never written back.
    pub(crate) title: Option<String>,
    pub(crate) context: Option<Usage>,
    pub(crate) metrics: Option<TurnMetrics>,
    pub(crate) usage_limit: Option<Limit>,
    /// The tasks running in the background, when that changed.
    pub(crate) background: Option<Vec<provider::BackgroundTask>>,
    /// Whether the provider has yielded and only waits on them, when that changed.
    pub(crate) yielded: Option<bool>,
    pub(crate) approvals: Vec<Approval>,
    pub(crate) approvals_resolved: Vec<String>,
    pub(crate) approvals_save_failed: Vec<(String, String)>,
    pub(crate) questions: Vec<Question>,
    pub(crate) questions_resolved: Vec<String>,
    pub(crate) handoff: Option<Option<Handoff>>,
    pub(crate) status: String,
    /// The turn succeeded, but its rows wait for a later save (see
    /// `persistence::Unsaved`); a retry must not run it again.
    pub(crate) kept_unsaved: bool,
    /// Clean local completion accounts for every steer written to the provider.
    pub(crate) steers_settled: bool,
    /// Set on the turn's last update.
    pub(crate) end: Option<End>,
}

impl Update {
    pub(crate) fn status(status: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            ..Default::default()
        }
    }

    /// The rows from `start` on, as the worker held them when it published.
    /// They must reach back at least to the end of the rows the view already
    /// holds: the view's `patch` refuses a gap.
    pub(crate) fn rows(start: usize, rows: &[Row], status: impl Into<String>) -> Self {
        Self {
            start,
            rows: rows.to_vec(),
            ..Self::status(status)
        }
    }

    pub(crate) fn finished(&self) -> bool {
        self.end.is_some()
    }

    /// Folds in `next`, which the worker published after this one, so that
    /// applying the result equals applying both in order. An update whose rows
    /// do not continue these (one was dropped in between) is handed back.
    pub(crate) fn absorb(&mut self, next: Update) -> Option<Update> {
        // Rows were dropped in between, so the ones after them are not a
        // continuation of these.
        if self.truncate.is_some() || next.truncate.is_some() {
            return Some(next);
        }
        let (held, incoming) = (
            self.start..self.start + self.rows.len(),
            next.start..next.start + next.rows.len(),
        );
        if !held.is_empty()
            && !incoming.is_empty()
            && (incoming.start > held.end || incoming.end < held.start)
        {
            return Some(next);
        }
        let Update {
            worktree_cwd,
            commands,
            provider_turn_id,
            turn_ready,
            follow_up_delivered,
            follow_up_refused,
            follow_up_errors,
            delivered,
            start,
            rows,
            truncate: _,
            provider_id,
            model,
            config_model,
            config_settings,
            title,
            context,
            metrics,
            usage_limit,
            background,
            yielded,
            approvals,
            approvals_resolved,
            approvals_save_failed,
            questions,
            questions_resolved,
            handoff,
            status,
            kept_unsaved,
            steers_settled,
            end,
        } = next;
        // A patch overwrites its rows and leaves the ones after it, so held rows
        // past the incoming ones survive, as they would applied one by one.
        if held.is_empty() {
            self.start = start;
            self.rows = rows;
        } else if !incoming.is_empty() {
            let tail = self
                .rows
                .split_off((incoming.end - held.start).min(self.rows.len()));
            self.rows
                .truncate(incoming.start.saturating_sub(held.start));
            self.rows.extend(rows);
            self.rows.extend(tail);
            self.start = held.start.min(incoming.start);
        }
        self.worktree_cwd = worktree_cwd.or(self.worktree_cwd.take());
        self.commands = commands.or(self.commands.take());
        self.provider_turn_id = provider_turn_id.or(self.provider_turn_id.take());
        self.turn_ready |= turn_ready;
        self.follow_up_delivered.extend(follow_up_delivered);
        self.follow_up_refused.extend(follow_up_refused);
        self.follow_up_errors.extend(follow_up_errors);
        self.delivered = self.delivered.take().or(delivered);
        self.provider_id = provider_id.or(self.provider_id.take());
        self.model = model.or(self.model.take());
        self.config_model = config_model.or(self.config_model.take());
        match (&mut self.config_settings, config_settings) {
            (Some(held), Some(more)) => held.extend(more),
            (held, more) => *held = more.or(held.take()),
        }
        self.title = title.or(self.title.take());
        self.context = context.or(self.context.take());
        self.metrics = metrics.or(self.metrics.take());
        self.usage_limit = usage_limit.or(self.usage_limit.take());
        self.background = background.or(self.background.take());
        self.yielded = yielded.or(self.yielded.take());
        let mut folded_approvals = crate::runtime::ApprovalUpdates {
            pending: std::mem::take(&mut self.approvals),
            resolved: std::mem::take(&mut self.approvals_resolved),
        };
        for id in approvals_resolved {
            self.approvals_save_failed
                .retain(|(failed, _)| failed != &id);
            folded_approvals.resolve(id);
        }
        for approval in approvals {
            self.approvals_save_failed
                .retain(|(failed, _)| failed != &approval.id);
            folded_approvals.request(approval);
        }
        self.approvals = folded_approvals.pending;
        self.approvals_resolved = folded_approvals.resolved;
        for (id, error) in approvals_save_failed {
            self.approvals_save_failed
                .retain(|(failed, _)| failed != &id);
            self.approvals_save_failed.push((id, error));
        }
        // The reducer dismisses resolved questions before it shows new ones, so
        // a question asked and resolved within the fold must not reach it.
        self.questions
            .retain(|question| !questions_resolved.contains(&question.id));
        self.questions.extend(questions);
        self.questions_resolved.extend(questions_resolved);
        self.handoff = handoff.or(self.handoff.take());
        self.status = status;
        self.kept_unsaved |= kept_unsaved;
        self.steers_settled |= steers_settled;
        self.end = end.or(self.end);
        None
    }
}

/// `first` and everything the worker has queued behind it, folded as far as
/// the rows allow, so a beat applies one change however much arrived since the
/// last one.
pub(crate) fn coalesce(first: Update, queue: &async_channel::Receiver<Update>) -> Vec<Update> {
    let mut batch = Vec::new();
    let mut current = first;
    while let Ok(next) = queue.try_recv() {
        if let Some(separate) = current.absorb(next) {
            batch.push(std::mem::replace(&mut current, separate));
        }
    }
    batch.push(current);
    batch
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::transcript::Role;

    fn rows(texts: &[&str]) -> Vec<Row> {
        texts
            .iter()
            .map(|text| Row {
                role: Role::Assistant,
                text: (*text).into(),
                first: true,
                sent_at: None,
                action: None,
            })
            .collect()
    }

    fn texts(update: &Update) -> Vec<&str> {
        update.rows.iter().map(|row| row.text.as_str()).collect()
    }

    #[test]
    fn a_later_update_replaces_the_rows_it_rewrites_and_keeps_the_ones_before() {
        let mut held = Update::rows(2, &rows(&["a", "b"]), "Streaming…");
        assert!(
            held.absorb(Update::rows(3, &rows(&["b2", "c"]), "Streaming…"))
                .is_none()
        );
        assert_eq!((held.start, texts(&held)), (2, vec!["a", "b2", "c"]));
        assert!(
            held.absorb(Update::rows(
                1,
                &rows(&["x", "a2", "b3", "d"]),
                "Streaming…"
            ))
            .is_none()
        );
        assert_eq!(
            (held.start, texts(&held)),
            (1, vec!["x", "a2", "b3", "d"]),
            "an update from an earlier row supersedes everything after it"
        );
    }

    #[test]
    fn folded_rows_patch_the_view_as_the_updates_would_one_by_one() {
        let mut held = Update::rows(2, &rows(&["a", "b", "c"]), "Streaming…");
        assert!(
            held.absorb(Update::rows(3, &rows(&["b2"]), "Streaming…"))
                .is_none()
        );
        assert_eq!(
            (held.start, texts(&held)),
            (2, vec!["a", "b2", "c"]),
            "a shorter patch leaves the rows after it"
        );
        assert!(held.absorb(Update::status("Ready")).is_none());
        assert_eq!(
            (held.start, texts(&held)),
            (2, vec!["a", "b2", "c"]),
            "an update without rows patches nothing"
        );
        let mut empty = Update::status("Connecting…");
        assert!(
            empty
                .absorb(Update::rows(5, &rows(&["e"]), "Streaming…"))
                .is_none()
        );
        assert_eq!((empty.start, texts(&empty)), (5, vec!["e"]));
        let before = held.absorb(Update::rows(0, &rows(&["x"]), "Streaming…"));
        assert_eq!(
            before.map(|update| update.start),
            Some(0),
            "rows ending before the held ones leave a gap between them"
        );
    }

    #[test]
    fn a_question_asked_and_resolved_within_a_fold_is_never_shown() {
        let question = Question {
            id: "q".into(),
            title: "Pick one".into(),
            items: Vec::new(),
            auto_resolve_at: None,
        };
        let mut held = Update {
            questions: vec![question],
            ..Update::status("Waiting for your answer")
        };
        let next = Update {
            questions_resolved: vec!["q".into()],
            ..Update::status("Streaming…")
        };
        assert!(held.absorb(next).is_none());
        assert!(held.questions.is_empty());
        assert_eq!(held.questions_resolved, ["q"]);
    }

    #[test]
    fn an_update_that_does_not_continue_the_rows_is_not_folded() {
        let mut held = Update::rows(0, &rows(&["a"]), "Streaming…");
        let gap = held.absorb(Update::rows(4, &rows(&["e"]), "Streaming…"));
        assert_eq!(gap.map(|update| update.start), Some(4));
        assert_eq!(texts(&held), ["a"]);
    }

    #[test]
    fn rows_the_host_removed_are_never_folded_into_the_ones_around_them() {
        let shrunk = || Update {
            truncate: Some(1),
            ..Update::rows(0, &rows(&["a"]), "Working…")
        };
        let mut held = Update::rows(0, &rows(&["a", "b"]), "Working…");
        assert!(held.absorb(shrunk()).is_some());
        let mut held = shrunk();
        let after = held.absorb(Update::rows(1, &rows(&["c"]), "Working…"));
        assert_eq!(after.map(|update| update.start), Some(1));
        assert_eq!(held.truncate, Some(1));
        assert_eq!(texts(&held), ["a"]);
    }

    #[test]
    fn events_that_add_up_do_and_the_rest_keep_their_latest_value() {
        let mut held = Update {
            follow_up_delivered: vec!["one".into()],
            approvals: vec![],
            approvals_resolved: vec!["gone".into()],
            model: Some("early".into()),
            config_settings: Some(HashMap::from([("a".into(), "1".into())])),
            delivered: Some("first".into()),
            ..Update::status("Streaming…")
        };
        let next = Update {
            follow_up_delivered: vec!["two".into()],
            model: Some("late".into()),
            config_settings: Some(HashMap::from([("b".into(), "2".into())])),
            delivered: Some("second".into()),
            turn_ready: true,
            end: Some(End::Ready),
            ..Update::status("Ready")
        };
        assert!(held.absorb(next).is_none());
        assert_eq!(held.follow_up_delivered, ["one", "two"]);
        assert_eq!(held.approvals_resolved, ["gone"]);
        assert_eq!(held.model.as_deref(), Some("late"));
        assert_eq!(held.config_settings.unwrap().len(), 2);
        assert_eq!(held.delivered.as_deref(), Some("first"));
        assert!(held.turn_ready);
        assert_eq!(held.status, "Ready");
        assert_eq!(held.end, Some(End::Ready));
    }

    #[test]
    fn a_burst_in_the_queue_comes_out_as_one_update() {
        let (send, receive) = async_channel::bounded(8);
        let mut text = String::new();
        for step in 0..6 {
            text.push_str(&format!("{step} "));
            send.try_send(Update::rows(1, &rows(&[&text]), "Streaming…"))
                .unwrap();
        }
        let first = receive.try_recv().unwrap();
        let batch = coalesce(first, &receive);
        assert_eq!(batch.len(), 1, "six queued updates are one apply");
        assert_eq!(texts(&batch[0]), ["0 1 2 3 4 5 "]);
        assert!(receive.try_recv().is_err(), "the queue is empty");
    }
}
