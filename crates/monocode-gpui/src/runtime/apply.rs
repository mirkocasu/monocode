//! Folds one beat's update from a turn's worker into the conversation.
use super::{Conversation, Run, SessionChanged, WAITING_FOR_ANSWER};
use crate::{
    pickers::{model_display_name, model_name},
    runtime::{End, Update},
};
use gpui::{Context, SharedString, prelude::*};
use monocode_core::{
    agent::{Control, Decision, Landing},
    provider::Kind,
};

impl Conversation {
    pub(super) fn apply_update(&mut self, update: Update, run: &mut Run, cx: &mut Context<Self>) {
        let this = self;
        if this.turn.submission_generation() != run.generation {
            return;
        }
        let finished = update.finished();
        let stopping = this.turn.stopping();
        // The final update settles accepted rows and storage.
        // Ignore streaming notifications after the user stops.
        if stopping && !finished {
            return;
        }
        let source_selected = this.summary.provider == run.source_provider
            && this.settings.account.id == run.source_account;
        // Rows, turn ids and metrics go to the transcript, which redraws on
        // its own; anything else may show in the composer or the chrome.
        let composer_changed = !carries_only_transcript(&update);
        let (status, sending) = (
            this.turn.status().to_owned(),
            this.follow_ups.sending_id().map(str::to_owned),
        );
        if let Some(cwd) = update.worktree_cwd
            && (this.settings.worktree_cwd.as_ref() != Some(&cwd) || this.settings.new_worktree)
        {
            this.turn.set_preparing_worktree(false);
            this.settings.worktree_cwd = Some(cwd);
            this.settings.new_worktree = false;
            this.save_settings(cx);
            this.generate_worktree_branch(&run.worktree_message, cx);
            this.refresh_git(cx);
        }
        // The host renamed the conversation; it is not sent back.
        if let Some(title) = update.title
            && this.summary.title != title
        {
            this.summary.title = title;
            cx.emit(SessionChanged::Title);
        }
        if let Some(commands) = update.commands.filter(|_| source_selected) {
            this.composer.completion().update(cx, |completion, cx| {
                completion.set_native_commands(commands, cx)
            });
        }
        let needed_approval = this.needs_approval();
        let incoming_notification_input =
            !stopping && (!update.approvals.is_empty() || !update.questions.is_empty());
        let resolved_notification_input =
            !update.approvals_resolved.is_empty() || !update.questions_resolved.is_empty();
        let mono_queue_changed = this.mono.is_active()
            && (update.turn_ready
                || update.delivered.is_some()
                || !update.follow_up_delivered.is_empty()
                || !update.follow_up_refused.is_empty()
                || !update.follow_up_errors.is_empty());
        this.transcript.update(cx, |v, cx| {
            v.patch(update.start, update.rows, cx);
            if let Some(len) = update.truncate {
                v.truncate_source(len, cx);
            }
            if stopping {
                v.stop_streaming(cx);
            }
        });
        if let Some(id) = update.provider_turn_id {
            this.transcript
                .update(cx, |view, _| view.record_provider_turn(id));
        }
        if let Some(id) = update.provider_id {
            match this.settings.landing(
                &this.summary.provider,
                &run.source_provider,
                &run.source_account,
            ) {
                Landing::Outgoing(pending) => pending.provider_id = Some(id),
                Landing::Selected => this.summary.provider_id = Some(id),
                Landing::Elsewhere => {}
            }
        }
        if let Some(handoff) = update.handoff {
            this.settings.pending_provider_switch = None;
            this.settings.handoff = handoff;
            this.save_settings(cx);
        }
        if let Some(model) = update.config_model {
            match this.settings.landing(
                &this.summary.provider,
                &run.source_provider,
                &run.source_account,
            ) {
                Landing::Outgoing(pending) => pending.model = Some(model),
                Landing::Selected => {
                    this.composer.set_model(Some(model.clone()));
                    this.settings.model = Some(model);
                }
                Landing::Elsewhere => {}
            }
        }
        if let Some(settings) = update.config_settings {
            match this.settings.landing(
                &this.summary.provider,
                &run.source_provider,
                &run.source_account,
            ) {
                Landing::Outgoing(pending) => pending.model_settings.extend(settings),
                Landing::Selected => this.settings.model_settings.extend(settings),
                Landing::Elsewhere => {}
            }
            this.save_settings(cx);
        }
        if let Some(model) = update.model {
            let source_kind = Kind::from_id(&run.source_provider);
            run.model_id = Some(model.clone());
            let name: SharedString = source_selected
                .then(|| this.accounts.find_model(source_kind, Some(&model)))
                .flatten()
                .map(|entry| {
                    let name = model_display_name(source_kind, &entry.id, &entry.name);
                    if source_kind == Kind::Antigravity {
                        name
                    } else {
                        crate::pickers::without_claude(&name).to_owned().into()
                    }
                })
                .unwrap_or_else(|| model_name(source_kind, Some(&model)));
            if source_selected {
                this.composer.set_resolved_model(Some(model));
            }
            this.transcript
                .update(cx, |v, _| v.identity(&run.source_provider, &name));
        }
        if let Some(context) = update.context.filter(|_| source_selected) {
            this.composer.set_context(Some(context));
        }
        if let Some(metrics) = update.metrics {
            this.transcript.update(cx, |v, _| v.metrics(metrics));
        }
        if update.turn_ready && !stopping {
            this.follow_ups.set_ready(true);
        }
        for id in update.follow_up_delivered {
            if this.mono.is_active() {
                this.mono_message_delivered(id, cx);
            } else {
                this.follow_up_delivered(&id, cx);
            }
        }
        for id in update.follow_up_refused {
            this.follow_up_refused(&id, cx);
        }
        for (id, error) in update.follow_up_errors {
            if this.mono.is_active() {
                this.mono_message_failed(id, error);
            } else {
                this.fail_follow_up(&id, error, cx);
            }
        }
        if let Some(id) = update.delivered {
            if this.mono.is_active() {
                this.mono_message_delivered(id, cx);
            } else {
                this.follow_up_delivered(&id, cx);
            }
        }
        if let Some(yielded) = update.yielded.filter(|_| !stopping) {
            this.set_provider_yielded(yielded, cx);
        }
        if let Some(tasks) = update.background.filter(|_| !stopping) {
            this.set_background(tasks, cx);
        }
        let yielded_changed = this.sync_background_yielded(cx);
        if !stopping || finished {
            let live_status = (!stopping && !finished && is_live_transcript_status(&update.status))
                .then(|| SharedString::from(update.status.clone()));
            this.turn.set_status(update.status);
            this.transcript
                .update(cx, |v, cx| v.set_live_status(live_status, cx));
        }
        if !stopping {
            this.sync_approvals(update.approvals, update.approvals_resolved);
        } else {
            this.sync_approvals(Vec::new(), update.approvals_resolved);
        }
        let mut approval_save_failed = false;
        for (id, error) in update.approvals_save_failed {
            if this.approval_ui.saving.remove(&id)
                && this
                    .turn
                    .approvals()
                    .iter()
                    .any(|approval| approval.id == id)
            {
                this.approval_ui.errors.insert(id, error);
                approval_save_failed = true;
            }
        }
        for id in update.questions_resolved {
            this.dismiss_questions(|card, cx| card.read(cx).id() == id, cx);
        }
        for request in update.questions.into_iter().filter(|_| !stopping) {
            let card = cx.new(|cx| crate::questions::QuestionCard::new(request, cx));
            let events = cx.subscribe(&card, |this, _, reply: &crate::questions::Answered, cx| {
                if this
                    .turn
                    .front_question()
                    .is_none_or(|card| card.read(cx).id() != reply.id)
                {
                    return;
                }
                let decision = reply
                    .answers
                    .clone()
                    .map_or(Decision::Deny, Decision::Answer);
                if this.turn.controls().is_none_or(|controls| {
                    controls
                        .send(Control {
                            approval_instance: None,
                            id: reply.id.clone(),
                            decision,
                        })
                        .is_err()
                }) {
                    this.turn
                        .set_status("The provider is no longer waiting for this answer");
                    cx.notify();
                    return;
                }
                if let Some(card) = this.turn.pop_question() {
                    this.turn.release_question_overlay(card, cx);
                }
                this.turn.set_status(this.turn_status());
                cx.emit(SessionChanged::Marks);
                cx.notify();
            });
            let keep_open = cx.subscribe(
                &card,
                |this, _, request: &crate::questions::KeptOpen, cx| {
                    if let Some(controls) = this.turn.controls() {
                        let _ = controls.send(Control {
                            approval_instance: None,
                            id: request.id.clone(),
                            decision: Decision::KeepOpen,
                        });
                    }
                    cx.emit(SessionChanged::Marks);
                    cx.notify();
                },
            );
            this.turn.push_question(card, vec![events, keep_open]);
            this.turn.set_status(WAITING_FOR_ANSWER);
        }
        if !finished
            && !approval_save_failed
            && let Some(waiting) = this.waiting_status()
        {
            this.turn.set_status(waiting);
        }
        if finished {
            if this.is_remote() {
                this.remote_state.finish_refresh();
            }
            this.summary.updated_at = monocode_core::time::now_ms();
            this.turn.finish_turn();
            this.approval_ui.clear();
            this.mobile_approval_tokens.clear();
            this.turn.set_reply_kept_unsaved(update.kept_unsaved);
            this.clear_background();
            if this.is_remote() {
                this.refresh_remote_snapshot(cx);
            }
            if !stopping && let Some(limit) = update.usage_limit {
                this.settings.usage_limit = Some(limit);
                this.sync_usage_watch(cx);
            }
            if !this.is_remote() {
                this.detect_usage_limit(cx);
                let kind = Kind::from_id(&run.source_provider);
                let profile = crate::accounts::get(cx)
                    .map(|data| data.read(cx).profile(&run.source_account))
                    .unwrap_or_else(|| this.settings.account.clone());
                crate::usage_footer::schedule_turn_refresh(
                    kind,
                    profile,
                    run.model_id.as_deref().or_else(|| this.account_model()),
                    cx,
                );
            }
            this.review
                .update(cx, |review, cx| review.set_busy(false, cx));
            if this
                .follow_ups
                .finish_turn_resume(!stopping && update.end == Some(End::Ready))
            {
                this.save_follow_ups(cx);
            }
            this.finish_pending_follow_up(
                Kind::from_id(&run.source_provider),
                update.steers_settled && !stopping,
                cx,
            );
            if update.end != Some(End::Ready) && this.follow_ups.pause_if_non_empty() {
                this.save_follow_ups(cx);
            }
            this.dismiss_questions(|_, _| true, cx);
            this.transcript.update(cx, |v, cx| v.streaming(false, cx));
            let model_id = run.model_id.clone();
            this.transcript
                .update(cx, |view, _| view.set_active_turn_model_id(model_id));
            if stopping {
                this.turn.set_planning_orchestration(false);
                this.turn.set_orchestration_progress(None);
            } else {
                this.finish_orchestration_plan(cx);
            }
            this.turn
                .set_receipts(this.transcript.read(cx).window_turns());
            this.save_settings(cx);
            this.refresh_git(cx);
            this.run_history_actions(cx);
            this.mono_flush_external(cx);
            cx.emit(SessionChanged::Busy);
        } else if incoming_notification_input
            || resolved_notification_input
            || mono_queue_changed
            || yielded_changed
            || needed_approval != this.needs_approval()
        {
            cx.emit(SessionChanged::Marks);
        }
        this.pump_follow_ups(cx);
        if composer_changed
            || yielded_changed
            || this.turn.status() != status
            || this.follow_ups.sending_id() != sending.as_deref()
        {
            cx.notify();
        }
    }
}

fn is_live_transcript_status(status: &str) -> bool {
    !status.trim().is_empty()
        && !matches!(
            status,
            "Working…"
                | "Thinking…"
                | "Streaming…"
                | "Ready"
                | "Waiting for approval"
                | "Waiting for your answer"
                | "Waiting for background tasks…"
                | "Compacting context…"
        )
}

fn carries_only_transcript(update: &Update) -> bool {
    let Update {
        worktree_cwd,
        commands,
        provider_turn_id: _,
        turn_ready,
        follow_up_delivered,
        follow_up_refused,
        follow_up_errors,
        delivered,
        start: _,
        rows: _,
        provider_id,
        model,
        config_model,
        config_settings,
        title,
        context,
        metrics: _,
        usage_limit,
        background,
        yielded,
        approvals,
        approvals_resolved,
        approvals_save_failed,
        questions,
        questions_resolved,
        handoff,
        status: _,
        kept_unsaved,
        steers_settled,
        end,
        truncate: _,
    } = update;
    worktree_cwd.is_none()
        && commands.is_none()
        && !turn_ready
        && follow_up_delivered.is_empty()
        && follow_up_refused.is_empty()
        && follow_up_errors.is_empty()
        && delivered.is_none()
        && provider_id.is_none()
        && model.is_none()
        && config_model.is_none()
        && config_settings.is_none()
        && title.is_none()
        && context.is_none()
        && usage_limit.is_none()
        && background.is_none()
        && yielded.is_none()
        && approvals.is_empty()
        && approvals_resolved.is_empty()
        && approvals_save_failed.is_empty()
        && questions.is_empty()
        && questions_resolved.is_empty()
        && handoff.is_none()
        && !kept_unsaved
        && !steers_settled
        && end.is_none()
}
