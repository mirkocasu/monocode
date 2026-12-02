use super::{
    Event, Inbox,
    detail::Tab,
    diff,
    ui::{action, error, message},
};
use crate::{diff_view::DiffView, theme::*, ui::icon};
use gpui::{AnyElement, Context, Entity, Hsla, div, prelude::*, px, rgb};
use monocode_core::inbox::Checks;

pub(super) struct State {
    pub(super) request: u64,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) diff_truncated: Option<bool>,
    pub(super) diff_view: Entity<DiffView>,
    pub(super) checks: Option<Checks>,
}

pub(super) fn failed_check(state: &str) -> bool {
    matches!(
        state.to_lowercase().as_str(),
        "failure" | "failed" | "error" | "timed_out" | "cancelled" | "action_required"
    )
}

impl Inbox {
    pub(super) fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.detail.tab = tab;
        self.extras.error = None;
        let Some(item) = self.item() else {
            return;
        };
        if tab == Tab::Summary
            || (tab == Tab::Code && self.extras.diff_truncated.is_some())
            || (tab == Tab::Checks && self.extras.checks.is_some())
        {
            self.extras.loading = false;
            cx.notify();
            return;
        }
        self.extras.loading = true;
        self.extras.request += 1;
        let request = self.extras.request;
        let key = item.key();
        let service = self.service.clone();
        let task = cx.background_executor().spawn(async move {
            if tab == Tab::Code {
                service.diff(&item).map(|diff| {
                    let files = diff::models(&diff);
                    (Some((diff, files)), None)
                })
            } else {
                service.checks(&item).map(|checks| (None, Some(checks)))
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.list.selected.as_ref() != Some(&key)
                    || this.detail.tab != tab
                    || request != this.extras.request
                {
                    return;
                }
                this.extras.loading = false;
                match result {
                    Ok((diff, checks)) => {
                        if let Some((diff, files)) = diff {
                            this.extras.diff_view.update(cx, |view, cx| {
                                view.file_count = Some(diff.files.len());
                                view.totals = Some((
                                    diff.additions.max(0).min(u32::MAX as i64) as u32,
                                    diff.deletions.max(0).min(u32::MAX as i64) as u32,
                                ));
                                view.set_files(files, cx);
                            });
                            this.extras.diff_truncated = Some(diff.truncated);
                        }
                        if let Some(checks) = checks {
                            this.extras.checks = Some(checks);
                        }
                    }
                    Err(error) => this.extras.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    /// Fetches the checks again behind the rows already shown, which stay
    /// (and keep their scroll position) until the new ones arrive.
    pub(super) fn refresh_checks(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.item() else {
            return;
        };
        self.extras.request += 1;
        let request = self.extras.request;
        let key = item.key();
        let service = self.service.clone();
        let task = cx
            .background_executor()
            .spawn(async move { service.checks(&item) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.checks_refreshed(&key, request, result, cx)
            });
        })
        .detach();
    }
    pub(super) fn checks_refreshed(
        &mut self,
        key: &str,
        request: u64,
        result: Result<Checks, String>,
        cx: &mut Context<Self>,
    ) {
        if self.list.selected.as_deref() == Some(key)
            && self.detail.tab == Tab::Checks
            && request == self.extras.request
            && let Ok(checks) = result
        {
            self.extras.checks = Some(checks);
            cx.notify();
        }
    }

    pub(super) fn diff_view(&self) -> AnyElement {
        div()
            .min_h_0()
            .flex_1()
            .flex()
            .flex_col()
            .when(self.extras.loading, |d| {
                d.child(message("Loading changes…"))
            })
            .when_some(self.extras.error.clone(), |d, text| d.child(error(text)))
            .when(self.extras.diff_truncated.is_some(), |d| {
                d.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(self.extras.diff_view.clone()),
                )
            })
            .when(self.extras.diff_truncated == Some(true), |d| {
                d.child(message(
                    "This diff is truncated. Open the pull request to see all changes.",
                ))
            })
            .into_any_element()
    }

    pub(super) fn checks_view(&self, cx: &mut Context<Self>) -> AnyElement {
        div().id("inbox-checks-scroll").min_h_0().flex_1().overflow_y_scroll().px(px(12.)).py(px(20.))
            .when(self.extras.loading, |d| d.child(message("Loading checks…")))
            .when_some(self.extras.error.clone(), |d, text| d.child(error(text)))
            .when_some(self.extras.checks.clone(), |d, checks| {
                let failed = checks.checks.iter().filter(|c| failed_check(&c.state)).cloned().collect::<Vec<_>>();
                d.when(checks.checks.is_empty(), |d| d.child(message("No checks reported")))
                    .when(!failed.is_empty(), |d| d.child(div().mb(px(12.)).flex().items_center().gap(px(8.))
                        .child(div().flex_1().text_size(px(12.)).text_color(content(0.7)).child(format!("{} failing checks", failed.len())))
                        .child(action("inbox-fix-checks", "Fix with agent").bg(content(0.1)).on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(mut item) = this.item() {
                                if item.project_path.is_empty() { item.project_path = this.actions.start_project.to_string_lossy().into_owned(); }
                                let evidence = failed.iter().map(|check| format!("{}: {} {}", check.name, check.state, check.url.as_deref().unwrap_or(""))).collect::<Vec<_>>().join("\n");
                                let prompt = format!("Investigate and repair the failing CI checks for {} {}: {}\n{}\n\n{}\n\nRead the check logs, reproduce the failures, implement the fix, and run relevant checks.", item.repo, item.reference(), item.title, item.url, evidence);
                                cx.emit(Event::StartSession { item: Box::new(item), prompt });
                            }
                        })))))
                    .children(checks.checks.iter().enumerate().map(|(ix, check)| {
                        let state = check.state.to_lowercase();
                        let color: Hsla = if matches!(state.as_str(), "success" | "neutral" | "skipped") { rgb(0x4ade80).into() }
                            else if failed_check(&state) { rgb(crate::ui::DANGER).into() }
                            else { rgb(crate::ui::WARNING).into() };
                        let url = check.url.clone();
                        div().id(("inbox-check", ix)).py(px(12.)).border_b_1().border_color(content(0.07)).flex().items_center().gap(px(10.))
                            .child(icon(if state == "success" { "check-circle" } else { "circle-dot" }, 15.).text_color(color))
                            .child(div().flex_1().min_w_0().child(div().text_size(px(12.)).text_color(content(0.85)).child(check.name.clone()))
                                .child(div().text_size(px(11.)).text_color(content(0.4)).child(check.workflow.clone())))
                            .child(div().text_size(px(11.)).text_color(color).child(check.state.replace('_', " ").to_lowercase()))
                            .when(url.is_some(), |d| d.child(action(format!("inbox-check-link-{ix}"), "Details ↗").on_click(move |_, _, cx| { if let Some(url) = &url { cx.open_url(url); } })))
                    }))
            }).into_any_element()
    }
}
