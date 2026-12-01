//! Folds one beat's update from a turn's worker into the conversation.
use super::*;

impl Conversation {
    pub(super) fn apply_update(&mut self, update: Update, run: &mut Run, cx: &mut Context<Self>) {
        let this = self;
        if this.submission_generation != run.generation {
            return;
        }
        let finished = update.finished();
        let stopping = this.stopping;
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
        let (status, sending) = (this.status.clone(), this.follow_ups.sending.clone());
        if let Some(cwd) = update.worktree_cwd
            && (this.settings.worktree_cwd.as_ref() != Some(&cwd) || this.settings.new_worktree)
        {
            this.preparing_worktree = false;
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
            cx.emit(SessionChanged);
        }
        if let Some(commands) = update.commands.filter(|_| source_selected) {
            this.completion.update(cx, |completion, cx| {
                completion.set_native_commands(commands, cx)
            });
        }
        let needed_approval = this.needs_approval();
        let incoming_notification_input =
            !stopping && (!update.approvals.is_empty() || !update.questions.is_empty());
        let mono_queue_changed = this.mono.is_some()
            && (update.turn_ready
                || update.delivered.is_some()
                || !update.follow_up_delivered.is_empty()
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
                    this.model = Some(model.clone());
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
            run.model_id = Some(model.clone());
            let name: SharedString = this
                .catalog
                .iter()
                .find(|entry| source_selected && entry.id == model)
                .map(|entry| {
                    let name = model_display_name(
                        Kind::from_id(&run.source_provider),
                        &entry.id,
                        &entry.name,
                    );
                    name.strip_prefix("Claude ")
                        .unwrap_or(&name)
                        .to_owned()
                        .into()
                })
                .unwrap_or_else(|| model_name(Kind::from_id(&run.source_provider), Some(&model)));
            if source_selected {
                this.resolved_model = Some(model);
            }
            this.transcript
                .update(cx, |v, _| v.identity(&run.source_provider, &name));
        }
        if let Some(context) = update.context.filter(|_| source_selected) {
            this.context = Some(context);
        }
        if let Some(metrics) = update.metrics {
            this.transcript.update(cx, |v, _| v.metrics(metrics));
        }
        if update.turn_ready && !stopping {
            this.follow_ups.ready = true;
        }
        for id in update.follow_up_delivered {
            if this.mono.is_some() {
                this.mono_message_delivered(id, cx);
            } else {
                this.follow_up_delivered(&id, cx);
            }
        }
        for (id, error) in update.follow_up_errors {
            if this.mono.is_some() {
                this.mono_message_failed(id, error);
            } else {
                this.fail_follow_up(&id, error, cx);
            }
        }
        if let Some(id) = update.delivered {
            if this.mono.is_some() {
                this.mono_message_delivered(id, cx);
            } else {
                this.follow_up_delivered(&id, cx);
            }
        }
        if !stopping || finished {
            this.status = update.status;
        }
        if let Some(tasks) = update.background.filter(|_| !stopping) {
            this.set_background(tasks, cx);
        }
        if !stopping {
            this.approvals.extend(update.approvals);
        }
        for id in update.approvals_resolved {
            this.approvals.retain(|approval| approval.id != id);
        }
        for id in update.questions_resolved {
            this.dismiss_questions(|card, cx| card.read(cx).id() == id, cx);
        }
        for request in update.questions.into_iter().filter(|_| !stopping) {
            let card = cx.new(|cx| crate::questions::QuestionCard::new(request, cx));
            let events = cx.subscribe(&card, |this, _, reply: &crate::questions::Answered, cx| {
                if this
                    .questions
                    .front()
                    .is_none_or(|(card, _)| card.read(cx).id() != reply.id)
                {
                    return;
                }
                let before = this.needs_approval();
                let decision = reply
                    .answers
                    .clone()
                    .map_or(Decision::Deny, Decision::Answer);
                if this.controls.as_ref().is_none_or(|controls| {
                    controls
                        .send(Control {
                            id: reply.id.clone(),
                            decision,
                        })
                        .is_err()
                }) {
                    this.status = "The provider is no longer waiting for this answer".into();
                    cx.notify();
                    return;
                }
                if let Some((card, _)) = this.questions.pop_front() {
                    this.question_overlay.release(card, cx);
                }
                this.status = this.turn_status().into();
                if before != this.needs_approval() {
                    cx.emit(SessionChanged);
                }
                cx.notify();
            });
            let keep_open = cx.subscribe(
                &card,
                |this, _, request: &crate::questions::KeptOpen, cx| {
                    if let Some(controls) = &this.controls {
                        let _ = controls.send(Control {
                            id: request.id.clone(),
                            decision: Decision::KeepOpen,
                        });
                    }
                    cx.emit(SessionChanged);
                    cx.notify();
                },
            );
            this.questions.push_back((card, vec![events, keep_open]));
            this.status = WAITING_FOR_ANSWER.into();
        }
        if !finished && let Some(waiting) = this.waiting_status() {
            this.status = waiting.into();
        }
        if finished {
            if this.is_remote() {
                this.remote_state.refreshing = false;
            }
            this.summary.updated_at = monocode_core::time::now_ms();
            this.busy = false;
            this.delivering = None;
            this.stopping = false;
            this.clear_background();
            if this.is_remote() {
                this.refresh_remote_snapshot(cx);
            }
            this.preparing_worktree = false;
            if !stopping && let Some(limit) = update.usage_limit {
                this.settings.usage_limit = Some(limit);
            }
            if !this.is_remote() {
                this.detect_usage_limit(cx);
            }
            this.review
                .update(cx, |review, cx| review.set_busy(false, cx));
            this.follow_ups.ready = false;
            if this.follow_ups.resuming {
                this.follow_ups.resuming = false;
                if !stopping && update.end == Some(End::Ready) {
                    this.follow_ups.state.paused = false;
                    for message in &mut this.follow_ups.state.messages {
                        message.error = None;
                    }
                    this.save_follow_ups(cx);
                }
            }
            if let Some(id) = this.follow_ups.sending.clone() {
                this.fail_follow_up(
                    &id,
                    "The turn ended before this message was accepted".into(),
                    cx,
                );
            }
            if update.end != Some(End::Ready) && !this.follow_ups.state.messages.is_empty() {
                this.follow_ups.state.paused = true;
                this.save_follow_ups(cx);
            }
            this.approvals.clear();
            this.dismiss_questions(|_, _| true, cx);
            this.controls = None;
            this.transcript.update(cx, |v, cx| v.streaming(false, cx));
            let model_id = run.model_id.clone();
            this.transcript.update(cx, |view, _| {
                if let Some(turn) = view.active_turn()
                    && let Some(info) = view.turns.get_mut(&turn)
                {
                    info.model_id = model_id;
                }
            });
            if stopping {
                this.planning_orchestration = false;
                this.orchestration_progress = None;
            } else {
                this.finish_orchestration_plan(cx);
            }
            this.receipts = this.transcript.read(cx).window_turns();
            this.save_settings(cx);
            this.refresh_git(cx);
            this.run_history_actions(cx);
            this.mono_flush_external(cx);
            cx.emit(SessionChanged);
        } else if incoming_notification_input
            || mono_queue_changed
            || needed_approval != this.needs_approval()
        {
            cx.emit(SessionChanged);
        }
        this.pump_follow_ups(cx);
        if composer_changed || this.status != status || this.follow_ups.sending != sending {
            cx.notify();
        }
    }
}

fn carries_only_transcript(update: &Update) -> bool {
    let Update {
        worktree_cwd,
        commands,
        provider_turn_id: _,
        turn_ready,
        follow_up_delivered,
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
        approvals,
        approvals_resolved,
        questions,
        questions_resolved,
        handoff,
        status: _,
        end,
        truncate: _,
    } = update;
    worktree_cwd.is_none()
        && commands.is_none()
        && !turn_ready
        && follow_up_delivered.is_empty()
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
        && approvals.is_empty()
        && approvals_resolved.is_empty()
        && questions.is_empty()
        && questions_resolved.is_empty()
        && handoff.is_none()
        && end.is_none()
}
