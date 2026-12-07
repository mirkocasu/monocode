use gpui::{AnyElement, Context, Render, Role, Window, div, prelude::*, px, rgb};
use monocode_core::{time, usage::Limit};
use std::time::Duration;

use crate::theme::content;

/// Extra buffer after the reported reset time before auto-resuming, matching
/// [`Limit::resume_due`].
pub(crate) const RESUME_GRACE_MS: i64 = 30_000;

/// Compute the wait duration until the next armed usage-limit continuation.
///
/// - Returns `None` when no thread is armed (`resume_at_reset == true`), so the
///   scheduler parks in [`crate::schedule::Next::Idle`] with zero idle wakeups.
/// - Returns `Some(Duration::ZERO)` when at least one armed thread is due now.
/// - Otherwise returns `Some(wait)` sleeping directly until the nearest armed
///   reset deadline (`resets_at + RESUME_GRACE_MS`), or `unknown_poll` when an
///   armed thread has no known `resets_at` yet.
pub(crate) fn next_continuation_wait<'a>(
    limits: impl IntoIterator<Item = &'a Limit>,
    now_ms: i64,
    unknown_poll: Duration,
) -> Option<Duration> {
    let mut earliest: Option<Duration> = None;
    for limit in limits {
        if !limit.resume_at_reset {
            continue;
        }
        let wait = match limit.resets_at {
            Some(at) => {
                let due = at.saturating_add(RESUME_GRACE_MS);
                if due <= now_ms {
                    Duration::ZERO
                } else {
                    Duration::from_millis((due - now_ms) as u64)
                }
            }
            None => unknown_poll,
        };
        earliest = Some(match earliest {
            Some(current) => current.min(wait),
            None => wait,
        });
    }
    earliest
}

pub(crate) fn label(limit: &Limit, now: i64) -> String {
    if !limit.resume_at_reset {
        return "Usage limit".into();
    }
    match limit.resets_at.map(|at| at.saturating_add(RESUME_GRACE_MS)) {
        Some(at) if at > now => format!(
            "Resumes in {}",
            time::duration((at - now).saturating_add(59_999))
        ),
        Some(_) => "Resume pending".into(),
        None => "Waiting for reset".into(),
    }
}

pub(crate) fn description(limit: &Limit, now: i64) -> String {
    let when = limit.resets_at.and_then(|at| {
        chrono::DateTime::from_timestamp_millis(at).map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%b %-d, %-I:%M %p %Z")
                .to_string()
        })
    });
    if limit.resume_at_reset {
        match when {
            Some(when) if limit.resets_at.is_some_and(|at| at > now) => {
                format!(
                    "Will continue automatically after the limit resets at {when}. Keep Monocode running."
                )
            }
            Some(_) => "Waiting to retry automatically. Keep Monocode running.".into(),
            None => {
                "Auto-resume is on. Checking when the limit resets. Keep Monocode running.".into()
            }
        }
    } else {
        match when {
            Some(when) if limit.resets_at.is_some_and(|at| at <= now) => {
                format!("Auto-resume is off. Limit reset at {when}.")
            }
            Some(when) => format!("Auto-resume is off. Limit resets at {when}."),
            None => "Auto-resume is off. Reset time is unavailable.".into(),
        }
    }
}

pub(crate) fn sidebar_status(id: i64, limit: &Limit, narrow: bool) -> AnyElement {
    let now = time::now_ms() as i64;
    let description = description(limit, now);
    div()
        .id(("session-usage-limit", id as usize))
        .debug_selector(move || format!("session-usage-limit-{id}"))
        .role(Role::Status)
        .aria_label(description.clone())
        .tooltip(move |_, cx| cx.new(|_| ScheduleTooltip(description.clone())).into())
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap_1()
        .max_w(px(150.))
        .text_size(px(11.))
        .line_height(px(16.5))
        .text_color(if crate::theme::is_light() {
            rgb(0x855b00)
        } else {
            rgb(0xffb900)
        })
        .child(
            gpui::svg()
                .path(if limit.resume_at_reset {
                    "clock"
                } else {
                    "circle-alert"
                })
                .size(px(12.))
                .flex_shrink_0(),
        )
        .child(
            div().min_w_0().truncate().child(
                if narrow
                    && limit.resume_at_reset
                    && limit
                        .resets_at
                        .is_some_and(|at| at.saturating_add(RESUME_GRACE_MS) > now)
                {
                    "Scheduled".into()
                } else {
                    label(limit, now)
                },
            ),
        )
        .into_any_element()
}

struct ScheduleTooltip(String);
impl Render for ScheduleTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let mut background = crate::theme::shell_fill();
        background.a = 1.;
        div()
            .px_2()
            .py_1()
            .max_w(px(320.))
            .rounded_md()
            .bg(background)
            .border_1()
            .border_color(content(0.12))
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(content(0.85))
            .child(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Database;
    use std::path::Path;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn continuation_labels_distinguish_cancelled_unknown_reset_and_due_retry() {
        let mut limit = Limit {
            resets_at: Some(60_000),
            resume_at_reset: false,
        };
        assert_eq!(label(&limit, 0), "Usage limit");
        assert!(description(&limit, 0).starts_with("Auto-resume is off."));
        limit.resume_at_reset = true;
        assert_eq!(label(&limit, 0), "Resumes in 2m");
        assert_eq!(label(&limit, 60_000), "Resumes in 1m");
        assert_eq!(label(&limit, 90_000), "Resume pending");
        assert!(description(&limit, 0).contains("Keep Monocode running."));
        limit.resets_at = None;
        assert_eq!(label(&limit, 0), "Waiting for reset");
    }

    #[test]
    fn continuation_wait_returns_none_when_unarmed_and_nearest_deadline_when_armed() {
        let poll = Duration::from_secs(30);
        let empty: [Limit; 0] = [];
        assert_eq!(next_continuation_wait(&empty, 1_000, poll), None);

        let unarmed = [
            Limit {
                resets_at: None,
                resume_at_reset: false,
            },
            Limit {
                resets_at: Some(500),
                resume_at_reset: false,
            },
            Limit {
                resets_at: Some(10_000_000),
                resume_at_reset: false,
            },
        ];
        assert_eq!(next_continuation_wait(&unarmed, 1_000, poll), None);

        let armed_future = [
            Limit {
                resets_at: Some(3_601_000),
                resume_at_reset: true,
            },
            Limit {
                resets_at: Some(601_000),
                resume_at_reset: true,
            },
        ];
        assert_eq!(
            next_continuation_wait(&armed_future, 1_000, poll),
            Some(Duration::from_millis(600_000 + 30_000))
        );

        let armed_unknown = [
            Limit {
                resets_at: Some(3_601_000),
                resume_at_reset: true,
            },
            Limit {
                resets_at: None,
                resume_at_reset: true,
            },
        ];
        assert_eq!(
            next_continuation_wait(&armed_unknown, 1_000, poll),
            Some(poll)
        );

        let armed_due = [Limit {
            resets_at: Some(1_000),
            resume_at_reset: true,
        }];
        assert_eq!(
            next_continuation_wait(&armed_due, 31_000, poll),
            Some(Duration::ZERO)
        );
    }

    #[gpui::test]
    fn continuation_scheduler_has_zero_idle_wakeups_when_unarmed_and_sleeps_to_deadline(
        cx: &mut gpui::TestAppContext,
    ) {
        let store =
            Database::new(monocode_core::store::Store::open(Path::new(":memory:")).unwrap());
        cx.update(|cx| crate::accounts::install(store, cx));
        let data = cx.update(|cx| crate::accounts::get(cx).unwrap());
        let ticks = Arc::new(AtomicUsize::new(0));
        let tick_count = ticks.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&data, move |_, _: &crate::accounts::UsageTick, _| {
                tick_count.fetch_add(1, Ordering::SeqCst);
            })
        });

        // 1) Nothing armed: zero wakeups across 10 minutes.
        cx.executor().advance_clock(Duration::from_secs(600));
        cx.run_until_parked();
        assert_eq!(data.read_with(cx, |d, _| d.limited_ticks), 0);
        assert_eq!(ticks.load(Ordering::SeqCst), 0);

        // 2) An unarmed limit causes zero wakeups across 10 minutes.
        let mut watch = None;
        let unarmed = Limit {
            resets_at: Some(time::now_ms() as i64 + 60_000),
            resume_at_reset: false,
        };
        data.update(cx, |d, cx| {
            d.sync_limited_watch(&mut watch, Some(&unarmed), cx);
        });
        cx.executor().advance_clock(Duration::from_secs(600));
        cx.run_until_parked();
        assert_eq!(data.read_with(cx, |d, _| d.limited_ticks), 0);
        assert_eq!(ticks.load(Ordering::SeqCst), 0);

        // 3) Arming a limit 1 hour away sleeps directly to the deadline with zero
        //    intermediate 30-second wakeups.
        let armed_far = Limit {
            resets_at: Some(time::now_ms() as i64 + 3_600_000),
            resume_at_reset: true,
        };
        data.update(cx, |d, cx| {
            d.sync_limited_watch(&mut watch, Some(&armed_far), cx);
        });
        cx.run_until_parked();
        let scheduled_ticks = data.read_with(cx, |d, _| d.limited_ticks);
        assert_eq!(ticks.load(Ordering::SeqCst), 0);
        cx.executor().advance_clock(Duration::from_secs(1800));
        cx.run_until_parked();
        assert_eq!(
            data.read_with(cx, |d, _| d.limited_ticks),
            scheduled_ticks,
            "armed future continuation must sleep directly to its deadline without 30s polls"
        );
        assert_eq!(ticks.load(Ordering::SeqCst), 0);

        // 4) Cancelling returns the scheduler to Next::Idle with zero future wakeups.
        data.update(cx, |d, cx| {
            d.sync_limited_watch(&mut watch, Some(&unarmed), cx);
        });
        cx.run_until_parked();
        let after_cancel = data.read_with(cx, |d, _| d.limited_ticks);
        cx.executor().advance_clock(Duration::from_secs(7200));
        cx.run_until_parked();
        assert_eq!(
            data.read_with(cx, |d, _| d.limited_ticks),
            after_cancel,
            "cancelled continuation must park in Next::Idle with zero wakeups"
        );
        assert_eq!(ticks.load(Ordering::SeqCst), 0);
    }
}
